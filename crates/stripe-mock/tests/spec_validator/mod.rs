//! Checks a payload directly against a vendored OpenAPI spec.
//!
//! This is independent of the library's own knowledge of the schemas: the generated types
//! (pinned version) and the shape tables (older versions) are both derived from the specs
//! by `tests/codegen`, while this reads the published file itself. It is as strict as the
//! library's `check_payload`: a field the schema does not list is an error, and so are a
//! missing required field, a `null` where the schema allows none, a value of the wrong type
//! and an unknown enum value.

use std::path::Path;

use serde_json::{Map, Value};

/// One vendored spec.
pub struct Spec {
    pub version: String,
    schemas: Map<String, Value>,
}

/// The file of `version` under `openapi/`: `spec3.json` for the pinned version.
pub fn spec_file(version: &str) -> String {
    if version == ductkit_stripe_mock::PINNED_API_VERSION {
        "spec3.json".to_string()
    } else {
        format!("spec3.{version}.json")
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

impl Spec {
    /// Loads the vendored spec of `version`.
    pub fn load(version: &str) -> Spec {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("openapi")
            .join(spec_file(version));
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut spec: Value = serde_json::from_slice(&bytes).expect("vendored spec is JSON");
        assert_eq!(spec["info"]["version"], version, "{}", path.display());
        let schemas = match spec["components"]["schemas"].take() {
            Value::Object(m) => m,
            _ => panic!("{}: no components.schemas", path.display()),
        };
        Spec {
            version: version.to_string(),
            schemas,
        }
    }

    /// Whether the spec has the schema `name`.
    pub fn has_schema(&self, name: &str) -> bool {
        self.schemas.contains_key(name)
    }

    /// The schemas whose `object` field can only be `kind`.
    fn schemas_of(&self, kind: &str) -> Vec<&str> {
        self.schemas
            .iter()
            .filter(|(_, s)| {
                s.pointer("/properties/object/enum")
                    .and_then(Value::as_array)
                    .is_some_and(|e| e.len() == 1 && e[0] == kind)
            })
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// The top-level fields of the schema `name`.
    pub fn fields(&self, name: &str) -> Vec<&str> {
        self.schemas
            .get(name)
            .and_then(|s| s["properties"].as_object())
            .map(|p| p.keys().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// The fields an object held by `field` of a `kind` object can have, over every
    /// alternative of the field's schema; empty for a map or free-form JSON.
    fn nested_fields(&self, kind: &str, field: &str) -> Vec<&str> {
        let mut out = Vec::new();
        for name in self.schemas_of(kind) {
            if let Some(node) = self.schemas[name].pointer(&format!("/properties/{field}")) {
                self.properties_of(node, &mut out);
            }
        }
        out
    }

    fn properties_of<'a>(&'a self, n: &'a Value, out: &mut Vec<&'a str>) {
        if let Some(target) = n.get("$ref").and_then(Value::as_str) {
            let name = target.rsplit('/').next().unwrap_or_default();
            if let Some(schema) = self.schemas.get(name) {
                self.properties_of(schema, out);
            }
        }
        for alt in n["anyOf"].as_array().into_iter().flatten() {
            self.properties_of(alt, out);
        }
        if let Some(properties) = n["properties"].as_object() {
            out.extend(properties.keys().map(String::as_str));
        }
    }

    /// Checks `v` (an object, a v1 or v2 list, an event, or an error envelope) against the
    /// spec. The error names the place and what is wrong there.
    pub fn check(&self, v: &Value) -> Result<(), String> {
        self.check_at(v, "")
    }

    fn check_at(&self, v: &Value, path: &str) -> Result<(), String> {
        let Some(m) = v.as_object() else {
            return Err(format!("{path}: payload is not a JSON object"));
        };
        match m.get("object").and_then(Value::as_str) {
            Some("list") => {
                for key in m.keys() {
                    if !["object", "data", "has_more", "url", "total_count"].contains(&key.as_str())
                    {
                        return Err(format!("{}: unknown field of a list", child(path, key)));
                    }
                }
                for key in ["data", "has_more", "url"] {
                    if !m.contains_key(key) {
                        return Err(format!("{}: missing from a list", child(path, key)));
                    }
                }
                self.check_items(m, path)
            }
            Some("event") => self.check_event(v, path),
            Some(kind) => self.check_object(kind, v, path),
            None if m.contains_key("next_page_url") => {
                for key in m.keys() {
                    if !["data", "next_page_url", "previous_page_url"].contains(&key.as_str()) {
                        return Err(format!("{}: unknown field of a v2 list", child(path, key)));
                    }
                }
                self.check_items(m, path)
            }
            None if m.get("error").is_some_and(Value::is_object) => {
                let v1 = self.check_schema("error", v, path);
                if v1.is_ok() || !self.has_schema("v2.error") {
                    return v1;
                }
                self.check_schema("v2.error", v, path).or(v1)
            }
            None => Err(format!(
                "{path}: payload has no `object` and is not a list or an error"
            )),
        }
    }

    fn check_items(&self, list: &Map<String, Value>, path: &str) -> Result<(), String> {
        let Some(items) = list.get("data").and_then(Value::as_array) else {
            return Err(format!("{}: not an array", child(path, "data")));
        };
        for (i, item) in items.iter().enumerate() {
            self.check_at(item, &format!("{}[{i}]", child(path, "data")))?;
        }
        Ok(())
    }

    fn check_event(&self, v: &Value, path: &str) -> Result<(), String> {
        self.check_schema("event", v, path)?;
        let at = child(&child(path, "data"), "object");
        let Some(object) = v.pointer("/data/object") else {
            return Err(format!("{at}: missing"));
        };
        // `invoice.upcoming` carries an invoice that does not exist yet, so it has no `id`
        // (calibration A.5); where the schema requires one, the rest is checked.
        if v["type"] == "invoice.upcoming" && object.get("id").is_none() {
            let mut with_id = object.clone();
            with_id["id"] = Value::from("in_upcoming");
            self.check_at(&with_id, &at)?;
        } else {
            self.check_at(object, &at)?;
        }
        if let Some(previous) = v
            .pointer("/data/previous_attributes")
            .and_then(Value::as_object)
        {
            let kind = object["object"].as_str().unwrap_or_default();
            let fields: Vec<&str> = self
                .schemas_of(kind)
                .into_iter()
                .filter(|name| !name.starts_with("deleted_"))
                .flat_map(|name| self.fields(name))
                .collect();
            let at = if path.is_empty() { "event" } else { path };
            for (key, value) in previous {
                if !fields.contains(&key.as_str()) {
                    return Err(format!(
                        "{at}.data.previous_attributes.{key}: not a field of `{kind}`"
                    ));
                }
                // An object's previous value holds only the fields that changed: each must
                // be one the field's schema has.
                let inner = self.nested_fields(kind, key);
                if let (Some(changed), false) = (value.as_object(), inner.is_empty()) {
                    for nested in changed.keys() {
                        // An embedded list's `total_count` is in no schema.
                        if !inner.contains(&nested.as_str()) && nested != "total_count" {
                            return Err(format!(
                                "{at}.data.previous_attributes.{key}.{nested}: \
                                 not a field of `{kind}.{key}`"
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Checks `v` against the schema of its `object` value `kind`: the `deleted_*` one for
    /// a `deleted: true` stub where the spec has one.
    fn check_object(&self, kind: &str, v: &Value, path: &str) -> Result<(), String> {
        let mut names = self.schemas_of(kind);
        if names.is_empty() {
            return Err(format!(
                "{path}: unknown object `{kind}`: {} has no such schema",
                self.version
            ));
        }
        let is_deleted = v["deleted"] == true;
        names.sort_by_key(|name| {
            (
                name.starts_with("deleted_") != is_deleted,
                *name != kind,
                name.len(),
            )
        });
        let first = self.check_schema(names[0], v, path);
        if first.is_ok() {
            return first;
        }
        if names[1..]
            .iter()
            .any(|n| self.check_schema(n, v, path).is_ok())
        {
            return Ok(());
        }
        first.map_err(|e| format!("{kind}: {e}"))
    }

    fn check_schema(&self, name: &str, v: &Value, path: &str) -> Result<(), String> {
        let schema = self
            .schemas
            .get(name)
            .ok_or_else(|| format!("{path}: {} has no schema `{name}`", self.version))?;
        self.check_node(schema, v, path)
    }

    fn check_node(&self, n: &Value, v: &Value, path: &str) -> Result<(), String> {
        if let Some(target) = n.get("$ref").and_then(Value::as_str) {
            let name = target.rsplit('/').next().unwrap_or_default();
            return self.check_schema(name, v, path);
        }
        if v.is_null() {
            return if n["nullable"] == true {
                Ok(())
            } else {
                Err(format!("{path}: `null` is not allowed here (not nullable)"))
            };
        }
        if let Some(alts) = n.get("anyOf").and_then(Value::as_array) {
            let mut errors = Vec::new();
            for alt in alts {
                match self.check_node(alt, v, path) {
                    Ok(()) => return Ok(()),
                    Err(e) => errors.push(e),
                }
            }
            // Report the alternative that got furthest: the longest error path.
            return Err(errors
                .into_iter()
                .max_by_key(|e| e.split(": ").next().map_or(0, str::len))
                .unwrap_or_else(|| format!("{path}: no alternative")));
        }
        if let Some(allowed) = n.get("enum").and_then(Value::as_array)
            && !allowed.contains(v)
        {
            return Err(format!("{path}: {v} is not one of the schema's values"));
        }
        let wrong = |want: &str| Err(format!("{path}: {} where {want} belongs", type_name(v)));
        match n.get("type").and_then(Value::as_str) {
            Some("string") if !v.is_string() => wrong("a string"),
            Some("boolean") if !v.is_boolean() => wrong("a boolean"),
            Some("integer") if !(v.is_i64() || v.is_u64()) => wrong("an integer"),
            Some("number") if !v.is_number() => wrong("a number"),
            Some("array") => {
                let Some(items) = v.as_array() else {
                    return wrong("an array");
                };
                if let Some(item_schema) = n.get("items") {
                    for (i, item) in items.iter().enumerate() {
                        self.check_node(item_schema, item, &format!("{path}[{i}]"))?;
                    }
                }
                Ok(())
            }
            Some("object") | None if n.get("properties").is_some() || v.is_object() => {
                self.check_fields(n, v, path)
            }
            Some("object") => wrong("an object"),
            _ => Ok(()),
        }
    }

    fn check_fields(&self, n: &Value, v: &Value, path: &str) -> Result<(), String> {
        let Some(m) = v.as_object() else {
            return Err(format!("{path}: {} where an object belongs", type_name(v)));
        };
        let Some(properties) = n.get("properties").and_then(Value::as_object) else {
            // A map (`metadata`), or free-form JSON (`data.object`).
            if let Some(values) = n.get("additionalProperties").filter(|a| a.is_object()) {
                for (key, value) in m {
                    self.check_node(values, value, &child(path, key))?;
                }
            }
            return Ok(());
        };
        let list = m.get("object").and_then(Value::as_str) == Some("list");
        for (key, value) in m {
            // An embedded list has a `total_count`, which no schema lists (the library's
            // `List` type allows it too).
            if list && key == "total_count" && (value.is_i64() || value.is_u64()) {
                continue;
            }
            let Some(schema) = properties.get(key) else {
                return Err(format!(
                    "{}: unknown field: the schema has none of this name",
                    child(path, key)
                ));
            };
            self.check_node(schema, value, &child(path, key))?;
        }
        for required in n["required"].as_array().into_iter().flatten() {
            let key = required.as_str().unwrap_or_default();
            if !m.contains_key(key) {
                return Err(format!("{}: required, but missing", child(path, key)));
            }
        }
        Ok(())
    }
}
