use baybo_super_agent::intake::{
    ClientEventId, InputState, Intake, Receipt, ReceiptProgress, WorkStatus, WorkView,
};
use baybo_super_agent::{Deliverable, Failure, Question, WorkAccess};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum SuperAgentAccess {
    Inherit,
    ReadOnly,
    MaterialsOnly,
    Deny,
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
pub(super) struct SuperAgentInput {
    #[schema(value_type = Uuid)]
    pub client_event_id: ClientEventId,
    pub content: String,
}

// Serde also accepts a positional array for a derived struct. Only named
// fields belong on this wire, and duplicate keys must reach the struct visitor.
pub(super) struct InputObject(pub SuperAgentInput);

impl<'de> Deserialize<'de> for InputObject {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> serde::de::Visitor<'de> for Object {
            type Value = InputObject;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an owner message object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                SuperAgentInput::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(InputObject)
            }
        }
        deserializer.deserialize_map(Object)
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
    /// In assignment order. Use the progress state to distinguish pending from handled.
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
    Handled,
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
    pub(super) fn new(progress: ReceiptProgress, intake: &Intake) -> Self {
        let ReceiptProgress {
            receipt,
            state,
            work,
        } = progress;
        Self {
            state: match state {
                InputState::Pending => RoutingState::Pending,
                InputState::Handled => RoutingState::Handled,
                InputState::Assigned => RoutingState::Assigned,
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
