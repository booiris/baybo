use baybo_model::{ContentBlock, IssueRunId, SpanId, TurnId};
use baybo_store::tagged::Object;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{decode_error, encode};
use crate::{CancelReason, Result, TurnInput, TurnInputKind, TurnStatus, TurnStatusKind};

pub(super) const EMPTY: &str = "{}";

fn decode_object<T: DeserializeOwned>(json: &str) -> Result<T> {
    serde_json::from_str::<Object<T>>(json)
        .map(|object| object.0)
        .map_err(decode_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

// One field list drives both the borrowed writer and the owned reader.
// Exhaustive matches keep the row shapes in sync with the domain enums.
macro_rules! row_fields {
    ($value:ident, $kind:ident, empty [$($unit:ident),+],
        $($variant:ident { $($field:ident: $ty:ty),+ }),+ $(,)?) => {
        impl $value {
            pub(super) fn encode_fields(&self) -> Result<Option<String>> {
                match self {
                    $(Self::$unit => Ok(None),)+
                    $(Self::$variant { $($field),+ } => {
                        #[derive(Serialize)]
                        struct Fields<'a> { $($field: &'a $ty),+ }
                        encode(&Fields { $($field),+ }).map(Some)
                    })+
                }
            }

            pub(super) fn decode_fields(kind: $kind, json: &str) -> Result<Self> {
                match kind {
                    $($kind::$unit => {
                        decode_object::<Empty>(json)?;
                        Ok(Self::$unit)
                    })+
                    $($kind::$variant => {
                        #[derive(Deserialize)]
                        #[serde(deny_unknown_fields)]
                        struct Fields { $($field: $ty),+ }
                        let Fields { $($field),+ } = decode_object(json)?;
                        Ok(Self::$variant { $($field),+ })
                    })+
                }
            }
        }
    };
}

row_fields!(TurnInput, TurnInputKind, empty [Compact, AskSettlement],
    UserChat { content: Vec<ContentBlock> },
    Cron { action_payload: Value },
    CronNotification { content: Vec<ContentBlock> },
    Spawned { initial_prompt: Vec<ContentBlock> },
    SubagentNotification { content: Vec<ContentBlock> },
    IssueRun { run_id: IssueRunId, brief: Vec<ContentBlock> },
    Resume { resumed_turn_id: TurnId },
);

row_fields!(TurnStatus, TurnStatusKind, empty [Pending, InProgress, Completed],
    Stuck { reason: String },
    Failed { reason: String },
    Cancelled { reason: CancelReason, partial_artifacts: Vec<SpanId> },
);
