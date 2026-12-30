//! Tools hand detached work to [`BackgroundJobSink`] through
//! [`baybo_tools::background::run`] when the session
//! [can host jobs](baybo_model::Session::can_host_background_jobs).
//! The escort sends [`AgentMessage::BackgroundJobFinished`] to a parent
//! actor or returns the result to the Worker for review in the same Turn.
//!
//! The supervisor registry keeps parent actors live. Chat `/stop` and
//! `JobStop` remove the entry and cancel its token to suppress delivery.
//! A Worker escort also observes Work cancellation and waits for the job
//! to exit. Process shutdown cancels jobs on both paths.

use std::sync::Arc;

use async_trait::async_trait;
use baybo_model::{BackgroundJobKind, ContentBlock, PendingBackgroundResult, SubagentExitStatus};
use baybo_session::SessionManager;
use baybo_tools::background::{BackgroundJobSink, DetachedJob};
use baybo_tools::{BackgroundJobControl, BackgroundJobInfo};
use futures::FutureExt;
use tracing::warn;

use crate::SecurityGateway;
use crate::actor::AgentMessage;
use crate::actor::supervisor::{AgentSupervisor, InFlightJob};
use crate::runtime::execution::ExecutionContext;

/// Implements [`BackgroundJobSink`] and [`BackgroundJobControl`].
pub struct BackgroundJobManager {
    supervisor: AgentSupervisor,
    session_manager: Arc<SessionManager>,
}

impl BackgroundJobManager {
    pub fn new(supervisor: AgentSupervisor, session_manager: Arc<SessionManager>) -> Self {
        Self {
            supervisor,
            session_manager,
        }
    }
}

#[async_trait]
impl BackgroundJobSink for BackgroundJobManager {
    async fn adopt(&self, job: DetachedJob) {
        let sup = self.supervisor.clone();
        sup.note_background_job_started(
            &job.parent,
            InFlightJob {
                handle: job.handle.clone(),
                kind: job.kind.clone(),
                task_summary: job.summary.clone(),
                session: job.session.clone(),
                cancel_token: job.cancel.clone(),
            },
        );
        // Registering and spawning the escort happen with no await between
        // them: `adopt` runs inside a tool call the agent loop may drop at any
        // await, and a registered job with no escort would never clear.
        let execution = ExecutionContext::caller();
        execution.spawn(escort(
            sup,
            self.session_manager.clone(),
            job,
            execution.clone(),
        ));
    }
}

#[async_trait]
impl BackgroundJobControl for BackgroundJobManager {
    async fn list(&self, session_id: &baybo_model::SessionId) -> Vec<BackgroundJobInfo> {
        self.supervisor
            .list_in_flight_background(session_id)
            .into_iter()
            .map(|info| BackgroundJobInfo {
                handle: info.handle,
                kind: info.kind,
                summary: info.task_summary,
            })
            .collect()
    }

    async fn stop(&self, session_id: &baybo_model::SessionId, handle: &str) -> bool {
        self.supervisor
            .cancel_in_flight_background(session_id, handle)
            .is_some()
    }
}

/// See the job to its end, then deliver its result to the parent — unless
/// `/stop` / `JobStop` drained its in-flight entry, or the process is
/// shutting down. The entry is cleared only AFTER delivery, so the reaper
/// cannot tear the parent down between the job ending and its result
/// reaching the mailbox.
async fn escort(
    supervisor: AgentSupervisor,
    sessions: Arc<SessionManager>,
    job: DetachedJob,
    execution: ExecutionContext,
) {
    let same_turn = execution.collects_job_results();
    if !same_turn && let Err(error) = sessions.touch(&job.parent).await {
        warn!(parent_session_id = %job.parent, %error, "background job: failed to touch parent session");
    }
    let shutdown = supervisor.root_token();
    let DetachedJob {
        handle,
        parent,
        cohort,
        cancel,
        result,
        ..
    } = job;
    // A job that panics still has to leave the registry, or its parent stays
    // pinned against the reaper and listed in `JobList` forever.
    let mut result = std::panic::AssertUnwindSafe(result).catch_unwind();
    let outcome = tokio::select! {
        biased;
        _ = execution.wait_for_job_stop(&shutdown) => {
            cancel.cancel();
            let _ = result.await;
            None
        }
        outcome = &mut result => Some(outcome),
    }
    .filter(|_| !shutdown.is_cancelled());
    let active = supervisor.is_background_job_in_flight(&parent, &handle);
    if same_turn {
        if active {
            execution.finish_job(outcome.and_then(Result::ok));
        }
    } else {
        let message = match outcome {
            None => None,
            Some(Err(_)) => {
                warn!(%parent, %handle, "background job panicked");
                Some(AgentMessage::BackgroundJobLost(handle.clone()))
            }
            // A recurring fire may be waiting for the job's report.
            Some(Ok(_)) if !active => Some(AgentMessage::BackgroundJobStopped(handle.clone())),
            Some(Ok(mut pending)) => {
                pending.group = cohort;
                Some(AgentMessage::BackgroundJobFinished(Box::new(pending)))
            }
        };
        if let Some(message) = message
            && !supervisor.route(&parent, message).await
        {
            warn!(%parent, %handle, "background job parent actor not registered");
        }
    }
    supervisor.note_background_job_finished(&parent, &handle);
}

