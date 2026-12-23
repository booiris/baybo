//! The client half of an API tunnel leg: dial, then drive requests over it.
//!
//! One leg is one ordered Noise stream. [`LegIo`] owns it whole — the socket, the
//! `ApiTunnelSession` (a `TransportState` plus a reassembler), the frames decoded
//! but not yet consumed, and the next request id — because every one of those is
//! only meaningful in lockstep with the others. Handing them around as loose
//! `&mut` arguments is what let the three bugs below live here for as long as they
//! did.
//!
//! ## What a leg may not do
//!
//! * **Interleave requests.** The Noise transport is stateful and ordered;
//!   decrypting out of order is fatal. A `LegIo` is therefore moved, never shared:
//!   whoever holds it is the only writer.
//! * **Survive a desync.** If a response arrives for the wrong request id, or the
//!   body of one request is still on the wire when the next head goes out, the
//!   stream's meaning is gone. There is no recovery — drop the leg.

use std::collections::VecDeque;
use std::time::Duration;

use device_proto::noise::StaticKeypair;
use futures_util::FutureExt;

use super::carrier;
use super::dial::dial_content_join;
use super::leg_pool::BindingKey;
use super::pairing::PairedRecord;
use crate::core::{
    ApiTunnelSession, ContentHandshake, TunnelHeader, TunnelRequest, TunnelResponse,
};
use crate::transport::LegSocket;

pub(crate) use device_proto::api_tunnel::TunnelReuse;

/// The id every request on a one-shot blob leg carries. Blob legs are never
/// reused (the gateway refuses to advertise reuse on them), so their ids never
/// need to advance.
pub(crate) const BLOB_REQUEST_ID: u64 = 1;

const TUNNEL_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// A leg that can no longer be trusted, and why.
///
/// The distinction is the whole point: a `Dead` leg must never be reused, while a
/// gateway that simply answered "no" left the stream perfectly intact.
#[derive(Debug)]
pub(crate) enum LegError {
    /// The transport failed, or the framing desynced. The leg is finished.
    Dead(String),
    /// The gateway answered with a non-2xx status. Its body has been drained, so
    /// the leg itself is still usable.
    Http { status: u16 },
}

impl LegError {
    pub(crate) fn dead(reason: impl Into<String>) -> Self {
        Self::Dead(reason.into())
    }
}

impl std::fmt::Display for LegError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dead(reason) => write!(f, "{reason}"),
            Self::Http { status } => write!(f, "api request failed: HTTP {status}"),
        }
    }
}

impl From<LegError> for String {
    fn from(e: LegError) -> Self {
        e.to_string()
    }
}

/// A response head, once it has been matched to the request that asked for it.
#[derive(Debug)]
pub(crate) struct ResponseHead {
    pub(crate) status: u16,
    pub(super) headers: Vec<TunnelHeader>,
    pub(crate) body_len: Option<u64>,
    /// The gateway's offer to hold this leg open for another request. `None` from
    /// an old gateway, and from every blob leg — which is what makes "blobs are
    /// never pooled" something this side does not have to remember.
    pub(crate) reuse: Option<TunnelReuse>,
}

/// The wire under a leg: sealed frames in, decoded frames out.
///
/// A seam, not an abstraction for its own sake. It is what makes the framing
/// rules below testable without a relay, a gateway, or a socket — and `recv`
/// returns a `Vec` on purpose, because ONE wire message can decode to several
/// frames and pretending otherwise is one of the bugs this module exists to fix.
pub(crate) trait TunnelFrames: Send {
    fn send(
        &mut self,
        request: &TunnelRequest,
    ) -> impl std::future::Future<Output = Result<(), LegError>> + Send;

    /// Must be cancel safe: [`LegIo::drain_ready_progress`] polls it once and
    /// drops it when nothing is there yet. `NoiseFrames` is, because the socket
    /// read under it is (see `LegReader::next`) and the decrypt after it is
    /// synchronous.
    fn recv(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Vec<TunnelResponse>, LegError>> + Send;

    fn close(&mut self) -> impl std::future::Future<Output = ()> + Send;
}

/// The real wire: msgpack frames sealed into a Noise transport over a leg's
/// socket (the relay's WebSocket, or a direct carrier's stream).
pub(crate) struct NoiseFrames {
    socket: LegSocket,
    session: ApiTunnelSession,
}

impl TunnelFrames for NoiseFrames {
    async fn send(&mut self, request: &TunnelRequest) -> Result<(), LegError> {
        for message in self
            .session
            .seal(request)
            .map_err(|e| LegError::dead(format!("seal tunnel request: {e}")))?
        {
            self.socket
                .send(message)
                .await
                .map_err(|e| LegError::dead(format!("send tunnel request: {e}")))?;
        }
        Ok(())
    }

