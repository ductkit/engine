//! Webhook destinations: config, the handle's operations and their views (spec 9.5, 12.3).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::{Receiver, get, get_with, json, mock};
use ductkit_stripe_mock::{
    ApiVersion, Config, DestinationConfig, Distribution, Flow, MockError, MockStripe,
    PayloadFormat, WebhooksConfig,
};
use serde_json::Value;

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

fn snapshot(name: &str, events: &[&str]) -> DestinationConfig {
    DestinationConfig {
        name: name.to_string(),
        url: format!("http://127.0.0.1:9/{name}"),
        payload: PayloadFormat::Snapshot,
        enabled_events: events.iter().map(|e| e.to_string()).collect(),
        secret: "whsec_test".to_string(),
        api_version: None,
        connect: false,
        events_from: Vec::new(),
    }
}

fn thin(name: &str, events: &[&str]) -> DestinationConfig {
    DestinationConfig {
        payload: PayloadFormat::Thin,
        ..snapshot(name, events)
    }
}

fn config_key(r: Result<(), MockError>) -> String {
    match r {
        Err(MockError::Config { key, message }) => {
            assert!(!message.is_empty());
            key
        }
        other => panic!("expected a config error, got {other:?}"),
    }
}

fn ids(list: &Value) -> Vec<String> {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn thin_destination_rejects_patterns() {
    let m = mock(config()).await;
    for bad in ["v1.customer.*", "*", "customer.created", "v1.nope.created"] {
        assert_eq!(
            config_key(m.add_destination(thin("t", &["v1.customer.created", bad]))),
            "enabled_events[1]",
            "{bad}"
        );
    }
    // Exact thin types are taken.
    m.add_destination(thin("t", &["v1.customer.created", "v1.price.updated"]))
        .unwrap();
}

#[tokio::test]
async fn destinations_are_validated() {
    let m = mock(config()).await;
    m.add_destination(snapshot("a", &["*"])).unwrap();
    let cases: Vec<(DestinationConfig, &str)> = vec![
        (snapshot("a", &["*"]), "name"),
        (snapshot("", &["*"]), "name"),
        (
            DestinationConfig {
                url: "not a url".into(),
                ..snapshot("b", &["*"])
            },
            "url",
        ),
        (
            DestinationConfig {
                url: "ftp://127.0.0.1/".into(),
                ..snapshot("b", &["*"])
            },
            "url",
        ),
        (snapshot("b", &[]), "enabled_events"),
        (
            DestinationConfig {
                secret: String::new(),
                ..snapshot("b", &["*"])
            },
            "secret",
        ),
        // Snapshot: exact names of the version's event enum, or `*`.
        (snapshot("b", &["customer.*"]), "enabled_events[0]"),
        (
            snapshot("b", &["customer.created", "nope.created"]),
            "enabled_events[1]",
        ),
        (
            DestinationConfig {
                events_from: vec!["@self".into()],
                ..snapshot("b", &["*"])
            },
            "events_from",
        ),
        (
            DestinationConfig {
                connect: true,
                ..thin("b", &["v1.customer.created"])
            },
            "connect",
        ),
        (
            DestinationConfig {
                events_from: vec!["@everyone".into()],
                ..thin("b", &["v1.customer.created"])
            },
            "events_from[0]",
        ),
        (
            DestinationConfig {
                api_version: Some(ApiVersion::Endive),
                ..thin("b", &["v1.customer.created"])
            },
            "api_version",
        ),
    ];
    for (d, key) in cases {
        let what = format!("{d:?}");
        assert_eq!(config_key(m.add_destination(d)), key, "{what}");
    }
    // A snapshot destination takes event types its version has but the mock never sends.
    m.add_destination(snapshot("b", &["charge.succeeded"]))
        .unwrap();
    m.add_destination(DestinationConfig {
        connect: true,
        ..snapshot("c", &["*"])
    })
    .unwrap();
}

#[tokio::test]
async fn update_and_remove_address_a_destination_by_name() {
    let rx = Receiver::ok().await;
    let m = mock(config()).await;
    let mut d = snapshot("a", &["product.created"]);
    d.url = rx.url("/");
    m.add_destination(d.clone()).unwrap();
    create_customer(&m);
    // Renaming through an update is refused, as is an unknown name.
    let renamed = DestinationConfig {
        name: "b".into(),
        ..d.clone()
    };
    assert_eq!(config_key(m.update_destination("a", renamed)), "name");
    assert_eq!(config_key(m.update_destination("zz", d.clone())), "name");
    assert_eq!(config_key(m.remove_destination("zz")), "name");
    assert_eq!(config_key(m.rotate_secret("zz", "whsec_x".into())), "name");
    assert_eq!(config_key(m.rotate_secret("a", String::new())), "secret");
    // The new enabled events apply to events created after the update.
    m.update_destination(
        "a",
        DestinationConfig {
            enabled_events: vec!["customer.created".into()],
            ..d.clone()
        },
    )
    .unwrap();
    let after = create_customer(&m);
    m.step(Duration::from_secs(1)).await.unwrap();
    let got = rx.requests();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].json()["data"]["object"]["id"], after.as_str());
    // The view shows the update and keeps the ID.
    let list = json(get(&m, "/v1/webhook_endpoints").await).await;
    assert_eq!(list["data"][0]["enabled_events"][0], "customer.created");
}

