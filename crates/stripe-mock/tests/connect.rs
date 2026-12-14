//! Connect as scopes (spec 5.2, 9.2): each connected account is a scope with its own
//! objects and events, selected by `Stripe-Account` or `Stripe-Context`; the platform
//! lists and retrieves the accounts; `account.application.*` announce connects and
//! disconnects; webhook destinations take connected accounts' events when asked to.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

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
    let a = m.connect_account().unwrap();
    let b = m.connect_account().unwrap();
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
    let a = m.connect_account().unwrap();
    let b = m.connect_account().unwrap();
    let cus = customer_in(&m, &a, "In A");
    let url = format!("/v1/customers/{cus}");
    let a_path = path(&m, &a);
    for headers in [
        vec![("Stripe-Account", a.as_str())],
        vec![("Stripe-Context", a.as_str())],
        // The path form a connected event's context carries.
        vec![("Stripe-Context", a_path.as_str())],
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

/// The header edge cases (all assumed): the path form in `Stripe-Account`, a foreign
/// platform in the path form, the platform's own ID, the header name's case, and a header
/// given twice.
#[tokio::test]
async fn header_edge_cases() {
    let m = mock(config()).await;
    let a = m.connect_account().unwrap();
    let cus = customer_in(&m, &a, "In A");
    let mine = customer_in(&m, &m.platform(), "Platform's");
    let platform = m.platform();
    let in_a = format!("/v1/customers/{cus}");
    let in_platform = format!("/v1/customers/{mine}");
    let a_path = path(&m, &a);
    let foreign = format!("acct_1111111111111111/{}", a.as_str());
    let platform_path = format!("{0}/{0}", platform.as_str());

    // The path form is Stripe-Context's: in Stripe-Account it is account_invalid.
    let r = get_with(&m, &in_a, &[("Stripe-Account", a_path.as_str())]).await;
    let status = r.status().as_u16();
    assert_account_invalid(status, &json(r).await, &a_path);
    let r = get_with(&m, &in_a, &[("Stripe-Context", a_path.as_str())]).await;
    assert_eq!(r.status(), 200);
    // On /v2/ too.
    let thin = thin_events(&m, &[("Stripe-Context", a_path.as_str())]).await;
    assert_eq!(thin.len(), 1);

    // A path form naming another platform is account_invalid, on both versions.
    let r = get_with(&m, &in_a, &[("Stripe-Context", foreign.as_str())]).await;
    let status = r.status().as_u16();
    assert_account_invalid(status, &json(r).await, &foreign);
    let r = get_with(
        &m,
        "/v2/core/events",
        &[("Stripe-Context", foreign.as_str())],
    )
    .await;
    let status = r.status().as_u16();
    assert_account_invalid_v2(status, &json(r).await, &foreign);

    // The platform's own ID, bare or as the path form's account, is the platform's scope.
    for (h, v) in [
        ("Stripe-Account", platform.as_str()),
        ("Stripe-Context", platform.as_str()),
        ("Stripe-Context", platform_path.as_str()),
    ] {
        let r = get_with(&m, &in_platform, &[(h, v)]).await;
        assert_eq!(r.status(), 200, "{h}: {v}");
        let r = get_with(&m, &in_a, &[(h, v)]).await;
        assert_eq!(r.status(), 404, "{h}: {v}");
    }
    assert_eq!(
        thin_events(&m, &[("Stripe-Context", platform.as_str())]).await,
        thin_events(&m, &[]).await
    );

    // Header names are case-insensitive.
    for h in [
        "stripe-account",
        "STRIPE-ACCOUNT",
        "stripe-context",
        "STRIPE-CONTEXT",
    ] {
        let r = get_with(&m, &in_a, &[(h, a.as_str())]).await;
        assert_eq!(r.status(), 200, "{h}");
    }
    assert_eq!(
        thin_events(&m, &[("stripe-context", a.as_str())]).await,
        thin_events(&m, &[("Stripe-Context", a.as_str())]).await
    );

    // A header given twice is its values joined by ", ", which names no account, even
    // when both name the same one.
    for (h, p) in [
        ("Stripe-Account", in_a.as_str()),
        ("Stripe-Context", in_a.as_str()),
    ] {
        let r = get_with(&m, p, &[(h, a.as_str()), (h, a.as_str())]).await;
        let status = r.status().as_u16();
        let joined = format!("{0}, {0}", a.as_str());
        assert_account_invalid(status, &json(r).await, &joined);
    }
    let r = get_with(
        &m,
        "/v2/core/events",
        &[
            ("Stripe-Context", a.as_str()),
            ("Stripe-Context", platform.as_str()),
        ],
    )
    .await;
    let status = r.status().as_u16();
    let joined = format!("{}, {}", a.as_str(), platform.as_str());
    assert_account_invalid_v2(status, &json(r).await, &joined);
    assert_valid(&m);
}

#[tokio::test]
async fn only_context_selects_on_v2() {
    let m = mock(config()).await;
    let a = m.connect_account().unwrap();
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
    let gone = m.connect_account().unwrap();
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
    let a = m.connect_account().unwrap();
    let b = m.connect_account().unwrap();
    // The list's refusal and message are G.3's; the 400, and the same for the retrieve and
    // for any path under /v1/accounts/ (judged before the path: a 400, not a 404), are
    // assumed.
    for p in [
        "/v1/accounts".to_string(),
        format!("/v1/accounts/{}", b.as_str()),
        format!("/v1/accounts/{}", a.as_str()),
        "/v1/accounts/x/anything".to_string(),
    ] {
        for h in ["Stripe-Account", "Stripe-Context"] {
            let r = get_with(&m, &p, &[(h, a.as_str())]).await;
            assert_eq!(r.status(), 400, "{p} {h}");
            let body = json(r).await;
            let e = error_of(&body);
            assert_eq!(e["type"], "invalid_request_error");
            assert_eq!(
                e["message"],
                "You cannot access the connected accounts of your platform's connected accounts"
            );
        }
    }
    // Without a header the same unknown path is a 404.
    assert_eq!(get(&m, "/v1/accounts/x/anything").await.status(), 404);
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

    // Webhook endpoints and event destinations are the platform's: G.3 saw the v1 list
    // refused as "not permitted"; the 400 and the rest of the message are assumed.
    for (p, h) in [
        ("/v1/webhook_endpoints", "Stripe-Account"),
        ("/v1/webhook_endpoints/we_x", "Stripe-Account"),
        ("/v2/core/event_destinations", "Stripe-Context"),
        ("/v2/core/event_destinations/ed_x", "Stripe-Context"),
    ] {
        let r = get_with(&m, p, &[(h, b.as_str())]).await;
        assert_eq!(r.status(), 400, "{p}");
        let body = json(r).await;
        let message = error_of(&body)["message"].as_str().unwrap().to_string();
        assert!(message.contains("not permitted"), "{p}: {message}");
    }
    assert_valid(&m);
}

#[tokio::test]
async fn v1_account_returns_the_calling_scope() {
    let m = mock(config()).await;
    let a = m.connect_account().unwrap();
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
    let a = m.connect_account().unwrap();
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
        let a = m.connect_account().unwrap();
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
    let a = m.connect_account().unwrap();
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
async fn thin_delivery_context_is_the_bare_id_and_absent_for_the_platform() {
    let rx = Receiver::ok().await;
    let m = mock(config()).await;
    m.add_destination(thin("both", rx.url("/both"), &["@self", "@accounts"]))
        .unwrap();
    let a = m.connect_account().unwrap();
    let in_a = customer_in(&m, &a, "In A");
    let mine = customer_in(&m, &m.platform(), "Platform's");
    m.step(Duration::from_secs(1)).await.unwrap();
    let got: Vec<Value> = rx.requests().iter().map(|r| r.json()).collect();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0]["related_object"]["id"], in_a.as_str());
    assert_eq!(got[0]["context"], a.as_str());
    assert_eq!(got[1]["related_object"]["id"], mine.as_str());
    // A platform event's delivery has no `context` (D.8, F.2).
    assert!(got[1].get("context").is_none(), "{}", got[1]);
    // Listed, the same thin event's context is the path; the platform's, its ID (T.7).
    let listed = thin_events(&m, &[("Stripe-Context", a.as_str())]).await;
    assert_eq!(listed[0]["id"], got[0]["id"]);
    assert_eq!(listed[0]["context"], path(&m, &a));
    let own = thin_events(&m, &[]).await;
    assert_eq!(own[0]["id"], got[1]["id"]);
    assert_eq!(own[0]["context"], m.platform().as_str());
    assert_valid(&m);
}

