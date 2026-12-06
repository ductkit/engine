//! Derives the compact "shape" of one older API version from its OpenAPI spec: which fields
//! each served schema has and how they nest. The library embeds the shapes
//! (`src/versions/shapes/`) and uses them to drop what a version does not have.
//!
//! A node is one of:
//!
//! - `0`: anything (a scalar, or free-form JSON),
//! - `"name"`: the schema `name`,
//! - `[node]`: an array of `node`,
//! - `{"p": {field: node}}`: an object with exactly these fields; a top-level schema also has
//!   `"k"`, the one value of its `object` field, when it has one,
//! - `{"m": node}`: a map whose values are `node`,
//! - `{"o": [node, ...]}`: one of several; `"x": 1` marks an expandable field.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

fn ref_name(n: &Value) -> Option<&str> {
    n.get("$ref")?.as_str()?.rsplit('/').next()
}

fn node(n: &Value) -> Value {
    if let Some(name) = ref_name(n) {
        return Value::from(name);
    }
    if let Some(alts) = n.get("anyOf").and_then(Value::as_array) {
        let mut nodes: Vec<Value> = alts.iter().map(node).collect();
        let expandable = n.get("x-expansionResources").is_some();
        if nodes.len() == 1 && !expandable {
            return nodes.remove(0);
        }
        if nodes.iter().all(|a| *a == json!(0)) {
            return json!(0);
        }
        let mut out = Map::new();
        out.insert("o".into(), Value::Array(nodes));
        if expandable {
            out.insert("x".into(), json!(1));
        }
        return Value::Object(out);
    }
    if let Some(items) = n.get("items") {
        return json!([node(items)]);
    }
    if let Some(props) = n.get("properties").and_then(Value::as_object) {
        let fields: BTreeMap<&String, Value> = props.iter().map(|(k, v)| (k, node(v))).collect();
        return json!({ "p": fields });
    }
    if let Some(values) = n.get("additionalProperties").filter(|v| v.is_object()) {
        let inner = node(values);
        if inner != json!(0) {
            return json!({ "m": inner });
        }
    }
    json!(0)
}

fn refs(n: &Value, out: &mut BTreeSet<String>) {
    match n {
        Value::String(s) => {
            out.insert(s.clone());
        }
        Value::Array(a) => a.iter().for_each(|v| refs(v, out)),
        Value::Object(m) => {
            for (k, v) in m {
                // `k` is an `object` value, not a schema name.
                if k != "k" {
                    refs(v, out);
                }
            }
        }
        _ => {}
    }
}

/// The paths of `spec` with a `GET` operation.
fn get_paths(spec: &Value) -> BTreeSet<String> {
    spec["paths"]
        .as_object()
        .map(|p| {
            p.iter()
                .filter(|(_, ops)| ops.get("get").is_some())
                .map(|(path, _)| path.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// The event types a webhook endpoint of `spec` can enable.
fn event_types(spec: &Value) -> BTreeSet<String> {
    spec.pointer(
        "/paths/~1v1~1webhook_endpoints/post/requestBody/content/\
         application~1x-www-form-urlencoded/schema/properties/enabled_events/items/enum",
    )
    .and_then(Value::as_array)
    .map(|e| {
        e.iter()
            .filter_map(Value::as_str)
            .filter(|t| *t != "*")
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

/// What the pinned spec has that `spec` does not have yet: `GET` paths and event types.
/// (What neither spec lists, such as a path or an event the mock has from calibration
/// alone, is not versioned.)
fn absent(spec: &Value, pinned: &Value) -> (Vec<String>, Vec<String>) {
    let (paths, events) = (get_paths(spec), event_types(spec));
    (
        get_paths(pinned)
            .into_iter()
            .filter(|path| !paths.contains(path))
            .collect(),
        event_types(pinned)
            .into_iter()
            .filter(|event| !events.contains(event))
            .collect(),
    )
}

/// The shape of `spec`: every schema reachable from `roots` (the ones this version has),
/// and what its surface lacks next to `pinned`, the newest version's spec.
pub fn shape(spec: &Value, pinned: &Value, roots: &[&str]) -> Result<Value, String> {
    let schemas = spec
        .pointer("/components/schemas")
        .and_then(Value::as_object)
        .ok_or("spec has no components.schemas")?;
    let version = spec
        .pointer("/info/version")
        .and_then(Value::as_str)
        .ok_or("spec has no info.version")?;
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    let mut todo: Vec<String> = roots
        .iter()
        .filter(|r| schemas.contains_key(**r))
        .map(|r| r.to_string())
        .collect();
    while let Some(name) = todo.pop() {
        if out.contains_key(&name) {
            continue;
        }
        let schema = schemas
            .get(&name)
            .ok_or_else(|| format!("{version}: `{name}` is referenced but not defined"))?;
        let mut n = node(schema);
        let kind = schema
            .pointer("/properties/object/enum")
            .and_then(Value::as_array)
            .filter(|e| e.len() == 1)
            .and_then(|e| e[0].as_str());
        if let (Some(kind), Some(map)) = (kind, n.as_object_mut()) {
            map.insert("k".into(), Value::from(kind));
        }
        let mut found = BTreeSet::new();
        refs(&n, &mut found);
        todo.extend(found.into_iter().filter(|f| !out.contains_key(f)));
        out.insert(name, n);
    }
    let (absent_paths, absent_events) = absent(spec, pinned);
    Ok(json!({
        "version": version,
        "schemas": out,
        "absent_paths": absent_paths,
        "absent_events": absent_events,
    }))
}

/// The shape as the committed file's text: compact JSON, keys sorted, one trailing newline.
pub fn shape_text(spec: &Value, pinned: &Value, roots: &[&str]) -> Result<String, String> {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let ordered: BTreeMap<&String, Value> =
                    m.iter().map(|(k, v)| (k, sorted(v))).collect();
                Value::Object(ordered.into_iter().map(|(k, v)| (k.clone(), v)).collect())
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    let mut text =
        serde_json::to_string(&sorted(&shape(spec, pinned, roots)?)).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}
