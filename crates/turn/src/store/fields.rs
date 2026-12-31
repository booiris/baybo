use baybo_store::tagged::{Empty, Object};
use serde::de::DeserializeOwned;

use super::{decode_error, encode};
use crate::{Result, TurnInput, TurnInputKind, TurnStatus, TurnStatusKind};

pub(super) const EMPTY: &str = "{}";

fn decode_object<T: DeserializeOwned>(json: &str) -> Result<T> {
    serde_json::from_str::<Object<T>>(json)
        .map(|object| object.0)
        .map_err(decode_error)
}

impl TurnInput {
    pub(super) fn encode_fields(&self) -> Result<String> {
        match self {
            Self::UserChat(input)
            | Self::CronNotification(input)
            | Self::SubagentNotification(input) => encode(input),
            Self::Cron(input) => encode(input),
            Self::Spawned(input) => encode(input),
            Self::IssueRun(input) => encode(input),
            Self::SuperAgentDelivery(input) => encode(input),
            Self::SuperAgentRun(input) => encode(input),
            Self::Resume(input) => encode(input),
            Self::Compact | Self::AskSettlement => Ok(EMPTY.into()),
        }
    }

    pub(super) fn decode_fields(kind: TurnInputKind, json: &str) -> Result<Self> {
        match kind {
            TurnInputKind::UserChat => decode_object(json).map(Self::UserChat),
            TurnInputKind::Cron => decode_object(json).map(Self::Cron),
            TurnInputKind::CronNotification => decode_object(json).map(Self::CronNotification),
            TurnInputKind::Spawned => decode_object(json).map(Self::Spawned),
            TurnInputKind::SubagentNotification => {
                decode_object(json).map(Self::SubagentNotification)
            }
            TurnInputKind::IssueRun => decode_object(json).map(Self::IssueRun),
            TurnInputKind::SuperAgentDelivery => decode_object(json).map(Self::SuperAgentDelivery),
            TurnInputKind::SuperAgentRun => decode_object(json).map(Self::SuperAgentRun),
            TurnInputKind::Resume => decode_object(json).map(Self::Resume),
            TurnInputKind::Compact => decode_object(json).map(|Empty {}| Self::Compact),
            TurnInputKind::AskSettlement => decode_object(json).map(|Empty {}| Self::AskSettlement),
        }
    }
}

impl TurnStatus {
    pub(super) fn encode_fields(&self) -> Result<Option<String>> {
        match self {
            Self::Pending | Self::InProgress | Self::Completed => Ok(None),
            Self::Stuck(detail) | Self::Failed(detail) => encode(detail).map(Some),
            Self::Cancelled(detail) => encode(detail).map(Some),
        }
    }

    pub(super) fn decode_fields(kind: TurnStatusKind, json: &str) -> Result<Self> {
        match kind {
            TurnStatusKind::Pending => decode_object(json).map(|Empty {}| Self::Pending),
            TurnStatusKind::InProgress => decode_object(json).map(|Empty {}| Self::InProgress),
            TurnStatusKind::Completed => decode_object(json).map(|Empty {}| Self::Completed),
            TurnStatusKind::Stuck => decode_object(json).map(Self::Stuck),
            TurnStatusKind::Cancelled => decode_object(json).map(Self::Cancelled),
            TurnStatusKind::Failed => decode_object(json).map(Self::Failed),
        }
    }
}
