//! Relay blob transfer over the API tunnel.
//!
//! Each operation uses its own `x-relay-leg-class: blob` data leg, preserving the
//! background bandwidth class and physical isolation from chat. The bytes now
//! ride URL-shaped tunnel messages (`GET/POST /v1/blobs`) instead of the
//! previous bespoke blob protocol.

use std::path::Path;

use device_proto::noise::StaticKeypair;
use futures_util::FutureExt;
use serde::Deserialize;

use super::pairing::{PairedRecord, load_paired_record};
use super::tunnel::{BLOB_REQUEST_ID, LegIo, body_frame, body_frames, dial_tunnel_leg};
use crate::blob_helper;
use crate::blob_helper::download::{Download, network};
use crate::blob_helper::error::DownloadError;
use crate::core::{TunnelHeader, TunnelRequest, TunnelResponse};
use crate::gateway_api::{GatewayBlobClient, PATH_BLOBS};

const HEADER_CONTENT_TYPE: &str = "content-type";
const HEADER_CONTENT_LENGTH: &str = "content-length";
const HEADER_CONTENT_SHA256: &str = "x-baybo-content-sha256";
const HEADER_RANGE: &str = "range";

fn paired_record() -> Result<PairedRecord, String> {
    load_paired_record()?.ok_or_else(|| "not paired; pair a gateway first".into())
}

async fn open_blob_leg(record: &PairedRecord) -> Result<LegIo, String> {
    let local = StaticKeypair::from_parts(record.noise_public, record.noise_secret);
    dial_tunnel_leg(record, &local, remote_host_protocol::relay::LegClass::Blob).await
}

async fn fetch_download<F: super::tunnel::TunnelFrames>(
    leg: &mut LegIo<F>,
    blob_id: &str,
    part: &mut Download,
) -> Result<(), DownloadError> {
    let headers = part
        .range()
        .map(|range| TunnelHeader::new(HEADER_RANGE, range))
        .into_iter()
        .collect();
    network(leg.send(&TunnelRequest::Head {
        request_id: BLOB_REQUEST_ID,
        method: "GET".into(),
        path: format!("{PATH_BLOBS}/{blob_id}"),
        headers,
        body_len: None,
        report_progress: false,
    }))
    .await?;

    let response = network(leg.next_response()).await?;
    let head = leg
        .head_of(response, BLOB_REQUEST_ID)
        .map_err(String::from)?;
    let range = head
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("content-range"))
        .map(|h| h.value.as_str());
    part.begin(head.status, head.body_len, range).await?;
    if head.body_len == Some(0) {
        return Ok(());
    }

    // A 206 starts a new HTTP response body at offset zero, even when
    // the first byte of that body belongs far into the file.
    let mut received = 0;
    loop {
        match network(leg.next_response()).await? {
            TunnelResponse::Body {
                request_id,
                offset,
                data,
                last,
            } => {
                if request_id != BLOB_REQUEST_ID || offset != received {
                    return Err(DownloadError::Failed(
                        "unexpected blob body id or offset".into(),
                    ));
                }
                part.write(&data).await?;
                received += data.len() as u64;
                if last {
                    return Ok(());
                }
            }
            TunnelResponse::Error { status, .. } => {
                return Err(DownloadError::Failed(format!(
                    "download failed: HTTP {status}"
                )));
            }
            TunnelResponse::Head { .. } | TunnelResponse::Progress { .. } => {
                return Err(DownloadError::Failed(
                    "unexpected frame in blob body".into(),
                ));
            }
        }
    }
}

async fn upload_bytes(
    bytes: Vec<u8>,
    mime_type: String,
    deck_card: Option<String>,
) -> Result<String, String> {
    let expected_hex = blob_helper::bytes_sha256_hex(&bytes);
    let blob_id =
        upload_bytes_over_tunnel(&bytes, &mime_type, &expected_hex, deck_card.as_deref()).await?;
    blob_helper::cache_uploaded_bytes_best_effort(&expected_hex, &bytes).await;
    Ok(blob_id)
}

