//! Thin events (API v2): `GET /v2/core/events` and `GET /v2/core/events/{id}` (spec 9.4).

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

#[tokio::test]
async fn notification_has_no_object_data() {
    let m = mock(config()).await;
    let cus = create_customer(&m);
    let info = m.event_timeline()[0].clone();
    let platform = m.platform();
    let page = json(get(&m, "/v2/core/events").await).await;
    let keys = |v: &Value| -> BTreeSet<String> { v.as_object().unwrap().keys().cloned().collect() };
    assert_eq!(
        keys(&page),
        BTreeSet::from(["data", "next_page_url", "previous_page_url"].map(String::from))
    );
    assert_eq!(page["next_page_url"], Value::Null);
    assert_eq!(page["previous_page_url"], Value::Null);
    let ev = &page["data"][0];
    let notification = [
        "id",
        "object",
        "type",
        "created",
        "livemode",
        "context",
        "related_object",
        "reason",
    ];
    assert_eq!(keys(ev), BTreeSet::from(notification.map(String::from)));
    assert_eq!(ev["object"], "v2.core.event");
    assert_eq!(ev["livemode"], false);
    assert_eq!(ev["context"], platform.as_str());
    assert_eq!(
        ev["related_object"],
        json!({"id": cus, "type": "customer", "url": format!("/v1/customers/{cus}")})
    );
    // The request that caused it is the snapshot event's.
    let snapshot = json(get(&m, &format!("/v1/events/{}", info.id)).await).await;
    assert_eq!(ev["reason"]["type"], "request");
    assert_eq!(ev["reason"]["request"]["id"], snapshot["request"]["id"]);
    // The retrieve adds `snapshot_event` and nothing else: no `changes`, no `data`.
    let full = json(
        get(
            &m,
            &format!("/v2/core/events/{}", ev["id"].as_str().unwrap()),
        )
        .await,
    )
    .await;
    let mut want: BTreeSet<String> = notification.map(String::from).into();
    want.insert("snapshot_event".into());
    assert_eq!(keys(&full), want);
    let mut stripped = full.clone();
    stripped.as_object_mut().unwrap().remove("snapshot_event");
    assert_eq!(&stripped, ev);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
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
    assert!(next.starts_with("/v2/core/events?page="), "{next}");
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

    // The page token carries the filters.
    let ty = "v1.customer.created";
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

#[tokio::test]
async fn limit_out_of_range_is_400() {
    let m = mock(config()).await;
    create_customer(&m);
    for q in [
        "limit=0",
        "limit=101",
        "limit=-1",
        "limit=x",
        "created[gt]=yesterday",
        "page=zz",
        "page=7b7d",
        "page=",
        "types[]=",
        "unknown=1",
    ] {
        let r = get(&m, &format!("/v2/core/events?{q}")).await;
        assert_eq!(r.status(), 400, "{q}");
        let body = json(r).await;
        let error = body["error"].as_object().expect("an error");
        // v2 errors carry a code and a message, and no type (G.5).
        assert!(error["code"].is_string(), "{q}: {body}");
        assert!(error["message"].is_string(), "{q}: {body}");
        assert!(!error.contains_key("type"), "{q}: {body}");
    }
    for q in ["limit=1", "limit=100"] {
        let r = get(&m, &format!("/v2/core/events?{q}")).await;
        assert_eq!(r.status(), 200, "{q}");
    }
    // A page token cannot be combined with other parameters.
    create_customer(&m);
    let page = json(get(&m, "/v2/core/events?limit=1").await).await;
    let next = page["next_page_url"].as_str().expect("a next page");
    let r = get(&m, &format!("{next}&limit=5")).await;
    assert_eq!(r.status(), 400);
    // At most 20 types.
    let many: String = (0..21)
        .map(|i| format!("types={i}"))
        .collect::<Vec<_>>()
        .join("&");
    let r = get(&m, &format!("/v2/core/events?{many}")).await;
    assert_eq!(r.status(), 400);
    // An unknown ID is 404 `not_found`, with no type.
    let r = get(&m, "/v2/core/events/evt_test_nothing").await;
    assert_eq!(r.status(), 404);
    let body = json(r).await;
    assert_eq!(body["error"]["code"], "not_found");
    assert!(body["error"].get("type").is_none(), "{body}");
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

#[tokio::test]
async fn thin_events_are_served_whatever_v2_version_and_not_at_acacia() {
    let m = mock(Config::new(7, ApiVersion::Dahlia)).await;
    create_customer(&m);
    let mut bodies = Vec::new();
    for v in [None, Some(ApiVersion::Dahlia), Some(ApiVersion::Endive)] {
        let headers: Vec<(&str, &str)> = v.iter().map(|v| ("Stripe-Version", v.as_str())).collect();
        let r = get_with(&m, "/v2/core/events", &headers).await;
        assert_eq!(r.status(), 200, "{v:?}");
        bodies.push(json(r).await);
    }
    assert!(bodies.windows(2).all(|w| w[0] == w[1]));
    assert_eq!(bodies[0]["data"].as_array().unwrap().len(), 1);
    // The acacia spec has no `/v2/` paths: 404 in the v2 envelope.
    let thin = m.event_timeline()[0].thin_id.clone().unwrap();
    for path in [
        "/v2/core/events".to_string(),
        format!("/v2/core/events/{thin}"),
    ] {
        let r = get_with(
            &m,
            &path,
            &[("Stripe-Version", ApiVersion::Acacia.as_str())],
        )
        .await;
        assert_eq!(r.status(), 404, "{path}");
        let body = json(r).await;
        assert_eq!(body["error"]["code"], "not_found", "{body}");
        assert!(body["error"].get("type").is_none(), "{body}");
    }
    // An account pinned at acacia has none either.
    let m = mock(Config::new(7, ApiVersion::Acacia)).await;
    create_customer(&m);
    let r = get(&m, "/v2/core/events").await;
    assert_eq!(r.status(), 404);
    // `/v1/` errors keep their envelope.
    let r = get(&m, "/v1/events/evt_nothing").await;
    assert_eq!(json(r).await["error"]["type"], "invalid_request_error");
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
