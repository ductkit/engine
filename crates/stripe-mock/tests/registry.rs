//! The type registry checked against the vendored OpenAPI specs (spec 13.3).

mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::{get_with, json, mock};
use ductkit_stripe_mock::{Config, ObjectKey, TruthState};
use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::{
    event_types, has_path, query_params, resolve_path, schema_fields,
};
use ductkit_stripe_world::{ObjectType, REGISTRY, TypeDescriptor, flow_decls};
use serde_json::Value;

/// The versions that have `d`'s type.
fn versions(d: &TypeDescriptor) -> impl Iterator<Item = ApiVersion> {
    ApiVersion::ALL.into_iter().filter(move |v| *v >= d.since)
}

/// The spec's template for a descriptor's template: the request gate resolves concrete
/// paths, so a descriptor's `{id}` stands in as a concrete ID.
fn spec_template(v: ApiVersion, template: &str) -> Option<&'static str> {
    resolve_path(v, &template.replace("{id}", "x_1"))
}

#[test]
fn every_endpoint_is_in_the_spec_or_declared_absent() {
    for d in REGISTRY {
        for v in versions(d) {
            let templates = d
                .retrieve
                .into_iter()
                .chain(d.list.as_ref().map(|l| l.path))
                .chain(d.sublists.iter().map(|s| s.path));
            for template in templates {
                let found = spec_template(v, template);
                assert!(
                    found.is_some_and(|t| has_path(v, t)),
                    "{} at {}: the spec has no path {template}",
                    d.object,
                    v.as_str()
                );
            }
        }
    }
}

#[test]
fn every_filter_is_in_the_spec() {
    for d in REGISTRY {
        // The list with the descriptor's filters, each sub-list with its own.
        let lists = d
            .list
            .iter()
            .map(|l| (l.path, d.filters))
            .chain(d.sublists.iter().map(|s| (s.path, s.filters)));
        for (path, filters) in lists {
            for v in versions(d) {
                let Some(template) = spec_template(v, path) else {
                    continue;
                };
                let params = query_params(v, template);
                for filter in filters {
                    assert!(
                        params.iter().any(|p| p == filter),
                        "{} at {}: filter {filter} is not a query parameter of {template}: {params:?}",
                        d.object,
                        v.as_str()
                    );
                }
            }
        }
    }
}

/// A filter that must name an existing object is one of the list's filters.
#[test]
fn every_lookup_is_a_filter() {
    for d in REGISTRY {
        let Some(list) = &d.list else { continue };
        for lookup in list.lookups {
            assert!(
                d.filters.contains(&lookup.param),
                "{}: lookup {} is not a filter",
                d.object,
                lookup.param
            );
        }
    }
}

/// Expandable fields of a registered type the mock does not expand, each with the reason.
/// Fields the mock never sets are not excused here: they are declared in the descriptor's
/// `expand` with no target.
/// A reason must hold for real Stripe or for what the mock models; entries are not added
/// to make a test pass.
const NOT_EXPANDABLE: &[(ObjectType, &str, &str)] = &[];

