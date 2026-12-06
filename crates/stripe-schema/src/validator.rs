//! Checks a payload directly against a vendored OpenAPI spec.
//!
//! This is independent of the generated types: it reads the spec JSON and nothing else. It
//! is as strict as the generated types: a field the schema does not list, a missing required
//! field, a `null` where the schema allows none, a value of the wrong type and an unknown
//! enum value are each a violation.

use serde_json::Value;

use crate::ApiVersion;
use crate::spec::{Spec, spec};

/// One place where a payload departs from its schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    /// Dotted path of the offending value; empty for the payload itself.
    pub path: String,
    pub message: String,
}

/// A caller-requested allowance for payloads the spec describes loosely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allowance {
    /// An `invoice` without an `id`: an upcoming invoice does not exist yet.
    UpcomingInvoice,
}

/// What the spec does not say but Stripe does (spec 13.1).
enum Rule {
    /// A list object carries a `total_count` that no schema lists.
    ListTotalCount,
    /// An `invoice` has no `id`, but only when the caller asks for it.
    InvoiceWithoutId(Allowance),
    /// A `v2.core.event` carries `changes`, `data` and `reason` as `null`, which its schema
    /// does not allow (calibration D.9, T.7).
    V2EventNulls,
}

const ALLOWANCES: &[Rule] = &[
    Rule::ListTotalCount,
    Rule::InvoiceWithoutId(Allowance::UpcomingInvoice),
    Rule::V2EventNulls,
];

/// The `v2.core.event` fields Stripe sends as `null`.
const V2_EVENT_NULLS: &[&str] = &["changes", "data", "reason"];

/// Checks `body` against the schema named `schema` (a key of `components.schemas`).
pub fn validate_schema(v: ApiVersion, schema: &str, body: &Value) -> Result<(), Vec<Violation>> {
    run(v, schema, body, None)
}

/// As [`validate_schema`], with one named allowance granted.
pub fn validate_schema_allowing(
    v: ApiVersion,
    schema: &str,
    body: &Value,
    allow: Allowance,
) -> Result<(), Vec<Violation>> {
    run(v, schema, body, Some(allow))
}

/// Checks `body` against the 200 response schema of the operation at the concrete request
/// path `path`, such as `/v1/customers/cus_1`.
pub fn validate_response(v: ApiVersion, path: &str, body: &Value) -> Result<(), Vec<Violation>> {
    let spec = spec(v);
    let fail = |message: String| {
        Err(vec![Violation {
            path: String::new(),
            message,
        }])
    };
    let Some(template) = spec.resolve_path(path) else {
        return fail(format!("{path}: no path of this shape in the spec"));
    };
    let Some(schema) = spec.response_schema(template) else {
        return fail(format!("{template}: no 200 JSON response in the spec"));
    };
    finish(Checker { spec }.node(schema, body, ""))
}

fn run(
    v: ApiVersion,
    schema: &str,
    body: &Value,
    allow: Option<Allowance>,
) -> Result<(), Vec<Violation>> {
    let spec = spec(v);
    let Some(node) = spec.schema(schema) else {
        return Err(vec![Violation {
            path: String::new(),
            message: format!("{}: no schema `{schema}`", v.as_str()),
        }]);
    };
    let mut patched;
    let mut body = body;
    let missing_id = body.as_object().is_some_and(|m| !m.contains_key("id"));
    if schema == "invoice"
        && missing_id
        && ALLOWANCES
            .iter()
            .any(|r| matches!(r, Rule::InvoiceWithoutId(a) if Some(*a) == allow))
    {
        patched = body.clone();
        patched["id"] = Value::from("in_upcoming");
        body = &patched;
    }
    finish(Checker { spec }.node(node, body, ""))
}

