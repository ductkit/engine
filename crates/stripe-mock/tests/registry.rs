//! The type registry checked against the vendored OpenAPI specs (spec 13.3). Every test
//! runs over every registered type, with no exemption. For the account (a scope object of
//! the platform's scope): its retrieve and list paths are in every spec; it has no filters,
//! lookups, expansions or events, so those tests pass vacuously for it; its list takes
//! `created` and its schema has `created`, both checked; it has a retrieve path, so thin
//! URLs could resolve to it, though it has no thin events.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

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
const NOT_EXPANDABLE: &[(ObjectType, &str, &str)] = &[(
    ObjectType::Charge,
    "balance_transaction",
    "balance transactions are not modelled in the core",
)];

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

#[test]
fn every_declared_event_is_in_the_enum_and_emitted() {
    let decls = flow_decls();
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
                .flat_map(|s| s.outcomes())
                .any(|o| o.events.iter().any(|e| e.name() == *name));
            assert!(
                emitted,
                "{} declares {name}, but no flow emits it",
                d.object
            );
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

/// Spec 9.4: for one event of every thin type a busy run produces (the customer, catalog,
/// billing and payment types), in the platform and in
/// each of two connected accounts, `GET related_object.url` with the event's context
/// answers 200 (the object or its deleted stub), or 404 only when the truth says the object
/// is deleted. The context is the path form `<platform>/<account>` for an account's event.
#[tokio::test]
async fn every_thin_related_object_url_resolves() {
    let mut c = Config::new(11, ApiVersion::Endive);
    c.accounts.initial = 2;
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
    // The billing and payment types too.
    r.start_subscription = 6.0;
    r.cancel_subscription = 1.0;
    r.update_subscription = 2.0;
    r.one_off_invoice = 6.0;
    r.update_invoice = 2.0;
    r.create_invoice_item = 4.0;
    r.delete_invoice_item = 1.0;
    r.one_off_payment = 8.0;
    r.refund = 3.0;
    r.detach_payment_method = 1.0;
    r.checkout = 3.0;
    r.payment_failure_probability = 0.3;
    let m = mock(c).await;
    m.step(Duration::from_secs(4 * 3600)).await.unwrap();
    let accounts = m.accounts();
    assert_eq!(accounts.len(), 3);
    let platform = m.platform();

    for account in &accounts {
        let context = if account.is_platform {
            platform.as_str().to_string()
        } else {
            format!("{}/{}", platform.as_str(), account.id.as_str())
        };
        let headers = [("Stripe-Context", context.as_str())];
        // One event of each type: the newest, as the list gives them newest first.
        let mut by_type: BTreeMap<String, Value> = BTreeMap::new();
        let mut url = "/v2/core/events?limit=100".to_string();
        loop {
            let page = json(get_with(&m, &url, &headers).await).await;
            for ev in page["data"].as_array().expect("data") {
                assert_eq!(ev["context"], context.as_str());
                by_type
                    .entry(ev["type"].as_str().unwrap().to_string())
                    .or_insert_with(|| ev.clone());
            }
            match page["next_page_url"].as_str() {
                Some(next) => url = next.to_string(),
                None => break,
            }
        }
        for t in [
            "v1.customer.created",
            "v1.customer.updated",
            "v1.customer.deleted",
            "v1.customer.subscription.created",
            "v1.invoice.created",
            "v1.invoice.paid",
            "v1.invoiceitem.created",
            "v1.invoice_payment.paid",
            "v1.payment_intent.succeeded",
            "v1.charge.succeeded",
            "v1.refund.created",
            "v1.payment_method.attached",
            "v1.checkout.session.completed",
        ] {
            assert!(by_type.contains_key(t), "no {t}: {:?}", by_type.keys());
        }
        for (ty, ev) in &by_type {
            let related = &ev["related_object"];
            let url = related["url"].as_str().unwrap();
            let resp = get_with(&m, url, &headers).await;
            let status = resp.status();
            let body = json(resp).await;
            let d = REGISTRY
                .iter()
                .find(|d| d.object == related["type"])
                .unwrap_or_else(|| panic!("{ty}: no registered type {}", related["type"]));
            let key = ObjectKey {
                scope: account.id.clone(),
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

/// The calibration fixtures (spec 13.4): raw payloads captured from Stripe under
/// `crates/stripe-schema/fixtures/calibration/<row>/`.
fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../stripe-schema/fixtures/calibration")
}

/// A fixture (`T.1/name.json`) and the version it was captured at: its `api_version`, else
/// the version its directory's `VERSION` file names, else `2026-11-18.endive`, as the
/// fixtures' README says.
fn fixture(path: &str) -> (Value, ApiVersion) {
    let full = fixtures_dir().join(path);
    let text = std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("{path}: {e}"));
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"));
    let parse =
        |s: &str| ApiVersion::parse(s).unwrap_or_else(|| panic!("{path}: unsupported version {s}"));
    let version = match v["api_version"].as_str() {
        Some(s) => parse(s),
        None => match std::fs::read_to_string(full.parent().unwrap().join("VERSION")) {
            Ok(named) => parse(named.trim()),
            Err(_) => ApiVersion::Endive,
        },
    };
    (v, version)
}

/// Every fixture file, as `T.1/name.json`: every file under the fixtures directory but its
/// README and the `VERSION` files.
fn fixture_files() -> std::collections::BTreeSet<String> {
    let mut found = std::collections::BTreeSet::new();
    let mut dirs = vec![(fixtures_dir(), String::new())];
    while let Some((dir, prefix)) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = format!("{prefix}{name}");
            if entry.file_type().unwrap().is_dir() {
                dirs.push((entry.path(), format!("{rel}/")));
            } else if rel != "README.md" && name != "VERSION" {
                found.insert(rel);
            }
        }
    }
    found
}

fn keys(v: &Value) -> std::collections::BTreeSet<String> {
    v.as_object()
        .unwrap_or_else(|| panic!("not an object: {v}"))
        .keys()
        .cloned()
        .collect()
}

/// Top-level keys the mock's rendering is allowed to differ in from a fixture, each with its
/// reason: (fixture, where in it, key, reason). The one list of the exceptions, in the manner
/// of v1's "Not applied" table (v1 spec 19.6, at tag `stripe-mock-v1`).
const NOT_APPLIED: &[(&str, &str, &str, &str)] = &[
    (
        "T.2/deleted_product_404.json",
        "error",
        "doc_url",
        "not modelled: the mock's errors carry no doc_url (G.5 saw one); a consumer keys on \
         status, type and code",
    ),
    (
        "T.2/deleted_product_404.json",
        "error",
        "request_log_url",
        "not modelled: the mock has no request log (G.5, T.7)",
    ),
    (
        "T.28/line_items_unknown_cursor_400.json",
        "error",
        "doc_url",
        "not modelled: as for T.2",
    ),
    (
        "T.28/line_items_unknown_cursor_400.json",
        "error",
        "request_log_url",
        "not modelled: as for T.2",
    ),
    (
        "T.28/line_items_unknown_session_404.json",
        "error",
        "doc_url",
        "not modelled: as for T.2",
    ),
    (
        "T.28/line_items_unknown_session_404.json",
        "error",
        "request_log_url",
        "not modelled: as for T.2",
    ),
    (
        "T.28/line_items_both_unknown_400.json",
        "error",
        "doc_url",
        "not modelled: as for T.2",
    ),
    (
        "T.28/line_items_both_unknown_400.json",
        "error",
        "request_log_url",
        "not modelled: as for T.2",
    ),
    (
        "T.28/line_items_unknown_expand_400.json",
        "error",
        "request_log_url",
        "not modelled: as for T.2",
    ),
];

/// For each fixture, the mock's rendering of the same thing at the fixture's version has the
/// same top-level keys, but for `NOT_APPLIED`: an event's envelope, its `data` and its
/// `data.object`; a bare object; an error body's `error`.
#[tokio::test]
async fn rendering_matches_fixture_shapes() {
    use ductkit_stripe_world::Flow;

    let m = mock(Config::new(5, ApiVersion::Endive)).await;
    let p = m.platform();
    let created = |flow: Flow, ty: ObjectType| -> String {
        let run = m.run(&p, flow).unwrap();
        run.created
            .iter()
            .find(|k| k.ty == ty)
            .expect("created")
            .id
            .clone()
    };
    let customer = created(
        Flow::CreateCustomer {
            email: None,
            name: Some("calibration fixture".into()),
        },
        ObjectType::Customer,
    );
    let product = created(
        Flow::CreateProduct {
            name: "fixture".into(),
        },
        ObjectType::Product,
    );
    let price = created(
        Flow::CreatePrice {
            product,
            unit_amount: 1200,
            currency: "eur".into(),
            recurring: None,
        },
        ObjectType::Price,
    );
    let item = created(
        Flow::CreateInvoiceItem {
            customer: customer.clone(),
            price,
            quantity: 1,
        },
        ObjectType::InvoiceItem,
    );
    // The events, before the customer's deletion sends more.
    let event = |ty: &'static str| {
        let m = &m;
        async move {
            let page = json(get_with(m, &format!("/v1/events?type={ty}&limit=1"), &[]).await).await;
            page["data"][0].clone()
        }
    };
    let customer_created = event("customer.created").await;
    let customer_updated = event("customer.updated").await;
    let item_created = event("invoiceitem.created").await;
    m.run(&p, Flow::DeleteCustomer { id: customer }).unwrap();
    let doomed = created(
        Flow::CreateProduct {
            name: "deleted".into(),
        },
        ObjectType::Product,
    );
    m.run(&p, Flow::DeleteProduct { id: doomed.clone() })
        .unwrap();

    let at = |version: ApiVersion| [("Stripe-Version", version.as_str())];
    let mut compared: Vec<(&str, &str, Value, Value)> = Vec::new();
    for (name, mine) in [
        ("T.3/customer.updated.json", &customer_updated),
        ("T.3/invoiceitem.created.json", &item_created),
        ("T.4/customer.created.json", &customer_created),
    ] {
        let (theirs, version) = fixture(name);
        assert_eq!(mine["api_version"], version.as_str(), "{name}");
        compared.push((name, "event", theirs.clone(), mine.clone()));
        compared.push((name, "data", theirs["data"].clone(), mine["data"].clone()));
        compared.push((
            name,
            "data.object",
            theirs["data"]["object"].clone(),
            mine["data"]["object"].clone(),
        ));
    }
    let (theirs, version) = fixture("T.1/invoiceitem_after_customer_deleted.json");
    let resp = get_with(&m, &format!("/v1/invoiceitems/{item}"), &at(version)).await;
    assert_eq!(resp.status(), 200);
    compared.push((
        "T.1/invoiceitem_after_customer_deleted.json",
        "object",
        theirs,
        json(resp).await,
    ));
    let (theirs, version) = fixture("T.2/deleted_product_404.json");
    let resp = get_with(&m, &format!("/v1/products/{doomed}"), &at(version)).await;
    assert_eq!(resp.status(), 404);
    compared.push((
        "T.2/deleted_product_404.json",
        "error",
        theirs["error"].clone(),
        json(resp).await["error"].clone(),
    ));

    // T.28: the line items of a Checkout session, the sub-list and its errors. Only the keys
    // are compared: the mock's session has one line, Stripe's had three, so values such as
    // `has_more` differ.
    let buyer = created(
        Flow::CreateCustomer {
            email: None,
            name: Some("line items".into()),
        },
        ObjectType::Customer,
    );
    m.run(
        &p,
        Flow::Checkout {
            customer: buyer,
            mode: Some(ductkit_stripe_mock::CheckoutMode::Payment),
            completes: Some(false),
        },
    )
    .unwrap();
    // A session is written when it ends.
    m.step(Duration::from_secs(24 * 3600 + 60)).await.unwrap();
    let sessions = json(get_with(&m, "/v1/checkout/sessions?limit=1", &[]).await).await;
    let session = sessions["data"][0]["id"]
        .as_str()
        .expect("a session")
        .to_owned();
    let read = |path: String, status: u16| {
        let m = &m;
        async move {
            let resp = get_with(m, &path, &at(ApiVersion::Endive)).await;
            assert_eq!(resp.status(), status, "{path}");
            json(resp).await
        }
    };
    let (theirs, _) = fixture("T.28/session_expand_line_items.json");
    let mine = read(
        format!("/v1/checkout/sessions/{session}?expand[]=line_items"),
        200,
    )
    .await;
    compared.push((
        "T.28/session_expand_line_items.json",
        "line_items",
        theirs["line_items"].clone(),
        mine["line_items"].clone(),
    ));
    compared.push((
        "T.28/session_expand_line_items.json",
        "line_items.data.0",
        theirs["line_items"]["data"][0].clone(),
        mine["line_items"]["data"][0].clone(),
    ));
    let (theirs, _) = fixture("T.28/line_items_page.json");
    let mine = read(
        format!("/v1/checkout/sessions/{session}/line_items?limit=1"),
        200,
    )
    .await;
    compared.push((
        "T.28/line_items_page.json",
        "list",
        theirs.clone(),
        mine.clone(),
    ));
    compared.push((
        "T.28/line_items_page.json",
        "data.0",
        theirs["data"][0].clone(),
        mine["data"][0].clone(),
    ));
    let (theirs, _) = fixture("T.28/line_items_expand_discounts_taxes.json");
    let mine = read(
        format!(
            "/v1/checkout/sessions/{session}/line_items?expand[]=data.discounts&expand[]=data.taxes"
        ),
        200,
    )
    .await;
    compared.push((
        "T.28/line_items_expand_discounts_taxes.json",
        "data.0",
        theirs["data"][0].clone(),
        mine["data"][0].clone(),
    ));
    for (name, path, status) in [
        (
            "T.28/line_items_unknown_cursor_400.json",
            format!("/v1/checkout/sessions/{session}/line_items?starting_after=li_nothing"),
            400,
        ),
        (
            "T.28/line_items_unknown_session_404.json",
            "/v1/checkout/sessions/cs_test_nothing/line_items".to_string(),
            404,
        ),
        (
            "T.28/line_items_both_unknown_400.json",
            "/v1/checkout/sessions/cs_test_nothing/line_items?starting_after=li_nothing"
                .to_string(),
            400,
        ),
        (
            "T.28/line_items_unknown_expand_400.json",
            format!("/v1/checkout/sessions/{session}/line_items?expand[]=data.nonsense"),
            400,
        ),
    ] {
        let (theirs, _) = fixture(name);
        let mine = read(path, status).await;
        assert_eq!(mine["error"]["param"], theirs["error"]["param"], "{name}");
        compared.push((
            name,
            "error",
            theirs["error"].clone(),
            mine["error"].clone(),
        ));
    }

    let mut differences = Vec::new();
    for (name, place, theirs, mine) in &compared {
        let (theirs, mine) = (keys(theirs), keys(mine));
        for key in theirs.symmetric_difference(&mine) {
            let excused = NOT_APPLIED
                .iter()
                .any(|(f, w, k, _)| f == name && w == place && k == key);
            if !excused {
                let side = if mine.contains(key) {
                    "only the mock"
                } else {
                    "only Stripe"
                };
                differences.push(format!("{name} {place}: {key} ({side})"));
            }
        }
    }
    // Every fixture is compared: a new one fails here until the test makes its counterpart.
    let names: std::collections::BTreeSet<String> =
        compared.iter().map(|(name, ..)| name.to_string()).collect();
    assert_eq!(fixture_files(), names, "fixtures not compared");
    // Every exception is used, so the list never keeps a stale entry.
    for (f, w, k, _) in NOT_APPLIED {
        let used = compared.iter().any(|(name, place, theirs, mine)| {
            name == f && place == w && (keys(theirs).contains(*k) != keys(mine).contains(*k))
        });
        assert!(used, "stale exception: {f} {w}: {k}");
    }
    assert_eq!(differences, Vec::<String>::new());
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}
