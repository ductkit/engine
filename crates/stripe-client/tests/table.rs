//! The test of the resource table against the vendored spec of each version (design section
//! 6.4).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::BTreeSet;
use std::sync::OnceLock;

use ductkit_stripe_client::{ApiVersion, ListMode, Resource, ResourceSpec, route_path};
use ductkit_stripe_schema::walk::{self, Kind, Shape};
use serde_json::Value;

fn spec(v: ApiVersion) -> &'static Value {
    static SPECS: [OnceLock<Value>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    let i = ApiVersion::ALL.iter().position(|x| *x == v).unwrap();
    SPECS[i].get_or_init(|| serde_json::from_str(v.spec_json()).unwrap())
}

/// A route with each name in braces replaced by `{}`, so `{id}` matches `{invoice}`.
fn normalize(path: &str) -> String {
    path.split('/')
        .map(|s| {
            if s.starts_with('{') && s.ends_with('}') {
                "{}"
            } else {
                s
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The `GET` operation of the spec path that matches `route` (its path part).
fn get_op(v: ApiVersion, route: &str) -> Option<&'static Value> {
    let want = normalize(route_path(route));
    spec(v)["paths"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(p, _)| normalize(p) == want)
        .and_then(|(_, item)| item.get("get"))
}

/// The query parameters of an operation: name and required.
fn query_params(op: &Value) -> Vec<(String, bool)> {
    op["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["in"] == "query")
        .map(|p| {
            (
                p["name"].as_str().unwrap().to_owned(),
                p["required"] == true,
            )
        })
        .collect()
}

fn schema_by_ref(v: ApiVersion, node: &Value) -> Option<&'static Value> {
    let name = node["$ref"]
        .as_str()?
        .strip_prefix("#/components/schemas/")?;
    spec(v)["components"]["schemas"].get(name)
}

/// The `object` values that a schema node can have, through `$ref` and `anyOf`.
fn object_values(v: ApiVersion, node: &'static Value) -> Vec<String> {
    let node = schema_by_ref(v, node).unwrap_or(node);
    let mut out: Vec<String> = node["properties"]["object"]["enum"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e.as_str().map(str::to_owned))
        .collect();
    for alt in node["anyOf"].as_array().into_iter().flatten() {
        out.extend(object_values(v, alt));
    }
    out
}

fn response_schema(op: &'static Value) -> &'static Value {
    &op["responses"]["200"]["content"]["application/json"]["schema"]
}

/// The kind at a dotted path of a shape, and the name of the schema that holds the last field.
fn kind_at(shape: &Shape, path: &str) -> Option<(Kind, Option<String>)> {
    let (first, rest) = match path.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (path, None),
    };
    let field = shape.field(first)?;
    match rest {
        None => Some((field.kind, shape.name().map(str::to_owned))),
        Some(rest) => objects_of(&field.kind)
            .into_iter()
            .find_map(|s| kind_at(&s, rest)),
    }
}

/// The object shapes that a kind can be.
fn objects_of(kind: &Kind) -> Vec<Shape> {
    match kind {
        Kind::Object(s) => vec![s.clone()],
        Kind::Shapes(ks) => ks.iter().flat_map(objects_of).collect(),
        _ => Vec::new(),
    }
}

/// What a walk of a kind finds.
#[derive(Default)]
struct Found {
    /// Each path of a list object.
    lists: BTreeSet<String>,
    /// Each embedded object of another resource: its path and its `object` value. The walk
    /// does not go into it. Its lists belong to its own entry of the table.
    embedded: BTreeSet<(String, String)>,
}

/// The `object` value of a named schema of a resource (`x-resourceId`).
fn resource_id(shape: &Shape) -> Option<&'static str> {
    let name = shape.name()?;
    spec(shape.version())["components"]["schemas"][name]["x-resourceId"].as_str()
}

/// Walks a kind. It goes into nested objects, arrays and maps, but not into the items of a
/// list, not into a reference to another object, and not into an embedded object of another
/// resource.
fn lists_in(kind: &Kind, prefix: &str, seen: &mut Vec<String>, out: &mut Found) {
    match kind {
        Kind::List(_) => {
            out.lists.insert(prefix.to_owned());
        }
        Kind::Object(shape) => {
            if !prefix.is_empty()
                && let Some(object) = resource_id(shape)
            {
                out.embedded.insert((prefix.to_owned(), object.to_owned()));
                return;
            }
            if let Some(name) = shape.name() {
                if seen.iter().any(|s| s == name) {
                    return;
                }
                seen.push(name.to_owned());
            }
            for f in shape.fields() {
                let path = if prefix.is_empty() {
                    f.name.clone()
                } else {
                    format!("{prefix}.{}", f.name)
                };
                lists_in(&f.kind, &path, seen, out);
            }
            if shape.name().is_some() {
                seen.pop();
            }
        }
        Kind::Shapes(ks) => ks.iter().for_each(|k| lists_in(k, prefix, seen, out)),
        Kind::Array(k) | Kind::Map(k) => lists_in(k, prefix, seen, out),
        _ => {}
    }
}

/// True if a kind has a list object anywhere in it, also in an embedded object of another
/// resource.
fn has_list(kind: &Kind, v: ApiVersion, depth: u32) -> bool {
    let mut out = Found::default();
    match kind {
        Kind::List(_) => return true,
        other => lists_in(other, "x", &mut Vec::new(), &mut out),
    }
    !out.lists.is_empty()
        || (depth < 4
            && out.embedded.iter().any(|(_, object)| {
                walk::object_shape(v, object)
                    .is_some_and(|s| has_list(&Kind::Object(s), v, depth + 1))
            }))
}

fn check_resource(r: Resource, v: ApiVersion, problems: &mut Vec<String>) {
    let s: &ResourceSpec = r.spec();
    let at = |m: String| format!("{} at {}: {m}", s.object, v.as_str());
    if !s.has_version(v) {
        for route in [s.list, s.retrieve].into_iter().flatten() {
            if get_op(v, route).is_some() {
                problems.push(at(format!(
                    "{route} exists, but the version is not in versions"
                )));
            }
        }
        return;
    }

    // The routes, their responses, and the filters.
    if let Some(route) = s.retrieve {
        match get_op(v, route) {
            None => problems.push(at(format!("no GET {route}"))),
            Some(op) => {
                if !object_values(v, response_schema(op))
                    .iter()
                    .any(|o| o == s.object)
                {
                    problems.push(at(format!("the response of {route} is not {}", s.object)));
                }
            }
        }
    }
    if let Some(route) = s.list {
        match get_op(v, route) {
            None => problems.push(at(format!("no GET {route}"))),
            Some(op) => {
                let schema = schema_by_ref(v, response_schema(op)).unwrap_or(response_schema(op));
                let items = &schema["properties"]["data"]["items"];
                if !object_values(v, items).iter().any(|o| o == s.object) {
                    problems.push(at(format!("the items of {route} are not {}", s.object)));
                }
                let params = query_params(op);
                let has = |n: &str| params.iter().find(|(p, _)| p == n);
                for f in s.filters {
                    match (f.versions.contains(&v), has(f.name)) {
                        (true, None) => {
                            problems.push(at(format!("{route} has no filter {}", f.name)))
                        }
                        (true, Some((_, req))) if *req != f.required => problems.push(at(format!(
                            "the filter {} of {route} is required: {req}",
                            f.name
                        ))),
                        (false, Some(_)) => problems.push(at(format!(
                            "{route} has the filter {}, but its versions do not have it",
                            f.name
                        ))),
                        _ => {}
                    }
                }
                for (p, req) in &params {
                    if *req && s.filter(p, v).is_none() {
                        problems.push(at(format!(
                            "{route} requires {p}, which the table does not list"
                        )));
                    }
                }
                if s.created_filter != has("created").is_some() {
                    problems.push(at(format!(
                        "created_filter is {}, but the spec differs",
                        s.created_filter
                    )));
                }
                // The names in braces of the spec path: the parent of the list route.
                let want = normalize(route_path(route));
                let spec_path = spec(v)["paths"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .find(|p| normalize(p) == want)
                    .unwrap();
                let names: Vec<&str> = spec_path
                    .split('/')
                    .filter_map(|s| s.strip_prefix('{').and_then(|s| s.strip_suffix('}')))
                    .collect();
                match s.list_parent {
                    Some(parent) if names != [parent] => problems.push(at(format!(
                        "the parent {parent} is not the name in braces of {spec_path}"
                    ))),
                    None if !names.is_empty() => problems.push(at(format!(
                        "{spec_path} has a name in braces, but the entry has no list_parent"
                    ))),
                    _ => {}
                }
            }
        }
    }

    // The lists of the object.
    if !s.complete_lists {
        if !s.lists.is_empty() {
            problems.push(at("an entry with no completion must have no lists".into()));
        }
        return;
    }
    let Some(shape) = walk::object_shape(v, s.object) else {
        problems.push(at("no object schema".into()));
        return;
    };
    for l in s.lists {
        let found = kind_at(&shape, l.path);
        let is_list = matches!(found, Some((Kind::List(_), _)));
        if !l.versions.contains(&v) {
            if is_list {
                problems.push(at(format!(
                    "{} is a list, but its versions do not have it",
                    l.path
                )));
            }
            continue;
        }
        let Some((Kind::List(items), holder)) = found else {
            problems.push(at(format!("{} is not a list object", l.path)));
            continue;
        };
        let last = l.path.rsplit('.').next().unwrap();
        if matches!(l.mode, ListMode::Expand | ListMode::Skip(_)) {
            let expandable = holder
                .as_deref()
                .and_then(|h| spec(v)["components"]["schemas"][h]["x-expandableFields"].as_array())
                .is_some_and(|a| a.iter().any(|x| x == last));
            if !expandable {
                problems.push(at(format!(
                    "{} is not in x-expandableFields of {holder:?}",
                    l.path
                )));
            }
        }
        match (l.mode, l.route) {
            (ListMode::Skip(_), Some(_)) => {
                problems.push(at(format!("the Skip list {} has a route", l.path)))
            }
            (ListMode::Sent | ListMode::Expand, None) => {
                problems.push(at(format!("the list {} has no route", l.path)))
            }
            (ListMode::Sent | ListMode::Expand, Some(route)) => {
                if has_list(&items, v, 0) {
                    problems.push(at(format!("the items of {} have a list", l.path)));
                }
                match get_op(v, route) {
                    None => {
                        problems.push(at(format!("the sub-list route {route} is not a GET path")))
                    }
                    Some(op) => {
                        let params = query_params(op);
                        let query = route.split_once('?').map_or("", |(_, q)| q);
                        for key in query.split('&').filter(|k| !k.is_empty()) {
                            let key = key.split('=').next().unwrap();
                            if !params.iter().any(|(p, _)| p == key) {
                                problems
                                    .push(at(format!("{route}: {key} is not a query parameter")));
                            }
                        }
                    }
                }
            }
            (ListMode::Skip(_), None) => {}
        }
    }
    // Each list object in the schema must have a ListField at this version.
    let mut found = Found::default();
    lists_in(&Kind::Object(shape), "", &mut Vec::new(), &mut found);
    for path in found.lists {
        if !s.lists_at(v).any(|l| l.path == path) {
            problems.push(at(format!("{path} is a list object with no ListField")));
        }
    }
    // An embedded object of another resource: its own entry gives the modes of its lists. If
    // the resource has no entry, it must have no lists.
    for (path, object) in found.embedded {
        if Resource::from_object(&object).is_some() {
            continue;
        }
        let Some(embedded) = walk::object_shape(v, &object) else {
            continue;
        };
        let mut inner = Found::default();
        lists_in(&Kind::Object(embedded), "", &mut Vec::new(), &mut inner);
        for list in inner.lists {
            problems.push(at(format!(
                "{path} embeds {object}, which has the list {list} and no entry in the table"
            )));
        }
    }
}

#[test]
fn each_entry_of_the_table_matches_the_spec_of_each_version() {
    let mut problems = Vec::new();
    for r in Resource::ALL {
        for v in ApiVersion::ALL {
            check_resource(r, v, &mut problems);
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn each_resource_has_its_own_object_value() {
    let objects: BTreeSet<&str> = Resource::ALL.iter().map(|r| r.spec().object).collect();
    assert_eq!(objects.len(), Resource::ALL.len());
    for r in Resource::ALL {
        assert_eq!(Resource::from_object(r.spec().object), Some(r));
        assert_eq!(r.to_string(), r.spec().object);
    }
}