    async fn recv(&mut self) -> Result<Vec<TunnelResponse>, LegError> {
        let bytes = self
            .socket
            .recv()
            .await
            .map_err(|e| LegError::dead(e.to_string()))?;
        self.session
            .open(&bytes)
            .map_err(|e| LegError::dead(format!("open tunnel response: {e}")))
    }

    async fn close(&mut self) {
        self.socket.close().await;
    }
}

/// A dialed, handshaked API tunnel leg.
pub(crate) struct LegIo<F: TunnelFrames = NoiseFrames> {
    frames: F,
    /// Frames decoded but not yet consumed. The reader used to take the first of a
    /// message's frames and DROP the rest — which held only because the gateway
    /// happens to seal one frame per WebSocket message. That is a coupling, not an
    /// invariant.
    pending: VecDeque<TunnelResponse>,
    /// Ids must strictly increase on a leg; the gateway closes it otherwise.
    next_request_id: u64,
    /// Whether ANY response frame has arrived for the request in flight.
    ///
    /// Not "a valid head arrived" — *any* frame. An `Error`, a frame for the wrong
    /// id, a body before its head: every one of those is still the gateway TALKING,
    /// and past the first word we can no longer claim it did not run the request.
    /// Only silence licenses a replay.
    saw_response: bool,
}

impl<F: TunnelFrames> LegIo<F> {
    pub(crate) fn new(frames: F) -> Self {
        Self {
            frames,
            pending: VecDeque::new(),
            next_request_id: 1,
            saw_response: false,
        }
    }

    /// Claim the next request id on this leg. This is the per-request boundary, so
    /// it is also where `saw_response` resets.
    pub(crate) fn claim_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        self.saw_response = false;
        id
    }

    /// Whether the gateway said anything at all about the request in flight.
    pub(crate) fn saw_response(&self) -> bool {
        self.saw_response
    }

    pub(crate) async fn send(&mut self, request: &TunnelRequest) -> Result<(), LegError> {
        self.frames.send(request).await
    }

    /// The next frame on the leg, whatever it is.
    pub(crate) async fn next_response(&mut self) -> Result<TunnelResponse, LegError> {
        loop {
            if let Some(response) = self.pending.pop_front() {
                // Whatever it turns out to be — an Error, a stray id, a body out of
                // order — the gateway has spoken. Record that BEFORE anyone judges
                // the frame's shape.
                self.saw_response = true;
                return Ok(response);
            }
            self.pending.extend(self.frames.recv().await?);
        }
    }

    /// The head of `request_id`'s response.
    ///
    /// A frame tagged with any other id means the leg's framing is not what we
    /// think it is — most likely the tail of a previous request we failed to
    /// drain. Answering the caller with it would hand request N's bytes to
    /// request N+1, so fail fast instead.
    ///
    /// Note there is no loop here, and that is the fix: the old reader SKIPPED
    /// any frame that was not the shape it wanted, which is precisely how a
    /// leftover body would have been swallowed on the way to the next head.
    pub(crate) async fn expect_response_head(
        &mut self,
        request_id: u64,
    ) -> Result<ResponseHead, LegError> {
        let response = self.next_response().await?;
        self.head_of(response, request_id)
    }

    /// [`Self::expect_response_head`] for a request that set `report_progress`:
    /// the gateway's `Progress` frames for it come first, and each one goes to
    /// `on_progress`.
    ///
    /// It loops, unlike the plain version, but only over `Progress` frames
    /// carrying this request's id. Every other frame gets exactly the plain
    /// version's judgment, so a stray body still fails rather than being
    /// skipped.
    pub(crate) async fn expect_upload_response_head(
        &mut self,
        request_id: u64,
        mut on_progress: impl FnMut(u64),
    ) -> Result<ResponseHead, LegError> {
        loop {
            match self.next_response().await? {
                TunnelResponse::Progress {
                    request_id: id,
                    received,
                } => {
                    self.check_id(id, request_id)?;
                    on_progress(received);
                }
                response => return self.head_of(response, request_id),
            }
        }
    }

