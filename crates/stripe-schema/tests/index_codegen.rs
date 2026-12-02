//! Generates the field index of the pinned Stripe spec and checks that the committed file in
//! `index/` is up to date.
//!
//! With `DUCTKIT_REGEN=1` the test writes the file instead of comparing it.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

const VERSION: &str = "2026-11-18.endive";
const OBJECTS: &[&str] = &[
    "customer",
    "product",
    "price",
    "subscription",
    "subscription_item",
    "invoice",
    "line_item",
];
const REGENERATE: &str =
    "DUCTKIT_REGEN=1 cargo test -p ductkit-stripe-schema --test index_codegen -j 4";

/// One index node: `{"k": kind, "n": true?, "f": {..}?, "m": node?}`.
struct Node {
    kind: &'static str,
    nullable: bool,
    fields: BTreeMap<String, Node>,
    map: Option<Box<Node>>,
}

impl Node {
    fn leaf(kind: &'static str, nullable: bool) -> Node {
        Node {
            kind,
            nullable,
            fields: BTreeMap::new(),
            map: None,
        }
    }

    /// Keys in sorted order (`f`, `k`, `m`, `n`), no whitespace.
    fn render(&self, out: &mut String) {
        out.push('{');
        if !self.fields.is_empty() {
            out.push_str("\"f\":{");
            for (i, (name, node)) in self.fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(name).unwrap());
                out.push(':');
                node.render(out);
            }
            out.push_str("},");
        }
        out.push_str(&format!("\"k\":\"{}\"", self.kind));
        if let Some(map) = &self.map {
            out.push_str(",\"m\":");
            map.render(out);
        }
        if self.nullable {
            out.push_str(",\"n\":true");
        }
        out.push('}');
    }
}

fn is_scalar(kind: &str) -> bool {
    matches!(
        kind,
        "string" | "integer" | "unix_time" | "number" | "boolean"
    )
}

fn build(spec: &Value, schema: &Value, stack: &mut Vec<String>) -> Node {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let name = reference
            .strip_prefix("#/components/schemas/")
            .expect("unexpected $ref form");
        if stack.iter().any(|s| s == name) {
            return Node::leaf("object", false);
        }
        stack.push(name.to_string());
        let target = &spec["components"]["schemas"][name];
        let node = build(spec, target, stack);
        stack.pop();
        return node;
    }
    let nullable = schema
        .get("nullable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(members) = schema.get("anyOf").and_then(Value::as_array) {
        if schema.get("x-expansionResources").is_some() {
            return Node::leaf("expandable", nullable);
        }
        if let [only] = members.as_slice() {
            let mut node = build(spec, only, stack);
            node.nullable |= nullable;
            return node;
        }
        let nodes: Vec<Node> = members.iter().map(|m| build(spec, m, stack)).collect();
        let first = nodes[0].kind;
        if is_scalar(first) && nodes.iter().all(|n| n.kind == first) {
            return Node::leaf(first, nullable || nodes.iter().any(|n| n.nullable));
        }
        return Node::leaf("mixed", nullable);
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => Node::leaf("string", nullable),
        Some("integer") => {
            let unix = schema.get("format").and_then(Value::as_str) == Some("unix-time");
            Node::leaf(if unix { "unix_time" } else { "integer" }, nullable)
        }
        Some("number") => Node::leaf("number", nullable),
        Some("boolean") => Node::leaf("boolean", nullable),
        Some("array") => Node::leaf("array", nullable),
        Some("object") => {
            let mut node = Node::leaf("object", nullable);
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                for (name, prop) in props {
                    node.fields.insert(name.clone(), build(spec, prop, stack));
                }
            } else if let Some(extra) = schema.get("additionalProperties").filter(|v| v.is_object())
            {
                node.map = Some(Box::new(build(spec, extra, stack)));
            }
            node
        }
        other => panic!("unsupported schema type {other:?}: {schema}"),
    }
}

fn generate() -> String {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../stripe-mock/openapi/spec3.json"
    );
    let bytes = std::fs::read(path).expect("vendored spec is missing");
    let spec: Value = serde_json::from_slice(&bytes).expect("vendored spec is not JSON");
    assert_eq!(
        spec["info"]["version"], VERSION,
        "spec version drifted from the pinned one"
    );
    let mut objects = OBJECTS.to_vec();
    objects.sort_unstable();
    let mut out = String::from("{");
    for (i, name) in objects.iter().enumerate() {
        let schema = &spec["components"]["schemas"][*name];
        assert!(schema.is_object(), "schema {name} is missing from the spec");
        let node = build(&spec, schema, &mut vec![name.to_string()]);
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("\"{name}\":"));
        node.render(&mut out);
    }
    out.push('}');
    out
}

#[test]
fn committed_index_is_up_to_date() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("index")
        .join(format!("{VERSION}.json"));
    let generated = generate();
    if std::env::var_os("DUCTKIT_REGEN").is_some_and(|v| v == "1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, generated).unwrap();
        return;
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == generated,
        "{} is stale; regenerate with:\n  {REGENERATE}",
        path.display()
    );
}