fn create_customer(m: &MockStripe) -> String {
    m.run(
        &m.platform(),
        Flow::CreateCustomer {
            email: None,
            name: None,
        },
    )
    .unwrap()
    .created[0]
        .id
        .clone()
}

#[tokio::test]
async fn webhook_endpoints_view_lists_snapshot_destinations() {
    let m = mock(config()).await;
    m.add_destination(snapshot("one", &["*"])).unwrap();
    m.step(Duration::from_secs(5)).await.unwrap();
    let mut two = snapshot("two", &["customer.created", "customer.updated"]);
    two.api_version = Some(ApiVersion::Acacia);
    m.add_destination(two).unwrap();
    m.add_destination(snapshot("three", &["*"])).unwrap();
    m.add_destination(thin("four", &["v1.customer.created"]))
        .unwrap();
    let list = json(get(&m, "/v1/webhook_endpoints").await).await;
    assert_eq!(list["object"], "list");
    assert_eq!(list["url"], "/v1/webhook_endpoints");
    assert_eq!(list["has_more"], false);
    let data = list["data"].as_array().unwrap();
    assert_eq!(data.len(), 3, "snapshot destinations only: {list}");
    let urls: Vec<&str> = data.iter().map(|d| d["url"].as_str().unwrap()).collect();
    assert_eq!(
        urls,
        [
            "http://127.0.0.1:9/three",
            "http://127.0.0.1:9/two",
            "http://127.0.0.1:9/one"
        ],
        "newest first"
    );
    for d in data {
        assert_eq!(d["object"], "webhook_endpoint");
        assert!(d["id"].as_str().unwrap().starts_with("we_"), "{d}");
        assert_eq!(d["id"].as_str().unwrap().len(), 27, "{d}");
        assert_eq!(d["status"], "enabled");
        assert_eq!(d["livemode"], false);
        assert!(d.get("secret").is_none(), "the secret is never listed: {d}");
    }
    assert_eq!(data[0]["api_version"], Value::Null);
    assert_eq!(data[1]["api_version"], ApiVersion::Acacia.as_str());
    assert_eq!(
        data[1]["enabled_events"],
        serde_json::json!(["customer.created", "customer.updated"])
    );
    let now = m.now().unix_seconds();
    assert_eq!(data[0]["created"], now);
    assert_eq!(data[2]["created"], now - 5);
    // Paging as every v1 list.
    let all = ids(&list);
    let page = json(get(&m, "/v1/webhook_endpoints?limit=2").await).await;
    assert_eq!(ids(&page), all[..2]);
    assert_eq!(page["has_more"], true);
    let rest = json(
        get(
            &m,
            &format!("/v1/webhook_endpoints?starting_after={}", all[1]),
        )
        .await,
    )
    .await;
    assert_eq!(ids(&rest), all[2..]);
    let r = get(&m, "/v1/webhook_endpoints?starting_after=we_nope").await;
    // 400, not 404 (calibration T.25).
    assert_eq!(r.status(), 400);
    let body = json(r).await;
    assert_eq!(body["error"]["code"], "resource_missing");
    assert_eq!(body["error"]["param"], "starting_after");
    assert_eq!(
        body["error"]["message"],
        "No such webhook endpoint: 'we_nope'"
    );
    let r = get(&m, "/v1/webhook_endpoints?url=x").await;
    assert_eq!(r.status(), 400);
    // Retrieve.
    let one = json(get(&m, &format!("/v1/webhook_endpoints/{}", all[0])).await).await;
    assert_eq!(one, data[0]);
    let r = get(&m, "/v1/webhook_endpoints/we_nope").await;
    assert_eq!(r.status(), 404);
    let body = json(r).await;
    assert_eq!(body["error"]["code"], "resource_missing");
    // Stripe names the object, not `id` (calibration T.25).
    assert_eq!(body["error"]["param"], "webhook_endpoint");
    assert_eq!(
        body["error"]["message"],
        "No such webhook endpoint: 'we_nope'"
    );
    // The same at another version.
    let old = json(
        get_with(
            &m,
            "/v1/webhook_endpoints",
            &[("Stripe-Version", ApiVersion::Acacia.as_str())],
        )
        .await,
    )
    .await;
    assert_eq!(ids(&old), all);
    // A removed destination leaves the list.
    m.remove_destination("three").unwrap();
    let list = json(get(&m, "/v1/webhook_endpoints").await).await;
    assert_eq!(ids(&list), all[1..]);
    assert!(m.validation_failures().is_empty());
}