pub(super) async fn job_result_blocks(
    security: &SecurityGateway,
    results: Vec<PendingBackgroundResult>,
) -> anyhow::Result<Vec<ContentBlock>> {
    let mut blocks = Vec::with_capacity(results.len());
    for result in results {
        let summary = security.sanitize_answer_text(&result.summary_text).await?;
        let code = match result.kind {
            BackgroundJobKind::Command { exit_code, .. } => Some(exit_code),
            BackgroundJobKind::Subagent { .. } => None,
        };
        let status = match result.status {
            SubagentExitStatus::Completed => "completed",
            SubagentExitStatus::Failed { .. } => "failed",
            SubagentExitStatus::Cancelled => "cancelled",
            SubagentExitStatus::Timeout | SubagentExitStatus::ForegroundWaitElapsed => "timeout",
        };
        let report = serde_json::json!({
            "job": result.handle_id,
            "status": status,
            "exit_code": code,
            "summary": summary,
        });
        blocks.push(ContentBlock::Text(report.to_string()));
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    use baybo_model::SessionId;
    use baybo_session::test_support::{MemorySessionFolderStore, MemorySessionStore};
    use futures::FutureExt;
    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use crate::actor::mailbox::{self, MailboxReceiver};

    struct Fixture {
        manager: BackgroundJobManager,
        supervisor: AgentSupervisor,
        parent: SessionId,
        mailbox: MailboxReceiver<AgentMessage>,
    }

    fn fixture() -> Fixture {
        let (tx, _rx) = mpsc::channel(8);
        let supervisor = AgentSupervisor::new(
            tx,
            std::sync::Arc::new(baybo_human_ask::test_support::NoLivePendingAsks),
            tokio_util::sync::CancellationToken::new(),
            crate::recovery::TurnRecovery::in_memory(),
        );
        let parent = SessionId::from("parent");
        let (sender, mailbox) = mailbox::channel(8);
        supervisor
            .register_if_absent(parent.clone(), sender)
            .expect("parent registers once");
        let sessions = Arc::new(SessionManager::new(
            Arc::new(MemorySessionStore::new()),
            Arc::new(MemorySessionFolderStore::new()),
        ));
        Fixture {
            manager: BackgroundJobManager::new(supervisor.clone(), sessions),
            supervisor,
            parent,
            mailbox,
        }
    }

    /// A job whose result is ready once `finish` fires — or, being cancelled,
    /// once its token does.
    fn job(
        parent: &SessionId,
        cohort: Option<baybo_model::CohortKey>,
    ) -> (DetachedJob, oneshot::Sender<()>) {
        let (finish, finished) = oneshot::channel::<()>();
        let cancel = CancellationToken::new();
        let result = {
            let cancel = cancel.clone();
            async move {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = finished => {}
                }
                PendingBackgroundResult::command(
                    "bg-1",
                    "make",
                    0,
                    "/dev/null",
                    "ok",
                    SubagentExitStatus::Completed,
                )
            }
            .boxed()
        };
        let job = DetachedJob {
            handle: "bg-1".into(),
            parent: parent.clone(),
            kind: "command".into(),
            summary: "make".into(),
            session: None,
            cohort,
            cancel,
            result,
        };
        (job, finish)
    }

    async fn settle(supervisor: &AgentSupervisor, parent: &SessionId) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while supervisor.has_in_flight_background_jobs(parent) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the escort clears the job");
    }

    #[tokio::test]
    async fn a_finished_job_is_delivered_to_its_parent_with_its_cohort() {
        let mut fx = fixture();
        let cohort = baybo_model::CohortKey::new(
            baybo_model::TurnId::new(),
            &baybo_model::BackgroundGroupName::parse("g").unwrap(),
        );
        let (job, finish) = job(&fx.parent, Some(cohort.clone()));
        fx.manager.adopt(job).await;
        assert!(
            fx.supervisor
                .is_background_job_in_flight(&fx.parent, &"bg-1".into())
        );

        finish.send(()).unwrap();
        settle(&fx.supervisor, &fx.parent).await;
        let Ok(AgentMessage::BackgroundJobFinished(pending)) = fx.mailbox.try_recv() else {
            panic!("the result reaches the parent's mailbox");
        };
        assert_eq!(pending.handle_id, "bg-1");
        assert_eq!(pending.group, Some(cohort));
    }

    /// A job whose work panics still leaves the registry, so its parent is
    /// neither pinned against the reaper nor listed in `JobList` forever.
    #[tokio::test]
    async fn a_panicking_job_still_clears_its_registry_entry() {
        let mut fx = fixture();
        let (mut job, _finish) = job(&fx.parent, None);
        job.result = async { panic!("the job blew up") }.boxed();
        fx.manager.adopt(job).await;

        settle(&fx.supervisor, &fx.parent).await;
        // No result, but the parent hears the job is gone: a cron fire
        // waiting on its report must be able to say so.
        let Ok(AgentMessage::BackgroundJobLost(handle)) = fx.mailbox.try_recv() else {
            panic!("the parent hears the job was lost");
        };
        assert_eq!(handle, "bg-1");
        assert!(fx.mailbox.try_recv().is_err(), "nothing to deliver");
    }

    #[tokio::test]
    async fn a_stopped_job_ends_and_delivers_nothing() {
        let mut fx = fixture();
        let (job, _finish) = job(&fx.parent, None);
        fx.manager.adopt(job).await;

        assert!(
            fx.manager.stop(&fx.parent, "bg-1").await,
            "JobStop finds it"
        );
        // The stop drained the entry at once; give the escort time to see the
        // cancelled job end and decide what to do with its result.
        tokio::time::sleep(Duration::from_millis(50)).await;
        // What does reach the parent is that the job is over: a cron fire
        // waiting on its report must stop waiting.
        let Ok(AgentMessage::BackgroundJobStopped(handle)) = fx.mailbox.try_recv() else {
            panic!("the parent hears the stopped job ended");
        };
        assert_eq!(handle, "bg-1");
        assert!(
            fx.mailbox.try_recv().is_err(),
            "a user-stopped result must not surface"
        );
    }
}
