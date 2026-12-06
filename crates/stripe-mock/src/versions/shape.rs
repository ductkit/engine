//! The fields of each schema of an older API version, and the pass that drops what the
//! version does not have.
//!
//! The tables in `shapes/` are derived from the vendored OpenAPI specs by
//! `tests/codegen/shape.rs` (regenerate with `DUCTKIT_REGEN=1`, like the generated types);
//! that file documents their format.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{Map, Value};

/// The embedded table of every supported version but the pinned one.
const TEXTS: &[(&str, &str)] = &[
    (
        "2026-08-26.dahlia",
        include_str!("shapes/2026-08-26.dahlia.json"),
    ),
    (
        "2025-02-24.acacia",
        include_str!("shapes/2025-02-24.acacia.json"),
    ),
];

/// What a value may be in a version's schema.
#[derive(Debug)]
enum Node {
    /// A scalar, or free-form JSON: kept as it is.
    Any,
    /// The schema of this name.
    Ref(String),
    Array(Box<Node>),
    /// An object with exactly these fields.
    Object(BTreeMap<String, Node>),
    /// An object with any keys, whose values are all this.
    Map(Box<Node>),
    OneOf {
        alts: Vec<Node>,
        expandable: bool,
    },
}

#[derive(Debug)]
struct Schema {
    node: Node,
    /// The one value of the schema's `object` field, if it has one.
    kind: Option<String>,
}

/// One version's schema table.
#[derive(Debug)]
pub(crate) struct Shape {
    schemas: HashMap<String, Schema>,
    /// Schema name by `object` value, for live objects.
    live: HashMap<String, String>,
    /// Schema name by `object` value, for `deleted: true` stubs.
    deleted: HashMap<String, String>,
    /// Every `GET` path the pinned version has and this one lacks, as segments.
    absent_paths: Vec<Vec<String>>,
    /// Every event type the pinned version has and this one lacks.
    absent_events: HashSet<String>,
}

/// The table of the supported, older version `version`.
pub(crate) fn of(version: &str) -> &'static Shape {
    static SHAPES: OnceLock<HashMap<&'static str, Shape>> = OnceLock::new();
    SHAPES
        .get_or_init(|| {
            TEXTS
                .iter()
                .map(|(version, text)| (*version, Shape::parse(version, text)))
                .collect()
        })
        .get(version)
        .unwrap_or_else(|| panic!("API version {version} has no schema table"))
}

fn node(v: &Value) -> Node {
    match v {
        Value::String(name) => Node::Ref(name.clone()),
        Value::Array(items) => match items.first() {
            Some(item) => Node::Array(Box::new(node(item))),
            None => Node::Any,
        },
        Value::Object(m) => {
            if let Some(fields) = m.get("p").and_then(Value::as_object) {
                Node::Object(fields.iter().map(|(k, v)| (k.clone(), node(v))).collect())
            } else if let Some(values) = m.get("m") {
                Node::Map(Box::new(node(values)))
            } else if let Some(alts) = m.get("o").and_then(Value::as_array) {
                Node::OneOf {
                    alts: alts.iter().map(node).collect(),
                    expandable: m.contains_key("x"),
                }
            } else {
                Node::Any
            }
        }
        _ => Node::Any,
    }
}

impl Shape {
    fn parse(version: &str, text: &str) -> Shape {
        let table: Value = serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("schema table of {version} is not JSON: {e}"));
        assert_eq!(table["version"], version, "schema table of {version}");
        let mut schemas = HashMap::new();
        let mut live: HashMap<String, String> = HashMap::new();
        let mut deleted = HashMap::new();
        for (name, v) in table["schemas"].as_object().into_iter().flatten() {
            let kind = v.get("k").and_then(Value::as_str).map(str::to_string);
            if let Some(kind) = &kind {
                if name.starts_with("deleted_") {
                    deleted.insert(kind.clone(), name.clone());
                } else if live
                    .get(kind)
                    .is_none_or(|other| name == kind || name < other)
                {
                    // Where two schemas share an `object` value, the one named like it wins.
                    if live.get(kind).is_none_or(|other| other != kind) {
                        live.insert(kind.clone(), name.clone());
                    }
                }
            }
            schemas.insert(
                name.clone(),
                Schema {
                    node: node(v),
                    kind,
                },
            );
        }
        let strings = |key: &str| -> Vec<String> {
            table[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        };
        Shape {
            schemas,
            live,
            deleted,
            absent_paths: strings("absent_paths")
                .iter()
                .map(|p| p.split('/').map(str::to_string).collect())
                .collect(),
            absent_events: strings("absent_events").into_iter().collect(),
        }
    }

    /// Whether this version has the event type `t`: `false` for a type the pinned
    /// version's schema lists and this one's does not.
    pub(crate) fn has_event(&self, t: &str) -> bool {
        !self.absent_events.contains(t)
    }