#[tokio::test]
async fn event_destinations_view_lists_thin_destinations() {
    let m = mock(config()).await;
    m.add_destination(snapshot("snap", &["*"])).unwrap();
    for name in ["a", "b", "c"] {
        m.add_destination(thin(name, &["v1.customer.created"]))
            .unwrap();
    }
    for version in ApiVersion::ALL {
        let r = get_with(
            &m,
            "/v2/core/event_destinations",
            &[("Stripe-Version", version.as_str())],
        )
        .await;
        assert_eq!(r.status(), 200, "{version:?}");
        let list = json(r).await;
        let names: Vec<&str> = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["c", "b", "a"], "thin destinations, newest first");
        assert_eq!(list["previous_page_url"], Value::Null);
        assert_eq!(list["next_page_url"], Value::Null);
    }
    let list = json(get(&m, "/v2/core/event_destinations").await).await;
    let d = &list["data"][0];
    assert_eq!(d["object"], "v2.core.event_destination");
    assert!(d["id"].as_str().unwrap().starts_with("ed_test_"), "{d}");
    assert_eq!(d["event_payload"], "thin");
    assert_eq!(d["type"], "webhook_endpoint");
    assert_eq!(d["status"], "enabled");
    assert_eq!(d["events_from"], serde_json::json!(["self"]));
    assert_eq!(
        d["enabled_events"],
        serde_json::json!(["v1.customer.created"])
    );
    assert_eq!(d["created"], m.now().rfc3339_millis());
    assert!(d.get("snapshot_api_version").is_none(), "{d}");
    assert_eq!(
        d["webhook_endpoint"],
        serde_json::json!({}),
        "url and secret redacted"
    );
    // `include` reveals the URL, never the secret.
    let list = json(
        get(
            &m,
            "/v2/core/event_destinations?include=webhook_endpoint.url",
        )
        .await,
    )
    .await;
    assert_eq!(
        list["data"][0]["webhook_endpoint"],
        serde_json::json!({"url": "http://127.0.0.1:9/c"})
    );
    let r = get(
        &m,
        "/v2/core/event_destinations?include=webhook_endpoint.signing_secret",
    )
    .await;
    assert_eq!(r.status(), 400);
    assert_eq!(json(r).await["error"]["code"], "invalid_fields");
    // Paging by page URL, as the thin events list.
    let page = json(get(&m, "/v2/core/event_destinations?limit=2").await).await;
    assert_eq!(page["data"].as_array().unwrap().len(), 2);
    let next = page["next_page_url"].as_str().unwrap().to_string();
    assert!(
        next.starts_with("/v2/core/event_destinations?page=page_"),
        "{next}"
    );
    let rest = json(get(&m, &next).await).await;
    assert_eq!(rest["data"][0]["name"], "a");
    assert_eq!(rest["next_page_url"], Value::Null);
    assert!(rest["previous_page_url"].is_string());
    let r = get(&m, "/v2/core/event_destinations?limit=0").await;
    assert_eq!(r.status(), 400);
    // Retrieve.
    let id = d["id"].as_str().unwrap();
    let one = json(get(&m, &format!("/v2/core/event_destinations/{id}")).await).await;
    assert_eq!(&one, d);
    let r = get(&m, "/v2/core/event_destinations/ed_test_nope").await;
    assert_eq!(r.status(), 404);
    assert_eq!(json(r).await["error"]["code"], "not_found");
    assert!(m.validation_failures().is_empty());
}

