//! A-side push dispatcher.
//!
//! Pushes replies and pending approvals for conversations in the owner chat pool.
//! Each device receives its own encrypted preview through the remote host.
//! Only the platform client decrypts it.
//!
//! The reply's persisted ordinal rides the `Completed` event
//! ([`TurnPhase::Completed { reply_ordinal }`](baybo_turn::TurnPhase)); the
//! dispatcher reads exactly that row (no read-after-write poll). A completion
//! with no ordinal — a non-message output, or a reply whose store write failed
//! — has no durable row to preview, so it is **not pushed** at all.
//!
//! The `owner` scope is not a preference: a push names its session so the app
//! can deep-link the tap, and every chat read is scoped to that pool, so a
//! session on `tui` or a Multiplexed channel answers `NotFound`. Pushing those
//! buzzed a phone about a conversation it could not open — and about work the
//! user was already watching on the surface that started it. See
//! [`PushDispatcher::is_pushable_session`].
//!
//! Modeled on `spawn_turn_state_projector`: subscribe synchronously, then a
//! `select!` loop over the bus with `Lagged`/`Closed` handling (push is
//! best-effort, so a lag just drops that buzz).

pub mod ask;
pub(crate) mod badge;
pub(crate) mod web;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use std::collections::HashMap;
use std::collections::HashSet;

use base64::Engine;
use baybo_model::{ContentBlock, Role, SessionId};
use baybo_security::SecretVault;
use baybo_session::SessionManager;
use baybo_store::{DeviceRow, DeviceStatus, DeviceStore, SessionStore};
use baybo_turn::{TurnInputKind, TurnLifecycle, TurnLifecycleEvent, TurnPhase};
use device_proto::aead;
use device_proto::delegation;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::OnceCell;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

/// Max preview characters (kept well under provider payload limits once
/// encrypted + base64'd).
const PREVIEW_MAX_CHARS: usize = 200;
/// How many active rows to pull from the reply's ordinal when building the
/// preview — 1 is enough (the reply sits exactly at `reply_ordinal`); a small
/// margin tolerates an interleaved row without a second round-trip.
const PREVIEW_READ_LIMIT: usize = 4;

/// Title of a completed-turn push. Unchanged from before approval pushes
/// existed, which is why it is spelled out beside
/// [`ask::APPROVAL_TITLE`] rather than shared with it.
const REPLY_TITLE: &str = "Baybo";

/// How long a computed badge total stays good enough to reuse. See
/// [`PushDispatcher::badge_memo`].
const BADGE_MEMO_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// Remote host (C) that direct-mode device push bindings register + notify
/// through. Not yet operator-configurable for direct mode.
pub(crate) const DEFAULT_PUSH_URL: &str = remote_host_protocol::DEFAULT_PUSH_URL;

/// Secret-vault name for a device's per-device push key. The single source of
/// truth shared by the write site (the device-pair route) and the read site
/// (this dispatcher) so the two can never drift.
pub(crate) fn device_push_key_secret_name(device_id: &str) -> String {
    format!("device.{device_id}.push_key")
}

/// Secret-vault name for a device's provider-tagged push registration.
pub(crate) fn device_push_registration_secret_name(device_id: &str) -> String {
    format!("device.{device_id}.push_registration")
}

/// The per-device provider target A persists so the dispatcher can restore C's
/// binding before its first push.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DevicePushRegistration {
    pub target: remote_host_protocol::push::PushTarget,
}

/// Secret-vault name for a device's push delegation — the 64-byte Ed25519
/// signature the device made at pairing authorizing A's gateway push key to
/// manage its push binding at C. Absent → push is disabled for the device (the
/// gateway can't prove ownership of the binding to the push routes).
pub(crate) fn device_push_delegation_secret_name(device_id: &str) -> String {
    format!("device.{device_id}.push_delegation")
}

/// `SecretVault` key holding A's gateway Ed25519 push-signing key (32-byte seed).
/// One per gateway, stable across restarts — a paired device delegated to its
/// public half, so rotating it forces re-pairing to re-delegate.
const PUSH_SIGNING_VAULT_KEY: &str = "gateway.push_signing_key";

/// Load A's gateway push-signing key, generating + persisting one on first use.
pub(crate) async fn load_or_create_push_signing_key(
    vault: &SecretVault,
) -> anyhow::Result<delegation::SigningKey> {
    if let Some(secret) = vault
        .get_secret(PUSH_SIGNING_VAULT_KEY)
        .await
        .map_err(|e| anyhow::anyhow!("vault get {PUSH_SIGNING_VAULT_KEY}: {e}"))?
    {
        if let Ok(seed) = <[u8; delegation::SEED_LEN]>::try_from(secret.as_bytes()) {
            return Ok(delegation::SigningKey::from_bytes(&seed));
        }
        tracing::warn!(
            "{PUSH_SIGNING_VAULT_KEY} is malformed; regenerating A's gateway push \
             key (paired devices will need to re-pair to re-delegate)",
        );
    }
    let key = delegation::generate_signing_key();
    vault
        .store_secret(PUSH_SIGNING_VAULT_KEY, key.to_bytes().as_slice())
        .await
        .map_err(|e| anyhow::anyhow!("vault store {PUSH_SIGNING_VAULT_KEY}: {e}"))?;
    Ok(key)
}

/// Vault key holding the high-water mark of the push replay counter. Persisting
/// it keeps the strictly-increasing counter rising across a restart even if the
/// wall clock steps backward: an NTP correction straddling a restart could
/// otherwise mint a value below what C last accepted and wedge every push at a
/// 403 until the clock caught up. Best-effort — a vault hiccup just falls back to
/// wall-clock seeding (the pre-existing behaviour).
const PUSH_COUNTER_VAULT_KEY: &str = "gateway.push_counter_highwater";

/// Mint the next counter from `counter`: never below `now`, never below the prior
/// value plus one — strictly increasing within the process regardless of the
/// wall clock. Pure (no I/O) so the monotonicity invariant is unit-testable.
/// Returns the new value; the atomic is left holding it.
fn mint_counter(counter: &AtomicU64, now: u64) -> u64 {
    let mut last = counter.load(Ordering::Relaxed);
    loop {
        let next = now.max(last.wrapping_add(1));
        match counter.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(observed) => last = observed,
        }
    }
}

/// Provider-neutral collapse key for a (device, session): a short hash, never
/// the raw `device_id:session_id`. It fits APNs' strictest current limit and
/// keeps C blind to the cleartext session id.
fn push_collapse_key(device_id: &str, session_id: &SessionId) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(device_id.as_bytes());
    h.update(b":");
    h.update(session_id.to_string().as_bytes());
    hex::encode(&h.finalize()[..16])
}

/// The `/notify` + `/register` request bodies are the shared protocol wire
/// types, so A and C serialize/deserialize the exact same shapes.
use remote_host_protocol::push::{
    NotifyRequest, NotifySigningInput, PushTarget as ProviderTarget, RegisterRequest,
};

/// Compose the error string for a rejected push POST (`op` = `notify` /
/// `register`): the status, a spelled-out reason where the bare status is the
/// whole story C gives, and any response-body excerpt.
fn push_status_error(op: &str, status: reqwest::StatusCode, body: &str) -> String {
    let reason = match status {
        reqwest::StatusCode::FORBIDDEN => Some("signature/counter rejected"),
        reqwest::StatusCode::TOO_MANY_REQUESTS => Some("rate limited"),
        s if s.is_server_error() => Some("remote host upstream error"),
        _ => None,
    };
    let mut msg = format!("{op} status {status}");
    if let Some(reason) = reason {
        msg.push_str(" (");
        msg.push_str(reason);
        msg.push(')');
    }
    let snippet = crate::http_body_snippet(body);
    if !snippet.is_empty() {
        msg.push_str(": ");
        msg.push_str(&snippet);
    }
    msg
}

/// Outcome of [`PushDispatcher::ensure_registered`], driving the `/notify` 404
/// self-heal: a retry is only worth sending after C plausibly (re)learned the
/// binding — i.e. a register landed, now or earlier this run. A skipped or
/// rejected register cannot have taught C the device, so retrying a 404'd
/// notify would fail identically (and double the log noise + round-trips).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RegisterOutcome {
    /// C accepted a register for the current provider target (now or cached this run).
    Registered,
    /// Nothing was sent: no registrar wired, or no usable durable material.
    Skipped,
    /// A register was sent and failed (transport error or a non-2xx from C).
    Rejected,
}

#[derive(Clone, PartialEq, Eq)]
struct RegisteredPushTarget {
    remote_host: String,
    target: ProviderTarget,
}