    /// Hand `request_id`'s `Progress` frames that have ALREADY arrived to
    /// `on_progress`, without waiting for more.
    ///
    /// An uploader calls this between body chunks. While it is writing it reads
    /// nothing, and the progress queued up behind it would otherwise only surface
    /// once the last chunk is out. Anything that is not a `Progress` frame (an
    /// early answer, say) stays queued for the head read to judge.
    pub(crate) fn drain_ready_progress(
        &mut self,
        request_id: u64,
        mut on_progress: impl FnMut(u64),
    ) -> Result<(), LegError> {
        loop {
            match self.pending.front() {
                Some(TunnelResponse::Progress {
                    request_id: id,
                    received,
                }) => {
                    let (id, received) = (*id, *received);
                    self.check_id(id, request_id)?;
                    self.pending.pop_front();
                    self.saw_response = true;
                    on_progress(received);
                }
                Some(_) => return Ok(()),
                None => match self.frames.recv().now_or_never() {
                    Some(frames) => self.pending.extend(frames?),
                    None => return Ok(()),
                },
            }
        }
    }

    pub(super) fn head_of(
        &self,
        response: TunnelResponse,
        request_id: u64,
    ) -> Result<ResponseHead, LegError> {
        match response {
            TunnelResponse::Head {
                request_id: id,
                status,
                body_len,
                reuse,
                headers,
            } => {
                self.check_id(id, request_id)?;
                Ok(ResponseHead {
                    status,
                    headers,
                    body_len,
                    reuse,
                })
            }
            // The gateway sends an Error INSTEAD of a head, and only ever when the
            // leg is already finished on its side (an Error frame has no `reuse`
            // field, so it could not say otherwise even if it wanted to).
            TunnelResponse::Error { status, reason, .. } => {
                Err(LegError::dead(format!("HTTP {status}: {reason}")))
            }
            TunnelResponse::Body { request_id: id, .. } => {
                self.check_id(id, request_id)?;
                Err(LegError::dead(
                    "tunnel body arrived before its response head".to_string(),
                ))
            }
            TunnelResponse::Progress { request_id: id, .. } => {
                self.check_id(id, request_id)?;
                Err(LegError::dead(
                    "upload progress for a request that did not ask for it".to_string(),
                ))
            }
        }
    }

    /// The body of `request_id`'s response, whatever its status — a non-2xx has a
    /// body too, and leaving it on the wire poisons whatever comes next.
    pub(crate) async fn collect_response_body(
        &mut self,
        request_id: u64,
        body_len: Option<u64>,
    ) -> Result<Vec<u8>, LegError> {
        let mut body = Vec::new();
        if body_len == Some(0) {
            return Ok(body);
        }
        loop {
            match self.next_response().await? {
                TunnelResponse::Body {
                    request_id: id,
                    offset,
                    data,
                    last,
                } => {
                    self.check_id(id, request_id)?;
                    if offset != body.len() as u64 {
                        return Err(LegError::dead(format!(
                            "body offset {offset} != expected {}",
                            body.len()
                        )));
                    }
                    let next = offset.saturating_add(data.len() as u64);
                    if body_len.is_some_and(|len| next > len || (last && next != len)) {
                        return Err(LegError::dead("response body length mismatch"));
                    }
                    body.extend(data);
                    if last {
                        return Ok(body);
                    }
                }
                TunnelResponse::Error { status, reason, .. } => {
                    return Err(LegError::dead(format!("HTTP {status}: {reason}")));
                }
                TunnelResponse::Head { request_id: id, .. } => {
                    self.check_id(id, request_id)?;
                    return Err(LegError::dead(
                        "a second response head arrived mid-body".to_string(),
                    ));
                }
                TunnelResponse::Progress { request_id: id, .. } => {
                    self.check_id(id, request_id)?;
                    return Err(LegError::dead(
                        "upload progress arrived after the response head".to_string(),
                    ));
                }
            }
        }
    }

    fn check_id(&self, got: u64, expected: u64) -> Result<(), LegError> {
        if got == expected {
            return Ok(());
        }
        Err(LegError::dead(format!(
            "tunnel response for request {got}, expected {expected}"
        )))
    }

    pub(crate) async fn close(mut self) {
        self.frames.close().await;
    }
}