#[tokio::test]
async fn destination_ids_are_reproducible() {
    async fn listed() -> Vec<String> {
        let mut c = config();
        c.destinations.push(snapshot("a", &["*"]));
        let m = mock(c).await;
        m.add_destination(snapshot("b", &["*"])).unwrap();
        ids(&json(get(&m, "/v1/webhook_endpoints").await).await)
    }
    let a = listed().await;
    assert_eq!(a.len(), 2);
    assert_ne!(a[0], a[1]);
    assert_eq!(a, listed().await);
}

#[test]
fn webhooks_and_destinations_load_from_toml() {
    let c = Config::from_toml_str(
        r#"
api_version = "2026-11-18.endive"

[webhooks]
delivery_delay = { Fixed = { ms = 250 } }
response_timeout = "2s"
connect_timeout = "500ms"
retry_schedule = ["1m", "30m"]
max_retry_duration = "1d"

[[destinations]]
name = "snap"
url = "http://127.0.0.1:4000/hook"
payload = "snapshot"
enabled_events = ["*"]
secret = "whsec_a"
api_version = "2025-02-24.acacia"
connect = true

[[destinations]]
name = "thin"
url = "http://127.0.0.1:4000/thin"
payload = "thin"
enabled_events = ["v1.customer.created"]
secret = "whsec_b"
events_from = ["@self", "@accounts"]
"#,
    )
    .unwrap();
    assert_eq!(
        c.webhooks,
        WebhooksConfig {
            delivery_delay: Distribution::Fixed { ms: 250 },
            response_timeout: Duration::from_secs(2),
            connect_timeout: Duration::from_millis(500),
            retry_schedule: vec![Duration::from_secs(60), Duration::from_secs(1800)],
            max_retry_duration: Duration::from_secs(86_400),
            ..WebhooksConfig::default()
        }
    );
    assert_eq!(c.destinations.len(), 2);
    assert_eq!(c.destinations[0].api_version, Some(ApiVersion::Acacia));
    assert!(c.destinations[0].connect);
    assert_eq!(c.destinations[1].payload, PayloadFormat::Thin);
    assert_eq!(c.destinations[1].events_from, ["@self", "@accounts"]);
    // Defaults.
    let d = WebhooksConfig::default();
    assert_eq!(d.delivery_delay, Distribution::Fixed { ms: 0 });
    assert_eq!(d.response_timeout, Duration::from_secs(30));
    assert_eq!(d.connect_timeout, Duration::from_secs(10));
    let m = 60;
    assert_eq!(
        d.retry_schedule,
        [m, 5 * m, 30 * m, 120 * m, 300 * m, 600 * m].map(Duration::from_secs)
    );
    assert_eq!(d.max_retry_duration, Duration::from_secs(3 * 86_400));
}

