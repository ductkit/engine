//! Connect as scopes (spec 5.2, 9.2): each connected account is a scope with its own
//! objects and events, selected by `Stripe-Account` or `Stripe-Context`; the platform
//! lists and retrieves the accounts; `account.application.*` announce connects and
//! disconnects; webhook destinations take connected accounts' events when asked to.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use common::{Receiver, get, get_with, json, mock, page_all};
use ductkit_stripe_mock::{
    AccountId, AccountInfo, ApiVersion, Config, DestinationConfig, Flow, FlowError, Interval,
    MockError, MockStripe, ObjectKey, ObjectType, PayloadFormat, Rates, Recurring, TruthState,
};
use serde_json::Value;

const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(24 * 3600);

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

fn assert_valid(m: &MockStripe) {
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// Creates a customer in `scope`; its ID.
fn customer_in(m: &MockStripe, scope: &AccountId, name: &str) -> String {
    created(
        m,
        scope,
        Flow::CreateCustomer {
            email: None,
            name: Some(name.to_string()),
        },
        ObjectType::Customer,
    )
}

fn created(m: &MockStripe, scope: &AccountId, flow: Flow, ty: ObjectType) -> String {
    m.run(scope, flow)
        .expect("the flow runs")
        .created
        .into_iter()
        .find(|k| k.ty == ty)
        .expect("the flow created the object")
        .id
}

/// A paid monthly subscription in `scope`, started now; its ID.
fn subscription_in(m: &MockStripe, scope: &AccountId) -> String {
    let product = created(
        m,
        scope,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    let price = created(
        m,
        scope,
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
    let customer = customer_in(m, scope, "Sub");
    created(
        m,
        scope,
        Flow::StartSubscription {
            customer,
            items: vec![(price, 1)],
            fail: Some(false),
        },
        ObjectType::Subscription,
    )
}

fn ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

fn error_of(body: &Value) -> &Value {
    body.get("error")
        .unwrap_or_else(|| panic!("no error: {body}"))
}

/// `context` of a connected account's events, as listed (D.6).
fn path(m: &MockStripe, acct: &AccountId) -> String {
    format!("{}/{}", m.platform().as_str(), acct.as_str())
}

/// Every item of the list at `path` in a scope selected by `headers`.
async fn page_all_with(m: &MockStripe, path: &str, headers: &[(&str, &str)]) -> Vec<Value> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let mut all: Vec<Value> = Vec::new();
    let mut url = path.to_string();
    loop {
        let resp = get_with(m, &url, headers).await;
        assert_eq!(resp.status(), 200, "GET {url} {headers:?}");
        let page = json(resp).await;
        let data = page["data"].as_array().expect("data").clone();
        let more = page["has_more"] == true;
        all.extend(data);
        if !more {
            return all;
        }
        let last = all.last().unwrap()["id"].as_str().unwrap().to_string();
        url = format!("{path}{sep}starting_after={last}");
    }
}

/// Every thin event in the scope selected by `headers`.
async fn thin_events(m: &MockStripe, headers: &[(&str, &str)]) -> Vec<Value> {
    let mut all = Vec::new();
    let mut url = "/v2/core/events?limit=100".to_string();
    loop {
        let resp = get_with(m, &url, headers).await;
        assert_eq!(resp.status(), 200, "GET {url} {headers:?}");
        let page = json(resp).await;
        all.extend(page["data"].as_array().unwrap().iter().cloned());
        match page["next_page_url"].as_str() {
            Some(next) => url = next.to_string(),
            None => return all,
        }
    }
}

/// The 403 `account_invalid` error for `id`, in the `/v1/` envelope.
fn assert_account_invalid(status: u16, body: &Value, id: &str) {
    assert_eq!(error_of(body)["type"], "api_error", "{body}");
    assert_account_invalid_v2(status, body, id);
}

/// The same in the `/v2/` envelope, which has no `type` (G.5).
fn assert_account_invalid_v2(status: u16, body: &Value, id: &str) {
    assert_eq!(status, 403, "{body}");
    let e = error_of(body);
    assert_eq!(e["code"], "account_invalid");
    assert_eq!(
        e["message"],
        format!(
            "The provided key does not have access to account '{id}' (or that account does \
             not exist). Application access may have been revoked."
        )
    );
}

fn snapshot(name: &str, url: String, connect: bool) -> DestinationConfig {
    DestinationConfig {
        name: name.to_string(),
        url,
        payload: PayloadFormat::Snapshot,
        enabled_events: vec!["*".to_string()],
        secret: "whsec_test".to_string(),
        api_version: None,
        connect,
        events_from: Vec::new(),
    }
}

fn thin(name: &str, url: String, from: &[&str]) -> DestinationConfig {
    DestinationConfig {
        payload: PayloadFormat::Thin,
        enabled_events: vec![
            "v1.customer.created".to_string(),
            "v1.customer.updated".to_string(),
        ],
        events_from: from.iter().map(|f| f.to_string()).collect(),
        ..snapshot(name, url, false)
    }
}

#[tokio::test]
async fn objects_lists_and_events_are_scoped() {
    let m = mock(config()).await;
    let a = m.connect_account();
    let b = m.connect_account();
    let cus = customer_in(&m, &a, "In A");
    let mine = customer_in(&m, &m.platform(), "Platform's");
    let path_cus = format!("/v1/customers/{cus}");

    // 404 from the platform and from B, 200 in A.
    for headers in [vec![], vec![("Stripe-Account", b.as_str())]] {
        let r = get_with(&m, &path_cus, &headers).await;
        assert_eq!(r.status(), 404, "{headers:?}");
        assert_eq!(error_of(&json(r).await)["code"], "resource_missing");
    }
    let r = get_with(&m, &path_cus, &[("Stripe-Account", a.as_str())]).await;
    assert_eq!(r.status(), 200);
    assert_eq!(json(r).await["id"], cus.as_str());

    // Listed only under A.
    assert_eq!(
        ids(&page_all(&m, "/v1/customers").await),
        std::slice::from_ref(&mine)
    );
    let in_a = page_all_with(&m, "/v1/customers", &[("Stripe-Account", a.as_str())]).await;
    assert_eq!(ids(&in_a), std::slice::from_ref(&cus));
    let in_b = page_all_with(&m, "/v1/customers", &[("Stripe-Account", b.as_str())]).await;
    assert!(in_b.is_empty());

    // Events too, both ways (E.5).
    let events_a = page_all_with(&m, "/v1/events", &[("Stripe-Account", a.as_str())]).await;
    let types: Vec<&str> = events_a
        .iter()
        .map(|e| e["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        ["customer.created", "account.application.authorized"]
    );
    let platform_events = page_all(&m, "/v1/events").await;
    assert_eq!(platform_events.len(), 1);
    let theirs = events_a[0]["id"].as_str().unwrap();
    let own = platform_events[0]["id"].as_str().unwrap();
    for (id, headers) in [
        (theirs, vec![]),
        (theirs, vec![("Stripe-Account", b.as_str())]),
        (own, vec![("Stripe-Account", a.as_str())]),
    ] {
        let r = get_with(&m, &format!("/v1/events/{id}"), &headers).await;
        assert_eq!(r.status(), 404, "{id} {headers:?}");
    }
    let thin_a = thin_events(&m, &[("Stripe-Context", a.as_str())]).await;
    assert_eq!(thin_a.len(), 1, "the application event has no thin twin");
    let thin_id = thin_a[0]["id"].as_str().unwrap();
    let r = get(&m, &format!("/v2/core/events/{thin_id}")).await;
    assert_eq!(r.status(), 404);
    let r = get_with(
        &m,
        &format!("/v2/core/events/{thin_id}"),
        &[("Stripe-Context", a.as_str())],
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_valid(&m);
}

#[tokio::test]
async fn either_header_selects_the_scope_on_v1() {
    let m = mock(config()).await;
    let a = m.connect_account();
    let b = m.connect_account();
    let cus = customer_in(&m, &a, "In A");
    let url = format!("/v1/customers/{cus}");
    for headers in [
        vec![("Stripe-Account", a.as_str())],
        vec![("Stripe-Context", a.as_str())],
        // The path form a connected event's context carries.
        vec![("Stripe-Context", path(&m, &a).leak() as &str)],
        // Both, the same.
        vec![
            ("Stripe-Account", a.as_str()),
            ("Stripe-Context", a.as_str()),
        ],
        // Both, different: Stripe-Account wins (assumed; G.1 saw no error).
        vec![
            ("Stripe-Account", a.as_str()),
            ("Stripe-Context", b.as_str()),
        ],
        // An empty value is absent.
        vec![("Stripe-Account", a.as_str()), ("Stripe-Context", "")],
        vec![("Stripe-Account", ""), ("Stripe-Context", a.as_str())],
    ] {
        let r = get_with(&m, &url, &headers).await;
        assert_eq!(r.status(), 200, "{headers:?}");
    }
    for headers in [
        vec![
            ("Stripe-Account", b.as_str()),
            ("Stripe-Context", a.as_str()),
        ],
        vec![("Stripe-Account", "")],
        vec![("Stripe-Context", "")],
    ] {
        let r = get_with(&m, &url, &headers).await;
        assert_eq!(r.status(), 404, "{headers:?}");
    }
    // The platform's own ID selects the platform.
    let mine = customer_in(&m, &m.platform(), "Platform's");
    let platform = m.platform();
    for h in ["Stripe-Account", "Stripe-Context"] {
        let r = get_with(
            &m,
            &format!("/v1/customers/{mine}"),
            &[(h, platform.as_str())],
        )
        .await;
        assert_eq!(r.status(), 200, "{h}");
    }
    assert_valid(&m);
}

#[tokio::test]
async fn only_context_selects_on_v2() {
    let m = mock(config()).await;
    let a = m.connect_account();
    customer_in(&m, &a, "In A");
    customer_in(&m, &m.platform(), "Platform's");
    let types = |events: &[Value]| -> Vec<String> {
        events
            .iter()
            .map(|e| e["type"].as_str().unwrap().to_string())
            .collect()
    };
    let platform = types(&thin_events(&m, &[]).await);
    assert_eq!(platform, ["v1.customer.created"]);
    let in_a = thin_events(&m, &[("Stripe-Context", a.as_str())]).await;
    assert_eq!(types(&in_a), ["v1.customer.created"]);
    assert_ne!(in_a, thin_events(&m, &[]).await);
    // Stripe-Account is ignored on /v2/ (G.1), whether alone or with a context.
    assert_eq!(
        thin_events(&m, &[("Stripe-Account", a.as_str())]).await,
        thin_events(&m, &[]).await
    );
    let bogus = "acct_0000000000000000";
    assert_eq!(
        thin_events(&m, &[("Stripe-Account", bogus)]).await,
        thin_events(&m, &[]).await
    );
    assert_eq!(
        thin_events(
            &m,
            &[("Stripe-Account", bogus), ("Stripe-Context", a.as_str())]
        )
        .await,
        in_a
    );
    assert_valid(&m);
}

#[tokio::test]
async fn unknown_and_disconnected_accounts_are_account_invalid_403() {
    let m = mock(config()).await;
    let gone = m.connect_account();
    let cus = customer_in(&m, &gone, "Gone");
    m.disconnect_account(&gone).unwrap();
    let paths = [
        "/v1/customers".to_string(),
        format!("/v1/customers/{cus}"),
        "/v1/events".to_string(),
        "/v1/account".to_string(),
        // An unknown path in a bad scope: the scope is judged first.
        "/v1/nothing_here".to_string(),
    ];
    for id in ["acct_0000000000000000", gone.as_str(), "not_an_account"] {
        for p in &paths {
            for h in ["Stripe-Account", "Stripe-Context"] {
                let r = get_with(&m, p, &[(h, id)]).await;
                let status = r.status().as_u16();
                assert_account_invalid(status, &json(r).await, id);
            }
        }
        for p in ["/v2/core/events", "/v2/core/events/evt_test_x"] {
            let r = get_with(&m, p, &[("Stripe-Context", id)]).await;
            let status = r.status().as_u16();
            let body = json(r).await;
            assert_account_invalid_v2(status, &body, id);
            assert!(error_of(&body).get("type").is_none(), "{body}");
        }
    }
    // A context path whose platform is not this one names no account of this platform.
    let foreign = format!("acct_1111111111111111/{}", gone.as_str());
    let r = get_with(&m, "/v1/customers", &[("Stripe-Context", &foreign)]).await;
    let status = r.status().as_u16();
    assert_account_invalid(status, &json(r).await, &foreign);

    // The gate's order: method, key, version, scope, path.
    let bad = [("Stripe-Account", "acct_0000000000000000")];
    let r = common::send(&m, reqwest::Method::POST, "/v1/customers", &bad).await;
    assert_eq!(r.status(), 400, "the method is judged before the scope");
    let body = json(r).await;
    assert!(
        error_of(&body)["message"]
            .as_str()
            .unwrap()
            .contains("read-only"),
        "{body}"
    );
    let r = get_with(
        &m,
        "/v1/customers",
        &[bad[0], ("Authorization", "Bearer sk_test_wrong")],
    )
    .await;
    assert_eq!(r.status(), 401, "the key is judged before the scope");
    let r = get_with(
        &m,
        "/v1/customers",
        &[bad[0], ("Stripe-Version", "2020-01-01")],
    )
    .await;
    assert_eq!(r.status(), 400, "the version is judged before the scope");
    let r = get_with(&m, "/v1/nothing_here", &bad).await;
    assert_eq!(r.status(), 403, "the scope is judged before the path");
    assert_valid(&m);
}

#[tokio::test]
async fn accounts_endpoints_refuse_scope_headers() {
    let m = mock(config()).await;
    let a = m.connect_account();
    let b = m.connect_account();
    for p in [
        "/v1/accounts".to_string(),
        format!("/v1/accounts/{}", b.as_str()),
        format!("/v1/accounts/{}", a.as_str()),
    ] {
        for h in ["Stripe-Account", "Stripe-Context"] {
            let r = get_with(&m, &p, &[(h, a.as_str())]).await;
            assert_eq!(r.status(), 400, "{p} {h}");
            let body = json(r).await;
            let e = error_of(&body);
            assert_eq!(e["type"], "invalid_request_error");
            assert_eq!(
                e["message"],
                "Accounts endpoints must be called by the platform."
            );
        }
    }
    // The platform lists and retrieves them.
    let listed = page_all(&m, "/v1/accounts").await;
    assert_eq!(ids(&listed), [b.as_str(), a.as_str()]);
    for acct in [&a, &b] {
        let r = get(&m, &format!("/v1/accounts/{}", acct.as_str())).await;
        assert_eq!(r.status(), 200);
        let body = json(r).await;
        assert_eq!(body["id"], acct.as_str());
        assert_eq!(body["object"], "account");
        assert_eq!(body["type"], "standard");
    }
    // A disconnected account leaves the list, and its retrieve is account_invalid (I.5).
    m.disconnect_account(&a).unwrap();
    assert_eq!(ids(&page_all(&m, "/v1/accounts").await), [b.as_str()]);
    let r = get(&m, &format!("/v1/accounts/{}", a.as_str())).await;
    let status = r.status().as_u16();
    assert_account_invalid(status, &json(r).await, a.as_str());
    let r = get(&m, "/v1/accounts/acct_0000000000000000").await;
    let status = r.status().as_u16();
    assert_account_invalid(status, &json(r).await, "acct_0000000000000000");

    // Webhook endpoints and event destinations are the platform's.
    let r = get_with(
        &m,
        "/v1/webhook_endpoints",
        &[("Stripe-Account", b.as_str())],
    )
    .await;
    assert_eq!(r.status(), 400);
    let r = get_with(
        &m,
        "/v2/core/event_destinations",
        &[("Stripe-Context", b.as_str())],
    )
    .await;
    assert_eq!(r.status(), 400);
    assert_valid(&m);
}

#[tokio::test]
async fn v1_account_returns_the_calling_scope() {
    let m = mock(config()).await;
    let a = m.connect_account();
    let platform = m.platform();
    for v in ApiVersion::ALL {
        let r = get_with(&m, "/v1/account", &[("Stripe-Version", v.as_str())]).await;
        assert_eq!(r.status(), 200);
        let own = json(r).await;
        assert_eq!(own["id"], platform.as_str());
        assert_eq!(own["object"], "account");
        assert_eq!(own["type"], "standard");
        assert_eq!(own["created"], m.now().unix_seconds());
        let r = get_with(
            &m,
            "/v1/account",
            &[
                ("Stripe-Version", v.as_str()),
                ("Stripe-Account", a.as_str()),
            ],
        )
        .await;
        assert_eq!(r.status(), 200);
        let theirs = json(r).await;
        assert_eq!(theirs["id"], a.as_str());
        // The same body the platform retrieves.
        let r = get_with(
            &m,
            &format!("/v1/accounts/{}", a.as_str()),
            &[("Stripe-Version", v.as_str())],
        )
        .await;
        assert_eq!(json(r).await, theirs);
    }
    assert_valid(&m);
}

#[tokio::test]
async fn connect_and_disconnect_emit_application_events_in_the_account_scope() {
    let rx = Receiver::ok().await;
    let m = mock(config()).await;
    m.add_destination(snapshot("snap", rx.url("/snap"), true))
        .unwrap();
    let a = m.connect_account();
    let headers = [("Stripe-Account", a.as_str())];
    let events = page_all_with(&m, "/v1/events", &headers).await;
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev["type"], "account.application.authorized");
    assert_eq!(ev["account"], a.as_str());
    assert_eq!(ev["context"], path(&m, &a));
    assert_eq!(ev["data"]["object"]["object"], "application");
    assert_eq!(ev["data"]["object"]["id"], "ca_MockPlatformApplication");
    assert_eq!(ev["data"]["object"]["name"], "Mock platform");
    // No thin twin, and nothing in the platform's scope.
    assert!(
        thin_events(&m, &[("Stripe-Context", a.as_str())])
            .await
            .is_empty()
    );
    assert!(page_all(&m, "/v1/events").await.is_empty());
    let info = m.event_timeline();
    assert_eq!(info.len(), 1);
    assert_eq!(info[0].thin_id, None);
    assert_eq!(info[0].scope, a);
    assert_eq!(info[0].object, None);

    // The disconnect's event is delivered; the scope itself is closed.
    m.disconnect_account(&a).unwrap();
    m.step(Duration::from_secs(1)).await.unwrap();
    let got: Vec<Value> = rx.requests().iter().map(|r| r.json()).collect();
    let types: Vec<&str> = got.iter().map(|b| b["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        [
            "account.application.authorized",
            "account.application.deauthorized"
        ]
    );
    let de = &got[1];
    assert_eq!(de["account"], a.as_str());
    assert_eq!(de["data"]["object"]["object"], "application");
    let timeline = m.event_timeline();
    assert_eq!(timeline[1].ty, "account.application.deauthorized");
    assert_eq!(timeline[1].thin_id, None);
    let r = get_with(&m, "/v1/events", &headers).await;
    assert_eq!(r.status(), 403);
    assert_valid(&m);
}

#[tokio::test]
async fn connected_events_carry_account_and_context_path() {
    // `/v1/events` renders at the config's version (D.5): a mock per version.
    for v in ApiVersion::ALL {
        let m = mock(Config::new(7, v)).await;
        let a = m.connect_account();
        let cus = customer_in(&m, &a, "In A");
        let headers = [("Stripe-Account", a.as_str())];
        let events = page_all_with(&m, "/v1/events", &headers).await;
        assert_eq!(events.len(), 2);
        for ev in &events {
            assert_eq!(ev["account"], a.as_str(), "{}", v.as_str());
            // `context` arrived after acacia (as for the platform's events).
            if v == ApiVersion::Acacia {
                assert!(ev.get("context").is_none(), "{ev}");
            } else {
                assert_eq!(ev["context"], path(&m, &a), "{}", v.as_str());
            }
        }
        assert_eq!(events[0]["data"]["object"]["id"], cus.as_str());
        assert_valid(&m);
    }
    let m = mock(config()).await;
    let a = m.connect_account();
    let cus = customer_in(&m, &a, "In A");
    let thin = thin_events(&m, &[("Stripe-Context", a.as_str())]).await;
    assert_eq!(thin.len(), 1);
    assert_eq!(thin[0]["context"], path(&m, &a));
    assert_eq!(thin[0]["related_object"]["id"], cus.as_str());
    // The platform's own events carry no account (T.4).
    customer_in(&m, &m.platform(), "Platform's");
    let own = page_all(&m, "/v1/events").await;
    assert!(own[0].get("account").is_none(), "{}", own[0]);
    assert_eq!(own[0]["context"], m.platform().as_str());
    assert_valid(&m);
}

#[tokio::test]
async fn thin_delivery_context_is_the_bare_id() {
    let rx = Receiver::ok().await;
    let m = mock(config()).await;
    m.add_destination(thin("both", rx.url("/both"), &["@self", "@accounts"]))
        .unwrap();
    let a = m.connect_account();
    let in_a = customer_in(&m, &a, "In A");
    let mine = customer_in(&m, &m.platform(), "Platform's");
    m.step(Duration::from_secs(1)).await.unwrap();
    let got: Vec<Value> = rx.requests().iter().map(|r| r.json()).collect();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0]["related_object"]["id"], in_a.as_str());
    assert_eq!(got[0]["context"], a.as_str());
    assert_eq!(got[1]["related_object"]["id"], mine.as_str());
    assert_eq!(got[1]["context"], m.platform().as_str());
    // Listed, the same thin event's context is the path.
    let listed = thin_events(&m, &[("Stripe-Context", a.as_str())]).await;
    assert_eq!(listed[0]["id"], got[0]["id"]);
    assert_eq!(listed[0]["context"], path(&m, &a));
    assert_valid(&m);
}

#[tokio::test]
async fn disconnect_drops_tasks_and_keeps_truth() {
    let m = mock(config()).await;
    let a = m.connect_account();
    let sub = subscription_in(&m, &a);
    let mine = subscription_in(&m, &m.platform());
    let before = m.state(ApiVersion::Endive);
    let in_a: Vec<&ObjectKey> = before.keys().filter(|k| k.scope == a).collect();
    assert!(in_a.len() > 3);
    m.disconnect_account(&a).unwrap();
    m.step(40 * DAY).await.unwrap();
    let renewals: Vec<_> = m
        .steps_taken()
        .into_iter()
        .filter(|s| s.flow == "renew_subscription")
        .collect();
    assert!(!renewals.is_empty(), "the platform's {mine} renews");
    assert!(
        renewals.iter().all(|s| s.scope == m.platform()),
        "{sub} renewed after its account disconnected"
    );
    let after = m.state(ApiVersion::Endive);
    for k in in_a {
        assert_eq!(after.get(k), before.get(k), "{k:?}");
    }
    let account = ObjectKey {
        scope: m.platform(),
        ty: ObjectType::Account,
        id: a.as_str().to_string(),
    };
    assert!(matches!(before.get(&account), Some(TruthState::Live(_))));
    assert_eq!(after.get(&account), Some(&TruthState::Deleted));
    assert_valid(&m);
}

#[tokio::test]
async fn connect_true_destination_receives_account_events() {
    let rx = Receiver::ok().await;
    let m = mock(config()).await;
    m.add_destination(snapshot("connect", rx.url("/connect"), true))
        .unwrap();
    m.add_destination(snapshot("own", rx.url("/own"), false))
        .unwrap();
    m.add_destination(thin("thin_own", rx.url("/thin_own"), &[]))
        .unwrap();
    m.add_destination(thin(
        "thin_accounts",
        rx.url("/thin_accounts"),
        &["@accounts"],
    ))
    .unwrap();
    let a = m.connect_account();
    customer_in(&m, &a, "In A");
    customer_in(&m, &m.platform(), "Platform's");
    m.step(Duration::from_secs(1)).await.unwrap();
    let mut by_path: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in rx.requests() {
        let body = r.json();
        let scope = body
            .get("account")
            .and_then(Value::as_str)
            .or(body.get("context").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        by_path.entry(r.path.clone()).or_default().push(format!(
            "{} {}",
            body["type"].as_str().unwrap(),
            scope
        ));
    }
    let p = m.platform();
    let (a, p) = (a.as_str(), p.as_str());
    let expect: BTreeMap<String, Vec<String>> = [
        (
            "/connect",
            vec![
                format!("account.application.authorized {a}"),
                format!("customer.created {a}"),
                format!("customer.created {p}"),
            ],
        ),
        ("/own", vec![format!("customer.created {p}")]),
        ("/thin_own", vec![format!("v1.customer.created {p}")]),
        ("/thin_accounts", vec![format!("v1.customer.created {a}")]),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(by_path, expect);
    assert_valid(&m);
}

/// A thin destination with `@accounts` shows it as `other_accounts` (F.2); every
/// destination view is the platform's.
#[tokio::test]
async fn destination_views_show_connected_events_from() {
    let m = mock(config()).await;
    m.add_destination(thin(
        "t",
        "http://127.0.0.1:9/t".into(),
        &["@self", "@accounts"],
    ))
    .unwrap();
    let list = page_all(&m, "/v2/core/event_destinations").await;
    let r = json(get(&m, "/v2/core/event_destinations").await).await;
    assert_eq!(list.len(), 1, "{r}");
    assert_eq!(
        list[0]["events_from"],
        serde_json::json!(["self", "other_accounts"])
    );
}

/// Three accounts at the start, more connecting, some disconnecting: one seed gives one
/// world across every scope.
#[tokio::test]
async fn same_seed_same_truth_with_three_accounts() {
    let c = || {
        let mut c = config();
        c.accounts.initial = 3;
        c.accounts.connect_rate = 2.0;
        c.accounts.disconnect_rate = 1.0;
        c.rates.create_customer = 10.0;
        c.rates.update_customer = 4.0;
        c.rates.create_product = 2.0;
        c
    };
    let a = mock(c()).await;
    let b = mock(c()).await;
    a.step(2 * DAY).await.unwrap();
    b.step(2 * DAY).await.unwrap();
    let accounts = a.accounts();
    assert!(accounts.len() > 4, "{accounts:?}");
    assert_eq!(accounts.iter().filter(|x| x.is_platform).count(), 1);
    assert!(accounts[0].is_platform && accounts[0].connected);
    assert!(accounts.iter().any(|x| !x.connected));
    assert_eq!(a.accounts(), b.accounts());
    assert_eq!(a.state(ApiVersion::Endive), b.state(ApiVersion::Endive));
    assert_eq!(a.event_timeline(), b.event_timeline());
    assert_eq!(a.steps_taken(), b.steps_taken());
    let scopes: BTreeSet<&AccountId> = a
        .state(ApiVersion::Endive)
        .keys()
        .map(|k| k.scope.clone())
        .collect::<BTreeSet<_>>()
        .iter()
        .map(|s| accounts.iter().find(|x| &x.id == s).map(|x| &x.id).unwrap())
        .collect();
    assert_eq!(scopes.len(), accounts.len());
    assert_valid(&a);
}

#[tokio::test]
async fn handle_refuses_bad_disconnects_and_lists_accounts() {
    let m = mock(config()).await;
    let platform = m.platform();
    assert_eq!(
        m.accounts(),
        [AccountInfo {
            id: platform.clone(),
            connected: true,
            is_platform: true
        }]
    );
    let a = m.connect_account();
    m.disconnect_account(&a).unwrap();
    for (id, want) in [
        (platform.clone(), "refused"),
        (
            AccountId::parse("acct_0000000000000000").unwrap(),
            "unknown",
        ),
        (a.clone(), "disconnected"),
    ] {
        match (m.disconnect_account(&id), want) {
            (Err(MockError::Flow(FlowError::Refused(_))), "refused")
            | (Err(MockError::Flow(FlowError::UnknownScope(_))), "unknown")
            | (Err(MockError::Flow(FlowError::Disconnected(_))), "disconnected") => {}
            (other, _) => panic!("{id:?}: {other:?}"),
        }
    }
    let b = m.connect_account();
    assert_ne!(a, b, "a reconnect is a new account");
    assert_eq!(
        m.accounts(),
        [
            AccountInfo {
                id: platform,
                connected: true,
                is_platform: true
            },
            AccountInfo {
                id: a,
                connected: false,
                is_platform: false
            },
            AccountInfo {
                id: b,
                connected: true,
                is_platform: false
            },
        ]
    );
}

#[test]
fn accounts_config_loads_from_toml_and_is_checked() {
    let c = Config::from_toml_str(
        r#"
api_version = "2026-11-18.endive"
[accounts]
platform_account = "acct_1Platform0000001"
initial = 2
connect_rate = 0.5
disconnect_rate = 0.25
"#,
    )
    .unwrap();
    assert_eq!(
        c.accounts.platform_account.as_str(),
        "acct_1Platform0000001"
    );
    assert_eq!(c.accounts.initial, 2);
    assert_eq!(c.accounts.connect_rate, 0.5);
    assert_eq!(c.accounts.disconnect_rate, 0.25);
    let default = Config::from_toml_str(r#"api_version = "2026-11-18.endive""#).unwrap();
    assert_eq!(
        default.accounts.platform_account.as_str(),
        "acct_1PlatformMock000"
    );
    assert_eq!(default.accounts.initial, 0);
    for (toml, key) in [
        (
            "platform_account = \"acct_short\"",
            "accounts.platform_account",
        ),
        ("connect_rate = -1.0", "accounts.connect_rate"),
        ("disconnect_rate = nan", "accounts.disconnect_rate"),
        ("nope = 1", "accounts.nope"),
    ] {
        let text = format!("api_version = \"2026-11-18.endive\"\n[accounts]\n{toml}\n");
        match Config::from_toml_str(&text).and_then(|c| c.validate().map(|()| c)) {
            Err(MockError::Config { key: k, .. }) => assert_eq!(k, key, "{toml}"),
            other => panic!("{toml}: {other:?}"),
        }
    }
}

/// Three accounts with every lane on: no ID of one scope is retrievable, listed,
/// expandable or present in an event, thin event or webhook body of another scope, and IDs
/// never collide across scopes.
#[tokio::test]
async fn nothing_leaks_across_scopes() {
    let rx = Receiver::ok().await;
    let mut c = config();
    c.accounts.initial = 3;
    c.rates = Rates {
        create_customer: 4.0,
        update_customer: 1.0,
        delete_customer: 0.5,
        create_product: 2.0,
        update_product: 1.0,
        archive_product: 0.5,
        delete_product: 0.5,
        create_price: 3.0,
        update_price: 1.0,
        archive_price: 0.5,
        start_subscription: 2.0,
        cancel_subscription: 0.5,
        update_subscription: 1.0,
        one_off_invoice: 1.0,
        update_invoice: 1.0,
        create_invoice_item: 1.0,
        delete_invoice_item: 0.5,
        one_off_payment: 2.0,
        refund: 1.0,
        detach_payment_method: 0.5,
        checkout: 2.0,
        ..Rates::default()
    };
    let m = mock(c).await;
    m.add_destination(snapshot("snap", rx.url("/snap"), true))
        .unwrap();
    let mut t = thin("thin", rx.url("/thin"), &["@self", "@accounts"]);
    t.enabled_events = ductkit_stripe_mock::thin_event_types();
    m.add_destination(t).unwrap();
    m.step(3 * HOUR).await.unwrap();

    let accounts: Vec<AccountId> = m.accounts().into_iter().map(|a| a.id).collect();
    assert_eq!(accounts.len(), 4);
    // Every ID, by scope: objects (the accounts themselves aside: they are the platform's
    // objects and their IDs name the scopes) and events.
    let state = m.state(ApiVersion::Endive);
    let mut owner: BTreeMap<String, AccountId> = BTreeMap::new();
    for k in state.keys() {
        if k.ty == ObjectType::Account {
            continue;
        }
        if let Some(prev) = owner.insert(k.id.clone(), k.scope.clone()) {
            assert_eq!(prev, k.scope, "{} is in two scopes", k.id);
        }
    }
    for e in m.event_timeline() {
        for id in std::iter::once(e.id).chain(e.thin_id) {
            assert!(
                owner.insert(id.clone(), e.scope.clone()).is_none(),
                "{id} twice"
            );
        }
    }
    for scope in &accounts {
        assert!(owner.values().any(|s| s == scope), "{scope:?} has nothing");
    }
    // The IDs in a body that belong to another scope.
    let foreign = |body: &Value, scope: &AccountId| -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![body];
        while let Some(v) = stack.pop() {
            match v {
                Value::String(s) => {
                    if owner.get(s).is_some_and(|o| o != scope) {
                        found.push(s.clone());
                    }
                }
                Value::Array(a) => stack.extend(a),
                Value::Object(o) => stack.extend(o.values()),
                _ => {}
            }
        }
        found
    };

    // Each list, and the same with the links to other objects expanded.
    let lists: [(&str, &[&str]); 11] = [
        ("/v1/customers", &[]),
        ("/v1/products", &[]),
        ("/v1/prices", &["data.product"]),
        (
            "/v1/subscriptions?status=all",
            &[
                "data.customer",
                "data.latest_invoice",
                "data.default_payment_method",
            ],
        ),
        ("/v1/invoices", &["data.customer", "data.subscription"]),
        ("/v1/invoiceitems", &["data.customer", "data.invoice"]),
        (
            "/v1/payment_intents",
            &["data.customer", "data.payment_method"],
        ),
        ("/v1/charges", &["data.customer", "data.payment_intent"]),
        ("/v1/refunds", &["data.charge", "data.payment_intent"]),
        (
            "/v1/checkout/sessions",
            &["data.customer", "data.subscription"],
        ),
        ("/v1/events", &[]),
    ];
    for scope in &accounts {
        let headers: Vec<(&str, &str)> = if scope == &m.platform() {
            vec![]
        } else {
            vec![("Stripe-Account", scope.as_str())]
        };
        let mut seen = 0;
        for (list, expand) in lists {
            let items = page_all_with(&m, list, &headers).await;
            for item in &items {
                let id = item["id"].as_str().unwrap();
                assert_eq!(owner.get(id), Some(scope), "{list}: {id}");
                assert_eq!(foreign(item, scope), Vec::<String>::new(), "{list}: {id}");
            }
            seen += items.len();
            if expand.is_empty() {
                continue;
            }
            let sep = if list.contains('?') { '&' } else { '?' };
            let paths: Vec<String> = expand.iter().map(|e| format!("expand[]={e}")).collect();
            let url = format!("{list}{sep}{}&limit=100", paths.join("&"));
            let r = get_with(&m, &url, &headers).await;
            assert_eq!(r.status(), 200, "{url}");
            let body = json(r).await;
            assert_eq!(foreign(&body, scope), Vec::<String>::new(), "{url}");
        }
        assert!(seen > 0, "{scope:?} lists nothing");
        let thin = thin_events(
            &m,
            &[(
                "Stripe-Context",
                if scope == &m.platform() {
                    ""
                } else {
                    scope.as_str()
                },
            )],
        )
        .await;
        for ev in &thin {
            assert_eq!(owner.get(ev["id"].as_str().unwrap()), Some(scope));
            assert_eq!(foreign(ev, scope), Vec::<String>::new());
        }
        // No other scope's object is retrievable here.
        let customer_of_another = state
            .keys()
            .find(|k| k.ty == ObjectType::Customer && &k.scope != scope)
            .unwrap();
        let r = get_with(
            &m,
            &format!("/v1/customers/{}", customer_of_another.id),
            &headers,
        )
        .await;
        assert_eq!(r.status(), 404);
    }

    // Webhook bodies: each names one scope's IDs.
    m.step(Duration::from_secs(60)).await.unwrap();
    let got = rx.requests();
    assert!(got.len() > 100, "{} webhooks", got.len());
    for r in got {
        let body = r.json();
        let scope = match (body.get("account"), body["context"].as_str()) {
            (Some(Value::String(a)), _) => AccountId::parse(a).unwrap(),
            (_, Some(c)) => AccountId::parse(c).unwrap(),
            _ => m.platform(),
        };
        assert_eq!(foreign(&body, &scope), Vec::<String>::new(), "{body}");
    }
    assert_valid(&m);
}