#[test]
fn every_expandable_field_expands_or_is_excused() {
    let mut missing = std::collections::BTreeSet::new();
    for d in REGISTRY {
        let expands = |field: &str| {
            d.expand
                .iter()
                .any(|e| e.path.split('.').next() == Some(field))
        };
        for v in versions(d) {
            for f in schema_fields(v, d.object).iter().filter(|f| f.expandable) {
                let excused = NOT_EXPANDABLE
                    .iter()
                    .any(|(ty, field, _)| *ty == d.ty && *field == f.name);
                if !expands(&f.name) && !excused {
                    missing.insert(format!("{}.{}", d.object, f.name));
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "expandable in a spec, but neither expanded nor in NOT_EXPANDABLE: {missing:?}"
    );
}

#[test]
fn not_expandable_has_no_stale_entry() {
    for (ty, field, reason) in NOT_EXPANDABLE {
        assert!(!reason.is_empty(), "{field} has no reason");
        let d = ductkit_stripe_world::descriptor(*ty);
        assert!(
            !d.expand
                .iter()
                .any(|e| e.path.split('.').next() == Some(field)),
            "{}.{field} is listed in NOT_EXPANDABLE but the descriptor expands it",
            d.object
        );
        assert!(
            versions(d).any(|v| schema_fields(v, d.object)
                .iter()
                .any(|f| f.name == *field && f.expandable)),
            "{}.{field} is not expandable in any version's schema",
            d.object
        );
    }
}

/// Declared snapshot events whose flows do not exist yet, each with the task that brings
/// the flow and removes the entry. The test fails once a listed event is emitted, so the
/// list only shrinks.
const FLOWS_PENDING: &[(&str, u32)] = &[
    ("customer.subscription.created", 18),
    ("customer.subscription.updated", 18),
    ("customer.subscription.deleted", 18),
    ("invoice.created", 18),
    ("invoice.updated", 18),
    ("invoice.finalized", 18),
    ("invoice.paid", 18),
    ("invoice.payment_succeeded", 18),
    ("invoice.payment_failed", 18),
    ("invoice.voided", 18),
    ("invoice.marked_uncollectible", 18),
    ("invoice.deleted", 18),
    ("invoice.upcoming", 19),
    ("invoiceitem.created", 19),
    ("invoiceitem.deleted", 19),
    ("payment_intent.created", 17),
    ("payment_intent.succeeded", 17),
    ("payment_intent.payment_failed", 17),
    ("payment_intent.canceled", 17),
    ("charge.succeeded", 17),
    ("charge.failed", 17),
    ("charge.updated", 17),
    ("charge.refunded", 17),
    ("refund.created", 17),
    ("refund.updated", 17),
    ("charge.refund.updated", 17),
    ("payment_method.attached", 17),
    ("payment_method.detached", 17),
    ("invoice_payment.paid", 18),
];

#[test]
fn every_declared_event_is_in_the_enum_and_emitted() {
    let decls = flow_decls();
    let declared: Vec<&str> = REGISTRY
        .iter()
        .flat_map(|d| d.events.iter().copied())
        .collect();
    for (name, task) in FLOWS_PENDING {
        assert!(
            declared.contains(name),
            "FLOWS_PENDING lists {name} (Task {task}), which no type declares"
        );
    }
    for d in REGISTRY {
        for name in d.events {
            for v in versions(d) {
                assert!(
                    event_types(v).iter().any(|t| t == name),
                    "{} declares {name}, which the event enum of {} lacks",
                    d.object,
                    v.as_str()
                );
            }
            let emitted = decls
                .iter()
                .flat_map(|f| f.steps)
                .any(|s| s.events.iter().any(|e| e.name() == *name));
            match FLOWS_PENDING.iter().find(|(n, _)| n == name) {
                Some((_, task)) => assert!(
                    !emitted,
                    "{name} is emitted now: remove it from FLOWS_PENDING (Task {task})"
                ),
                None => assert!(
                    emitted,
                    "{} declares {name}, but no flow emits it",
                    d.object
                ),
            }
        }
    }
}

/// A list takes `created` bounds exactly where the version's spec lists `created` for its
/// path: on the objects' `created` (`list.created`), or through a filter that reads another
/// field (invoice items' `date`).
#[test]
fn every_list_takes_created_exactly_where_the_spec_has_it() {
    for d in REGISTRY {
        let Some(list) = &d.list else { continue };
        let ours = list.created || d.filters.contains(&"created");
        for v in versions(d) {
            let template = spec_template(v, list.path).expect("the list is in the spec");
            let spec = query_params(v, template).iter().any(|p| p == "created");
            assert_eq!(
                ours,
                spec,
                "{} at {}: the list takes created: {ours}; the spec: {spec}",
                d.object,
                v.as_str()
            );
        }
    }
}

/// `has_created` says whether the type's schema has `created`.
#[test]
fn has_created_follows_the_schema() {
    for d in REGISTRY {
        for v in versions(d) {
            let schema = schema_fields(v, d.object)
                .iter()
                .any(|f| f.name == "created");
            assert_eq!(d.has_created, schema, "{} at {}", d.object, v.as_str());
        }
    }
}

/// Spec 9.4: for one event of every thin type a busy run produces, `GET related_object.url`
/// with the event's context answers 200 (the object or its deleted stub), or 404 only when
/// the truth says the object is deleted.
#[tokio::test]
async fn every_thin_related_object_url_resolves() {
    let mut c = Config::new(11, ApiVersion::Endive);
    let r = &mut c.rates;
    r.create_customer = 20.0;
    r.update_customer = 10.0;
    r.delete_customer = 4.0;
    r.create_product = 6.0;
    r.update_product = 3.0;
    r.archive_product = 1.0;
    r.delete_product = 2.0;
    r.create_price = 10.0;
    r.update_price = 3.0;
    r.archive_price = 2.0;
    let m = mock(c).await;
    m.step(Duration::from_secs(4 * 3600)).await.unwrap();

    // One event of each type: the newest, as the list gives them newest first.
    let mut by_type: BTreeMap<String, Value> = BTreeMap::new();
    let mut url = "/v2/core/events?limit=100".to_string();
    loop {
        let page = json(get_with(&m, &url, &[]).await).await;
        for ev in page["data"].as_array().expect("data") {
            by_type
                .entry(ev["type"].as_str().unwrap().to_string())
                .or_insert_with(|| ev.clone());
        }
        match page["next_page_url"].as_str() {
            Some(next) => url = next.to_string(),
            None => break,
        }
    }
    assert!(!by_type.is_empty());
    for t in [
        "v1.customer.created",
        "v1.customer.updated",
        "v1.customer.deleted",
    ] {
        assert!(by_type.contains_key(t), "no {t}: {:?}", by_type.keys());
    }
    for (ty, ev) in &by_type {
        let related = &ev["related_object"];
        let url = related["url"].as_str().unwrap();
        let context = ev["context"].as_str().unwrap();
        let resp = get_with(&m, url, &[("Stripe-Context", context)]).await;
        let status = resp.status();
        let body = json(resp).await;
        let d = REGISTRY
            .iter()
            .find(|d| d.object == related["type"])
            .unwrap_or_else(|| panic!("{ty}: no registered type {}", related["type"]));
        let key = ObjectKey {
            scope: m.platform(),
            ty: d.ty,
            id: related["id"].as_str().unwrap().to_string(),
        };
        let deleted = m.object(ApiVersion::Endive, &key) == Some(TruthState::Deleted);
        match status.as_u16() {
            200 => assert_eq!(body["id"], related["id"], "{ty}: {url}"),
            404 => assert!(deleted, "{ty}: {url} is 404, but the object is not deleted"),
            other => panic!("{ty}: GET {url} answered {other}: {body}"),
        }
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// A thin event's `related_object.url` is its object's retrieve path or, for a type with
/// none, its parent's (`events::related_url`): every type must have one of the two.
#[test]
fn every_type_has_a_retrieve_path_or_a_parent() {
    for d in REGISTRY {
        assert!(
            d.retrieve.is_some() || d.parent.is_some(),
            "{} has neither a retrieve path nor a parent",
            d.object
        );
    }
}
