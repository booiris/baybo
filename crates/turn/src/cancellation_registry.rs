//! Track the entire execution scope, including the insert before its owner
//! can register a cancellation token.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use baybo_model::{SpanId, TurnId};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{CancelReason, TurnError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum TurnIdle {
    Exited,
    TimedOut,
    /// No scope was observed and the ID may still start.
    Unconfirmed,
}

#[derive(Default)]
struct Entry {
    contenders: usize,
    token: Option<CancellationToken>,
    cancellation: Option<(CancelReason, Vec<SpanId>)>,
    exited: CancellationToken,
}

#[derive(Default)]
pub(crate) struct TurnCancellationRegistry {
    entries: Mutex<HashMap<TurnId, Entry>>,
}

impl TurnCancellationRegistry {
    pub(crate) fn tracks(&self, id: &TurnId) -> bool {
        self.entries.lock().contains_key(id)
    }

    // All candidates are counted before their first await. Only the durable
    // insert winner can install a token. No gap between starting and running.
    pub(crate) fn track(self: &Arc<Self>, id: TurnId) -> TurnCancellationGuard {
        self.entries.lock().entry(id).or_default().contenders += 1;
        TurnCancellationGuard {
            registry: self.clone(),
            id,
        }
    }

    pub(crate) fn cancel(
        &self,
        id: &TurnId,
        reason: CancelReason,
        artifacts: Vec<SpanId>,
    ) -> (CancelReason, Vec<SpanId>) {
        let (token, request) = {
            let mut entries = self.entries.lock();
            let Some(entry) = entries.get_mut(id) else {
                return (reason, artifacts);
            };
            let request = entry
                .cancellation
                .get_or_insert((reason, artifacts))
                .clone();
            (entry.token.clone(), request)
        };
        if let Some(token) = token {
            token.cancel();
        }
        request
    }

    pub(crate) async fn wait_until_idle(&self, id: &TurnId, timeout: Duration) -> TurnIdle {
        let exit = self
            .entries
            .lock()
            .get(id)
            .map(|entry| entry.exited.clone());
        let Some(exit) = exit else {
            return TurnIdle::Unconfirmed;
        };
        match tokio::time::timeout(timeout, exit.cancelled()).await {
            Ok(()) => TurnIdle::Exited,
            Err(_) => TurnIdle::TimedOut,
        }
    }
}

#[must_use = "bind the guard for the lifetime of the execution scope"]
pub struct TurnCancellationGuard {
    registry: Arc<TurnCancellationRegistry>,
    id: TurnId,
}

impl TurnCancellationGuard {
    /// Signal the owning scope and latch the first cause for its terminal write.
    /// The scope must still settle through the same TurnLifecycle.
    pub fn request_cancel(&self, reason: CancelReason) {
        self.registry.cancel(&self.id, reason, Vec::new());
    }

    pub(crate) fn register(&self, token: &CancellationToken) -> crate::Result<()> {
        let cancelled = {
            let mut entries = self.registry.entries.lock();
            let entry = entries
                .get_mut(&self.id)
                .ok_or_else(|| TurnError::NotFound(self.id.to_string()))?;
            if entry.token.is_some() {
                return Err(TurnError::AlreadyRunning(self.id));
            }
            entry.token = Some(token.clone());
            entry.cancellation.is_some()
        };
        if cancelled {
            token.cancel();
        }
        Ok(())
    }
}

impl Drop for TurnCancellationGuard {
    fn drop(&mut self) {
        let mut entries = self.registry.entries.lock();
        if let Some(entry) = entries.get_mut(&self.id) {
            entry.contenders -= 1;
            if entry.contenders == 0 {
                let exit = entry.exited.clone();
                entries.remove(&self.id);
                drop(entries);
                exit.cancel();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_before_registration_is_latched_only_for_the_owner() {
        let registry = Arc::new(TurnCancellationRegistry::default());
        let id = TurnId::new();
        let owner = registry.track(id);
        let other = registry.track(id);
        registry.cancel(&id, CancelReason::UserStopped, vec![]);
        let token = CancellationToken::new();
        owner.register(&token).unwrap();
        assert!(token.is_cancelled());
        let duplicate = CancellationToken::new();
        assert!(other.register(&duplicate).is_err());
        drop(other);
        assert!(!duplicate.is_cancelled());
        assert_eq!(
            registry.wait_until_idle(&id, Duration::ZERO).await,
            TurnIdle::TimedOut
        );
    }

    #[tokio::test]
    async fn wait_until_idle_resolves_when_the_guard_drops() {
        let registry = Arc::new(TurnCancellationRegistry::default());
        let id = TurnId::new();
        assert_eq!(
            registry.wait_until_idle(&id, Duration::ZERO).await,
            TurnIdle::Unconfirmed
        );
        let guard = registry.track(id);
        let (status, ()) = tokio::join!(biased;
            registry.wait_until_idle(&id, Duration::from_secs(1)),
            async { drop(guard); }
        );
        assert_eq!(status, TurnIdle::Exited);
        assert!(registry.entries.lock().is_empty());
    }

    #[tokio::test]
    async fn wait_until_idle_gives_up_after_timeout() {
        let registry = Arc::new(TurnCancellationRegistry::default());
        let id = TurnId::new();
        let guard = registry.track(id);
        let token = CancellationToken::new();
        guard.register(&token).unwrap();
        assert_eq!(
            registry
                .wait_until_idle(&id, Duration::from_millis(5))
                .await,
            TurnIdle::TimedOut
        );
        registry.cancel(&id, CancelReason::OperatorCancel, vec![]);
        assert!(token.is_cancelled());
    }
}
