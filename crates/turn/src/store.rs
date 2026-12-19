//! The Turn domain owns the wire tags and both legacy snapshot formats.
use crate::{Result, Turn, TurnError, TurnInputKind, TurnOutput, TurnStatus, TurnStatusKind};
use baybo_model::{SessionId, SpanId, TriggerKind, TurnId};
use baybo_store::turn::{TurnHeader, TurnRow, TurnUpdate, TurnUpgrade};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

const INPUT_TAG: &str = "kind";
const STATUS_TAG: &str = "status";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnFields {
    origin: TriggerKind,
    input: Map<String, Value>,
    #[serde(default)]
    status: Map<String, Value>,
    final_result: Option<TurnOutput>,
    #[serde(default)]
    emitted_span_ids: Vec<SpanId>,
}

// Reuse the wire enums' tags, including for variants with no payload.
fn split_tag(value: &impl Serialize, tag: &str) -> Result<(String, Map<String, Value>)> {
    if let Value::Object(mut fields) = serde_json::to_value(value).map_err(encode_error)?
        && let Some(Value::String(kind)) = fields.remove(tag)
    {
        return Ok((kind, fields));
    }
    Err(TurnError::Storage(format!("missing turn {tag} tag")))
}

fn with_tag<T: DeserializeOwned>(
    mut fields: Map<String, Value>,
    tag: &str,
    kind: String,
) -> Result<T> {
    if fields.insert(tag.into(), Value::String(kind)).is_some() {
        return Err(TurnError::Storage(format!("duplicate turn {tag} tag")));
    }
    serde_json::from_value(Value::Object(fields)).map_err(decode_error)
}

fn encode_error(e: serde_json::Error) -> TurnError {
    TurnError::Storage(format!("failed to serialize turn: {e}"))
}

fn decode_error(e: serde_json::Error) -> TurnError {
    TurnError::Storage(format!("failed to deserialize turn: {e}"))
}

fn encode<T: Serialize + ?Sized>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(encode_error)
}

fn wire_name(value: &impl Serialize) -> Result<String> {
    match serde_json::to_value(value).map_err(encode_error)? {
        Value::String(s) => Ok(s),
        _ => Err(TurnError::Storage("expected a turn enum tag".into())),
    }
}

fn tag<T: DeserializeOwned>(value: String) -> Result<T> {
    serde_json::from_value(Value::String(value)).map_err(decode_error)
}

fn status_fields(status: &TurnStatus) -> Result<(String, Option<String>)> {
    let (kind, fields) = split_tag(status, STATUS_TAG)?;
    Ok((
        kind,
        (!fields.is_empty()).then(|| encode(&fields)).transpose()?,
    ))
}

impl Turn {
    fn input_fields(&self) -> Result<TurnUpgrade> {
        let (kind, fields) = split_tag(&self.input, INPUT_TAG)?;
        Ok(TurnUpgrade {
            origin: wire_name(&self.origin)?,
            kind,
            input: encode(&fields)?,
            created_at: self.created_at,
            emitted_span_ids: (!self.emitted_span_ids.is_empty())
                .then(|| encode(&self.emitted_span_ids))
                .transpose()?,
        })
    }

    /// Serialize the complete row for insertion only.
    pub fn to_row(&self) -> Result<TurnRow> {
        let fields = self.input_fields()?;
        let (status_kind, status_detail) = status_fields(&self.status)?;
        Ok(TurnRow {
            header: TurnHeader {
                id: self.id,
                session_id: self.session_id.clone(),
                parent_turn_id: self.parent_turn_id,
                origin: Some(fields.origin),
                kind: fields.kind,
                status_kind,
                created_at: self.created_at,
                started_at: self.started_at,
                ended_at: self.ended_at,
            },
            input: fields.input,
            status_detail,
            final_result: self.final_result.as_ref().map(encode).transpose()?,
            emitted_span_ids: fields.emitted_span_ids,
        })
    }

    pub fn from_row(row: TurnRow) -> Result<Turn> {
        let h = row.header;
        let body = if let Some(origin) = h.origin {
            TurnFields {
                origin: tag(origin)?,
                input: serde_json::from_str(&row.input).map_err(decode_error)?,
                status: serde_json::from_str(row.status_detail.as_deref().unwrap_or("{}"))
                    .map_err(decode_error)?,
                final_result: row
                    .final_result
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(decode_error)?,
                emitted_span_ids: serde_json::from_str(
                    row.emitted_span_ids.as_deref().unwrap_or("[]"),
                )
                .map_err(decode_error)?,
            }
        } else {
            match serde_json::from_str::<TurnFields>(&row.input) {
                Ok(data) => data,
                Err(_) => {
                    let turn: Turn = serde_json::from_str(&row.input).map_err(decode_error)?;
                    if turn.id != h.id
                        || turn.session_id != h.session_id
                        || turn.parent_turn_id != h.parent_turn_id
                        || turn.status.kind().as_snake_case() != h.status_kind
                    {
                        return Err(TurnError::Storage(format!(
                            "inconsistent turn row {}",
                            h.id
                        )));
                    }
                    return Ok(turn);
                }
            }
        };
        Ok(Self {
            id: h.id,
            session_id: h.session_id,
            parent_turn_id: h.parent_turn_id,
            origin: body.origin,
            input: with_tag(body.input, INPUT_TAG, h.kind)?,
            status: with_tag(body.status, STATUS_TAG, h.status_kind)?,
            final_result: body.final_result,
            emitted_span_ids: body.emitted_span_ids,
            created_at: h.created_at,
            started_at: h.started_at,
            ended_at: h.ended_at,
        })
    }
}

/// State required to validate, persist and announce an edge. Only a legacy
/// row needs its input decoded to recover the original kind and precision.
pub(crate) struct TurnState {
    pub id: TurnId,
    pub session_id: SessionId,
    pub parent_turn_id: Option<TurnId>,
    pub kind: TurnInputKind,
    pub status: TurnStatusKind,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    legacy: Option<Box<Turn>>,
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
            legacy: None,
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
            legacy: None,
        }
    }

    pub fn legacy(turn: Turn) -> Self {
        let mut state = Self::from_turn(&turn);
        state.legacy = Some(Box::new(turn));
        state
    }

    pub fn update(
        &self,
        target: &TurnStatus,
        output: Option<&TurnOutput>,
        at: DateTime<Utc>,
    ) -> Result<(TurnUpdate, Option<TurnUpgrade>)> {
        let times = self.status.transition_times(
            self.id,
            target.kind(),
            output.is_some(),
            self.started_at,
            at,
        )?;
        let (status_kind, status_detail) = status_fields(target)?;
        Ok((
            TurnUpdate {
                id: self.id,
                expected_status: self.status.to_string(),
                status_kind,
                status_detail,
                started_at: times.started_at,
                ended_at: times.ended_at,
                final_result: output.map(encode).transpose()?,
            },
            self.legacy.as_deref().map(Turn::input_fields).transpose()?,
        ))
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
