//! Conversions between Turn domain types and persistence rows.
mod fields;

use crate::{
    Result, Turn, TurnError, TurnInput, TurnInputKind, TurnOutput, TurnStatus, TurnStatusKind,
};
use baybo_model::{SessionId, TurnId};
use baybo_store::turn::{TurnHeader, TurnRow, TurnUpdate};
use chrono::{DateTime, Utc};
use serde::{
    Serialize,
    de::{DeserializeOwned, IntoDeserializer},
};
use serde_json::Value;

fn encode_error(e: serde_json::Error) -> TurnError {
    TurnError::Storage(format!("failed to serialize turn: {e}"))
}

fn decode_error(e: serde_json::Error) -> TurnError {
    TurnError::Storage(format!("failed to deserialize turn: {e}"))
}

fn encode<T: Serialize + ?Sized>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(encode_error)
}

fn input_tag(kind: TurnInputKind) -> Result<String> {
    match serde_json::to_value(kind).map_err(encode_error)? {
        Value::String(s) => Ok(s),
        _ => Err(TurnError::Storage("expected a turn enum tag".into())),
    }
}

fn tag<T: DeserializeOwned>(value: String) -> Result<T> {
    T::deserialize(value.into_deserializer()).map_err(decode_error)
}

impl Turn {
    pub fn to_row(&self) -> Result<TurnRow> {
        Ok(TurnRow {
            header: TurnHeader {
                id: self.id,
                session_id: self.session_id.clone(),
                parent_turn_id: self.parent_turn_id,
                origin: self.origin.as_str().to_owned(),
                kind: input_tag(self.input_kind())?,
                status_kind: self.status.kind().to_string(),
                created_at: self.created_at,
                started_at: self.started_at,
                ended_at: self.ended_at,
            },
            input: self
                .input
                .encode_fields()?
                .unwrap_or_else(|| fields::EMPTY.into()),
            status_detail: self.status.encode_fields()?,
            final_result: self.final_result.as_ref().map(encode).transpose()?,
            emitted_span_ids: (!self.emitted_span_ids.is_empty())
                .then(|| encode(&self.emitted_span_ids))
                .transpose()?,
        })
    }

    pub fn from_row(row: TurnRow) -> Result<Turn> {
        let h = row.header;
        Ok(Self {
            id: h.id,
            session_id: h.session_id,
            parent_turn_id: h.parent_turn_id,
            origin: tag(h.origin)?,
            input: TurnInput::decode_fields(tag(h.kind)?, &row.input)?,
            status: TurnStatus::decode_fields(
                tag(h.status_kind)?,
                row.status_detail.as_deref().unwrap_or(fields::EMPTY),
            )?,
            final_result: row
                .final_result
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(decode_error)?,
            emitted_span_ids: serde_json::from_str(row.emitted_span_ids.as_deref().unwrap_or("[]"))
                .map_err(decode_error)?,
            created_at: h.created_at,
            started_at: h.started_at,
            ended_at: h.ended_at,
        })
    }
}

/// State required to validate, persist and announce an edge.
pub(crate) struct TurnState {
    pub id: TurnId,
    pub session_id: SessionId,
    pub parent_turn_id: Option<TurnId>,
    pub kind: TurnInputKind,
    pub status: TurnStatusKind,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
}

impl TurnState {
    pub fn from_header(h: TurnHeader) -> Result<Self> {
        Ok(Self {
            id: h.id,
            session_id: h.session_id,
            parent_turn_id: h.parent_turn_id,
            kind: tag(h.kind)?,
            status: tag(h.status_kind)?,
            created_at: h.created_at,
            started_at: h.started_at,
        })
    }

    pub fn from_turn(turn: &Turn) -> Self {
        Self {
            id: turn.id,
            session_id: turn.session_id.clone(),
            parent_turn_id: turn.parent_turn_id,
            kind: turn.input_kind(),
            status: turn.status.kind(),
            created_at: turn.created_at,
            started_at: turn.started_at,
        }
    }

    pub fn update(
        &self,
        target: &TurnStatus,
        output: Option<&TurnOutput>,
        at: DateTime<Utc>,
    ) -> Result<TurnUpdate> {
        let times = self.status.transition_times(
            self.id,
            target.kind(),
            output.is_some(),
            self.started_at,
            at,
        )?;
        Ok(TurnUpdate {
            id: self.id,
            expected_status: self.status.to_string(),
            status_kind: target.kind().to_string(),
            status_detail: target.encode_fields()?,
            started_at: times.started_at,
            ended_at: times.ended_at,
            final_result: output.map(encode).transpose()?,
        })
    }
}

impl From<baybo_store::StorageError> for TurnError {
    fn from(e: baybo_store::StorageError) -> Self {
        match e {
            baybo_store::StorageError::NotFound(s) => TurnError::NotFound(s),
            baybo_store::StorageError::Internal(e) => TurnError::Internal(e),
            other => TurnError::Storage(other.to_string()),
        }
    }
}