    /// Whether this version has `path`: no `GET` path template the version lacks matches
    /// it (`{name}` segments match anything).
    pub(crate) fn has_path(&self, path: &str) -> bool {
        let segments: Vec<&str> = path.trim_end_matches('/').split('/').collect();
        !self.absent_paths.iter().any(|template| {
            template.len() == segments.len()
                && template
                    .iter()
                    .zip(&segments)
                    .all(|(t, s)| t == s || (t.starts_with('{') && !s.is_empty()))
        })
    }

    /// The schema of the object `m`, by its `object` value; a `deleted: true` stub has its
    /// own schema where the version has one.
    fn schema_of(&self, m: &Map<String, Value>) -> Option<&str> {
        let kind = m.get("object")?.as_str()?;
        if m.get("deleted") == Some(&Value::Bool(true))
            && let Some(name) = self.deleted.get(kind)
        {
            return Some(name);
        }
        self.live.get(kind).map(String::as_str)
    }

    /// Whether `path` (the segments of an `expand[]` path) names an expandable field of the
    /// objects whose `object` value is `kind`. A list's items are reached through `data`.
    pub(crate) fn expandable(&self, kind: &str, path: &[&str]) -> bool {
        let Some(schema) = self.live.get(kind).and_then(|name| self.schemas.get(name)) else {
            return false;
        };
        let mut current = &schema.node;
        for (i, segment) in path.iter().enumerate() {
            let Some(next) = self.inner_fields(current).and_then(|f| f.get(*segment)) else {
                return false;
            };
            if i + 1 == path.len() {
                let mut field = next;
                while let Node::Array(inner) = field {
                    field = inner;
                }
                return matches!(
                    field,
                    Node::OneOf {
                        expandable: true,
                        ..
                    }
                );
            }
            current = next;
        }
        false
    }

    /// The fields of the object `n` holds: through references, arrays, and the object
    /// alternative of a field that is an ID or an object.
    fn inner_fields<'a>(&'a self, mut n: &'a Node) -> Option<&'a BTreeMap<String, Node>> {
        loop {
            match n {
                Node::Ref(name) => n = &self.schemas.get(name)?.node,
                Node::Array(inner) => n = inner,
                Node::OneOf { alts, .. } => n = alts.iter().find(|a| self.fields(a).is_some())?,
                Node::Object(fields) => return Some(fields),
                Node::Any | Node::Map(_) => return None,
            }
        }
    }