/// Dial an API or blob leg: on the live direct carrier when one is usable,
/// and on the relay otherwise. A carrier dial that fails, or exceeds
/// `DIRECT_LEG_DIAL_TIMEOUT`, re-dials this leg on the relay at once; the
/// hub then judges the carrier.
pub(crate) async fn dial_tunnel_leg(
    record: &PairedRecord,
    local: &StaticKeypair,
    leg_class: remote_host_protocol::relay::LegClass,
) -> Result<LegIo, String> {
    let hub = carrier::hub();
    if let Some(lease) = hub.lease(&BindingKey::from(record)) {
        match carrier::dial_leg(
            &lease.handle,
            leg_class,
            || true,
            |socket| tunnel_handshake(socket, record, local),
        )
        .await
        {
            Ok(io) => return Ok(io),
            Err(failure) => {
                log::info!(
                    "carrier leg dial failed, dialing the relay: {}",
                    failure.reason()
                );
                hub.dial_failed(lease.id, &failure);
            }
        }
    }
    let socket = LegSocket::ws(dial_content_join(record, Some(leg_class)).await?);
    tunnel_handshake(socket, record, local).await
}

/// Run the Noise IK initiator over a dialed leg socket, confirming it when the
/// socket is a carrier stream, and wrap the result as a tunnel leg.
pub(crate) async fn tunnel_handshake(
    mut socket: LegSocket,
    record: &PairedRecord,
    local: &StaticKeypair,
) -> Result<LegIo, String> {
    let (handshake, msg1) = ContentHandshake::start(local, &record.gateway_static_pubkey)
        .map_err(|e| format!("start handshake: {e}"))?;
    socket
        .send(msg1)
        .await
        .map_err(|e| format!("send handshake: {e}"))?;
    let msg2 = tokio::time::timeout(TUNNEL_HANDSHAKE_TIMEOUT, socket.recv())
        .await
        .map_err(|_| "handshake timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let mut session = handshake
        .finish_api_tunnel(&msg2)
        .map_err(|e| format!("finish handshake: {e}"))?;
    if socket.confirms_handshake() {
        let confirmation = session
            .confirmation()
            .map_err(|e| format!("confirm handshake: {e}"))?;
        socket
            .send(confirmation)
            .await
            .map_err(|e| format!("send handshake confirmation: {e}"))?;
    }
    Ok(LegIo::new(NoiseFrames { socket, session }))
}

/// Body chunks for `request_id`, sized to the tunnel's chunk ceiling.
///
/// LAZY, and it has to be: an attachment runs to 100 MiB, and it is already held
/// twice (Swift's `Data`, then the `Vec<u8>` that crossed the FFI). Materialising
/// every frame up front would own a third copy of the whole thing before the first
/// byte left the device — enough to have iOS kill an upload that would otherwise
/// have gone through. Only one chunk is alive at a time.
///
/// An EMPTY body is no body at all: the head declares `body_len: None` and not a
/// single `Body` frame goes out. The gateway folds a declared length of zero into
/// its no-body branch and NEVER reads that frame — on a one-shot leg the close
/// reclaimed it, but on a reused one it surfaces as the next request's first
/// frame. (The gateway drops such a straggler by id, but that seatbelt exists for
/// clients already in the field; this one must not need it.)
pub(crate) fn body_frames(
    request_id: u64,
    body: &[u8],
) -> impl Iterator<Item = TunnelRequest> + '_ {
    let size = body.len() as u64;
    let mut offset = 0u64;
    body.chunks(crate::core::MAX_TUNNEL_CHUNK)
        .map(move |chunk| {
            let frame = body_frame(request_id, offset, size, chunk.to_vec());
            offset += chunk.len() as u64;
            frame
        })
}

/// One body frame — the streaming twin of [`body_frames`], for a body that
/// arrives a chunk at a time instead of as one slice. Both spell the `last`
/// rule here, so a streamed body and a buffered one frame identically.
pub(crate) fn body_frame(request_id: u64, offset: u64, size: u64, data: Vec<u8>) -> TunnelRequest {
    let last = offset + data.len() as u64 >= size;
    TunnelRequest::Body {
        request_id,
        offset,
        data,
        last,
    }
}

/// The `Content-Length`-shaped declaration for a request body: `None` for an
/// empty one, so it takes the gateway's no-body path.
pub(crate) fn declared_body_len(body: Option<&[u8]>) -> Option<u64> {
    match body {
        Some(body) if !body.is_empty() => Some(body.len() as u64),
        _ => None,
    }
}