async fn upload_bytes_over_tunnel(
    bytes: &[u8],
    mime_type: &str,
    expected_hex: &str,
    deck_card: Option<&str>,
) -> Result<String, String> {
    let size = bytes.len() as u64;
    let mut leg = open_upload_leg(mime_type, expected_hex, size, deck_card, false).await?;
    for frame in body_frames(BLOB_REQUEST_ID, bytes) {
        leg.send(&frame).await?;
    }
    finish_upload(leg, expected_hex, |_| {}).await
}

async fn upload_file(
    path: String,
    mime_type: String,
    deck_card: Option<String>,
    progress: blob_helper::ProgressSink,
) -> Result<String, String> {
    let source = Path::new(&path);
    let digest = blob_helper::hash_upload_file(source).await?;
    upload_file_over_tunnel(source, &mime_type, &digest, deck_card.as_deref(), progress).await
}

async fn upload_file_over_tunnel(
    source: &Path,
    mime_type: &str,
    digest: &blob_helper::FileDigest,
    deck_card: Option<&str>,
    progress: blob_helper::ProgressSink,
) -> Result<String, String> {
    // The head declares the digest, so the file is hashed BEFORE a byte of it
    // is dialed for — hence the second read here rather than one streaming pass.
    let tee = blob_helper::UploadCacheTee::open(&digest.hex).await;
    let mut reader = blob_helper::UploadReader::open(
        source,
        digest.len,
        crate::core::MAX_TUNNEL_CHUNK,
        progress,
        tee.clone(),
    )
    .await?;
    let mut leg = open_upload_leg(mime_type, &digest.hex, digest.len, deck_card, true).await?;
    let mut offset = 0u64;
    while let Some(chunk) = reader.next_chunk().await? {
        let len = chunk.len() as u64;
        leg.send(&body_frame(BLOB_REQUEST_ID, offset, digest.len, chunk))
            .await?;
        offset += len;
        leg.drain_ready_progress(BLOB_REQUEST_ID, |received| reader.acknowledged(received))?;
    }
    let blob_id = finish_upload(leg, &digest.hex, |received| reader.acknowledged(received)).await?;
    tee.publish().await;
    Ok(blob_id)
}

async fn open_upload_leg(
    mime_type: &str,
    expected_hex: &str,
    size: u64,
    deck_card: Option<&str>,
    report_progress: bool,
) -> Result<LegIo, String> {
    let mut leg = open_blob_leg(&paired_record()?).await?;

    let mut headers = vec![
        TunnelHeader::new(HEADER_CONTENT_TYPE, mime_type),
        TunnelHeader::new(HEADER_CONTENT_LENGTH, size.to_string()),
        TunnelHeader::new(HEADER_CONTENT_SHA256, expected_hex),
    ];
    if let Some(card_id) = deck_card {
        headers.push(TunnelHeader::new(
            crate::gateway_api::HEADER_DECK_CARD,
            card_id,
        ));
    }
    leg.send(&TunnelRequest::Head {
        request_id: BLOB_REQUEST_ID,
        method: "POST".into(),
        path: PATH_BLOBS.into(),
        headers,
        body_len: Some(size),
        report_progress,
    })
    .await?;
    Ok(leg)
}

/// Wait out the gateway's answer to an upload. Most of a relay upload's time is
/// spent HERE, not in the send loop: the socket accepts the whole body long
/// before the relay lets it through, so `on_progress` is what keeps the count
/// moving while the gateway takes the rest in.
async fn finish_upload(
    mut leg: LegIo,
    expected_hex: &str,
    on_progress: impl FnMut(u64),
) -> Result<String, String> {
    let head = leg
        .expect_upload_response_head(BLOB_REQUEST_ID, on_progress)
        .await?;
    let body = leg
        .collect_response_body(BLOB_REQUEST_ID, head.body_len)
        .await?;
    leg.close().await;
    if !(200..300).contains(&head.status) {
        return Err(format!("upload failed: HTTP {}", head.status));
    }
    #[derive(Deserialize)]
    struct BlobIdResp {
        blob_id: String,
    }
    let parsed: BlobIdResp =
        serde_json::from_slice(&body).map_err(|e| format!("decode blob id: {e}"))?;
    blob_helper::ensure_blob_id_matches(expected_hex, &parsed.blob_id)?;
    Ok(parsed.blob_id)
}

