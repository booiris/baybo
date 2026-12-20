//! A board archived mid-run still owes settlement and prompt cleanup.

use std::sync::Arc;

use baybo_store::project::{
    IssueActor, IssueEventBody, IssueRunRow, NewIssueEvent, ProjectStore, RunSettlement,
};

use crate::error::Result;
use crate::events::ProjectEvents;

/// Only a committed winner owes notifications and cleanup. The dispatcher
/// snapshot can predate claim, so use the session returned by the write.
pub(crate) async fn settle_run(
    store: &Arc<dyn ProjectStore>,
    events: &Arc<dyn ProjectEvents>,
    prompts: Option<&dyn crate::CardPromptCloser>,
    run: &IssueRunRow,
    settlement: RunSettlement,
) -> Result<Option<IssueRunRow>> {
    let Some(settled) = store.settle_run(&run.id, &settlement).await? else {
        return Ok(None);
    };
    events.run_changed(&settled.project_id, settled.number);
    events.timeline_changed(&settled.project_id, settled.number);
    if let Some(prompts) = prompts
        && let Some(session_id) = settled.session_id.as_ref()
    {
        prompts.close_run_prompts(session_id).await;
    }
    Ok(Some(settled))
}

/// Retry only a failed conditional write. Either committed or lost ends the retry.
pub async fn retry_settlement<F, Fut>(
    run: &IssueRunRow,
    shutdown: impl std::future::Future<Output = ()>,
    mut error: crate::ProjectError,
    retry: F,
) where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
    tokio::pin!(shutdown);
    loop {
        tracing::warn!(run_id = %run.id, %error, "retrying settlement with the original result");
        tokio::select! {
            biased;
            _ = &mut shutdown => return,
            _ = tokio::time::sleep(RETRY_DELAY) => {}
        }
        match retry().await {
            Ok(_) => return,
            Err(next) => error = next,
        }
    }
}

/// Append one entry addressed by the run that caused it.
///
/// Built from the run row rather than re-read by number: the row carries
/// every field the entry needs, and a run's own bookkeeping must not depend
/// on its card still being readable.
pub(crate) async fn record(
    store: &Arc<dyn ProjectStore>,
    events: &Arc<dyn ProjectEvents>,
    run: &IssueRunRow,
    actor: IssueActor,
    body: IssueEventBody,
) {
    let entry = NewIssueEvent {
        issue_id: run.issue_id.clone(),
        project_id: run.project_id.clone(),
        number: run.number,
        actor,
        body,
    };
    match store.append_event(&entry).await {
        Ok(_) => events.timeline_changed(&run.project_id, run.number),
        Err(e) => {
            tracing::error!(run = %run.id, error = %e, "could not record a run's timeline entry");
        }
    }
}
