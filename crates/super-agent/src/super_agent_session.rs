//! Resolve a scoped settlement request against the commitment as it stands now.

use baybo_model::event_log::EventScope;
use baybo_model::{AttemptId, ChannelType, EventId, SessionId, WorkId};
use baybo_store::work::{NotificationRequested, SuppressionReason};
use baybo_turn::TurnLifecycle;
use chrono::{DateTime, Utc};

use crate::{
    CurrentGrant, Error, Failure, Grant, GrantError, GrantResult, Question, Result,
    SuperAgentManager, WorkState, decision::check_row_grant,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuperAgentSessionNotice {
    Completed,
    Question { id: AttemptId, question: Question },
    Failed(Failure),
}

pub enum Delivery {
    Deliver(String),
    Suppressed,
}

pub struct SessionNotification<'a> {
    pub source: EventId,
    pub request: &'a NotificationRequested,
    pub destination: &'a SessionId,
    pub owner: &'a str,
}

impl<'a> SessionNotification<'a> {
    async fn check(
        &self,
        manager: &SuperAgentManager,
        current: &GrantResult<Grant>,
    ) -> Result<Option<SuperAgentSessionNotice>> {
        manager
            .super_agent_session_notice(
                self.source,
                self.request,
                self.destination,
                self.owner,
                current.as_ref().map_err(|e| *e),
                Utc::now(),
            )
            .await
    }

    /// A definitive denial during material access outlives a later grant restoration.
    /// Recheck after sanitization even on transient errors, since the Work can change mid-read.
    pub async fn resolve<R, S, E>(
        &self,
        manager: &SuperAgentManager,
        current: &CurrentGrant,
        turns: &TurnLifecycle,
        read_result: impl FnOnce(&'a str, WorkId) -> R,
        sanitize: impl FnOnce(String) -> S,
    ) -> Result<Delivery>
    where
        R: Future<Output = Result<String>>,
        S: Future<Output = std::result::Result<String, E>>,
    {
        let work = self.request.work_id;
        let grant = current(work);
        let Some(notice) = self.check(manager, &grant).await? else {
            return Ok(Delivery::Suppressed);
        };
        let body = match notice {
            SuperAgentSessionNotice::Completed => read_result(self.owner, work).await,
            SuperAgentSessionNotice::Question { id, .. } => {
                manager
                    .question_body(work, id, turns, &grant?, Utc::now())
                    .await
            }
            SuperAgentSessionNotice::Failed(reason) => Ok(public_failure(reason).to_owned()),
        };
        let prepared = match body {
            Err(Error::Denied | Error::Grant(GrantError::Denied(_))) => {
                manager
                    .store
                    .suppress_notification(
                        &manager.scope,
                        self.source,
                        self.request,
                        SuppressionReason::Unauthorized,
                        Utc::now(),
                    )
                    .await?;
                return Ok(Delivery::Suppressed);
            }
            Err(error) => Err(error),
            Ok(text) => sanitize(text).await.map_err(|_| Error::InvalidInput),
        };
        if self.check(manager, &current(work)).await?.is_none() {
            return Ok(Delivery::Suppressed);
        }
        Ok(Delivery::Deliver(prepared?))
    }
}

fn public_failure(reason: Failure) -> &'static str {
    match reason {
        Failure::InvalidReport => "The worker could not produce a valid result.",
        Failure::Permission => "The required permission was unavailable.",
        Failure::Budget => "This work reached its execution budget.",
        Failure::Blocked => "The worker could not complete this work.",
        Failure::RetryLimit => "This work reached its retry limit.",
    }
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
        } else if let Err(error) = check_row_grant(&row, current, now) {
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