#[test]
fn bad_webhook_config_names_the_key() {
    let v = "api_version = \"2026-11-18.endive\"\n";
    let key = |s: &str| match Config::from_toml_str(&format!("{v}{s}")) {
        Err(MockError::Config { key, .. }) => key,
        other => panic!("expected a config error for {s}, got {other:?}"),
    };
    assert_eq!(key("[webhooks]\nnope = 1\n"), "webhooks.nope");
    assert_eq!(
        key("[webhooks]\nconnect_timeout = \"0s\"\n"),
        "webhooks.connect_timeout"
    );
    assert_eq!(
        key("[webhooks]\nresponse_timeout = \"soon\"\n"),
        "webhooks.response_timeout"
    );
    assert_eq!(
        key("[webhooks]\nresponse_timeout = \"0s\"\n"),
        "webhooks.response_timeout"
    );
    assert_eq!(
        key("[webhooks]\nretry_schedule = [\"0s\"]\n"),
        "webhooks.retry_schedule[0]"
    );
    let dest = "[[destinations]]\nname = \"a\"\nurl = \"http://127.0.0.1/\"\npayload = \"snapshot\"\nenabled_events = [\"*\"]\nsecret = \"whsec_a\"\n";
    assert_eq!(key(&format!("{dest}nope = 1\n")), "destinations[0].nope");
    assert_eq!(key(&format!("{dest}{dest}")), "destinations[1].name");
    assert_eq!(
        key(&dest.replace("\"*\"", "\"nope.created\"")),
        "destinations[0].enabled_events[0]"
    );
    assert_eq!(
        key(&dest.replace("snapshot", "fat")),
        "destinations[0].payload"
    );
}

#[test]
fn debug_output_hides_the_secret() {
    let d = DestinationConfig {
        secret: "whsec_do_not_print".to_string(),
        ..snapshot("a", &["*"])
    };
    let shown = format!("{d:?}");
    assert!(!shown.contains("whsec_do_not_print"), "{shown}");
    assert!(shown.contains("redacted"), "{shown}");
    let mut c = config();
    c.destinations.push(d);
    assert!(!format!("{c:?}").contains("whsec_do_not_print"));
}

fn created_of(m: &MockStripe, flow: Flow, ty: ductkit_stripe_mock::ObjectType) -> String {
    m.run(&m.platform(), flow)
        .unwrap()
        .created
        .into_iter()
        .find(|k| k.ty == ty)
        .unwrap()
        .id
}

/// A delivery is rendered at the version its destination had when the event was matched
/// to it: a later `api_version` change applies to later events only, and an
/// `invoice_payment.paid` queued at endive is not re-rendered at acacia (which has no
/// invoice payments).
#[tokio::test]
async fn a_version_change_applies_to_later_events_only() {
    use ductkit_stripe_mock::{Interval, ObjectType, Recurring};
    let rx = Receiver::ok().await;
    let m = mock(config()).await;
    let mut d = snapshot("a", &["*"]);
    d.url = rx.url("/");
    m.add_destination(d.clone()).unwrap();
    let product = created_of(
        &m,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    let price = created_of(
        &m,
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
        &m.platform(),
        Flow::StartSubscription {
            customer,
            items: vec![(price, 1)],
            fail: Some(false),
        },
    )
    .unwrap();
    // Every event so far is queued at endive; the destination moves to acacia.
    let before: Vec<String> = common::page_all(&m, "/v1/events")
        .await
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect();
    m.update_destination(
        "a",
        DestinationConfig {
            api_version: Some(ApiVersion::Acacia),
            ..d.clone()
        },
    )
    .unwrap();
    let later = create_customer(&m);
    m.step(Duration::from_secs(60)).await.unwrap();
    let got = rx.requests();
    assert!(
        got.iter()
            .any(|r| r.json()["type"] == "invoice_payment.paid"),
        "the queued invoice payment event is delivered"
    );
    for r in &got {
        let body = r.json();
        let want = if before.iter().any(|id| body["id"] == id.as_str()) {
            ApiVersion::Endive
        } else {
            ApiVersion::Acacia
        };
        assert_eq!(body["api_version"], want.as_str(), "{}", body["type"]);
    }
    assert!(
        got.iter()
            .any(|r| r.json()["data"]["object"]["id"] == later.as_str()),
        "the later event is delivered"
    );
    // The world still answers: the lock was not poisoned.
    assert_eq!(get(&m, "/v1/customers").await.status(), 200);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}
