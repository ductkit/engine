//! Thin events (API v2): `GET /v2/core/events` and `GET /v2/core/events/{id}` (spec 9.4).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{get, get_with, json, mock};
use ductkit_stripe_mock::{ApiVersion, Config, EventInfo, Flow, MockStripe, thin_event_types};
use serde_json::{Value, json};

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

/// A config whose generator creates, updates, archives and deletes customers, products and
/// prices.
fn busy_config() -> Config {
    let mut c = config();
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
    c
}

fn create_customer(m: &MockStripe) -> String {
    let run = m
        .run(
            &m.platform(),
            Flow::CreateCustomer {
                email: Some("a@example.com".into()),
                name: None,
            },
        )
        .expect("customer created");
    run.created[0].id.clone()
}

fn create_product(m: &MockStripe, name: &str) -> String {
    let run = m
        .run(
            &m.platform(),
            Flow::CreateProduct {
                name: name.to_string(),
            },
        )
        .expect("product created");
    run.created[0].id.clone()
}

fn ids(page: &Value) -> Vec<String> {
    page["data"]
        .as_array()
        .expect("data")
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect()
}

/// Every thin event of the list at `path`, following `next_page_url` until it is `null`.
async fn page_all(m: &MockStripe, path: &str) -> Vec<Value> {
    let mut all = Vec::new();
    let mut url = path.to_string();
    loop {
        let r = get(m, &url).await;
        assert_eq!(r.status(), 200, "GET {url}");
        let page = json(r).await;
        all.extend(page["data"].as_array().expect("data").iter().cloned());
        match page["next_page_url"].as_str() {
            Some(next) => url = next.to_string(),
            None => {
                assert_eq!(page["next_page_url"], Value::Null);
                return all;
            }
        }
    }
}

/// The thin IDs of the timeline in list order: newest first by `created` in milliseconds,
/// ties by timeline position, later first.
fn thin_order(timeline: &[EventInfo]) -> Vec<String> {
    let mut thin: Vec<(usize, &EventInfo)> = timeline
        .iter()
        .enumerate()
        .filter(|(_, e)| e.thin_id.is_some())
        .collect();
    thin.sort_by(|(ia, a), (ib, b)| b.created.cmp(&a.created).then(ib.cmp(ia)));
    thin.into_iter()
        .map(|(_, e)| e.thin_id.clone().unwrap())
        .collect()
}

#[tokio::test]
async fn thin_twin_shares_created_and_links_its_snapshot() {
    let m = mock(config()).await;
    create_customer(&m);
    let info = m.event_timeline()[0].clone();
    let thin_id = info
        .thin_id
        .clone()
        .expect("customer.created has a thin twin");
    let r = get(&m, &format!("/v2/core/events/{thin_id}")).await;
    assert_eq!(r.status(), 200);
    let ev = json(r).await;
    assert_eq!(ev["id"], thin_id.as_str());
    assert_eq!(ev["snapshot_event"], info.id.as_str());
    assert_eq!(ev["type"], "v1.customer.created");
    let created = chrono::DateTime::parse_from_rfc3339(ev["created"].as_str().unwrap())
        .expect("created is RFC 3339");
    assert_eq!(created.timestamp_millis(), info.created.0);
    assert!(
        ev["created"].as_str().unwrap().ends_with('Z')
            && ev["created"].as_str().unwrap().len() == "2026-01-01T00:00:00.000Z".len(),
        "{}",
        ev["created"]
    );
    // The snapshot event has the same `created`, in whole seconds.
    let snapshot = json(get(&m, &format!("/v1/events/{}", info.id)).await).await;
    assert_eq!(snapshot["created"], info.created.unix_seconds());
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn thin_id_is_55_characters() {
    let m = mock(busy_config()).await;
    m.step(Duration::from_secs(3600)).await.unwrap();
    let timeline = m.event_timeline();
    assert!(timeline.len() > 10, "{} events", timeline.len());
    let mut seen = BTreeSet::new();
    for e in &timeline {
        let id = e
            .thin_id
            .as_deref()
            .expect("every current type has a thin twin");
        assert_eq!(id.len(), 55, "{id}");
        assert!(id.starts_with("evt_test_"), "{id}");
        assert!(id[9..].bytes().all(|b| b.is_ascii_alphanumeric()), "{id}");
        assert!(seen.insert(id.to_string()), "{id} twice");
    }
    let listed: BTreeSet<String> = page_all(&m, "/v2/core/events?limit=100")
        .await
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(listed, seen);
    // The same seed draws the same IDs.
    let again = mock(busy_config()).await;
    again.step(Duration::from_secs(3600)).await.unwrap();
    assert_eq!(again.event_timeline(), timeline);
}

/// The keys of a thin event as the API serves it at `v`, in order (T.7).
fn api_keys(v: ApiVersion) -> Vec<&'static str> {
    let mut keys = vec!["id", "object"];
    if v >= ApiVersion::Dahlia {
        keys.push("changes");
    }
    keys.extend(["context", "created", "data", "reason", "related_object"]);
    if v >= ApiVersion::Endive {
        keys.push("snapshot_event");
    }
    keys.extend(["type", "livemode"]);
    keys
}