#[allow(clippy::manual_async_fn)]
impl GatewayBlobClient for super::GatewayApi {
    async fn get_poster(&self, path: String) -> Result<Vec<u8>, String> {
        let mut leg = open_blob_leg(&paired_record()?).await?;
        let body = fetch_poster(&mut leg, path).await;
        leg.close().await;
        body
    }

    fn upload_blob(
        &self,
        bytes: Vec<u8>,
        mime_type: String,
        deck_card: Option<String>,
    ) -> impl std::future::Future<Output = Result<String, String>> + Send + '_ {
        async move { upload_bytes(bytes, mime_type, deck_card).await }
    }

    fn upload_blob_file(
        &self,
        path: String,
        mime_type: String,
        deck_card: Option<String>,
        progress: blob_helper::ProgressSink,
    ) -> impl std::future::Future<Output = Result<String, String>> + Send + '_ {
        async move { upload_file(path, mime_type, deck_card, progress).await }
    }

    async fn download_blob(&self, blob_id: &str, part: &mut Download) -> Result<(), DownloadError> {
        let mut leg = network(open_blob_leg(&paired_record()?)).await?;
        fetch_download(&mut leg, blob_id, part).await?;
        // A one-shot leg can be dropped if writing the close frame would block.
        let _ = leg.close().now_or_never();
        Ok(())
    }
}