#[tokio::test]
async fn disconnect_drops_tasks_and_keeps_truth() {
    let m = mock(config()).await;
    let a = m.connect_account().unwrap();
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
    let a = m.connect_account().unwrap();
    customer_in(&m, &a, "In A");
    customer_in(&m, &m.platform(), "Platform's");
    m.step(Duration::from_secs(1)).await.unwrap();
    let mut by_path: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let platform = m.platform();
    for r in rx.requests() {
        let body = r.json();
        // A platform event's thin delivery has no `context` (D.8, F.2).
        let scope = body
            .get("account")
            .and_then(Value::as_str)
            .or(body.get("context").and_then(Value::as_str))
            .unwrap_or(platform.as_str())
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
    m.add_destination(snapshot("s", "http://127.0.0.1:9/s".into(), true))
        .unwrap();
    let list = page_all(&m, "/v2/core/event_destinations").await;
    assert_eq!(list.len(), 1);
    assert_eq!(
        list[0]["events_from"],
        serde_json::json!(["self", "other_accounts"])
    );
    // The v1 webhook_endpoint has no field for connect: the view shows nothing of it,
    // and is the same as for a destination without connect.
    let endpoints = page_all(&m, "/v1/webhook_endpoints").await;
    assert_eq!(endpoints.len(), 1);
    let keys: BTreeSet<&str> = endpoints[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert!(
        keys.iter()
            .all(|k| !k.contains("connect") && !k.contains("account")),
        "{keys:?}"
    );
    let plain = mock(config()).await;
    plain
        .add_destination(snapshot("s", "http://127.0.0.1:9/s".into(), false))
        .unwrap();
    let mut theirs = page_all(&plain, "/v1/webhook_endpoints").await.remove(0);
    let mut ours = endpoints[0].clone();
    for e in [&mut theirs, &mut ours] {
        let e = e.as_object_mut().unwrap();
        e.remove("id");
        e.remove("created");
    }
    assert_eq!(ours, theirs);
    assert_valid(&m);
    assert_valid(&plain);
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
    let a = m.connect_account().unwrap();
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
    let b = m.connect_account().unwrap();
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
    let platform = m.platform();
    let state = m.state(ApiVersion::Endive);
    // Every scope made objects of the generator's main lanes, so no check below is vacuous.
    for scope in &accounts {
        for ty in [
            ObjectType::Customer,
            ObjectType::Product,
            ObjectType::Price,
            ObjectType::PaymentIntent,
            ObjectType::Invoice,
            ObjectType::Subscription,
        ] {
            assert!(
                state.keys().any(|k| &k.scope == scope && k.ty == ty),
                "{scope:?} has no {ty:?}"
            );
        }
    }

    // Who owns each ID. An object's ID is its scope's; an account's ID is its own scope's
    // (the platform holds the account objects, but the ID names the account), and the
    // platform's ID is the platform's. Events' IDs are their scope's.
    let mut owner: BTreeMap<String, AccountId> = BTreeMap::new();
    owner.insert(platform.as_str().to_string(), platform.clone());
    for k in state.keys() {
        let own = if k.ty == ObjectType::Account {
            AccountId::parse(&k.id).unwrap()
        } else {
            k.scope.clone()
        };
        if let Some(prev) = owner.insert(k.id.clone(), own.clone()) {
            assert_eq!(prev, own, "{} is in two scopes", k.id);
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
    // The IDs in a body that belong to another scope than `scope`. A string is split at `/`
    // (a context path, a URL), so an ID inside one counts. The only places another
    // scope's ID may appear:
    // - an account's ID in its own scope's bodies (its events' `account` and `context`,
    //   `/v1/account`): it is that scope's own;
    // - the platform's ID in a connected scope's `context`, as `<platform>/<account>`;
    // - in the platform's scope, an account object (the platform's account objects:
    //   `/v1/accounts`, events about accounts) may name its own account.
    let foreign = |body: &Value, scope: &AccountId| -> Vec<String> {
        let context = format!("{}/{}", platform.as_str(), scope.as_str());
        let mut found = Vec::new();
        let mut stack: Vec<(&str, &Value, Option<&str>)> = vec![("", body, None)];
        while let Some((key, v, account_object)) = stack.pop() {
            match v {
                Value::String(s) => {
                    if key == "context" && scope != &platform && *s == context {
                        continue;
                    }
                    for part in s.split('/') {
                        let other = owner.get(part).is_some_and(|o| o != scope);
                        if other && account_object != Some(part) {
                            found.push(s.clone());
                        }
                    }
                }
                Value::Array(a) => stack.extend(a.iter().map(|x| (key, x, account_object))),
                Value::Object(o) => {
                    let account_object = match (o.get("object"), o.get("id")) {
                        (Some(Value::String(obj)), Some(Value::String(id)))
                            if obj == "account" && scope == &platform =>
                        {
                            Some(id.as_str())
                        }
                        _ => account_object,
                    };
                    stack.extend(o.iter().map(|(k, x)| (k.as_str(), x, account_object)));
                }
                _ => {}
            }
        }
        found
    };
    let headers_of = |scope: &AccountId| -> Vec<(&'static str, String)> {
        if scope == &platform {
            vec![]
        } else {
            vec![("Stripe-Account", scope.as_str().to_string())]
        }
    };
    let context_of = |scope: &AccountId| -> Vec<(&'static str, String)> {
        if scope == &platform {
            vec![]
        } else {
            vec![("Stripe-Context", scope.as_str().to_string())]
        }
    };

    // Every list of a type (`subscription_items` needs a subscription: the scope's first),
    // with the links to other objects expanded: each item and each expanded object is the
    // scope's.
    let lists: [(&str, ObjectType, &[&str]); 14] = [
        ("/v1/customers", ObjectType::Customer, &[]),
        ("/v1/products", ObjectType::Product, &[]),
        ("/v1/prices", ObjectType::Price, &["data.product"]),
        (
            "/v1/subscriptions?status=all",
            ObjectType::Subscription,
            &[
                "data.customer",
                "data.latest_invoice",
                "data.default_payment_method",
            ],
        ),
        (
            "/v1/subscription_items?subscription={sub}",
            ObjectType::SubscriptionItem,
            &[],
        ),
        (
            "/v1/invoices",
            ObjectType::Invoice,
            &["data.customer", "data.subscription"],
        ),
        (
            "/v1/invoiceitems",
            ObjectType::InvoiceItem,
            &["data.customer", "data.invoice"],
        ),
        ("/v1/invoice_payments", ObjectType::InvoicePayment, &[]),
        (
            "/v1/payment_intents",
            ObjectType::PaymentIntent,
            &["data.customer", "data.payment_method"],
        ),
        ("/v1/payment_methods", ObjectType::PaymentMethod, &[]),
        (
            "/v1/charges",
            ObjectType::Charge,
            &["data.customer", "data.payment_intent"],
        ),
        (
            "/v1/refunds",
            ObjectType::Refund,
            &["data.charge", "data.payment_intent"],
        ),
        (
            "/v1/checkout/sessions",
            ObjectType::CheckoutSession,
            &["data.customer", "data.subscription"],
        ),
        ("/v1/accounts", ObjectType::Account, &[]),
    ];
    let mut events_of: BTreeMap<&AccountId, (Vec<String>, Vec<String>)> = BTreeMap::new();
    let mut tokens_of: BTreeMap<&AccountId, String> = BTreeMap::new();
    for scope in &accounts {
        let h = headers_of(scope);
        let hs: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let first_sub = state
            .keys()
            .find(|k| &k.scope == scope && k.ty == ObjectType::Subscription)
            .unwrap()
            .id
            .clone();
        for (list, ty, expand) in lists {
            // The accounts are the platform's to list; a connected scope's refusal is
            // `accounts_endpoints_refuse_scope_headers`'.
            if ty == ObjectType::Account && scope != &platform {
                continue;
            }
            let list = list.replace("{sub}", &first_sub);
            let items = page_all_with(&m, &list, &hs).await;
            for item in &items {
                let id = item["id"].as_str().unwrap();
                let own = if ty == ObjectType::Account {
                    owner.get(id).is_some_and(|o| o != &platform)
                } else {
                    owner.get(id) == Some(scope)
                };
                assert!(own, "{list} in {scope:?}: {id}");
                assert_eq!(foreign(item, scope), Vec::<String>::new(), "{list}: {id}");
            }
            if !expand.is_empty() {
                let sep = if list.contains('?') { '&' } else { '?' };
                let paths: Vec<String> = expand.iter().map(|e| format!("expand[]={e}")).collect();
                let url = format!("{list}{sep}{}&limit=100", paths.join("&"));
                let r = get_with(&m, &url, &hs).await;
                assert_eq!(r.status(), 200, "{url}");
                let body = json(r).await;
                assert_eq!(foreign(&body, scope), Vec::<String>::new(), "{url}");
            }
        }
        let snapshot = page_all_with(&m, "/v1/events", &hs).await;
        for ev in &snapshot {
            assert_eq!(owner.get(ev["id"].as_str().unwrap()), Some(scope), "{ev}");
            assert_eq!(foreign(ev, scope), Vec::<String>::new(), "{ev}");
        }
        let c = context_of(scope);
        let cs: Vec<(&str, &str)> = c.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let thin = thin_events(&m, &cs).await;
        for ev in &thin {
            assert_eq!(owner.get(ev["id"].as_str().unwrap()), Some(scope), "{ev}");
            assert_eq!(foreign(ev, scope), Vec::<String>::new(), "{ev}");
        }
        assert!(!snapshot.is_empty() && thin.len() > 1, "{scope:?}");
        events_of.insert(scope, (ids(&snapshot), ids(&thin)));
        let r = get_with(&m, "/v2/core/events?limit=1", &cs).await;
        let page = json(r).await;
        let next = page["next_page_url"].as_str().expect("a second page");
        tokens_of.insert(scope, next.to_string());
    }

    // Every way to name another scope's object or event, from each scope. The expected
    // answers are those of an ID this scope does not have:
    // - a retrieve: 404 resource_missing, "No such <object>: '<id>'", param id (T.6);
    // - starting_after / ending_before: 400 resource_missing, param the cursor (E.3, H.4,
    //   T.25), but 404 with param invoice_payment on invoice payments (T.24), and 400 with
    //   no code, "Subscription … does not have a subscription item with ID …", on
    //   subscription_items (T.19);
    // - a sub-list's parent: 404 resource_missing, param the parent's object (T.8), or id
    //   for a customer's payment methods (T.20); subscription_items' subscription: 400,
    //   param subscription (T.8, T.25);
    // - /v1/events/{id}: 404 resource_missing (E.5); its cursors: 400 (T.25);
    // - /v2/core/events/{id}: 404 not_found (G.5);
    // - another scope's /v2 page URL: 400 invalid_fields on page, as any token naming no
    //   listed event (T.7).
    let missing = |body: &Value, id: &str, param: &str, what: &str| {
        let e = error_of(body);
        assert_eq!(e["type"], "invalid_request_error", "{what}: {body}");
        assert_eq!(e["code"], "resource_missing", "{what}: {body}");
        assert_eq!(e["param"], param, "{what}: {body}");
        assert!(
            e["message"]
                .as_str()
                .unwrap()
                .ends_with(&format!(": '{id}'")),
            "{what}: {body}"
        );
    };
    for scope in &accounts {
        let h = headers_of(scope);
        let hs: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let c = context_of(scope);
        let cs: Vec<(&str, &str)> = c.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let first_sub = state
            .keys()
            .find(|k| &k.scope == scope && k.ty == ObjectType::Subscription)
            .unwrap()
            .id
            .clone();
        let of_another = |ty: ObjectType| -> String {
            state
                .keys()
                .find(|k| k.ty == ty && &k.scope != scope)
                .unwrap_or_else(|| panic!("no {ty:?} outside {scope:?}"))
                .id
                .clone()
        };
        for (list, ty, _) in lists {
            if ty == ObjectType::Account {
                continue;
            }
            let theirs = of_another(ty);
            let object = list
                .trim_start_matches("/v1/")
                .split('?')
                .next()
                .unwrap()
                .to_string();
            let retrieve = format!("/v1/{object}/{theirs}");
            let r = get_with(&m, &retrieve, &hs).await;
            assert_eq!(r.status(), 404, "{retrieve} in {scope:?}");
            missing(&json(r).await, &theirs, "id", &retrieve);
            let list = list.replace("{sub}", &first_sub);
            let sep = if list.contains('?') { '&' } else { '?' };
            for cursor in ["starting_after", "ending_before"] {
                let url = format!("{list}{sep}{cursor}={theirs}");
                let r = get_with(&m, &url, &hs).await;
                match ty {
                    ObjectType::InvoicePayment => {
                        assert_eq!(r.status(), 404, "{url} in {scope:?}");
                        missing(&json(r).await, &theirs, "invoice_payment", &url);
                    }
                    ObjectType::SubscriptionItem => {
                        assert_eq!(r.status(), 400, "{url} in {scope:?}");
                        let body = json(r).await;
                        let e = error_of(&body);
                        assert_eq!(e["code"], Value::Null, "{url}: {body}");
                        assert_eq!(e["param"], cursor, "{url}: {body}");
                        assert_eq!(
                            e["message"],
                            format!(
                                "Subscription {first_sub} does not have a subscription item \
                                 with ID {theirs}"
                            ),
                            "{url}"
                        );
                    }
                    _ => {
                        assert_eq!(r.status(), 400, "{url} in {scope:?}");
                        missing(&json(r).await, &theirs, cursor, &url);
                    }
                }
            }
        }
        for (path, parent, status, param) in [
            ("/v1/invoices/{}/lines", ObjectType::Invoice, 404, "invoice"),
            (
                "/v1/customers/{}/payment_methods",
                ObjectType::Customer,
                404,
                "id",
            ),
            ("/v1/charges/{}/refunds", ObjectType::Charge, 404, "charge"),
            (
                "/v1/subscription_items?subscription={}",
                ObjectType::Subscription,
                400,
                "subscription",
            ),
        ] {
            let theirs = of_another(parent);
            let url = path.replace("{}", &theirs);
            let r = get_with(&m, &url, &hs).await;
            assert_eq!(r.status(), status, "{url} in {scope:?}");
            missing(&json(r).await, &theirs, param, &url);
        }
        for (other, (snapshot, thin)) in &events_of {
            if *other == scope {
                continue;
            }
            let evt = &snapshot[0];
            let url = format!("/v1/events/{evt}");
            let r = get_with(&m, &url, &hs).await;
            assert_eq!(r.status(), 404, "{url} in {scope:?}");
            missing(&json(r).await, evt, "id", &url);
            for cursor in ["starting_after", "ending_before"] {
                let url = format!("/v1/events?{cursor}={evt}");
                let r = get_with(&m, &url, &hs).await;
                assert_eq!(r.status(), 400, "{url} in {scope:?}");
                missing(&json(r).await, evt, cursor, &url);
            }
            let thin_id = &thin[0];
            let url = format!("/v2/core/events/{thin_id}");
            let r = get_with(&m, &url, &cs).await;
            assert_eq!(r.status(), 404, "{url} in {scope:?}");
            let body = json(r).await;
            assert_eq!(error_of(&body)["code"], "not_found", "{body}");
            let token = &tokens_of[other];
            let r = get_with(&m, token, &cs).await;
            assert_eq!(r.status(), 400, "{token} in {scope:?}");
            let body = json(r).await;
            assert_eq!(error_of(&body)["code"], "invalid_fields", "{body}");
            assert_eq!(
                error_of(&body)["invalid_fields"][0]["field"],
                "page",
                "{body}"
            );
        }
    }

    // Webhook bodies: each names one scope's IDs. A snapshot delivery's scope is its
    // `account`; a thin one's, its bare-ID `context`.
    m.step(Duration::from_secs(60)).await.unwrap();
    let got = rx.requests();
    assert!(got.len() > 100, "{} webhooks", got.len());
    for r in got {
        let body = r.json();
        let scope = match (body.get("account"), body["context"].as_str()) {
            (Some(Value::String(a)), _) => AccountId::parse(a).unwrap(),
            (_, Some(c)) => AccountId::parse(c).unwrap(),
            _ => platform.clone(),
        };
        assert_eq!(foreign(&body, &scope), Vec::<String>::new(), "{body}");
    }
    assert_valid(&m);
}