fn keys(v: &Value) -> Vec<&str> {
    v.as_object().unwrap().keys().map(String::as_str).collect()
}

#[tokio::test]
async fn notification_has_no_object_data() {
    let m = mock(config()).await;
    let cus = create_customer(&m);
    let info = m.event_timeline()[0].clone();
    let thin_id = info.thin_id.clone().unwrap();
    let platform = m.platform();
    let snapshot = json(get(&m, &format!("/v1/events/{}", info.id)).await).await;
    for v in ApiVersion::ALL {
        let headers = [("Stripe-Version", v.as_str())];
        let page = json(get_with(&m, "/v2/core/events", &headers).await).await;
        assert_eq!(
            keys(&page),
            ["data", "next_page_url", "previous_page_url"],
            "{}",
            v.as_str()
        );
        assert_eq!(page["next_page_url"], Value::Null);
        assert_eq!(page["previous_page_url"], Value::Null);
        let ev = &page["data"][0];
        // The list item and the retrieve body have the same shape at a version.
        let one = json(get_with(&m, &format!("/v2/core/events/{thin_id}"), &headers).await).await;
        assert_eq!(&one, ev, "{}", v.as_str());
        assert_eq!(keys(ev), api_keys(v), "{}", v.as_str());
        assert_eq!(ev["id"], thin_id.as_str());
        assert_eq!(ev["object"], "v2.core.event");
        assert_eq!(ev["livemode"], false);
        assert_eq!(ev["context"], platform.as_str());
        // No object data: `data` is null, and so is `changes` where present.
        assert_eq!(ev["data"], Value::Null);
        assert_eq!(
            ev.get("changes").cloned().unwrap_or(Value::Null),
            Value::Null
        );
        assert_eq!(
            ev["related_object"],
            json!({"id": cus, "type": "customer", "url": format!("/v1/customers/{cus}")})
        );
        // The request that caused it is the snapshot event's; it sent no idempotency key.
        assert_eq!(
            ev["reason"],
            json!({"request": {"id": snapshot["request"]["id"], "idempotency_key": ""}, "type": "request"})
        );
        if v >= ApiVersion::Endive {
            assert_eq!(ev["snapshot_event"], info.id.as_str());
        }
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn both_endpoints_answer_at_every_version() {
    for default in ApiVersion::ALL {
        let m = mock(Config::new(7, default)).await;
        create_customer(&m);
        let thin = m.event_timeline()[0].thin_id.clone().unwrap();
        for v in ApiVersion::ALL.map(Some).into_iter().chain([None]) {
            let headers: Vec<(&str, &str)> =
                v.iter().map(|v| ("Stripe-Version", v.as_str())).collect();
            for path in [
                "/v2/core/events".to_string(),
                format!("/v2/core/events/{thin}"),
            ] {
                let r = get_with(&m, &path, &headers).await;
                assert_eq!(
                    r.status(),
                    200,
                    "{path} at {v:?}, default {}",
                    default.as_str()
                );
                let body = json(r).await;
                let ev = if path == "/v2/core/events" {
                    body["data"][0].clone()
                } else {
                    body
                };
                assert_eq!(keys(&ev), api_keys(v.unwrap_or(default)), "{path} at {v:?}");
            }
        }
        // An unsupported version is still refused.
        let r = get_with(&m, "/v2/core/events", &[("Stripe-Version", "2020-01-01")]).await;
        assert_eq!(r.status(), 400);
        assert_eq!(m.validation_failures(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn pages_by_next_page_url_until_null_and_sees_each_event_once() {
    let m = mock(busy_config()).await;
    for _ in 0..3 {
        create_customer(&m);
    }
    m.step(Duration::from_secs(2 * 3600)).await.unwrap();
    let timeline = m.event_timeline();
    assert!(timeline.len() > 30, "{} events", timeline.len());
    let want = thin_order(&timeline);

    let listed: Vec<String> = page_all(&m, "/v2/core/events?limit=7")
        .await
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(listed, want);

    // The first page has no previous page; the second's previous page is the first.
    let first = json(get(&m, "/v2/core/events?limit=7").await).await;
    assert_eq!(first["previous_page_url"], Value::Null);
    assert_eq!(ids(&first), want[..7]);
    let next = first["next_page_url"].as_str().expect("a next page");
    // The observed form: `/v2/core/events?page=page_<token>&limit=<n>` (T.7).
    let token = next
        .strip_prefix("/v2/core/events?page=page_")
        .and_then(|rest| rest.strip_suffix("&limit=7"))
        .unwrap_or_else(|| panic!("{next}"));
    assert!(token.bytes().all(|b| b.is_ascii_alphanumeric()), "{next}");
    let second = json(get(&m, next).await).await;
    assert_eq!(ids(&second), want[7..14]);
    let previous = second["previous_page_url"]
        .as_str()
        .expect("a previous page");
    let back = json(get(&m, previous).await).await;
    assert_eq!(ids(&back), want[..7]);
    // The same request gives the same page URLs.
    let again = json(get(&m, "/v2/core/events?limit=7").await).await;
    assert_eq!(again, first);

    // The page URLs carry the filters.
    let ty = "v1.customer.created";
    let first = json(get(&m, &format!("/v2/core/events?limit=2&types={ty}")).await).await;
    let next = first["next_page_url"].as_str().expect("a next page");
    assert!(next.ends_with(&format!("&limit=2&types={ty}")), "{next}");
    let filtered = page_all(&m, &format!("/v2/core/events?limit=2&types={ty}")).await;
    let want_filtered: Vec<&String> = want
        .iter()
        .filter(|id| {
            timeline
                .iter()
                .find(|e| e.thin_id.as_ref() == Some(*id))
                .unwrap()
                .ty
                == "customer.created"
        })
        .collect();
    assert!(want_filtered.len() > 2, "{}", want_filtered.len());
    let got: Vec<String> = filtered
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(got.iter().collect::<Vec<_>>(), want_filtered);

    // `created` takes RFC 3339 times and compares milliseconds.
    let mid = &timeline[timeline.len() / 2];
    let at = mid.created;
    let got: Vec<String> = page_all(
        &m,
        &format!(
            "/v2/core/events?limit=100&created[gte]={}",
            chrono::DateTime::from_timestamp_millis(at.0)
                .unwrap()
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        ),
    )
    .await
    .iter()
    .map(|e| e["id"].as_str().unwrap().to_string())
    .collect();
    let want_created: Vec<String> = want
        .iter()
        .filter(|id| {
            timeline
                .iter()
                .find(|e| e.thin_id.as_ref() == Some(*id))
                .unwrap()
                .created
                >= at
        })
        .cloned()
        .collect();
    assert_eq!(got, want_created);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// The v2 `invalid_fields` body for one field (T.7).
fn invalid_field(field: &str, message: &str) -> Value {
    json!({"error": {
        "code": "invalid_fields",
        "message": format!("Some fields in the request were invalid: '{field}: {message}'"),
        "invalid_fields": [{"field": field, "message": message}],
    }})
}

#[tokio::test]
async fn limit_out_of_range_is_400() {
    let m = mock(config()).await;
    create_customer(&m);
    let page_token = "Invalid value for page token parameter.";
    let many_types: String = (0..21)
        .map(|i| format!("types={i}"))
        .collect::<Vec<_>>()
        .join("&");
    for (q, field, message) in [
        ("limit=0", "limit", "Value must be greater than 0"),
        ("limit=-1", "limit", "Value must be greater than 0"),
        ("limit=101", "limit", "Value must be at most 100"),
        ("limit=x", "limit", "Value must be an integer"),
        (
            "created[gt]=yesterday",
            "created[gt]",
            "Value must be an RFC 3339 timestamp",
        ),
        ("types[]=", "types", "Value must not be empty"),
        (
            many_types.as_str(),
            "types",
            "At most 20 types may be given",
        ),
        ("page=", "page", page_token),
        ("page=zz", "page", page_token),
        ("page=7b7d", "page", page_token),
        ("page=page_zz", "page", page_token),
        ("page=page_7b7d", "page", page_token),
    ] {
        let r = get(&m, &format!("/v2/core/events?{q}")).await;
        assert_eq!(r.status(), 400, "{q}");
        assert_eq!(json(r).await, invalid_field(field, message), "{q}");
    }
    for q in ["limit=1", "limit=100"] {
        let r = get(&m, &format!("/v2/core/events?{q}")).await;
        assert_eq!(r.status(), 200, "{q}");
    }
    // An unknown parameter keeps its own code; v2 errors have no `type` (G.5).
    let r = get(&m, "/v2/core/events?unknown=1").await;
    assert_eq!(r.status(), 400);
    let body = json(r).await;
    assert_eq!(body["error"]["code"], "parameter_unknown");
    assert!(body["error"].get("type").is_none(), "{body}");
    // An unknown ID is 404 `not_found` (T.7).
    let r = get(&m, "/v2/core/events/evt_test_nothing").await;
    assert_eq!(r.status(), 404);
    assert_eq!(
        json(r).await,
        json!({"error": {"code": "not_found", "message": "No such event: 'evt_test_nothing'"}})
    );
    // A snapshot event's ID is no thin event's.
    let snapshot = m.event_timeline()[0].id.clone();
    let r = get(&m, &format!("/v2/core/events/{snapshot}")).await;
    assert_eq!(r.status(), 404);
}

#[tokio::test]
async fn object_id_filters() {
    let m = mock(config()).await;
    let a = create_customer(&m);
    let b = create_customer(&m);
    let product = create_product(&m, "P");
    let only = |events: &[Value], id: &str| events.iter().all(|e| e["related_object"]["id"] == id);
    let got = page_all(&m, &format!("/v2/core/events?object_id={a}")).await;
    assert_eq!(got.len(), 1);
    assert!(only(&got, &a));
    let got = page_all(&m, &format!("/v2/core/events?object_id={product}")).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["type"], "v1.product.created");
    assert_eq!(
        got[0]["related_object"]["url"],
        format!("/v1/products/{product}")
    );
    let got = page_all(
        &m,
        &format!("/v2/core/events?object_id={b}&types=v1.customer.created"),
    )
    .await;
    assert_eq!(got.len(), 1);
    assert!(only(&got, &b));
    let got = page_all(&m, "/v2/core/events?object_id=cus_nothing").await;
    assert!(got.is_empty());
    // `types` takes exact names, repeated, and no pattern.
    let got = page_all(
        &m,
        "/v2/core/events?types=v1.customer.created&types[]=v1.product.created",
    )
    .await;
    assert_eq!(got.len(), 3);
    let got = page_all(&m, "/v2/core/events?types=v1.customer.*").await;
    assert!(got.is_empty());
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[test]
fn thin_event_types_are_the_declared_types_with_a_twin() {
    let types = thin_event_types();
    let mut sorted = types.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(types, sorted);
    for t in [
        "v1.customer.created",
        "v1.customer.updated",
        "v1.customer.deleted",
        "v1.product.created",
        "v1.product.updated",
        "v1.product.deleted",
        "v1.price.created",
        "v1.price.updated",
    ] {
        assert!(types.iter().any(|x| x == t), "{t} missing from {types:?}");
    }
    assert!(types.iter().all(|t| t.starts_with("v1.")), "{types:?}");
    assert!(!types.iter().any(|t| t == "v1.invoice.upcoming"));
}

#[tokio::test]
async fn repeated_parameters_are_400() {
    let m = mock(config()).await;
    let cus = create_customer(&m);
    create_customer(&m);
    let page = json(get(&m, "/v2/core/events?limit=1").await).await;
    let next = page["next_page_url"].as_str().expect("a next page");
    let token = next
        .strip_prefix("/v2/core/events?page=")
        .and_then(|rest| rest.split('&').next())
        .unwrap();
    for (q, field) in [
        (format!("object_id={cus}&object_id=cus_other"), "object_id"),
        ("limit=5&limit=7".to_string(), "limit"),
        (
            "created[gte]=2026-01-01T00:00:00Z&created[gte]=2026-01-02T00:00:00Z".to_string(),
            "created[gte]",
        ),
        (format!("page={token}&page={token}"), "page"),
    ] {
        let r = get(&m, &format!("/v2/core/events?{q}")).await;
        assert_eq!(r.status(), 400, "{q}");
        assert_eq!(
            json(r).await,
            invalid_field(field, "Value must be given only once"),
            "{q}"
        );
    }
    // `types` repeats: that is its normal form.
    let r = get(
        &m,
        "/v2/core/events?types=v1.customer.created&types=v1.customer.updated",
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_eq!(json(r).await["data"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn unknown_or_snapshot_only_types_match_nothing() {
    let m = mock(config()).await;
    create_customer(&m);
    for ty in [
        "v1.nothing.happened",
        "v1.invoice.upcoming",
        "customer.created",
    ] {
        let r = get(&m, &format!("/v2/core/events?types={ty}")).await;
        assert_eq!(r.status(), 200, "{ty}");
        let page = json(r).await;
        assert_eq!(page["data"], json!([]), "{ty}");
        assert_eq!(page["next_page_url"], Value::Null, "{ty}");
    }
    // Alongside a known type, it does not hide that type's events.
    let got = page_all(
        &m,
        "/v2/core/events?types=v1.nothing.happened&types=v1.customer.created",
    )
    .await;
    assert_eq!(got.len(), 1);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn page_token_naming_no_listed_event_is_400() {
    let m = mock(config()).await;
    create_customer(&m);
    // A well-formed token, in the form the mock issues, whose cursor names no event.
    let token = format!(
        "page_{}",
        hex::encode(br#"{"dir":"After","id":"evt_test_unknown"}"#)
    );
    for q in [format!("page={token}"), format!("page={token}&limit=5")] {
        let r = get(&m, &format!("/v2/core/events?{q}")).await;
        assert_eq!(r.status(), 400, "{q}");
        assert_eq!(
            json(r).await,
            invalid_field("page", "Invalid value for page token parameter."),
            "{q}"
        );
    }
    // The snapshot twin's ID is no thin event either.
    let snapshot = m.event_timeline()[0].id.clone();
    let token = format!(
        "page_{}",
        hex::encode(format!(r#"{{"dir":"Before","id":"{snapshot}"}}"#))
    );
    let r = get(&m, &format!("/v2/core/events?page={token}")).await;
    assert_eq!(r.status(), 400);
}

/// At an account whose default version is older than an event type, a thin event read at a
/// newer `Stripe-Version` names no snapshot event that `/v1/events/{id}` cannot retrieve:
/// `snapshot_event` is left out for an event `/v1/events` does not serve.
#[tokio::test]
async fn snapshot_event_names_only_a_retrievable_event() {
    use ductkit_stripe_mock::{Interval, ObjectType, Recurring};
    let m = mock(Config::new(7, ApiVersion::Acacia)).await;
    let p = m.platform();
    let first = |flow, ty| {
        m.run(&p, flow)
            .unwrap()
            .created
            .into_iter()
            .find(|k: &ductkit_stripe_mock::ObjectKey| k.ty == ty)
            .unwrap()
            .id
    };
    let product = create_product(&m, "Plan");
    let price = first(
        Flow::CreatePrice {
            product,
            unit_amount: 1000,
            currency: "usd".into(),
            recurring: Some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
        ObjectType::Price,
    );
    let customer = create_customer(&m);
    m.run(
        &p,
        Flow::StartSubscription {
            customer,
            items: vec![(price, 1)],
            fail: Some(false),
        },
    )
    .unwrap();
    m.step(Duration::from_secs(60)).await.unwrap();
    let endive = [("Stripe-Version", ApiVersion::Endive.as_str())];
    let list = json(get_with(&m, "/v2/core/events?limit=100", &endive).await).await;
    let items = list["data"].as_array().unwrap();
    assert!(
        items.iter().any(|e| e["type"] == "v1.invoice_payment.paid"),
        "the invoice payment's thin event is listed"
    );
    for e in items {
        let id = e["id"].as_str().unwrap();
        let one = json(get_with(&m, &format!("/v2/core/events/{id}"), &endive).await).await;
        for body in [e, &one] {
            match body["snapshot_event"].as_str() {
                Some(snap) => {
                    let r = get(&m, &format!("/v1/events/{snap}")).await;
                    assert_eq!(r.status(), 200, "{}: {snap}", e["type"]);
                }
                None => {
                    assert!(body.get("snapshot_event").is_none(), "{}", e["type"]);
                    assert_eq!(e["type"], "v1.invoice_payment.paid");
                }
            }
        }
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}