/// Why a `/notify` POST to C failed. Distinguishes the one outcome the
/// dispatcher can self-heal — C no longer knows the device (HTTP 404), e.g. its
/// in-memory token store was reset by a remote-host restart — from every other
/// (transient) failure, which is just retried on a later turn.
#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    /// C has no binding for this `device_id` (HTTP 404). The dispatcher drops its
    /// stale "already registered" cache, re-registers from durable pairing
    /// material, and retries the push once.
    #[error("remote host does not know this device (404)")]
    DeviceUnknown,
    /// Any other failure (transport, signing, or a non-404 status). Not specially
    /// handled — the next completed turn retries.
    #[error("{0}")]
    Transient(String),
}

/// Seam over the POST to C's `/notify`. The real impl uses reqwest; tests use a
/// mock so the whole dispatch path is host-testable.
#[async_trait::async_trait]
pub trait NotifySink: Send + Sync {
    async fn post(&self, notify_url: &str, body: &NotifyRequest) -> Result<(), NotifyError>;
}

/// reqwest-backed sink POSTing to a per-device `<base>/notify`.
pub struct HttpNotifySink {
    client: reqwest::Client,
}

impl HttpNotifySink {
    /// `client` should be the workspace's proxy-aware client
    /// ([`baybo_security::http::client`]) — these POST to the remote host (C),
    /// a non-loopback egress target subject to the operator's egress proxy.
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl NotifySink for HttpNotifySink {
    async fn post(&self, notify_url: &str, body: &NotifyRequest) -> Result<(), NotifyError> {
        let resp = push_post(&self.client, notify_url, body)
            .send()
            .await
            .map_err(|e| NotifyError::Transient(format!("notify post: {e}")))?;
        let status = resp.status();
        if status.is_success() {
            Ok(())
        } else if status == reqwest::StatusCode::NOT_FOUND {
            // C's in-memory token store has no binding for this device — the
            // self-healable case (see [`NotifyError::DeviceUnknown`]).
            Err(NotifyError::DeviceUnknown)
        } else {
            let body = resp.text().await.unwrap_or_default();
            Err(NotifyError::Transient(push_status_error(
                "notify", status, &body,
            )))
        }
    }
}

/// Seam over the POST to C's `/register`. The dispatcher calls it before a
/// `/notify`, using provider-tagged material persisted by the client, so C can
/// recover from a missing or stale in-memory binding.
#[async_trait::async_trait]
pub trait PushRegistrar: Send + Sync {
    async fn register(&self, register_url: &str, body: &RegisterRequest) -> Result<(), String>;
}

/// reqwest-backed registrar POSTing to a per-device `<base>/register`.
pub struct HttpPushRegistrar {
    client: reqwest::Client,
}

impl HttpPushRegistrar {
    /// `client` should be the workspace's proxy-aware client
    /// ([`baybo_security::http::client`]) — `/register` POSTs to the remote
    /// host (C), a non-loopback egress target subject to the egress proxy.
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl PushRegistrar for HttpPushRegistrar {
    async fn register(&self, register_url: &str, body: &RegisterRequest) -> Result<(), String> {
        let resp = push_post(&self.client, register_url, body)
            .send()
            .await
            .map_err(|e| format!("register post: {e}"))?;
        let status = resp.status();
        if status.is_success() {
            Ok(())
        } else {
            let body = resp.text().await.unwrap_or_default();
            Err(push_status_error("register", status, &body))
        }
    }
}

fn push_post<T: Serialize + ?Sized>(
    client: &reqwest::Client,
    url: &str,
    body: &T,
) -> reqwest::RequestBuilder {
    client.post(url).json(body)
}

/// A single push destination: the binding `device_id` plus the remote host (C)
/// base URL to POST `/register` + `/notify` to. Built from a paired [`DeviceRow`]
/// (relay path) or a [`web::WebPushBinding`] (direct path) — the builders below
/// are identical for both, since the push material is keyed by `device_id` in the
/// vault the same way (see [`web`]). The Ed25519 delegation chain authorizes the
/// device binding and each request; relay admission credentials never ride push.
struct PushTarget {
    device_id: String,
    push_url: String,
}

impl From<&DeviceRow> for PushTarget {
    fn from(d: &DeviceRow) -> Self {
        Self {
            device_id: d.device_id.clone(),
            push_url: d.push_url.clone(),
        }
    }
}

impl From<web::WebPushBinding> for PushTarget {
    fn from(b: web::WebPushBinding) -> Self {
        Self {
            device_id: b.device_id,
            push_url: b.push_url,
        }
    }
}

#[derive(Clone)]
struct SuperAgentSessionPush {
    session: SessionId,
    quiet: watch::Receiver<bool>,
}

impl SuperAgentSessionPush {
    fn eligible(&self, event: &TurnLifecycleEvent) -> bool {
        event.session_id == self.session
            && self.quiet.has_changed().is_ok()
            && !*self.quiet.borrow()
    }

    async fn wait_until_open(&mut self) -> bool {
        self.quiet.wait_for(|quiet| !*quiet).await.is_ok()
    }
}

/// Composes the stores, vault, and sink into the per-turn dispatch.
pub struct PushDispatcher {
    super_agent_session_push: Option<SuperAgentSessionPush>,
    device_store: Arc<dyn DeviceStore>,
    session_store: Arc<dyn SessionStore>,
    session_manager: Arc<SessionManager>,
    secret_vault: Arc<SecretVault>,
    sink: Arc<dyn NotifySink>,
    /// Re-registers an approved device with C from durable provider material.
    registrar: Option<Arc<dyn PushRegistrar>>,
    /// The exact remote host + provider target last registered per device this run.
    registered: Mutex<HashMap<String, RegisteredPushTarget>>,
    /// A's gateway Ed25519 push-signing key, lazily loaded from the vault and
    /// cached for the dispatcher's lifetime.
    push_signing_key: OnceCell<Arc<delegation::SigningKey>>,
    /// Strictly-increasing replay counter for signed pushes; the vault high-water
    /// (seeded once via `push_counter_seeded`) carries the floor across restarts.
    /// See [`Self::next_counter`].
    push_counter: AtomicU64,
    /// One-shot guard so the vault high-water is read into `push_counter` exactly
    /// once, on the first mint.
    push_counter_seeded: OnceCell<()>,
    /// Last computed icon-badge total, and when. Internal state, not a
    /// dependency — same class as `registered` / `push_counter`.
    ///
    /// The count is a full session-list read plus an unread scan, and it runs
    /// on the single task that also drains the turn-lifecycle bus. That bus is
    /// bounded and a lagged reader *drops* pushes, so paying the scan on every
    /// completed turn would let a burst (a cron sweep, a batch of finishing
    /// turns) turn "the badge is a beat stale" into "the reply push never
    /// went out". Memoising bounds it to one scan per [`BADGE_MEMO_TTL`],
    /// which the badge can afford: it is an absolute value that the next push
    /// or the next foreground corrects.
    badge_memo: Mutex<Option<(std::time::Instant, i64)>>,
}

impl PushDispatcher {
    pub fn new(
        device_store: Arc<dyn DeviceStore>,
        session_store: Arc<dyn SessionStore>,
        session_manager: Arc<SessionManager>,
        secret_vault: Arc<SecretVault>,
        sink: Arc<dyn NotifySink>,
        registrar: Option<Arc<dyn PushRegistrar>>,
    ) -> Self {
        Self {
            super_agent_session_push: None,
            device_store,
            session_store,
            session_manager,
            secret_vault,
            sink,
            registrar,
            registered: Mutex::new(HashMap::new()),
            push_signing_key: OnceCell::new(),
            push_counter: AtomicU64::new(0),
            push_counter_seeded: OnceCell::new(),
            badge_memo: Mutex::new(None),
        }
    }

    /// A single owner has one SuperAgentSession. The Gateway keeps the live quiet-hours
    /// sender for the lifetime of the delivery service.
    pub fn with_super_agent_session_push(
        mut self,
        session: SessionId,
        quiet: watch::Receiver<bool>,
    ) -> Self {
        self.super_agent_session_push = Some(SuperAgentSessionPush { session, quiet });
        self
    }

    /// The icon-badge total, recomputed at most once per [`BADGE_MEMO_TTL`].
    /// `None` means "could not count" and the caller omits the key entirely —
    /// never a zero, which APNs would apply as a clear.
    async fn badge_total(&self) -> Option<i64> {
        // Read and drop the guard BEFORE the await. Holding a lock across it
        // trips `clippy::await_holding_lock` and would serialise the push task
        // behind a store scan.
        let fresh = {
            let memo = self.badge_memo.lock();
            (*memo)
                .filter(|(at, _)| at.elapsed() < BADGE_MEMO_TTL)
                .map(|(_, total)| total)
        };
        if let Some(total) = fresh {
            return Some(total);
        }
        let total = badge::unread_badge_total(&self.session_manager).await?;
        *self.badge_memo.lock() = Some((std::time::Instant::now(), total));
        Some(total)
    }

