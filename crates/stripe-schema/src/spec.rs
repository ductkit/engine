//! Queries over the vendored OpenAPI specs. Each spec is parsed once, on first use.

use std::sync::OnceLock;

use serde_json::{Map, Value};

use crate::ApiVersion;

/// One parsed spec.
pub(crate) struct Spec {
    doc: Value,
    event_types: Vec<String>,
}

/// A field of a schema, as the spec describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldInfo {
    pub name: String,
    pub required: bool,
    pub nullable: bool,
    pub expandable: bool,
}

static SPECS: [OnceLock<Spec>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];

pub(crate) fn spec(v: ApiVersion) -> &'static Spec {
    let slot = match v {
        ApiVersion::Acacia => 0,
        ApiVersion::Dahlia => 1,
        ApiVersion::Endive => 2,
    };
    SPECS[slot].get_or_init(|| Spec::parse(v))
}

impl Spec {
    fn parse(v: ApiVersion) -> Spec {
        let doc: Value = serde_json::from_str(v.spec_json()).expect("vendored spec is JSON");
        let event_types = doc
            .pointer("/paths/~1v1~1webhook_endpoints/post/requestBody/content/application~1x-www-form-urlencoded/schema/properties/enabled_events/items/enum")
            .and_then(Value::as_array)
            .map(|e| {
                e.iter()
                    .filter_map(Value::as_str)
                    .filter(|t| *t != "*")
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        Spec { doc, event_types }
    }

    pub(crate) fn schema(&self, name: &str) -> Option<&Value> {
        self.schemas()?.get(name)
    }

    pub(crate) fn schemas(&self) -> Option<&Map<String, Value>> {
        self.doc.pointer("/components/schemas")?.as_object()
    }

    fn paths(&self) -> Option<&Map<String, Value>> {
        self.doc.get("paths")?.as_object()
    }

    /// The path template that a concrete request path matches: the one with the most literal
    /// segments, so `/v1/customers/search` beats `/v1/customers/{customer}`.
    pub(crate) fn resolve_path(&self, path: &str) -> Option<&str> {
        let want: Vec<&str> = path.trim_matches('/').split('/').collect();
        self.paths()?
            .keys()
            .filter_map(|template| {
                let have: Vec<&str> = template.trim_matches('/').split('/').collect();
                if have.len() != want.len() {
                    return None;
                }
                let mut literals = 0;
                for (h, w) in have.iter().zip(&want) {
                    if h.starts_with('{') && h.ends_with('}') {
                        continue;
                    }
                    if h != w {
                        return None;
                    }
                    literals += 1;
                }
                Some((literals, template.as_str()))
            })
            .max_by_key(|(literals, _)| *literals)
            .map(|(_, template)| template)
    }

    /// The schema of the 200 response of the GET (or else POST) operation of `template`.
    pub(crate) fn response_schema(&self, template: &str) -> Option<&Value> {
        let item = self.paths()?.get(template)?;
        ["get", "post", "delete"].iter().find_map(|method| {
            item.pointer(&format!(
                "/{method}/responses/200/content/application~1json/schema"
            ))
        })
    }
}

/// Whether the spec of `v` has the path template `template`, e.g.
/// `/v1/invoice_payments/{invoice_payment}`.
pub fn has_path(v: ApiVersion, template: &str) -> bool {
    spec(v).paths().is_some_and(|p| p.contains_key(template))
}

/// The path template of the spec of `v` that the concrete request path `path` matches, e.g.
/// `/v1/customers/{customer}` for `/v1/customers/cus_1`; `None` if the spec has none.
pub fn resolve_path(v: ApiVersion, path: &str) -> Option<&'static str> {
    spec(v).resolve_path(path)
}

/// The query parameters of the GET operation of `template`.
pub fn query_params(v: ApiVersion, template: &str) -> Vec<String> {
    let Some(item) = spec(v).paths().and_then(|p| p.get(template)) else {
        return Vec::new();
    };
    item.pointer("/get/parameters")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|p| p["in"] == "query")
        .filter_map(|p| p["name"].as_str().map(str::to_string))
        .collect()
}

/// The event types a webhook endpoint can enable: the `enabled_events` enum of
/// `POST /v1/webhook_endpoints`, without the `"*"` entry.
pub fn event_types(v: ApiVersion) -> &'static [String] {
    &spec(v).event_types
}

/// The fields of the schema `schema`, in spec order; empty when the schema is unknown.
pub fn schema_fields(v: ApiVersion, schema: &str) -> Vec<FieldInfo> {
    let spec = spec(v);
    let Some(node) = spec.schema(schema) else {
        return Vec::new();
    };
    let required: Vec<&str> = node["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    node["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, prop)| FieldInfo {
            name: name.clone(),
            required: required.contains(&name.as_str()),
            nullable: prop["nullable"] == true,
            expandable: is_expandable(prop),
        })
        .collect()
}

/// An expandable field is an `anyOf` of an ID string and the object it refers to, or an
/// array of such references (the `anyOf` and `x-expansionResources` then sit on `items`).
fn is_expandable(prop: &Value) -> bool {
    if prop["type"] == "array"
        && let Some(items) = prop.get("items")
    {
        return is_reference(items);
    }
    is_reference(prop)
}

/// Whether `prop` is an ID string or the object it refers to.
fn is_reference(prop: &Value) -> bool {
    if prop.get("x-expansionResources").is_some() {
        return true;
    }
    let Some(alts) = prop["anyOf"].as_array() else {
        return false;
    };
    alts.iter().any(|a| a["type"] == "string") && alts.iter().any(|a| a.get("$ref").is_some())
}

/// The newest version whose spec has the schema `schema`.
pub fn newest_with(schema: &str) -> Option<ApiVersion> {
    ApiVersion::ALL
        .into_iter()
        .rev()
        .find(|v| spec(*v).schema(schema).is_some())
}
