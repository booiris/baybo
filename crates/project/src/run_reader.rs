use std::sync::Arc;

use baybo_model::{IssueId, IssueRunId, ProjectId};
use baybo_store::project::{ProjectStore, RunStatus};
use chrono::{DateTime, Utc};

use crate::runs::{GAVE_UP_RESUMING, WAITED_TOO_LONG};

pub struct ProjectRunReader {
    store: Arc<dyn ProjectStore>,
    project: ProjectId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub project_id: ProjectId,
    pub issue_id: IssueId,
    pub number: i64,
    pub run_id: IssueRunId,
    pub attempt: i64,
    pub status: RunStatus,
    pub settled_at: Option<DateTime<Utc>>,
    pub error: Option<RunErrorSummary>,
}

/// Provider and checkout diagnostics can contain secrets even after clipping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunErrorSummary {
    ResumeLimitReached,
    QueueWaitExceeded,
    Redacted,
}

impl ProjectRunReader {
    pub(crate) fn new(store: Arc<dyn ProjectStore>, project: ProjectId) -> Self {
        Self { store, project }
    }

    /// Missing, mismatched and archived targets are indistinguishable.
    pub async fn summary(
        &self,
        issue: &IssueId,
        run: &IssueRunId,
    ) -> crate::Result<Option<RunSummary>> {
        let Some(row) = self
            .store
            .run_on_active_board(&self.project, issue, run)
            .await?
        else {
            return Ok(None);
        };
        let error = match (row.status, row.error.as_deref().map(str::trim)) {
            (RunStatus::Failed, Some(GAVE_UP_RESUMING)) => {
                Some(RunErrorSummary::ResumeLimitReached)
            }
            (RunStatus::Failed, Some(WAITED_TOO_LONG)) => Some(RunErrorSummary::QueueWaitExceeded),
            (RunStatus::Failed, Some(text)) if !text.is_empty() => Some(RunErrorSummary::Redacted),
            _ => None,
        };
        Ok(Some(RunSummary {
            project_id: row.project_id,
            issue_id: row.issue_id,
            number: row.number,
            run_id: row.id,
            attempt: row.attempt,
            status: row.status,
            settled_at: row.settled_at,
            error,
        }))
    }
}