    /// The next strictly-increasing replay counter for a signed push. On first
    /// use it lifts the floor to the persisted high-water (so a backward
    /// wall-clock step across a restart can't regress below what C last
    /// accepted), then advances and re-persists it. A globally-increasing value
    /// is per-device increasing too, so C rejects a `/register`/`/notify` whose
    /// counter doesn't exceed the device's last accepted.
    async fn next_counter(&self) -> u64 {
        self.push_counter_seeded
            .get_or_init(|| async {
                if let Ok(Some(secret)) = self.secret_vault.get_secret(PUSH_COUNTER_VAULT_KEY).await
                    && let Ok(bytes) = <[u8; 8]>::try_from(secret.as_bytes())
                {
                    // Lift the floor to the stored high-water (a no-op if the
                    // clock is already ahead of it).
                    mint_counter(&self.push_counter, u64::from_be_bytes(bytes));
                }
            })
            .await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let next = mint_counter(&self.push_counter, now);
        // Persist the new high-water best-effort; pushes are human-paced (≤ one
        // per completed turn per device) so a write per mint is negligible.
        if let Err(e) = self
            .secret_vault
            .store_secret(PUSH_COUNTER_VAULT_KEY, next.to_be_bytes().as_slice())
            .await
        {
            tracing::warn!(
                error = %e,
                "push: failed to persist replay-counter high-water; a clock step across restart \
                 could 403-wedge pushes"
            );
        }
        next
    }

    /// A's gateway push-signing key, loaded from the vault and cached on first push.
    async fn signing_key(&self) -> Result<Arc<delegation::SigningKey>, String> {
        self.push_signing_key
            .get_or_try_init(|| async {
                load_or_create_push_signing_key(&self.secret_vault)
                    .await
                    .map(Arc::new)
                    .map_err(|e| e.to_string())
            })
            .await
            .map(Arc::clone)
    }

    /// True iff a push naming this session would land somewhere the app can
    /// actually open.
    ///
    /// Every chat read is scoped to the `owner` pool — a session on `tui` or
    /// on a Multiplexed channel (Telegram/WeChat) answers `NotFound` from
    /// [`crate::api::admin::chat`], deliberately. A notification for one of
    /// those deep-links into a 404, and buzzes a phone about a conversation
    /// the user is already holding somewhere else. Scoped off the chat API's
    /// own channel so the two cannot drift.
    fn is_pushable_session(session: &baybo_model::Session) -> bool {
        (session.trigger.is_chat_conversation()
            || session.is_super_agent_session_for(crate::auth::OWNER_USER_ID))
            && session.channel == crate::api::admin::chat::chat_list_channel(None)
    }

    async fn pushable_session(&self, id: &SessionId) -> Option<baybo_model::Session> {
        match self.session_manager.get(id).await {
            Ok(session) => session.filter(Self::is_pushable_session),
            Err(error) => {
                tracing::warn!(session = %id, %error, "push: session lookup failed");
                None
            }
        }
    }

    /// True iff this terminal event might buzz a phone: a successfully-
    /// completed turn whose reply a user is meant to read.
    ///
    /// SuperAgentSession publishes an ordinal only for a new push-eligible assistant reply.
    /// Four other kinds qualify — a real user turn, its continuation after the user
    /// answered an ask (they may have walked away), and both halves of the cron
    /// story: a **recurring** fire, whose session is a conversation the user
    /// reads the result in, and the **delivery** of a one-shot's result into
    /// the conversation that scheduled it. A recurring fire is only confirmed
    /// once the session is loaded (`dispatch_completed`) — a cron session that
    /// is *not* a conversation is a private workspace nobody would open.
    /// Everything else (compaction, subagents, their notifications) is
    /// machinery, not a message.
    pub fn should_dispatch(ev: &TurnLifecycleEvent) -> bool {
        if ev.kind == TurnInputKind::SuperAgentDelivery {
            return matches!(
                ev.phase,
                TurnPhase::Completed {
                    reply_ordinal: Some(_)
                }
            );
        }
        matches!(ev.phase, TurnPhase::Completed { .. })
            && matches!(
                ev.kind,
                TurnInputKind::UserChat
                    | TurnInputKind::Resume
                    | TurnInputKind::Cron
                    | TurnInputKind::CronNotification
            )
    }

    /// Dispatch on the completed edge of a real user turn. The reply's ordinal
    /// rides the event, so there's no per-turn cursor to track on other edges.
    pub async fn handle_event(&self, ev: &TurnLifecycleEvent) {
        if Self::should_dispatch(ev)
            && (ev.kind != TurnInputKind::SuperAgentDelivery
                || self
                    .super_agent_session_push
                    .as_ref()
                    .is_some_and(|policy| policy.eligible(ev)))
        {
            self.dispatch_completed(ev).await;
        }
    }

    async fn dispatch_completed(&self, ev: &TurnLifecycleEvent) {
        // `handle_event` only calls this on a Completed edge; the reply ordinal
        // rides that variant. No ordinal → no durable reply row to preview
        // (a Structured completion, or a failed reply write) → don't push at all.
        let TurnPhase::Completed {
            reply_ordinal: Some(reply_ordinal),
        } = &ev.phase
        else {
            tracing::debug!(
                session = %ev.session_id,
                turn = %ev.turn_id,
                "push: completed turn has no durable reply row; not pushing"
            );
            return;
        };
        let reply_ordinal = *reply_ordinal;
        let Some(session) = self.pushable_session(&ev.session_id).await else {
            return;
        };
        if session.trigger.is_super_agent_session()
            != (ev.kind == TurnInputKind::SuperAgentDelivery)
        {
            return;
        }
        if ev.kind == TurnInputKind::Cron && !session.trigger.is_cron_conversation() {
            tracing::debug!(
                session = %ev.session_id,
                "push: one-shot cron fire pushes from its origin conversation; not pushing here"
            );
            return;
        }
        if ev.kind == TurnInputKind::SuperAgentDelivery {
            let Some(text) = self.reply_text_at(&ev.session_id, reply_ordinal).await else {
                return;
            };
            self.fan_out(&ev.session_id, || async {
                reply_preview_json(Some(&text), &ev.session_id, self.badge_total().await)
            })
            .await;
            return;
        }
        self.fan_out(&ev.session_id, || {
            let session_id = ev.session_id.clone();
            async move { self.build_preview(&session_id, reply_ordinal).await }
        })
        .await;
    }