async fn fetch_poster<F: super::tunnel::TunnelFrames>(
    leg: &mut LegIo<F>,
    path: String,
) -> Result<Vec<u8>, String> {
    leg.send(&TunnelRequest::Head {
        request_id: BLOB_REQUEST_ID,
        method: "GET".into(),
        path,
        headers: Vec::new(),
        body_len: None,
        report_progress: false,
    })
    .await?;
    let head = leg.expect_response_head(BLOB_REQUEST_ID).await?;
    crate::gateway_api::check_poster_response(head.status, head.body_len)?;
    Ok(leg
        .collect_response_body(BLOB_REQUEST_ID, head.body_len)
        .await?)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::tunnel::testing::{ScriptedFrames, body, head};
    use super::*;
    use crate::blob_helper::download::ensure_cached;
    use crate::blob_helper::testing::RecordingProgress;

    fn chunk(offset: u64, bytes: &[u8], last: bool) -> TunnelResponse {
        TunnelResponse::Body {
            request_id: BLOB_REQUEST_ID,
            offset,
            data: bytes.to_vec(),
            last,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_leg_resumes_at_the_file_offset_with_a_zero_based_body() {
        let bytes = b"abcdefghij";
        let blob_id = format!("sha256:{}.ab", blob_helper::bytes_sha256_hex(bytes));
        let progress = Arc::new(RecordingProgress::default());
        let mut legs = [
            ScriptedFrames::new(vec![vec![
                head(BLOB_REQUEST_ID, 200, 10),
                chunk(0, b"abcd", false),
            ]]),
            ScriptedFrames::new(vec![vec![
                TunnelResponse::Head {
                    request_id: BLOB_REQUEST_ID,
                    status: 206,
                    headers: vec![TunnelHeader::new("content-range", "bytes 4-9/10")],
                    body_len: Some(6),
                    reuse: None,
                },
                chunk(0, b"efg", false),
                chunk(3, b"hij", true),
            ]]),
        ]
        .into_iter();
        let mut requests = Vec::new();
        let entry = ensure_cached(&blob_id, Some(progress.clone()), async |part| {
            let mut leg = LegIo::new(legs.next().expect("unexpected redial"));
            let result = fetch_download(&mut leg, &blob_id, part).await;
            let [TunnelRequest::Head { headers, .. }] = leg.sent() else {
                panic!("expected GET")
            };
            requests.push(headers.clone());
            result
        })
        .await
        .unwrap();

        assert_eq!(
            requests,
            [vec![], vec![TunnelHeader::new("range", "bytes=4-")]]
        );
        assert_eq!(blob_helper::read_cached(&entry).await.unwrap(), bytes);
        let ticks = progress.ticks.lock();
        assert!(ticks.contains(&(4, Some(10))));
        assert_eq!(ticks.last(), Some(&(10, Some(10))));
        assert!(ticks.windows(2).all(|pair| pair[0].0 <= pair[1].0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_leg_times_out_and_a_later_tap_still_resumes() {
        let bytes = b"preserved";
        let id = format!("sha256:{}.cd", blob_helper::bytes_sha256_hex(bytes));
        let entry = blob_helper::cache_entry(&id).await.unwrap();
        tokio::fs::write(entry.part_path(), &bytes[..3])
            .await
            .unwrap();
        let mut attempts = 0;
        let failed = ensure_cached(&id, None, async |part| {
            attempts += 1;
            let mut leg = LegIo::new(ScriptedFrames::silent());
            fetch_download(&mut leg, &id, part).await
        })
        .await;
        assert_eq!(failed.err().as_deref(), Some("download timed out"));
        assert_eq!(attempts, 5);
        assert!(!blob_helper::is_cached(&id).await);
        assert_eq!(tokio::fs::read(entry.part_path()).await.unwrap(), b"pre");

        ensure_cached(&id, None, async |part| {
            assert_eq!(part.range().as_deref(), Some("bytes=3-"));
            let mut leg = LegIo::new(ScriptedFrames::new(vec![vec![
                head(BLOB_REQUEST_ID, 206, 6),
                body(BLOB_REQUEST_ID, b"served"),
            ]]));
            fetch_download(&mut leg, &id, part).await
        })
        .await
        .unwrap();
        assert_eq!(blob_helper::read_cached(&entry).await.unwrap(), bytes);
    }

    #[tokio::test]
    async fn a_bad_frame_fails_without_appending_or_losing_the_prefix() {
        let id = format!("sha256:{}.ef", blob_helper::bytes_sha256_hex(b"prefix"));
        let entry = blob_helper::cache_entry(&id).await.unwrap();
        tokio::fs::write(entry.part_path(), b"pre").await.unwrap();
        for frame in [
            chunk(3, b"fix", true),
            body(99, b"fix"),
            body(BLOB_REQUEST_ID, b"long"),
        ] {
            let result = ensure_cached(&id, None, async |part| {
                let mut leg = LegIo::new(ScriptedFrames::new(vec![vec![
                    head(BLOB_REQUEST_ID, 206, 3),
                    frame.clone(),
                ]]));
                fetch_download(&mut leg, &id, part).await
            })
            .await;
            assert!(result.is_err());
            assert!(!blob_helper::is_cached(&id).await);
            assert_eq!(tokio::fs::read(entry.part_path()).await.unwrap(), b"pre");
        }
    }

    #[tokio::test]
    async fn poster_body_must_match_a_bounded_successful_response() {
        let jpeg = [0xff, 0xd8, 0xff, 0xd9];
        for (status, len) in [(200, 4), (200, 3), (200, 5), (200, u64::MAX), (404, 4)] {
            let mut leg = LegIo::new(ScriptedFrames::new(vec![vec![
                head(BLOB_REQUEST_ID, status, len),
                body(BLOB_REQUEST_ID, &jpeg),
            ]]));
            let response = fetch_poster(&mut leg, "/v1/blobs/clip/poster".into()).await;
            if status == 200 && len == jpeg.len() as u64 {
                assert_eq!(response.unwrap(), jpeg);
            } else {
                assert!(response.is_err());
            }
        }
    }
}
