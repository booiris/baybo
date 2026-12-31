//! Resolve a scoped settlement request against the commitment as it stands now.

use baybo_model::event_log::EventScope;
use baybo_model::{AttemptId, ChannelType, EventId, SessionId};
use baybo_store::work::{NotificationRequested, SuppressionReason};
use chrono::{DateTime, Utc};

use crate::{
    Error, Failure, Grant, GrantError, GrantResult, Question, Result, SuperAgentManager, WorkState,
    check_grant,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuperAgentSessionNotice {
    Completed,
    Question { id: AttemptId, question: Question },
    Failed(Failure),
}

impl SuperAgentManager {
    pub fn delivery_scope(&self) -> &EventScope {
        &self.scope
    }

    /// None confirms durable suppression. A failed read or a conflicting
    /// destination must be retried without acknowledging the event.
    pub async fn super_agent_session_notice(
        &self,
        source: EventId,
        request: &NotificationRequested,
        destination: &SessionId,
        owner: &str,
        current: GrantResult<&Grant>,
        now: DateTime<Utc>,
    ) -> Result<Option<SuperAgentSessionNotice>> {
        if request.super_agent_session_id != *destination {
            return Err(Error::Conflict);
        }
        if !self
            .store
            .notification_pending(&self.scope, source, request)
            .await?
        {
            return Ok(None);
        }
        let row = self.row(request.work_id).await?;
        let grant = &row.spec.grant;
        if row.spec.super_agent_session_id != *destination
            || grant.agent.owner != owner
            || grant.agent.channel != ChannelType::owner()
            || row.version < request.result_version
        {
            return Err(Error::Conflict);
        }
        let reason = if matches!(row.state, WorkState::Stopping { .. } | WorkState::Cancelled) {
            SuppressionReason::Stopped
        } else if row.version > request.result_version {
            SuppressionReason::Superseded
        } else if let Err(error) = check_grant(grant, current, now) {
            match error {
                GrantError::Unavailable => return Err(error.into()),
                GrantError::Denied(_) => SuppressionReason::Unauthorized,
            }
        } else {
            return Ok(Some(match row.state {
                WorkState::Done { .. } if row.spec.notify => SuperAgentSessionNotice::Completed,
                WorkState::WaitingUser {
                    question_id,
                    question,
                } => SuperAgentSessionNotice::Question {
                    id: question_id,
                    question,
                },
                WorkState::Failed { reason } => SuperAgentSessionNotice::Failed(reason),
                _ => return Err(Error::InvalidInput),
            }));
        };
        self.store
            .suppress_notification(&self.scope, source, request, reason, now)
            .await?;
        Ok(None)
    }
}
