//! Split a serde-tagged enum between a queryable column and its JSON fields.

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

pub fn split(
    value: &impl Serialize,
    tag: &str,
) -> serde_json::Result<(String, Map<String, Value>)> {
    if let Value::Object(mut fields) = serde_json::to_value(value)?
        && let Some(Value::String(kind)) = fields.remove(tag)
    {
        return Ok((kind, fields));
    }
    Err(serde::ser::Error::custom(format!("missing {tag} tag")))
}

pub fn join<T: DeserializeOwned>(
    mut fields: Map<String, Value>,
    tag: &str,
    kind: String,
) -> serde_json::Result<T> {
    if fields.insert(tag.into(), Value::String(kind)).is_some() {
        return Err(serde::de::Error::custom(format!("duplicate {tag} tag")));
    }
    serde_json::from_value(Value::Object(fields))
}
