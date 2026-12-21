use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path as RoutePath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use baybo_process::{HostTool, ProcessManager};
use baybo_store::StorageError;
use bytes::Bytes;
use parking_lot::Mutex;
use tokio::process::Command;
use tokio::sync::{OnceCell, Semaphore};

use super::WsChannelState;

const CACHE_ENTRIES: usize = 64;
const MAX_JPEG_BYTES: usize = 512 * 1024;
const MAX_DECODERS: usize = 2;
const POSTER_TIMEOUT: Duration = Duration::from_secs(10);

// Exclude playlists and external protocols. Only the verified local payload
// may be read, even if the uploader supplied a misleading MIME type.
const DEMUXERS: &str =
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,flv,mpeg,mpegts,ogg,asf,h264,hevc";
// Keep frame zero when usable. After a blank opening let a fade develop
// before selecting another frame. Padding retains the last usable frame
// even when the entire clip is shorter than that delay.
const FILTER: &str = concat!(
    "setpts=PTS-STARTPTS,",
    "scale=w='min(768,iw)':h='min(768,ih)':force_original_aspect_ratio=decrease:force_divisible_by=2:out_range=full,",
    "format=yuvj420p,signalstats,",
    "metadata=mode=select:key=lavfi.signalstats.YAVG:value=15:function=greater,",
    "metadata=mode=select:key=lavfi.signalstats.YAVG:value=248:function=less,",
    "tpad=stop_mode=clone:stop_duration=0.5,select='eq(t,0)+gte(t,0.45)'"
);

type Poster = Arc<OnceCell<Bytes>>;

/// Shared across the dashboard, device and tunnel routers of one gateway.
pub struct VideoPosters {
    processes: Arc<ProcessManager>,
    slots: Semaphore,
    cache: Mutex<VecDeque<(PathBuf, Poster)>>,
}

impl VideoPosters {
    pub fn new(processes: Arc<ProcessManager>) -> Self {
        Self {
            processes,
            slots: Semaphore::new(MAX_DECODERS),
            cache: Mutex::new(VecDeque::new()),
        }
    }

    async fn jpeg(&self, path: &Path) -> Result<Bytes, StatusCode> {
        let cell = {
            let mut cache = self.cache.lock();
            if let Some((_, cell)) = cache.iter().find(|(key, _)| key == path) {
                Arc::clone(cell)
            } else {
                if cache.len() == CACHE_ENTRIES {
                    cache.pop_front();
                }
                let cell = Arc::new(OnceCell::new());
                cache.push_back((path.to_owned(), Arc::clone(&cell)));
                cell
            }
        };
        let job = cell.get_or_try_init(|| self.decode(path));
        tokio::time::timeout(POSTER_TIMEOUT, job)
            .await
            .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
            .cloned()
    }

