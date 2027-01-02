use baybo_super_agent::intake::{
    ClientEventId, EffectEvidence, InputIntent, Intake, Receipt, WorkStatus, WorkView,
};
use baybo_super_agent::{Deliverable, Failure, Question, WorkAccess};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use super::{ApiResult, bad_request};

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum SuperAgentAccess {
    Inherit,
    ReadOnly,
    MaterialsOnly,
    Deny,
}

impl From<SuperAgentAccess> for WorkAccess {
    fn from(value: SuperAgentAccess) -> Self {
        match value {
            SuperAgentAccess::Inherit => Self::Inherit,
            SuperAgentAccess::ReadOnly => Self::ReadOnly,
            SuperAgentAccess::MaterialsOnly => Self::MaterialsOnly,
            SuperAgentAccess::Deny => Self::Deny,
        }
    }
}

impl From<WorkAccess> for SuperAgentAccess {
    fn from(value: WorkAccess) -> Self {
        match value {
            WorkAccess::Inherit => Self::Inherit,
            WorkAccess::ReadOnly => Self::ReadOnly,
            WorkAccess::MaterialsOnly => Self::MaterialsOnly,
            WorkAccess::Deny => Self::Deny,
        }
    }
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkRestrictions {
    access: SuperAgentAccess,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct FollowUpTarget {
    work_id: String,
}

#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum OwnerEvidence {
    ConfirmedApplied,
    ConfirmedNotApplied,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AnswerTarget {
    work_id: String,
    question_id: String,
    /// Required only for verify_effects. Describe the observation in content.
    evidence: Option<OwnerEvidence>,
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "intent", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum SuperAgentInput {
    New {
        #[schema(value_type = Uuid)]
        client_event_id: ClientEventId,
        content: String,
        restrictions: Option<WorkRestrictions>,
    },
    FollowUp {
        #[schema(value_type = Uuid)]
        client_event_id: ClientEventId,
        content: String,
        target: FollowUpTarget,
    },
    Answer {
        #[schema(value_type = Uuid)]
        client_event_id: ClientEventId,
        content: String,
        target: AnswerTarget,
    },
}

impl SuperAgentInput {
    pub(super) fn into_parts(self) -> ApiResult<(ClientEventId, InputIntent, String)> {
        Ok(match self {
            Self::New {
                client_event_id,
                content,
                restrictions,
            } => (
                client_event_id,
                InputIntent::New {
                    access: restrictions.map(|r| r.access.into()),
                },
                content,
            ),
            Self::FollowUp {
                client_event_id,
                content,
                target,
            } => (
                client_event_id,
                InputIntent::FollowUp {
                    work_id: target.work_id.parse().map_err(|_| bad_request())?,
                },
                content,
            ),
            Self::Answer {
                client_event_id,
                content,
                target,
            } => (
                client_event_id,
                InputIntent::Answer {
                    work_id: target.work_id.parse().map_err(|_| bad_request())?,
                    question_id: target.question_id.parse().map_err(|_| bad_request())?,
                    evidence: target.evidence.map(|value| match value {
                        OwnerEvidence::ConfirmedApplied => EffectEvidence::ConfirmedApplied,
                        OwnerEvidence::ConfirmedNotApplied => EffectEvidence::ConfirmedNotApplied,
                    }),
                },
                content,
            ),
        })
    }
}

#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub(super) struct WorkQuery {
    pub cursor: Option<String>,
    /// Page size from 1 to 100. Defaults to 30.
    pub limit: Option<u32>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct SuperAgentSessionAddress {
    pub super_agent_session_id: String,
}

#[derive(Serialize, ToSchema)]
struct ReceiptDetails {
    receipt_id: String,
    super_agent_session_id: String,
    /// In assignment order. Empty while a decision is pending.
    work_ids: Vec<String>,
}

impl ReceiptDetails {
    fn new(receipt: Receipt, intake: &Intake) -> Self {
        Self {
            receipt_id: receipt.receipt_id.to_string(),
            super_agent_session_id: intake.super_agent_session_id().to_string(),
            work_ids: receipt.work_ids.iter().map(ToString::to_string).collect(),
        }
    }
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum ReceiptState {
    Accepted,
}

#[derive(Serialize, ToSchema)]
pub(super) struct InputReceipt {
    #[serde(flatten)]
    details: ReceiptDetails,
    state: ReceiptState,
}

impl InputReceipt {
    pub(super) fn new(receipt: Receipt, intake: &Intake) -> Self {
        Self {
            details: ReceiptDetails::new(receipt, intake),
            state: ReceiptState::Accepted,
        }
    }
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum RoutingState {
    Pending,
    Assigned,
}

#[derive(Serialize, ToSchema)]
pub(super) struct InputProgress {
    #[serde(flatten)]
    details: ReceiptDetails,
    state: RoutingState,
    work: Vec<SuperAgentWork>,
}

impl InputProgress {
    pub(super) fn new(receipt: Receipt, work: Vec<WorkView>, intake: &Intake) -> Self {
        Self {
            state: if receipt.work_ids.is_empty() {
                RoutingState::Pending
            } else {
                RoutingState::Assigned
            },
            details: ReceiptDetails::new(receipt, intake),
            work: work.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum WorkFailure {
    InvalidReport,
    Permission,
    Budget,
    Blocked,
    RetryLimit,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum WorkQuestionKind {
    Material,
    Clarification,
    VerifyEffects,
}

#[derive(Serialize, ToSchema)]
struct WorkQuestion {
    question_id: String,
    kind: WorkQuestionKind,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum WorkDeliverable {
    Summary,
    PrivateDraft,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
enum WorkProgress {
    Queued {
        retry_at: DateTime<Utc>,
    },
    Running,
    WaitingUser {
        question: Option<WorkQuestion>,
    },
    WaitingEvent,
    Stopping,
    Done {
        deliverable: Option<WorkDeliverable>,
    },
    Failed {
        reason: WorkFailure,
        /// Check for external changes before submitting the goal again.
        needs_effect_verification: bool,
    },
    Cancelled {
        /// Cancellation cannot undo an external change. Check before resubmitting.
        needs_effect_verification: bool,
    },
}

#[derive(Serialize, ToSchema)]
pub(super) struct SuperAgentWork {
    work_id: String,
    trigger_event_id: String,
    version: u64,
    access: SuperAgentAccess,
    authorized: bool,
    input_seq: u64,
    consumed_seq: u64,
    remaining: u32,
    progress: WorkProgress,
}

impl From<WorkView> for SuperAgentWork {
    fn from(view: WorkView) -> Self {
        let progress = match view.status {
            WorkStatus::Queued { retry_at } => WorkProgress::Queued { retry_at },
            WorkStatus::Running => WorkProgress::Running,
            WorkStatus::WaitingUser { question } => WorkProgress::WaitingUser {
                question: question.map(|(id, kind)| WorkQuestion {
                    question_id: id.to_string(),
                    kind: match kind {
                        Question::Material => WorkQuestionKind::Material,
                        Question::Clarification => WorkQuestionKind::Clarification,
                        Question::VerifyEffects => WorkQuestionKind::VerifyEffects,
                    },
                }),
            },
            WorkStatus::WaitingEvent => WorkProgress::WaitingEvent,
            WorkStatus::Stopping => WorkProgress::Stopping,
            WorkStatus::Done { deliverable } => WorkProgress::Done {
                deliverable: deliverable.map(|d| match d {
                    Deliverable::Summary => WorkDeliverable::Summary,
                    Deliverable::PrivateDraft => WorkDeliverable::PrivateDraft,
                }),
            },
            WorkStatus::Failed {
                reason,
                needs_effect_verification,
            } => WorkProgress::Failed {
                needs_effect_verification,
                reason: match reason {
                    Failure::InvalidReport => WorkFailure::InvalidReport,
                    Failure::Permission => WorkFailure::Permission,
                    Failure::Budget => WorkFailure::Budget,
                    Failure::Blocked => WorkFailure::Blocked,
                    Failure::RetryLimit => WorkFailure::RetryLimit,
                },
            },
            WorkStatus::Cancelled {
                needs_effect_verification,
            } => WorkProgress::Cancelled {
                needs_effect_verification,
            },
        };
        Self {
            work_id: view.work_id.to_string(),
            trigger_event_id: view.trigger_event_id.to_string(),
            version: view.version,
            access: view.access.into(),
            authorized: view.authorized,
            input_seq: view.input_seq,
            consumed_seq: view.consumed_seq,
            remaining: view.remaining,
            progress,
        }
    }
}