    /// Enumerate every push target and deliver `preview` to each.
    ///
    /// Shared by the completed-turn and approval paths: the target set (every
    /// approved paired device plus every direct-mode binding, deduped) and the
    /// per-target delivery are identical for both — only *what* gets composed
    /// differs, which is why the preview arrives as a builder rather than a
    /// string. The builder runs **after** the empty-target check, so a gateway
    /// with nothing paired never pays to compose a preview nobody receives.
    async fn fan_out<F, Fut>(&self, session_id: &SessionId, build_preview: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = String>,
    {
        let device_rows = match self.device_store.list(Some(DeviceStatus::Approved)).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "push: listing approved devices failed; device targets skipped this turn"
                );
                Vec::new()
            }
        };
        let mut targets: Vec<PushTarget> = device_rows.iter().map(PushTarget::from).collect();
        // Filter unroutable paired rows before deduplication so one without a
        // push URL cannot mask a valid direct binding for the same device.
        retain_routable_targets(&mut targets);
        let mut seen: HashSet<String> = targets.iter().map(|t| t.device_id.clone()).collect();
        for binding in web::list_bindings(&self.secret_vault).await {
            // The same phone, paired then switched to direct, can hold both a
            // device row and a web binding for one device_id — push once. The
            // device row (enumerated first) wins.
            if seen.insert(binding.device_id.clone()) {
                targets.push(binding.into());
            }
        }
        // Direct bindings can also contain legacy or malformed durable data.
        retain_routable_targets(&mut targets);
        if targets.is_empty() {
            tracing::debug!(
                session = %session_id,
                "push: no push targets (no approved device, no web binding); skipping"
            );
            return;
        }
        let preview = build_preview().await;
        for t in &targets {
            match self.dispatch_to_target(t, session_id, &preview).await {
                // A 2xx from C's `/notify` means C handled the request. C also
                // returns 200 after a provider prunes a bad/unregistered token,
                // so only C's provider verdict log proves upstream acceptance.
                Ok(()) => {
                    tracing::info!(
                        device = %t.device_id,
                        "push: remote host handled preview request; check its provider verdict"
                    )
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        device = %t.device_id,
                        session = %session_id,
                        "push: notify to remote host failed for this device"
                    )
                }
            }
        }
    }

    /// Dispatch on a tool call parking on an ask — the second push source,
    /// fed by [`ask::AskPushRelay`] rather than the turn lifecycle bus
    /// (nothing terminal has happened; that is the point).
    pub async fn dispatch_ask(&self, push: &ask::AskPush) {
        if self
            .pushable_session(&push.session_id)
            .await
            .is_none_or(|session| session.trigger.is_super_agent_session())
        {
            return;
        }
        // Everything between the relay's `try_send` and the POST below — store
        // reads, vault reads, crypto, two TLS round-trips — is time in which
        // someone at a desk can answer this prompt. Sending anyway would buzz a
        // phone whose tap opens a conversation with no card in it.
        let Some(channel) = push.channel.upgrade() else {
            return;
        };
        if !channel
            .ask_queue()
            .is_some_and(|queue| queue.contains(&push.ask_id))
        {
            tracing::debug!(
                session = %push.session_id,
                ask_id = %push.ask_id,
                "push: ask was resolved before its push went out; dropping"
            );
            return;
        }
        let (title, body) = ask::ask_push_text(push);
        self.fan_out(&push.session_id, || {
            let session_id = push.session_id.clone();
            async move {
                // A pending ask is not an unread message, so this carries the
                // CURRENT total rather than bumping it: an ask can be
                // abandoned with no server-side signal to decrement, and a
                // badge that counted it would strand a digit on the icon
                // forever. Its urgency rides the alert, which is louder than a
                // digit anyway.
                let badge = self.badge_total().await;
                preview_json(title, &body, &session_id, badge)
            }
        })
        .await;
    }

    async fn dispatch_to_target(
        &self,
        target: &PushTarget,
        session_id: &SessionId,
        preview: &str,
    ) -> Result<(), String> {
        if target.push_url.is_empty() {
            return Err("push target has no push url (re-pair to populate)".into());
        }
        let notify_url = remote_host_protocol::push::notify_url(&target.push_url);
        let first_register = self.ensure_registered(target, &target.push_url).await;
        match self
            .post_notify(target, session_id, preview, &notify_url)
            .await
        {
            Ok(()) => Ok(()),
            // C no longer knows this device — its in-memory token store was reset
            // (typically a remote-host restart) — while a register for this token
            // did land (now or earlier this run). Our "already registered" cache is
            // stale: drop it, re-register from durable material, and retry the
            // push once so delivery self-heals on this very turn instead of
            // 404'ing until A restarts or the provider token changes.
            Err(NotifyError::DeviceUnknown) if first_register == RegisterOutcome::Registered => {
                tracing::info!(
                    device = %target.device_id,
                    "push: remote host lost this device's binding (404); re-registering and \
                     retrying once"
                );
                self.registered.lock().remove(target.device_id.as_str());
                if self.ensure_registered(target, &target.push_url).await
                    != RegisterOutcome::Registered
                {
                    return Err(
                        "remote host does not know this device (404) and re-register failed".into(),
                    );
                }
                // No inner warn here: the one per-target WARN in
                // `dispatch_completed` logs this returned error, so the retry
                // failure surfaces exactly once, with the re-register context.
                self.post_notify(target, session_id, preview, &notify_url)
                    .await
                    .map_err(|e| {
                        format!(
                            "notify rejected right after a successful re-register; \
                             delivery wedged for this turn: {e}"
                        )
                    })
            }
            // The register that ran just above was skipped or rejected, so C
            // cannot have learned the binding since this 404 — a re-register +
            // retry would fail identically. One error, no extra round-trips.
            Err(NotifyError::DeviceUnknown) => Err(format!(
                "remote host does not know this device (404); register {}",
                match first_register {
                    RegisterOutcome::Skipped => "was skipped (no registrar or push target)",
                    _ => "was rejected",
                }
            )),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Build + sign the `/notify` body and POST it to `notify_url`. Split out of
    /// [`Self::dispatch_to_target`] so the 404 self-heal path can re-send the same
    /// push (with a fresh, strictly-larger counter) after a forced re-register.
    async fn post_notify(
        &self,
        target: &PushTarget,
        session_id: &SessionId,
        preview: &str,
        notify_url: &str,
    ) -> Result<(), NotifyError> {
        let signing_key = self.signing_key().await.map_err(NotifyError::Transient)?;
        let key = self
            .load_push_key(&target.device_id)
            .await
            .map_err(NotifyError::Transient)?;
        let body = build_notify_body(
            &target.device_id,
            session_id,
            &key,
            preview,
            &signing_key,
            self.next_counter().await,
        )
        .map_err(NotifyError::Transient)?;
        self.sink.post(notify_url, &body).await
    }

    /// Best-effort: register an approved device with C from the material A
    /// persisted at pairing, the first time we push to it this run. Without this
    /// a restarted or pruned remote-host token store leaves C unaware of the
    /// device, so `/notify` would be rejected as unknown until the app registers
    /// again. Cached so it costs at most one `/register` per device per run.
    async fn ensure_registered(&self, target: &PushTarget, base_http: &str) -> RegisterOutcome {
        let Some(registrar) = &self.registrar else {
            tracing::debug!(
                device = %target.device_id,
                "push: no registrar wired; register skipped"
            );
            return RegisterOutcome::Skipped;
        };
        let device_id = target.device_id.as_str();
        let secret = match self
            .secret_vault
            .get_secret(&device_push_registration_secret_name(device_id))
            .await
        {
            Ok(Some(secret)) => secret,
            Ok(None) => {
                tracing::debug!(
                    device = %device_id,
                    "push: skipping remote-host register (no push target persisted)"
                );
                return RegisterOutcome::Skipped;
            }
            Err(e) => {
                tracing::warn!(
                    device = %device_id,
                    error = %e,
                    "push: vault read of push registration failed; register skipped"
                );
                return RegisterOutcome::Skipped;
            }
        };
        let reg = match serde_json::from_slice::<DevicePushRegistration>(secret.as_bytes()) {
            Ok(reg) => reg,
            Err(e) => {
                tracing::warn!(
                    device = %device_id,
                    error = %e,
                    "push: persisted registration is malformed; register skipped"
                );
                return RegisterOutcome::Skipped;
            }
        };
        if reg.target.token().is_empty() {
            tracing::debug!(
                device = %device_id,
                "push: skipping remote-host register (empty provider token)"
            );
            return RegisterOutcome::Skipped;
        }
        // Provider, token, and provider-specific configuration all participate
        // in equality, so any registration change is sent once this run.
        let registered = RegisteredPushTarget {
            remote_host: base_http.to_string(),
            target: reg.target.clone(),
        };
        if self.registered.lock().get(device_id) == Some(&registered) {
            return RegisterOutcome::Registered;
        }
        let signing_key = match self.signing_key().await {
            Ok(key) => key,
            Err(e) => {
                tracing::warn!(
                    device = %device_id,
                    error = %e,
                    "push: gateway push signing key unavailable; register skipped"
                );
                return RegisterOutcome::Skipped;
            }
        };
        // The binding is authenticated to C by the device's pairing-time
        // delegation plus our gateway push signature. No delegation means we
        // cannot prove ownership of the binding,
        // so skip registration rather than send an unverifiable one.
        let delegation_sig = match self
            .secret_vault
            .get_secret(&device_push_delegation_secret_name(device_id))
            .await
        {
            Ok(Some(sig)) => sig,
            Ok(None) => {
                tracing::debug!(device = %device_id, "push: no delegation stored; skipping register");
                return RegisterOutcome::Skipped;
            }
            Err(e) => {
                tracing::warn!(
                    device = %device_id,
                    error = %e,
                    "push: vault read of push delegation failed; register skipped"
                );
                return RegisterOutcome::Skipped;
            }
        };
        let body = build_register_body(
            device_id,
            &reg.target,
            &signing_key,
            delegation_sig.as_bytes(),
            self.next_counter().await,
        );
        let register_url = remote_host_protocol::push::register_url(base_http);
        match registrar.register(&register_url, &body).await {
            Ok(()) => {
                tracing::info!(
                    device = %device_id,
                    provider = reg.target.provider().as_str(),
                    token_len = reg.target.token().len(),
                    counter = body.counter,
                    "push: registered device binding with remote host"
                );
                self.registered
                    .lock()
                    .insert(device_id.to_string(), registered);
                RegisterOutcome::Registered
            }
            Err(e) => {
                tracing::warn!(
                    device = %device_id,
                    register_url = %register_url,
                    error = %e,
                    "push: device registration with remote host failed; binding not \
                     refreshed (notify may 404 if the remote host does not already hold it)"
                );
                RegisterOutcome::Rejected
            }
        }
    }

    async fn load_push_key(&self, device_id: &str) -> Result<[u8; aead::KEY_LEN], String> {
        let name = device_push_key_secret_name(device_id);
        let secret = self
            .secret_vault
            .get_secret(&name)
            .await
            .map_err(|e| format!("vault: {e}"))?
            .ok_or_else(|| "no push key for device".to_string())?;
        secret
            .as_bytes()
            .try_into()
            .map_err(|_| "push key wrong length".to_string())
    }

    /// Build the preview JSON from the turn's reply row, read directly at the
    /// `reply_ordinal` the `Completed` event carried (the no-ordinal case is
    /// dropped upstream in `dispatch_completed`, so it never reaches here). No
    /// read-after-write poll: the reply is appended (awaited) before the event
    /// publishes, and the store is a single shared connection, so the row is
    /// already visible here. A missing/non-assistant/text-less row (e.g. a
    /// tool-only reply) yields the generic placeholder — **never** a stale
    /// previous reply.
    async fn build_preview(&self, session_id: &SessionId, reply_ordinal: i64) -> String {
        reply_preview_json(
            self.reply_text_at(session_id, reply_ordinal)
                .await
                .as_deref(),
            session_id,
            self.badge_total().await,
        )
    }

    /// The assistant text of the reply row at `ordinal`. Pulls the short slice
    /// at/after that ordinal and returns the matching row's first text block.
    async fn reply_text_at(&self, session_id: &SessionId, ordinal: i64) -> Option<String> {
        let rows = self
            .session_store
            .load_active_session_messages_since(session_id, ordinal - 1, PREVIEW_READ_LIMIT)
            .await
            .ok()?;
        rows.into_iter()
            .find(|(ord, _, _)| *ord == ordinal)
            .filter(|(_, _, m)| m.role == Role::Assistant)
            .and_then(|(_, _, m)| {
                m.content.iter().find_map(|cb| match cb {
                    ContentBlock::Text(t) => Some(t.clone()),
                    _ => None,
                })
            })
    }
}

/// The preview JSON the NSE rewrites into `title`/`body`. `None` text yields the
/// generic placeholder (used when the reply row can't be read), so a stale
/// previous-turn reply is never encrypted.
///
/// `session_id` rides INSIDE the sealed plaintext — never the outer APNs
/// payload — so the app can deep-link a notification tap to its conversation
/// while C stays blind to session ids (the same invariant that hashes
/// [`push_collapse_key`]). Older clients ignore the extra field
/// (`JSONDecoder` tolerates unknown keys); newer ones treat it as optional.
fn reply_preview_json(text: Option<&str>, session_id: &SessionId, badge: Option<i64>) -> String {
    let body = match text {
        Some(t) => t.chars().take(PREVIEW_MAX_CHARS).collect::<String>(),
        None => "New message".to_string(),
    };
    preview_json(REPLY_TITLE, &body, session_id, badge)
}

/// Frame the sealed plaintext. `badge` rides **inside** the AEAD for the same
/// reason `session_id` does — the remote host relays it blind and must not
/// learn it — and is omitted (not zeroed) when unknown, because APNs reads a
/// missing badge as "leave the icon alone" and a `0` as "clear it".
fn preview_json(title: &str, body: &str, session_id: &SessionId, badge: Option<i64>) -> String {
    let mut v = json!({
        "title": title,
        "body": body,
        "session_id": session_id.to_string(),
    });
    if let Some(badge) = badge
        && let Some(obj) = v.as_object_mut()
    {
        obj.insert("badge".into(), json!(badge));
    }
    v.to_string()
}

/// Pure: AEAD-seal `preview` under `key`, base64 the output, and frame the
/// `/notify` body. Extracted so the encrypt path is unit-testable without any
/// stores.
fn build_notify_body(
    device_id: &str,
    session_id: &SessionId,
    key: &[u8; aead::KEY_LEN],
    preview: &str,
    signing_key: &delegation::SigningKey,
    counter: u64,
) -> Result<NotifyRequest, String> {
    let (nonce, ciphertext) =
        aead::seal(key, preview.as_bytes()).map_err(|e| format!("seal: {e}"))?;
    let b64 = base64::engine::general_purpose::STANDARD;
    let enc = b64.encode(&ciphertext);
    let n = b64.encode(&nonce);
    // Sign the notify so C can verify it against the gateway key it stored at
    // register and reject a forged push to this device_id (the traffic key is
    // not device-binding authorization).
    let collapse_key = push_collapse_key(device_id, session_id);
    let sig = delegation::sign_notify(
        signing_key,
        &NotifySigningInput {
            device_id,
            collapse_key: &collapse_key,
            enc: &enc,
            n: &n,
            bid: device_id,
            counter,
        },
    );
    Ok(NotifyRequest {
        device_id: device_id.to_string(),
        collapse_key,
        bid: device_id.to_string(),
        enc,
        n,
        sig: b64.encode(sig.to_bytes()),
        counter,
    })
}

/// Pure: build + sign a `/register` body. The gateway proves ownership of the
/// binding to C with the device's pairing-time `delegation_sig` (device→gateway)
/// plus its own signature over the binding, so C need not treat the caller's
/// remote API key as device-binding authorization.
fn build_register_body(
    device_id: &str,
    target: &ProviderTarget,
    signing_key: &delegation::SigningKey,
    delegation_sig: &[u8],
    counter: u64,
) -> RegisterRequest {
    let sig = delegation::sign_register(signing_key, device_id, target, counter);
    let b64 = base64::engine::general_purpose::STANDARD;
    RegisterRequest {
        device_id: device_id.to_string(),
        target: target.clone(),
        gateway_pubkey: b64.encode(signing_key.verifying_key().to_bytes()),
        delegation: b64.encode(delegation_sig),
        sig: b64.encode(sig.to_bytes()),
        counter,
    }
}

/// Drop any target whose `device_id` is not self-certifying or whose push URL is
/// empty. C re-derives the device key from the id to verify the delegation chain;
/// a target without either value cannot complete the flow.
fn retain_routable_targets(targets: &mut Vec<PushTarget>) {
    // Once per process, not per turn: the unroutable set is static durable
    // state, so one INFO keeps the skip observable at default RUST_LOG without
    // re-announcing it on every completed turn (per-target detail is at debug).
    static UNROUTABLE_TARGETS_NOTICE: std::sync::Once = std::sync::Once::new();
    let before = targets.len();
    targets.retain(|t| {
        if delegation::device_pubkey_from_id(&t.device_id).is_err() {
            tracing::debug!(
                device = %t.device_id,
                "push: device id is not self-certifying; excluded from push fan-out"
            );
            return false;
        }
        if t.push_url.is_empty() {
            tracing::debug!(
                device = %t.device_id,
                "push: push URL is empty; excluded from push fan-out"
            );
            return false;
        }
        true
    });
    let dropped = before - targets.len();
    if dropped > 0 {
        UNROUTABLE_TARGETS_NOTICE.call_once(|| {
            tracing::info!(
                count = dropped,
                "push: unroutable push bindings excluded from push fan-out; \
                 pair or register those devices again to restore their push"
            );
        });
    }
}

async fn recv_ask(asks: &mut Option<ask::AskPushStream>) -> Option<ask::AskPush> {
    match asks {
        Some(stream) => stream.recv().await,
        None => None,
    }
}

/// Subscribe to the lifecycle bus and dispatch pushes until `shutdown` fires.
/// Subscribe happens before the spawn returns so no post-subscribe event slips
/// through unobserved.
pub fn spawn<F>(
    dispatcher: Arc<PushDispatcher>,
    turn_lifecycle: Arc<TurnLifecycle>,
    mut asks: Option<ask::AskPushStream>,
    shutdown: F,
) -> JoinHandle<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let mut events = turn_lifecycle.subscribe_lifecycle_events();
    // A missing or closed ask stream disables its arm rather than ending the
    // task: completed-turn pushes are a separate, independently-useful
    // feature and must survive the ask relay going away.
    let mut asks_open = asks.is_some();
    let mut push_policy = dispatcher.super_agent_session_push.clone();
    let mut deferred = None;
    tokio::spawn(async move {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                open = async {
                    match &mut push_policy {
                        Some(policy) => policy.wait_until_open().await,
                        None => std::future::pending().await,
                    }
                }, if deferred.is_some() => {
                    if let Some(event) = deferred.take() && open {
                        dispatcher.handle_event(&event).await;
                    }
                }
                recv = recv_ask(&mut asks), if asks_open => match recv {
                    Some(push) => dispatcher.dispatch_ask(&push).await,
                    None => asks_open = false,
                },
                recv = events.recv() => match recv {
                    Ok(ev) => {
                        if ev.kind == TurnInputKind::SuperAgentDelivery && PushDispatcher::should_dispatch(&ev)
                            && let Some(policy) = &push_policy && ev.session_id == policy.session
                        {
                            // Like the device collapse key, keep only the newest wake-up.
                            if !policy.eligible(&ev) {
                                deferred = Some(ev);
                                continue;
                            }
                            deferred = None;
                        }
                        dispatcher.handle_event(&ev).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(
                            skipped = n,
                            "push: dispatcher lagged behind the lifecycle bus; pushes dropped"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
        tracing::debug!("push dispatcher: stopped");
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use baybo_model::TurnId;
    use remote_host_protocol::push::ApnsEnvironment;

    fn apns_target(token: &str) -> ProviderTarget {
        ProviderTarget::Apns {
            token: token.to_string(),
            environment: ApnsEnvironment::Sandbox,
        }
    }

    fn event(phase: TurnPhase, kind: TurnInputKind) -> TurnLifecycleEvent {
        TurnLifecycleEvent {
            turn_id: TurnId::new(),
            session_id: SessionId::from("s1"),
            parent_turn_id: None,
            phase,
            kind,
        }
    }

    fn session_on(channel: baybo_model::ChannelType) -> baybo_model::Session {
        let now = chrono::Utc::now();
        let id = SessionId::from("s1");
        baybo_model::Session {
            id: id.clone(),
            user: baybo_model::User {
                id: "u1".to_owned(),
                name: None,
                channel: channel.clone(),
            },
            channel,
            created_at: now,
            last_active: now,
            state: Default::default(),
            root_session_id: id,
            trigger: baybo_model::TriggerSource::User,
            lineage: None,
            hidden: false,
            pinned: false,
            archived: false,
            folder_id: None,
            title: None,
        }
    }

    /// A push names a session the app opens by id, and every chat read is
    /// scoped to the `owner` pool — so a `tui` or Telegram session would
    /// deep-link into a `NotFound`. Locks the push gate to the same scope the
    /// chat API enforces.
    #[test]
    fn only_owner_pool_sessions_are_worth_a_push() {
        let mut worker = session_on(baybo_model::ChannelType::owner());
        worker.trigger = baybo_model::TriggerSource::SuperAgentWork {
            work_id: baybo_model::WorkId::new(),
        };
        assert!(!PushDispatcher::is_pushable_session(&worker));
        assert!(PushDispatcher::is_pushable_session(&session_on(
            baybo_model::ChannelType::owner()
        )));
        for off_pool in [
            baybo_model::ChannelType::tui(),
            baybo_model::ChannelType::telegram(),
        ] {
            assert!(
                !PushDispatcher::is_pushable_session(&session_on(off_pool.clone())),
                "{off_pool} is not reachable from the app and must not buzz a phone",
            );
        }
    }

    #[tokio::test]
    async fn super_agent_session_quiet_hours_delay_only_the_push_and_fail_closed_on_policy_loss() {
        let (updates, quiet) = watch::channel(true);
        let mut policy = SuperAgentSessionPush {
            session: SessionId::from("s1"),
            quiet,
        };
        let mut delivery = event(
            TurnPhase::Completed {
                reply_ordinal: Some(2),
            },
            TurnInputKind::SuperAgentDelivery,
        );
        assert!(!policy.eligible(&delivery));
        assert!(futures::poll!(Box::pin(policy.wait_until_open())).is_pending());
        updates.send(false).unwrap();
        assert!(policy.wait_until_open().await);
        assert!(policy.eligible(&delivery));
        delivery.session_id = SessionId::from("other");
        assert!(!policy.eligible(&delivery));
        updates.send(true).unwrap();
        drop(updates);
        assert!(!policy.wait_until_open().await);
    }

    #[test]
    fn super_agent_session_push_requires_owner_binding_and_a_new_assistant_ordinal() {
        let mut session = session_on(baybo_model::ChannelType::owner());
        session.trigger = baybo_model::TriggerSource::SuperAgentSession;
        assert!(!PushDispatcher::is_pushable_session(&session));
        session.user.id = crate::auth::OWNER_USER_ID.to_owned();
        assert!(PushDispatcher::is_pushable_session(&session));
        for reply_ordinal in [None, Some(0)] {
            let completed = event(
                TurnPhase::Completed { reply_ordinal },
                TurnInputKind::SuperAgentDelivery,
            );
            assert_eq!(
                PushDispatcher::should_dispatch(&completed),
                reply_ordinal.is_some()
            );
        }
    }

    #[test]
    fn dispatches_only_completed_turns_a_user_is_meant_to_read() {
        // The buzzing cases: a real user turn (or its resume), a cron fire (confirmed to
        // be a conversation once the session is loaded), and the delivery of a
        // one-shot fire's result into the conversation that scheduled it.
        for kind in [
            TurnInputKind::UserChat,
            TurnInputKind::Resume,
            TurnInputKind::Cron,
            TurnInputKind::CronNotification,
        ] {
            assert!(PushDispatcher::should_dispatch(&event(
                TurnPhase::Completed {
                    reply_ordinal: None
                },
                kind,
            )));
        }
        // Machinery, not messages.
        for kind in [
            TurnInputKind::Compact,
            TurnInputKind::Spawned,
            TurnInputKind::SubagentNotification,
            TurnInputKind::SuperAgentRun,
            TurnInputKind::AskSettlement,
        ] {
            assert!(!PushDispatcher::should_dispatch(&event(
                TurnPhase::Completed {
                    reply_ordinal: None
                },
                kind,
            )));
        }
        // Non-terminal edges, and failed / cancelled turns, don't buzz.
        assert!(!PushDispatcher::should_dispatch(&event(
            TurnPhase::Started,
            TurnInputKind::UserChat,
        )));
        assert!(!PushDispatcher::should_dispatch(&event(
            TurnPhase::Failed,
            TurnInputKind::UserChat,
        )));
    }

    #[test]
    fn notify_body_is_decryptable_with_the_push_key() {
        let key = [9u8; aead::KEY_LEN];
        let preview = r#"{"title":"Baybo","body":"the agent finished"}"#;
        let session = SessionId::from("sess-7");
        let signing = delegation::generate_signing_key();
        let body = build_notify_body("dev-1", &session, &key, preview, &signing, 11).unwrap();

        assert_eq!(body.device_id, "dev-1");
        assert_eq!(body.bid, "dev-1");
        assert_eq!(body.counter, 11);
        // collapse_key is a short hash — it neither equals the raw
        // device_id:session_id nor leaks the session id, but is stable per pair.
        assert_eq!(body.collapse_key, push_collapse_key("dev-1", &session));
        assert_ne!(body.collapse_key, "dev-1:sess-7");

        let b64 = base64::engine::general_purpose::STANDARD;
        // The notify is signed by the gateway key over the exact wire fields.
        let sig = delegation::signature_from_bytes(&b64.decode(&body.sig).unwrap()).unwrap();
        assert!(delegation::verify_notify(
            &signing.verifying_key(),
            &body.signing_input(),
            &sig,
        ));

        // The NSE recovers the preview from enc/n with the push key.
        let nonce = b64.decode(&body.n).unwrap();
        let ct = b64.decode(&body.enc).unwrap();
        let plaintext = aead::open(&key, &nonce, &ct).unwrap();
        assert_eq!(plaintext, preview.as_bytes());
    }

    #[test]
    fn preview_json_truncates_and_falls_back_to_placeholder() {
        let session = SessionId::from("sess-9");
        let long = "x".repeat(500);
        let v: serde_json::Value =
            serde_json::from_str(&reply_preview_json(Some(&long), &session, None)).unwrap();
        assert_eq!(v["title"], "Baybo");
        assert_eq!(
            v["body"].as_str().unwrap().chars().count(),
            PREVIEW_MAX_CHARS
        );
        // The tap-routing target rides inside the sealed plaintext (the outer
        // payload must never carry it — C stays blind to session ids).
        assert_eq!(v["session_id"], "sess-9");
        // None → generic placeholder (never a stale previous-turn reply).
        let g: serde_json::Value =
            serde_json::from_str(&reply_preview_json(None, &session, None)).unwrap();
        assert_eq!(g["body"], "New message");
        assert_eq!(g["session_id"], "sess-9");
    }

    #[test]
    fn preview_json_omits_the_badge_key_when_unknown() {
        // APNs reads an ABSENT badge as "leave the icon alone" and a `0` as
        // "clear it". A gateway that failed to count must not wipe a truthful
        // badge, so `None` has to omit the key rather than send zero.
        let session = SessionId::from("s1");
        let v: serde_json::Value =
            serde_json::from_str(&preview_json("T", "b", &session, None)).unwrap();
        assert!(
            v.as_object().unwrap().get("badge").is_none(),
            "None must omit the key, not emit null or 0"
        );

        let v: serde_json::Value =
            serde_json::from_str(&preview_json("T", "b", &session, Some(0))).unwrap();
        assert_eq!(v["badge"], 0, "an explicit zero is a real clear");

        let v: serde_json::Value =
            serde_json::from_str(&preview_json("T", "b", &session, Some(7))).unwrap();
        assert_eq!(v["badge"], 7);
        assert_eq!(v["title"], "T");
        assert_eq!(v["body"], "b");
        assert_eq!(v["session_id"], "s1");
    }

    #[test]
    fn approval_and_reply_pushes_are_distinguishable_on_a_locked_screen() {
        // With "Show Previews: When Unlocked" the title is the only line a
        // locked phone renders, so it has to carry whether this is something
        // to read or something to act on.
        let session = SessionId::from("s1");
        let reply: serde_json::Value =
            serde_json::from_str(&reply_preview_json(Some("hi"), &session, None)).unwrap();
        assert_eq!(reply["title"], REPLY_TITLE);
        let approval: serde_json::Value = serde_json::from_str(&preview_json(
            ask::APPROVAL_TITLE,
            &ask::approval_push_body("Bash"),
            &session,
            None,
        ))
        .unwrap();
        assert_ne!(approval["title"], reply["title"]);
        // And the body never carries the call's arguments.
        let body = approval["body"].as_str().unwrap();
        assert!(body.contains("Bash"));
        assert!(!body.contains('{') && !body.contains('"'));
    }

    #[test]
    fn notify_body_uses_a_fresh_nonce_each_time() {
        let key = [1u8; aead::KEY_LEN];
        let s = SessionId::from("s");
        let signing = delegation::generate_signing_key();
        let a = build_notify_body("d", &s, &key, "same", &signing, 1).unwrap();
        let b = build_notify_body("d", &s, &key, "same", &signing, 2).unwrap();
        assert_ne!(a.n, b.n, "nonce must be random per message");
        assert_ne!(a.enc, b.enc, "ciphertext differs under a fresh nonce");
    }

    #[test]
    fn register_body_matches_remote_host_wire_shape() {
        let signing = delegation::generate_signing_key();
        let target = apns_target("tok");
        let body = build_register_body("dev-1", &target, &signing, &[7u8; 64], 5);
        let v: serde_json::Value = serde_json::to_value(&body).unwrap();
        assert_eq!(v["device_id"], "dev-1");
        assert_eq!(v["target"]["provider"], "apns");
        assert_eq!(v["target"]["token"], "tok");
        assert_eq!(v["target"]["environment"], "sandbox");
        assert_eq!(v["counter"], 5);
        // The signing material rides the wire (base64), so C can verify the chain.
        assert!(!v["gateway_pubkey"].as_str().unwrap().is_empty());
        assert!(!v["delegation"].as_str().unwrap().is_empty());
        assert!(!v["sig"].as_str().unwrap().is_empty());

        // The register signature verifies under the gateway key over the binding.
        let b64 = base64::engine::general_purpose::STANDARD;
        let sig = delegation::signature_from_bytes(&b64.decode(&body.sig).unwrap()).unwrap();
        assert!(delegation::verify_register(
            &signing.verifying_key(),
            "dev-1",
            &target,
            5,
            &sig,
        ));
    }

    #[test]
    fn push_post_omits_remote_api_key_header() {
        let body = serde_json::json!({ "device_id": "device-aa" });
        let request = push_post(
            &reqwest::Client::new(),
            "https://push.example/notify",
            &body,
        )
        .build()
        .unwrap();
        assert!(
            request
                .headers()
                .get(remote_host_protocol::REMOTE_API_KEY_HEADER)
                .is_none()
        );
    }

    #[test]
    fn default_push_url_uses_the_dedicated_host() {
        assert_eq!(DEFAULT_PUSH_URL, "https://push.baybo.space");
        assert_eq!(
            remote_host_protocol::push::register_url(DEFAULT_PUSH_URL),
            "https://push.baybo.space/register"
        );
    }

    // --- 404 self-heal + durable counter (the remote-host-restart fix) ---

    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /// A `NotifySink` that returns `DeviceUnknown` for its first `fail_first`
    /// calls (C lost the binding), then `Ok`. Counts every call.
    struct ScriptedSink {
        calls: AtomicUsize,
        fail_first: usize,
    }
    #[async_trait::async_trait]
    impl NotifySink for ScriptedSink {
        async fn post(&self, _url: &str, _body: &NotifyRequest) -> Result<(), NotifyError> {
            let n = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            if n < self.fail_first {
                Err(NotifyError::DeviceUnknown)
            } else {
                Ok(())
            }
        }
    }

    /// A registrar that always succeeds and counts `/register` calls.
    #[derive(Default)]
    struct CountingRegistrar(AtomicUsize);
    #[async_trait::async_trait]
    impl PushRegistrar for CountingRegistrar {
        async fn register(&self, _url: &str, _body: &RegisterRequest) -> Result<(), String> {
            self.0.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        }
    }

    /// A dispatcher backed by a tempdir sqlite store, with the durable pairing
    /// material `ensure_registered` reads already seeded in the vault.
    async fn test_dispatcher(
        sink: Arc<dyn NotifySink>,
        registrar: Arc<dyn PushRegistrar>,
    ) -> (Arc<PushDispatcher>, DeviceRow, tempfile::TempDir) {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let stores = baybo_storage::Store::open(&tempdir.path().join("push-test.db"))
            .await
            .expect("open store");
        let session_manager = Arc::new(SessionManager::new(
            stores.session.clone(),
            stores.session_folder.clone(),
        ));
        let vault = Arc::new(baybo_security::SecretVault::new(
            baybo_security::EncryptionKey::new(b"test-master-key-32-bytes-long!!!".to_vec())
                .expect("test key"),
            stores.secret.clone(),
        ));
        let device_id = "dev-1";
        vault
            .store_secret(
                &device_push_registration_secret_name(device_id),
                &serde_json::to_vec(&DevicePushRegistration {
                    target: apns_target("apns-tok"),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        vault
            .store_secret(
                &device_push_key_secret_name(device_id),
                &[7u8; aead::KEY_LEN],
            )
            .await
            .unwrap();
        vault
            .store_secret(&device_push_delegation_secret_name(device_id), &[9u8; 64])
            .await
            .unwrap();
        let dispatcher = Arc::new(PushDispatcher::new(
            stores.device.clone(),
            stores.session.clone(),
            session_manager,
            vault,
            sink,
            Some(registrar),
        ));
        let row = DeviceRow {
            device_id: device_id.into(),
            device_pubkey: vec![1u8; 32],
            auth_token_sha256: baybo_store::device::hash_auth_token("auth"),
            status: DeviceStatus::Approved,
            rendezvous_id: None,
            created_at: 0,
            approved_at: Some(0),
            last_seen_at: None,
            relay_url: "ws://127.0.0.1:9".into(),
            push_url: "http://127.0.0.1:9".into(),
            remote_api_key: "key-A".into(),
        };
        (dispatcher, row, tempdir)
    }

    #[tokio::test]
    async fn notify_404_invalidates_cache_reregisters_and_retries() {
        let sink = Arc::new(ScriptedSink {
            calls: AtomicUsize::new(0),
            fail_first: 1,
        });
        let registrar = Arc::new(CountingRegistrar::default());
        let (dispatcher, row, _td) = test_dispatcher(
            Arc::clone(&sink) as Arc<dyn NotifySink>,
            Arc::clone(&registrar) as Arc<dyn PushRegistrar>,
        )
        .await;

        let res = dispatcher
            .dispatch_to_target(&PushTarget::from(&row), &SessionId::from("s1"), "preview")
            .await;
        assert!(res.is_ok(), "push self-heals after a 404: {res:?}");
        // Two notify attempts (the 404 then the retry) and two registers (the
        // initial ensure + the forced re-register after cache invalidation).
        assert_eq!(sink.calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(registrar.0.load(AtomicOrdering::SeqCst), 2);
    }

    /// A registrar that always fails and counts `/register` calls.
    #[derive(Default)]
    struct FailingRegistrar {
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl PushRegistrar for FailingRegistrar {
        async fn register(&self, _url: &str, _body: &RegisterRequest) -> Result<(), String> {
            self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            Err("register status 403 Forbidden (signature/counter rejected)".into())
        }
    }

    #[tokio::test]
    async fn notify_404_after_rejected_register_does_not_reregister_or_retry() {
        // C rejected the register (e.g. 403), then 404'd the notify: a second
        // register + retry would fail identically, so the turn ends after one
        // notify attempt and one register attempt — no self-heal round-trips.
        let sink = Arc::new(ScriptedSink {
            calls: AtomicUsize::new(0),
            fail_first: 99,
        });
        let registrar = Arc::new(FailingRegistrar::default());
        let (dispatcher, row, _td) = test_dispatcher(
            Arc::clone(&sink) as Arc<dyn NotifySink>,
            Arc::clone(&registrar) as Arc<dyn PushRegistrar>,
        )
        .await;

        let res = dispatcher
            .dispatch_to_target(&PushTarget::from(&row), &SessionId::from("s1"), "preview")
            .await;
        let err = res.expect_err("delivery cannot succeed");
        assert!(err.contains("was rejected"), "err: {err}");
        assert_eq!(sink.calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(registrar.calls.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn notify_404_with_no_register_material_does_not_retry() {
        // No durable push target for this device (register skipped): a 404'd
        // notify cannot be healed, so there is exactly one attempt and no
        // register at all.
        let sink = Arc::new(ScriptedSink {
            calls: AtomicUsize::new(0),
            fail_first: 99,
        });
        let registrar = Arc::new(CountingRegistrar::default());
        let (dispatcher, row, _td) = test_dispatcher(
            Arc::clone(&sink) as Arc<dyn NotifySink>,
            Arc::clone(&registrar) as Arc<dyn PushRegistrar>,
        )
        .await;
        let bare = DeviceRow {
            device_id: "dev-2".into(),
            ..row
        };
        dispatcher
            .secret_vault
            .store_secret(&device_push_key_secret_name("dev-2"), &[7u8; aead::KEY_LEN])
            .await
            .unwrap();

        let res = dispatcher
            .dispatch_to_target(&PushTarget::from(&bare), &SessionId::from("s1"), "preview")
            .await;
        let err = res.expect_err("delivery cannot succeed");
        assert!(err.contains("was skipped"), "err: {err}");
        assert_eq!(sink.calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(registrar.0.load(AtomicOrdering::SeqCst), 0);
    }

    #[test]
    fn fan_out_keeps_only_self_certifying_ids_with_push_urls() {
        let valid = delegation::device_id_for(&delegation::generate_signing_key().verifying_key());
        let mut targets = vec![
            PushTarget {
                device_id: valid.clone(),
                push_url: "https://push.example".into(),
            },
            PushTarget {
                device_id: valid.clone(),
                push_url: String::new(),
            },
            // The retired pre-rename prefix: C can never verify these again.
            PushTarget {
                device_id: "ios-7b26d0fce05cd672aa87a000000000000000000000000000000000000000000"
                    .into(),
                push_url: "https://push.example".into(),
            },
            PushTarget {
                device_id: "device-zz".into(),
                push_url: "https://push.example".into(),
            },
        ];
        retain_routable_targets(&mut targets);
        assert_eq!(
            targets
                .iter()
                .map(|t| t.device_id.as_str())
                .collect::<Vec<_>>(),
            vec![valid.as_str()]
        );
    }

    #[tokio::test]
    async fn notify_404_persisting_after_reregister_surfaces_an_error() {
        let sink = Arc::new(ScriptedSink {
            calls: AtomicUsize::new(0),
            fail_first: 99,
        });
        let registrar = Arc::new(CountingRegistrar::default());
        let (dispatcher, row, _td) = test_dispatcher(
            Arc::clone(&sink) as Arc<dyn NotifySink>,
            Arc::clone(&registrar) as Arc<dyn PushRegistrar>,
        )
        .await;

        let res = dispatcher
            .dispatch_to_target(&PushTarget::from(&row), &SessionId::from("s1"), "preview")
            .await;
        assert!(res.is_err(), "a persistent 404 still surfaces an error");
        // Exactly one retry — never an unbounded loop.
        assert_eq!(sink.calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(registrar.0.load(AtomicOrdering::SeqCst), 2);
    }

    /// A `NotifySink` that records the last body it was posted, so a test can
    /// assert the dispatched ciphertext decrypts under the binding's push key.
    struct CapturingSink(parking_lot::Mutex<Option<NotifyRequest>>);
    #[async_trait::async_trait]
    impl NotifySink for CapturingSink {
        async fn post(&self, _url: &str, body: &NotifyRequest) -> Result<(), NotifyError> {
            *self.0.lock() = Some(body.clone());
            Ok(())
        }
    }

    /// End-to-end for the direct-mode path: a registered direct push binding is a
    /// valid [`PushTarget`] whose dispatched `/notify` decrypts under the
    /// client's push key — proving the direct binding reuses the device notify
    /// pipeline byte-for-byte.
    #[tokio::test]
    async fn web_binding_dispatch_yields_decryptable_notify() {
        let sink = Arc::new(CapturingSink(parking_lot::Mutex::new(None)));
        let registrar = Arc::new(CountingRegistrar::default());
        let (dispatcher, _row, _td) = test_dispatcher(
            Arc::clone(&sink) as Arc<dyn NotifySink>,
            Arc::clone(&registrar) as Arc<dyn PushRegistrar>,
        )
        .await;

        // Register a web binding (mirrors what POST /v1/push/register persists):
        // a client Ed25519 identity, random push key, provider target, delegation.
        let push_key = [5u8; aead::KEY_LEN];
        let device = delegation::generate_signing_key();
        let device_id = delegation::device_id_for(&device.verifying_key());
        let binding = web::WebPushBinding {
            device_id: device_id.clone(),
            push_url: "http://127.0.0.1:9".into(),
            created_at: 0,
        };
        web::store_binding(
            &dispatcher.secret_vault,
            &binding,
            &push_key,
            &apns_target("apns-tok"),
            &[7u8; 64],
        )
        .await
        .unwrap();

        // The binding is enumerable and dispatches like any device target.
        assert_eq!(web::list_bindings(&dispatcher.secret_vault).await.len(), 1);
        let preview = r#"{"title":"Baybo","body":"hi"}"#;
        dispatcher
            .dispatch_to_target(&PushTarget::from(binding), &SessionId::from("s1"), preview)
            .await
            .unwrap();

        // The captured notify is addressed to the web bid and decrypts under the
        // client's push key — exactly what the NSE does on-device.
        let body = sink.0.lock().clone().expect("a notify was posted");
        assert_eq!(body.device_id, device_id);
        assert_eq!(body.bid, device_id);
        let b64 = base64::engine::general_purpose::STANDARD;
        let nonce = b64.decode(&body.n).unwrap();
        let ct = b64.decode(&body.enc).unwrap();
        assert_eq!(
            aead::open(&push_key, &nonce, &ct).unwrap(),
            preview.as_bytes()
        );
    }

    #[test]
    fn mint_counter_is_strictly_increasing_even_when_the_clock_steps_back() {
        let c = AtomicU64::new(0);
        assert_eq!(mint_counter(&c, 1000), 1000);
        // Clock jumps backward: the prior+1 floor wins, never a regression.
        assert_eq!(mint_counter(&c, 500), 1001);
        // Equal-to-last clock still advances.
        assert_eq!(mint_counter(&c, 1001), 1002);
        // Clock jumps forward past the floor: takes the clock value.
        assert_eq!(mint_counter(&c, 5000), 5000);
    }

    #[tokio::test]
    async fn next_counter_mints_above_the_persisted_high_water() {
        // A prior run advanced + persisted a high counter; then the wall clock
        // stepped back and the process restarted. The new dispatcher must mint
        // ABOVE the stored high-water, never below it (GR-1).
        let sink = Arc::new(ScriptedSink {
            calls: AtomicUsize::new(0),
            fail_first: 0,
        });
        let registrar = Arc::new(CountingRegistrar::default());
        let (dispatcher, _row, _td) = test_dispatcher(
            Arc::clone(&sink) as Arc<dyn NotifySink>,
            Arc::clone(&registrar) as Arc<dyn PushRegistrar>,
        )
        .await;
        // Well above any plausible current unix-nanos, so only the high-water (not
        // the wall clock) can satisfy the floor.
        let high = u64::MAX - 10;
        dispatcher
            .secret_vault
            .store_secret(PUSH_COUNTER_VAULT_KEY, high.to_be_bytes().as_slice())
            .await
            .unwrap();
        let next = dispatcher.next_counter().await;
        assert!(next > high, "minted {next} must exceed high-water {high}");
    }
}