    async fn decode(&self, path: &Path) -> Result<Bytes, StatusCode> {
        let _slot = self
            .slots
            .acquire()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let ffmpeg = HostTool::ffmpeg();
        let mut command = Command::new(ffmpeg.path());
        command
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .args(["-nostdin", "-threads", "2", "-filter_threads", "1"])
            .args(["-protocol_whitelist", "file", "-format_whitelist", DEMUXERS])
            .args(["-max_pixels", "33554432", "-t", "4", "-i"])
            .arg(path)
            .args(["-map", "0:V:0", "-an", "-vf", FILTER, "-frames:v", "1"])
            .args([
                "-threads",
                "1",
                "-q:v",
                "4",
                "-c:v",
                "mjpeg",
                "-f",
                "image2pipe",
                "pipe:1",
            ]);
        let child = self
            .processes
            .spawn(&mut command, "video-poster")
            .map_err(|err| {
                tracing::warn!("{}", ffmpeg.launch_failure(err));
                StatusCode::SERVICE_UNAVAILABLE
            })?;
        let output = child
            .wait_with_output()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if !output.status.success()
            || output.stdout.is_empty()
            || output.stdout.len() > MAX_JPEG_BYTES
        {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        Ok(Bytes::from(output.stdout))
    }
}

fn store_error(err: StorageError) -> StatusCode {
    match err {
        StorageError::NotFound(_) => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(super) async fn get(
    State(state): State<WsChannelState>,
    RoutePath(blob_id): RoutePath<String>,
) -> Result<Response, StatusCode> {
    // Validate the full capability on every hit. Two different read tokens
    // can refer to the same content-addressed local path.
    let meta = state.blob_store.stat(&blob_id).await.map_err(store_error)?;
    if !meta.mime_type.to_ascii_lowercase().starts_with("video/") {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let path = state
        .blob_store
        .local_path(&blob_id)
        .await
        .map_err(store_error)?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let jpeg = state.video_posters.jpeg(&path).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/jpeg"),
            (header::CACHE_CONTROL, "private, no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        jpeg,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::server::build_admin_router_for_tests;
    use crate::test_support::build_test_deps;

    fn request(id: &str, token: &str) -> Request<Body> {
        Request::get(format!("/v1/blobs/{id}/poster"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn non_video_and_unauthenticated_requests_never_start_a_decoder() {
        let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
        let app = build_admin_router_for_tests(&tg.deps);
        let blob = tg
            .deps
            .stores
            .blob
            .put(b"file", "text/plain", None)
            .await
            .unwrap();
        let denied = app
            .clone()
            .oneshot(request(&blob.blob_id, "invalid"))
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        let resp = app
            .oneshot(request(&blob.blob_id, &tg.deps.admin_token))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(tg.deps.video_posters.cache.lock().is_empty());
    }

    async fn test_video(service: &VideoPosters, source: &str) -> Option<Vec<u8>> {
        let mut command = Command::new(HostTool::ffmpeg().path());
        command.stdout(Stdio::piped()).stderr(Stdio::piped()).args([
            "-nostdin", "-v", "error", "-f", "lavfi", "-i", source, "-c:v", "ffv1", "-f",
            "matroska", "pipe:1",
        ]);
        let child = match service.processes.spawn(&mut command, "test-video") {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(err) => panic!("{err}"),
        };
        let output = child.wait_with_output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Some(output.stdout)
    }

    #[tokio::test]
    async fn fade_in_and_short_blank_intro_reach_the_same_visible_frame() {
        let service = VideoPosters::new(ProcessManager::transient());
        let dir = tempfile::tempdir().unwrap();
        let mut posters = Vec::new();
        for (i, source) in [
            "color=yellow:size=160x90:duration=1,drawbox=color=red:t=fill:enable='gt(t,0)'",
            "color=yellow:size=160x90:duration=1,fade=in:duration=0.4",
            "color=yellow:size=160x90:duration=0.2,drawbox=color=white:t=fill:enable='lt(t,0.08)'",
        ]
        .iter()
        .enumerate()
        {
            let Some(bytes) = test_video(&service, source).await else {
                return;
            };
            let path = dir.path().join(format!("{i}.mkv"));
            tokio::fs::write(&path, bytes).await.unwrap();
            posters.push(service.jpeg(&path).await.unwrap());
        }
        assert!(posters.iter().all(|poster| poster == &posters[0]));
    }

    #[tokio::test]
    async fn blank_black_and_white_frames_are_not_posters() {
        let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
        let Some(video) = test_video(
            &tg.deps.video_posters,
            "color=black:size=160x90:duration=1,drawbox=color=white:t=fill:enable='gte(t,0.5)'",
        )
        .await
        else {
            return;
        };
        let blob = tg
            .deps
            .stores
            .blob
            .put(&video, "video/x-matroska", None)
            .await
            .unwrap();
        let response = build_admin_router_for_tests(&tg.deps)
            .oneshot(request(&blob.blob_id, &tg.deps.admin_token))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn video_poster_skips_black_and_rechecks_capability_on_cache_hits() {
        let tg = build_test_deps("127.0.0.1:0".parse().unwrap()).await;
        let app = build_admin_router_for_tests(&tg.deps);
        let service = &tg.deps.video_posters;
        let Some(video) = test_video(
            service,
            "color=black:size=160x90:duration=1,drawbox=color=red:t=fill:enable='gte(t,0.5)'",
        )
        .await
        else {
            return;
        };
        let blob = tg
            .deps
            .stores
            .blob
            .put(&video, "video/x-matroska", None)
            .await
            .unwrap();
        let get = |id: &str| app.clone().oneshot(request(id, &tg.deps.admin_token));
        let (a, b) = tokio::join!(get(&blob.blob_id), get(&blob.blob_id));
        let response = a.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
        let length: usize = response.headers()[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let jpeg = to_bytes(response.into_body(), MAX_JPEG_BYTES)
            .await
            .unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        assert_eq!(jpeg.len(), length);
        assert_eq!(
            jpeg,
            to_bytes(b.unwrap().into_body(), MAX_JPEG_BYTES)
                .await
                .unwrap()
        );
        assert_eq!(service.cache.lock().len(), 1);
        let forged = format!("{}0", blob.blob_id);
        assert_eq!(get(&forged).await.unwrap().status(), StatusCode::NOT_FOUND);
    }
}
