//! Projection of a fetched entity into column values.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ColumnType, Mapping};
use crate::time::Timestamp;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ColumnValue {
    Null,
    Text(String),
    BigInt(i64),
    Double(f64),
    Boolean(bool),
    Timestamp(Timestamp),
    Json(Value),
}

/// A value that cannot be stored in the column it is mapped to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectError {
    pub column: String,
    pub path: String,
    pub expected: ColumnType,
    /// The JSON type name of the value found.
    pub found: &'static str,
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Walks `path` one segment at a time. When a segment is missing at an object, the whole
/// remaining path is tried as a single key of that object.
fn resolve<'a>(entity: &'a Value, path: &str) -> Option<&'a Value> {
    let mut node = entity;
    let mut rest = path;
    loop {
        let obj = node.as_object()?;
        let (segment, tail) = match rest.split_once('.') {
            Some((segment, tail)) => (segment, Some(tail)),
            None => (rest, None),
        };
        match (obj.get(segment), tail) {
            (Some(child), None) => return Some(child),
            (Some(child), Some(tail)) if child.is_object() => {
                node = child;
                rest = tail;
            }
            _ => return obj.get(rest),
        }
    }
}

fn convert(value: &Value, ty: ColumnType) -> Option<ColumnValue> {
    Some(match (ty, value) {
        (_, Value::Null) => ColumnValue::Null,
        (ColumnType::Json, v) => ColumnValue::Json(v.clone()),
        (ColumnType::Text, Value::String(s)) => ColumnValue::Text(s.clone()),
        (ColumnType::Text, Value::Object(o)) => {
            ColumnValue::Text(o.get("id")?.as_str()?.to_string())
        }
        (ColumnType::BigInt, Value::Number(n)) => ColumnValue::BigInt(n.as_i64()?),
        (ColumnType::Double, Value::Number(n)) => ColumnValue::Double(n.as_f64()?),
        (ColumnType::Boolean, Value::Bool(b)) => ColumnValue::Boolean(*b),
        (ColumnType::Timestamp, Value::Number(n)) => {
            ColumnValue::Timestamp(Timestamp::from_timestamp(n.as_i64()?, 0)?)
        }
        _ => return None,
    })
}

/// The mapped columns only, in mapping order. Reserved columns are the target's business.
pub fn project_row(
    mapping: &Mapping,
    entity: &Value,
) -> Result<Vec<(String, ColumnValue)>, ProjectError> {
    mapping
        .columns
        .iter()
        .map(|c| {
            let value = resolve(entity, &c.path).unwrap_or(&Value::Null);
            convert(value, c.ty)
                .map(|v| (c.column.clone(), v))
                .ok_or_else(|| ProjectError {
                    column: c.column.clone(),
                    path: c.path.clone(),
                    expected: c.ty,
                    found: type_name(value),
                })
        })
        .collect()
}