    /// The fields of `n` if it is an object, through references.
    fn fields<'a>(&'a self, n: &'a Node) -> Option<(&'a BTreeMap<String, Node>, Option<&'a str>)> {
        match n {
            Node::Object(fields) => Some((fields, None)),
            Node::Ref(name) => {
                let schema = self.schemas.get(name)?;
                let (fields, _) = self.fields(&schema.node)?;
                Some((fields, schema.kind.as_deref()))
            }
            _ => None,
        }
    }

    /// Drops from the payload `v` (an object, a v1 or v2 list, or an error envelope) every
    /// field this version's schema does not have. An object of a type the version does not
    /// have is left as it is, and so is an event's `data`.
    pub(crate) fn fit(&self, v: &mut Value) {
        let Some(m) = v.as_object_mut() else {
            return;
        };
        match m.get("object").and_then(Value::as_str) {
            Some("list") => self.fit_items(m),
            Some(_) => {
                if let Some(name) = self.schema_of(m).map(str::to_string) {
                    self.fit_node(v, &Node::Ref(name));
                }
            }
            None if m.contains_key("next_page_url") => self.fit_items(m),
            None if m.get("error").is_some_and(Value::is_object)
                && self.schemas.contains_key("error") =>
            {
                self.fit_node(v, &Node::Ref("error".to_string()));
            }
            None => {}
        }
    }

    fn fit_items(&self, list: &mut Map<String, Value>) {
        if let Some(items) = list.get_mut("data").and_then(Value::as_array_mut) {
            items.iter_mut().for_each(|item| self.fit(item));
        }
    }

    fn fit_node(&self, v: &mut Value, n: &Node) {
        match n {
            Node::Any => {}
            Node::Ref(name) => {
                if let Some(schema) = self.schemas.get(name) {
                    self.fit_node(v, &schema.node);
                }
            }
            Node::Array(inner) => {
                if let Some(items) = v.as_array_mut() {
                    items.iter_mut().for_each(|item| self.fit_node(item, inner));
                }
            }
            Node::Map(inner) => {
                if let Some(m) = v.as_object_mut() {
                    m.values_mut().for_each(|item| self.fit_node(item, inner));
                }
            }
            Node::Object(fields) => {
                if let Some(m) = v.as_object_mut() {
                    // Stripe counts an embedded list (`total_count`) at every version,
                    // though no schema lists the field.
                    let list = m.get("object").and_then(Value::as_str) == Some("list");
                    m.retain(|k, _| fields.contains_key(k) || (list && k == "total_count"));
                    for (k, child) in m.iter_mut() {
                        if let Some(field) = fields.get(k) {
                            self.fit_node(child, field);
                        }
                    }
                }
            }
            Node::OneOf { alts, .. } => {
                if let Some(alt) = v.as_object().and_then(|m| self.pick(m, alts)) {
                    self.fit_node(v, alt);
                }
            }
        }
    }

    /// The alternative the object `m` is: the one whose `object` value is `m`'s (a
    /// `deleted` stub prefers the one with a `deleted` field), else the one that knows most
    /// of `m`'s keys.
    fn pick<'a>(&'a self, m: &Map<String, Value>, alts: &'a [Node]) -> Option<&'a Node> {
        let objects: Vec<(&Node, &BTreeMap<String, Node>, Option<&str>)> = alts
            .iter()
            .filter_map(|a| self.fields(a).map(|(fields, kind)| (a, fields, kind)))
            .collect();
        if let Some(kind) = m.get("object").and_then(Value::as_str) {
            let is_deleted = m.get("deleted") == Some(&Value::Bool(true));
            let same: Vec<_> = objects
                .iter()
                .filter(|(_, _, k)| *k == Some(kind))
                .collect();
            if let Some((alt, _, _)) = same
                .iter()
                .find(|(_, fields, _)| fields.contains_key("deleted") == is_deleted)
                .or(same.first())
            {
                return Some(alt);
            }
        }
        objects
            .iter()
            .max_by_key(|(_, fields, _)| m.keys().filter(|k| fields.contains_key(*k)).count())
            .map(|(alt, _, _)| *alt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn acacia() -> &'static Shape {
        of("2025-02-24.acacia")
    }

    #[test]
    fn drops_what_the_version_lacks_at_every_depth() {
        let mut v = json!({
            "object": "list", "url": "/v1/customers", "has_more": false,
            "data": [{
                "object": "customer", "id": "cus_1", "customer_account": null,
                "invoice_settings": {"default_payment_method": null, "made_up": 1},
                "metadata": {"any": "key"},
            }],
        });
        acacia().fit(&mut v);
        assert_eq!(
            v["data"][0],
            json!({
                "object": "customer", "id": "cus_1",
                "invoice_settings": {"default_payment_method": null},
                "metadata": {"any": "key"},
            })
        );
    }

    #[test]
    fn expanded_and_unexpanded_fields_both_fit() {
        let mut v = json!({
            "object": "charge", "id": "ch_1", "presentment_details": {},
            "customer": {"object": "customer", "id": "cus_1", "customer_account": null},
            "balance_transaction": "txn_1",
        });
        acacia().fit(&mut v);
        assert_eq!(
            v,
            json!({
                "object": "charge", "id": "ch_1",
                "customer": {"object": "customer", "id": "cus_1"},
                "balance_transaction": "txn_1",
            })
        );
    }

    #[test]
    fn a_deleted_stub_uses_the_deleted_schema() {
        let mut v = json!({"object": "customer", "id": "cus_1", "deleted": true, "email": "x"});
        acacia().fit(&mut v);
        assert_eq!(
            v,
            json!({"object": "customer", "id": "cus_1", "deleted": true})
        );
    }

    #[test]
    fn unknown_objects_and_event_data_are_left_alone() {
        let mut v = json!({"object": "invoice_payment", "id": "inpay_1", "is_default": true});
        let before = v.clone();
        acacia().fit(&mut v);
        assert_eq!(v, before);
        let mut e = json!({
            "object": "event", "id": "evt_1", "context": "acct_1", "made_up": 1,
            "data": {"object": {"object": "customer", "customer_account": null}},
        });
        acacia().fit(&mut e);
        assert_eq!(
            e,
            json!({
                "object": "event", "id": "evt_1",
                "data": {"object": {"object": "customer", "customer_account": null}},
            })
        );
    }

    #[test]
    fn expandable_paths_follow_the_schema() {
        let s = acacia();
        assert!(s.expandable("invoice", &["charge"]));
        assert!(s.expandable("invoice", &["charge", "balance_transaction"]));
        assert!(s.expandable("invoice", &["lines", "data", "price", "product"]));
        assert!(s.expandable("invoice", &["discounts"]));
        assert!(!s.expandable("invoice", &["payments"]));
        assert!(!s.expandable("invoice", &["status"]));
        assert!(!s.expandable("invoice", &[]));
        assert!(!s.expandable("invoice_payment", &["invoice"]));
    }
}