pub(crate) fn content_length_header(len: u64) -> TunnelHeader {
    TunnelHeader::new("content-length", len.to_string())
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::collections::VecDeque as Deque;

    /// A scripted gateway. Each entry is ONE wire message, which may decode to
    /// several frames — the shape that used to lose all but the first.
    pub(crate) struct ScriptedFrames {
        pub(crate) script: Deque<Vec<TunnelResponse>>,
        pub(crate) sent: Vec<TunnelRequest>,
        pub(crate) closed: bool,
        /// A leg that takes writes and never answers — a zombie whose flow a NAT
        /// dropped, or whose socket went with a suspended process. There is no
        /// signal for one but silence, which is what the first-byte budget exists
        /// to bound.
        silent: bool,
    }

    impl ScriptedFrames {
        pub(crate) fn new(script: Vec<Vec<TunnelResponse>>) -> Self {
            Self {
                script: script.into(),
                sent: Vec::new(),
                closed: false,
                silent: false,
            }
        }

        pub(crate) fn silent() -> Self {
            Self {
                silent: true,
                ..Self::new(vec![])
            }
        }
    }

    impl LegIo<ScriptedFrames> {
        pub(crate) fn sent(&self) -> &[TunnelRequest] {
            &self.frames.sent
        }
    }

    impl TunnelFrames for ScriptedFrames {
        async fn send(&mut self, request: &TunnelRequest) -> Result<(), LegError> {
            self.sent.push(request.clone());
            Ok(())
        }

        async fn recv(&mut self) -> Result<Vec<TunnelResponse>, LegError> {
            if self.silent {
                std::future::pending::<()>().await;
            }
            self.script
                .pop_front()
                .ok_or_else(|| LegError::dead("scripted gateway ran out of messages"))
        }

        async fn close(&mut self) {
            self.closed = true;
        }
    }

    pub(crate) fn head(request_id: u64, status: u16, body_len: u64) -> TunnelResponse {
        reusable_head(request_id, status, body_len, None)
    }

    /// A head from a gateway that offers to hold the leg open.
    pub(crate) fn reusable_head(
        request_id: u64,
        status: u16,
        body_len: u64,
        reuse: Option<TunnelReuse>,
    ) -> TunnelResponse {
        TunnelResponse::Head {
            request_id,
            status,
            headers: vec![],
            body_len: Some(body_len),
            reuse,
        }
    }

    pub(crate) fn progress(request_id: u64, received: u64) -> TunnelResponse {
        TunnelResponse::Progress {
            request_id,
            received,
        }
    }

    pub(crate) fn body(request_id: u64, data: &[u8]) -> TunnelResponse {
        TunnelResponse::Body {
            request_id,
            offset: 0,
            data: data.to_vec(),
            last: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    /// The gateway reports an upload's progress ahead of its answer, and the
    /// wait for that answer is where a relay upload spends most of its time.
    #[tokio::test]
    async fn an_upload_head_wait_reports_progress_on_the_way() {
        let mut leg = LegIo::new(ScriptedFrames::new(vec![
            vec![progress(1, 0), progress(1, 40)],
            vec![progress(1, 100), head(1, 201, 2)],
        ]));
        let mut seen = Vec::new();

        let id = leg.claim_request_id();
        let response = leg
            .expect_upload_response_head(id, |received| seen.push(received))
            .await
            .expect("head");

        assert_eq!(response.status, 201);
        assert_eq!(seen, [0, 40, 100]);
    }

    /// A progress frame is still a frame for SOME request, and one carrying
    /// another id means the framing is not what we think — same as a stray body.
    #[tokio::test]
    async fn progress_for_another_request_is_a_desync() {
        let mut leg = LegIo::new(ScriptedFrames::new(vec![vec![
            progress(2, 10),
            head(1, 201, 2),
        ]]));

        let id = leg.claim_request_id();
        assert!(leg.expect_upload_response_head(id, |_| {}).await.is_err());
    }

    /// Only a request that set `report_progress` may be sent a `Progress`. One
    /// anywhere else is a gateway we no longer understand.
    #[tokio::test]
    async fn unrequested_progress_kills_the_leg() {
        let mut leg = LegIo::new(ScriptedFrames::new(vec![vec![
            progress(1, 10),
            head(1, 200, 2),
        ]]));

        let id = leg.claim_request_id();
        assert!(leg.expect_response_head(id).await.is_err());

        let mut leg = LegIo::new(ScriptedFrames::new(vec![vec![
            head(1, 200, 2),
            progress(1, 10),
        ]]));
        let id = leg.claim_request_id();
        let response = leg.expect_response_head(id).await.expect("head");
        assert!(
            leg.collect_response_body(id, response.body_len)
                .await
                .is_err(),
            "progress never follows the head"
        );
    }

    /// Between chunks the uploader takes what has already arrived and no more,
    /// and leaves an early answer queued for the head read to judge.
    #[tokio::test]
    async fn draining_progress_takes_only_what_is_ready_and_keeps_the_head() {
        let mut leg = LegIo::new(ScriptedFrames::new(vec![vec![
            progress(1, 10),
            progress(1, 20),
            head(1, 413, 0),
        ]]));
        let mut seen = Vec::new();

        let id = leg.claim_request_id();
        leg.drain_ready_progress(id, |received| seen.push(received))
            .expect("drain");
        assert_eq!(seen, [10, 20]);
        assert!(leg.saw_response(), "the gateway has spoken");

        let response = leg
            .expect_upload_response_head(id, |_| panic!("no progress left"))
            .await
            .expect("the early answer is still there");
        assert_eq!(response.status, 413);
    }

    /// Nothing on the wire yet: the drain must return at once, not wait.
    #[tokio::test]
    async fn draining_progress_never_waits_for_the_gateway() {
        let mut leg = LegIo::new(ScriptedFrames::silent());

        let id = leg.claim_request_id();
        leg.drain_ready_progress(id, |_| panic!("nothing arrived"))
            .expect("an idle leg is not an error");
        assert!(!leg.saw_response());
    }

    /// One wire message can decode to several frames. The reader took the first and
    /// dropped the rest — safe only for as long as the gateway happened to seal one
    /// frame per message, which is a coupling nobody wrote down.
    #[tokio::test]
    async fn every_frame_in_one_wire_message_is_kept() {
        let mut leg = LegIo::new(ScriptedFrames::new(vec![vec![
            head(1, 200, 2),
            body(1, b"hi"),
        ]]));

        let id = leg.claim_request_id();
        let response = leg.expect_response_head(id).await.expect("head");
        assert_eq!(response.status, 200);
        assert_eq!(
            leg.collect_response_body(id, response.body_len)
                .await
                .expect("body"),
            b"hi",
            "the body rode the SAME message as the head"
        );
    }

    /// A non-2xx carries a body like anything else. Returning without draining it
    /// leaves those bytes on the wire for the next request to mistake for its own —
    /// and `chat_lookup_message`'s 404 is the ordinary result of an outbox rebase,
    /// so this is a hot path, not a corner.
    #[tokio::test]
    async fn a_404_body_is_drained_and_the_next_request_gets_its_own() {
        let mut leg = LegIo::new(ScriptedFrames::new(vec![
            vec![head(1, 404, 9)],
            vec![body(1, b"not found")],
            vec![head(2, 200, 4)],
            vec![body(2, b"[{}]")],
        ]));

        let first = leg.claim_request_id();
        let response = leg.expect_response_head(first).await.expect("head");
        assert_eq!(response.status, 404);
        assert_eq!(
            leg.collect_response_body(first, response.body_len)
                .await
                .expect("the 404's body must be drained"),
            b"not found"
        );

        let second = leg.claim_request_id();
        assert_eq!(second, 2, "ids strictly increase on a leg");
        let response = leg.expect_response_head(second).await.expect("head");
        let body = leg
            .collect_response_body(second, response.body_len)
            .await
            .expect("body");
        assert_eq!(body, b"[{}]", "and not the tail of the 404");
    }

    /// The fail-fast that makes the drain rule enforceable: a frame for the wrong
    /// request is a desync, not something to skip past. The old reader silently
    /// skipped any frame it did not want — which is exactly how request N's
    /// leftovers would have been handed to request N+1.
    #[tokio::test]
    async fn a_response_for_another_request_kills_the_leg() {
        let mut leg = LegIo::new(ScriptedFrames::new(vec![vec![head(7, 200, 0)]]));

        let id = leg.claim_request_id();
        let err = leg
            .expect_response_head(id)
            .await
            .expect_err("a head for request 7 must not answer request 1");
        assert!(matches!(err, LegError::Dead(_)), "{err:?}");
    }

    /// The same rule inside the body: a stray body frame from a previous request
    /// must not be appended to this one's.
    #[tokio::test]
    async fn a_body_for_another_request_kills_the_leg() {
        let mut leg = LegIo::new(ScriptedFrames::new(vec![
            vec![head(1, 200, 4)],
            vec![body(2, b"nope")],
        ]));

        let id = leg.claim_request_id();
        let response = leg.expect_response_head(id).await.expect("head");
        let err = leg
            .collect_response_body(id, response.body_len)
            .await
            .expect_err("a body for request 2 must not fill request 1");
        assert!(matches!(err, LegError::Dead(_)), "{err:?}");
    }

    /// An `Error` frame is the gateway saying the leg is finished — it has no
    /// `reuse` field, so it could not say otherwise even if it wanted to.
    #[tokio::test]
    async fn an_error_frame_kills_the_leg() {
        let mut leg = LegIo::new(ScriptedFrames::new(vec![vec![TunnelResponse::Error {
            request_id: 1,
            status: 400,
            reason: "forbidden tunnel header".into(),
        }]]));

        let id = leg.claim_request_id();
        let err = leg.expect_response_head(id).await.expect_err("an error");
        assert!(matches!(err, LegError::Dead(_)), "{err:?}");
    }

    #[test]
    fn an_empty_body_produces_no_frames_and_no_declared_length() {
        assert_eq!(body_frames(1, &[]).count(), 0);
        assert_eq!(declared_body_len(Some(&[])), None);
        assert_eq!(declared_body_len(None), None);
        assert_eq!(declared_body_len(Some(&[1, 2, 3])), Some(3));
    }

    /// An attachment runs to 100 MiB and is already held twice before it gets here.
    /// Materialising every frame up front would own a third copy of the whole thing
    /// before the first byte left the device — enough for iOS to kill an upload that
    /// would otherwise have gone through. Taking one frame must not build the rest.
    #[test]
    fn body_frames_are_built_one_at_a_time() {
        let body = vec![7u8; crate::core::MAX_TUNNEL_CHUNK * 4];
        let mut frames = body_frames(1, &body);

        let first = frames.next().expect("a frame");
        let TunnelRequest::Body { data, .. } = &first else {
            panic!("expected a body frame, got {first:?}");
        };
        assert_eq!(data.len(), crate::core::MAX_TUNNEL_CHUNK);
        assert_eq!(
            frames.size_hint(),
            (3, Some(3)),
            "the other three are still unbuilt"
        );
    }

    /// A streamed body (the file upload) frames identically to a buffered one:
    /// `last` is set by where the chunk ENDS, not by who built it.
    #[test]
    fn a_streamed_chunk_is_last_only_when_it_closes_the_declared_size() {
        let mid = body_frame(4, 0, 10, vec![1u8; 6]);
        let end = body_frame(4, 6, 10, vec![1u8; 4]);

        assert!(
            matches!(mid, TunnelRequest::Body { last: false, .. }),
            "{mid:?}"
        );
        assert!(
            matches!(end, TunnelRequest::Body { last: true, .. }),
            "{end:?}"
        );
    }

    #[test]
    fn a_body_is_chunked_contiguously_with_last_only_at_the_end() {
        let body = vec![7u8; crate::core::MAX_TUNNEL_CHUNK + 1];
        let frames: Vec<_> = body_frames(9, &body).collect();

        assert_eq!(frames.len(), 2);
        let mut expected_offset = 0u64;
        for (i, frame) in frames.iter().enumerate() {
            let TunnelRequest::Body {
                request_id,
                offset,
                data,
                last,
            } = frame
            else {
                panic!("expected a body frame, got {frame:?}");
            };
            assert_eq!(*request_id, 9);
            assert_eq!(*offset, expected_offset);
            assert_eq!(*last, i == 1, "only the final chunk is `last`");
            expected_offset += data.len() as u64;
        }
        assert_eq!(expected_offset, body.len() as u64);
    }

    #[test]
    fn a_non_2xx_renders_as_it_always_did() {
        assert_eq!(
            LegError::Http { status: 404 }.to_string(),
            "api request failed: HTTP 404"
        );
        assert_eq!(LegError::dead("socket died").to_string(), "socket died");
    }
}