fn finish(violations: Vec<Violation>) -> Result<(), Vec<Violation>> {
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn child(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

struct Checker<'a> {
    spec: &'a Spec,
}

impl Checker<'_> {
    fn violation(path: &str, message: String) -> Vec<Violation> {
        vec![Violation {
            path: path.to_string(),
            message,
        }]
    }

    fn node(&self, n: &Value, v: &Value, path: &str) -> Vec<Violation> {
        if let Some(target) = n.get("$ref").and_then(Value::as_str) {
            let name = target.rsplit('/').next().unwrap_or_default();
            return match self.spec.schema(name) {
                Some(schema) => self.node(schema, v, path),
                None => Self::violation(path, format!("spec has no schema `{name}`")),
            };
        }
        if v.is_null() {
            return if n["nullable"] == true {
                Vec::new()
            } else {
                Self::violation(path, "`null` is not allowed here (not nullable)".into())
            };
        }
        let alternatives = ["anyOf", "oneOf"]
            .iter()
            .find_map(|k| n.get(*k).and_then(Value::as_array));
        if let Some(alts) = alternatives {
            // The first alternative that accepts; otherwise the one with the fewest violations, wrong-kind ones last.
            let mut best: Option<Vec<Violation>> = None;
            for alt in alts {
                let found = self.node(alt, v, path);
                if found.is_empty() {
                    return found;
                }
                // An alternative of the wrong kind (a string for an object) says nothing about
                // the value's contents, so it ranks behind any alternative of the right kind.
                let rank = |f: &[Violation]| {
                    (
                        f.len() == 1 && f[0].path == path && f[0].message.ends_with("belongs"),
                        f.len(),
                    )
                };
                if best.as_ref().is_none_or(|b| rank(&found) < rank(b)) {
                    best = Some(found);
                }
            }
            return best.unwrap_or_default();
        }
        if let Some(parts) = n.get("allOf").and_then(Value::as_array) {
            return parts.iter().flat_map(|p| self.node(p, v, path)).collect();
        }
        if let Some(allowed) = n.get("enum").and_then(Value::as_array)
            && !allowed.contains(v)
        {
            return Self::violation(path, format!("{v} is not one of the schema's values"));
        }
        let wrong =
            |want: &str| Self::violation(path, format!("{} where {want} belongs", type_name(v)));
        match n.get("type").and_then(Value::as_str) {
            Some("string") if !v.is_string() => wrong("a string"),
            Some("boolean") if !v.is_boolean() => wrong("a boolean"),
            Some("integer") if !(v.is_i64() || v.is_u64()) => wrong("an integer"),
            Some("number") if !v.is_number() => wrong("a number"),
            Some("array") => {
                let Some(items) = v.as_array() else {
                    return wrong("an array");
                };
                let Some(item_schema) = n.get("items") else {
                    return Vec::new();
                };
                items
                    .iter()
                    .enumerate()
                    .flat_map(|(i, item)| self.node(item_schema, item, &format!("{path}[{i}]")))
                    .collect()
            }
            Some("object") | None if n.get("properties").is_some() || v.is_object() => {
                self.fields(n, v, path)
            }
            Some("object") => wrong("an object"),
            _ => Vec::new(),
        }
    }

    fn fields(&self, n: &Value, v: &Value, path: &str) -> Vec<Violation> {
        let Some(m) = v.as_object() else {
            return Self::violation(path, format!("{} where an object belongs", type_name(v)));
        };
        let Some(properties) = n.get("properties").and_then(Value::as_object) else {
            // A map (`metadata`), or free-form JSON.
            return match n.get("additionalProperties").filter(|a| a.is_object()) {
                Some(values) => m
                    .iter()
                    .flat_map(|(key, value)| self.node(values, value, &child(path, key)))
                    .collect(),
                None => Vec::new(),
            };
        };
        let is_list = m.get("object").and_then(Value::as_str) == Some("list");
        let is_v2_event = m.get("object").and_then(Value::as_str) == Some("v2.core.event");
        let mut out = Vec::new();
        for (key, value) in m {
            if is_v2_event
                && value.is_null()
                && V2_EVENT_NULLS.contains(&key.as_str())
                && ALLOWANCES.iter().any(|r| matches!(r, Rule::V2EventNulls))
            {
                continue;
            }
            let Some(schema) = properties.get(key) else {
                if is_list
                    && key == "total_count"
                    && (value.is_i64() || value.is_u64())
                    && ALLOWANCES.iter().any(|r| matches!(r, Rule::ListTotalCount))
                {
                    continue;
                }
                out.extend(Self::violation(
                    &child(path, key),
                    "unknown field: the schema has none of this name".into(),
                ));
                continue;
            };
            out.extend(self.node(schema, value, &child(path, key)));
        }
        for required in n["required"].as_array().into_iter().flatten() {
            let key = required.as_str().unwrap_or_default();
            if !m.contains_key(key) {
                out.extend(Self::violation(
                    &child(path, key),
                    "required, but missing".into(),
                ));
            }
        }
        out
    }
}
