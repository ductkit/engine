//! The request gate, retrieve and list, driven by the world's type registry.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::{get, get_with, json, mock, page_all, send};
use ductkit_stripe_mock::{
    ApiVersion, ClockError, ClockMode, Config, Flow, InvoiceOutcome, MockError, MockStripe,
    ObjectType, Rates, SimTime, TruthState,
};
use ductkit_stripe_schema::validator::validate_response;
use serde_json::Value;

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

/// Creates a customer in the platform scope; returns its ID.
fn create_customer(m: &MockStripe, email: Option<&str>) -> String {
    let run = m
        .run(
            &m.platform(),
            Flow::CreateCustomer {
                email: email.map(str::to_string),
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

/// Asserts the body is a Stripe error envelope; returns its `error` object.
fn error_of(body: &Value) -> &Value {
    let error = &body["error"];
    assert!(error["type"].is_string(), "no error.type in {body}");
    assert!(error["message"].is_string(), "no error.message in {body}");
    error
}

fn ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .map(|o| o["id"].as_str().unwrap().to_string())
        .collect()
}

fn assert_valid(m: &MockStripe) {
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn unknown_key_is_401() {
    let m = mock(config()).await;
    let r = get_with(
        &m,
        "/v1/customers",
        &[("Authorization", "Bearer sk_test_wrong")],
    )
    .await;
    assert_eq!(r.status(), 401);
    let body = json(r).await;
    assert_eq!(error_of(&body)["type"], "invalid_request_error");
    let r = get_with(&m, "/v1/customers", &[("Authorization", "Basic abc")]).await;
    assert_eq!(r.status(), 401);
    error_of(&json(r).await);
}

#[tokio::test]
async fn post_is_refused_as_read_only() {
    let m = mock(config()).await;
    for method in [reqwest::Method::POST, reqwest::Method::DELETE] {
        let r = send(&m, method.clone(), "/v1/customers", &[]).await;
        assert_eq!(r.status(), 400, "{method}");
        let body = json(r).await;
        let error = error_of(&body);
        assert_eq!(error["type"], "invalid_request_error");
        assert!(
            error["message"].as_str().unwrap().contains("read-only"),
            "{body}"
        );
    }
    // The method is checked before the key.
    let r = send(
        &m,
        reqwest::Method::POST,
        "/v1/customers",
        &[("Authorization", "Bearer sk_test_wrong")],
    )
    .await;
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn unsupported_version_is_400_and_lists_supported() {
    let m = mock(config()).await;
    let r = get_with(&m, "/v1/customers", &[("Stripe-Version", "2020-08-27")]).await;
    assert_eq!(r.status(), 400);
    let body = json(r).await;
    let message = error_of(&body)["message"].as_str().unwrap().to_string();
    assert!(
        message.contains("Invalid Stripe API version: 2020-08-27"),
        "{message}"
    );
    for v in ApiVersion::ALL {
        assert!(
            message.contains(v.as_str()),
            "{message} lacks {}",
            v.as_str()
        );
    }
    // The key is checked before the version.
    let r = get_with(
        &m,
        "/v1/customers",
        &[
            ("Stripe-Version", "2020-08-27"),
            ("Authorization", "Bearer sk_test_wrong"),
        ],
    )
    .await;
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn request_without_version_uses_the_config_default() {
    let m = mock(Config::new(7, ApiVersion::Acacia)).await;
    let id = create_customer(&m, Some("a@example.com"));
    let path = format!("/v1/customers/{id}");
    let body = json(get(&m, &path).await).await;
    assert_eq!(body["id"], id.as_str());
    validate_response(ApiVersion::Acacia, &path, &body).expect("the acacia shape");
    // A header picks another version.
    let r = get_with(
        &m,
        &path,
        &[("Stripe-Version", ApiVersion::Endive.as_str())],
    )
    .await;
    assert_eq!(r.status(), 200);
    validate_response(ApiVersion::Endive, &path, &json(r).await).expect("the endive shape");
    assert_valid(&m);
}

#[tokio::test]
async fn retrieve_and_list_customers() {
    let m = mock(config()).await;
    let created: Vec<String> = (0..25).map(|_| create_customer(&m, None)).collect();
    let listed = page_all(&m, "/v1/customers?limit=10").await;
    let mut newest_first = created.clone();
    newest_first.reverse();
    assert_eq!(ids(&listed), newest_first);

    let first = json(get(&m, "/v1/customers").await).await;
    assert_eq!(first["object"], "list");
    assert_eq!(first["url"], "/v1/customers");
    assert_eq!(first["has_more"], true);
    assert_eq!(first["data"].as_array().unwrap().len(), 10, "default limit");

    let one = json(get(&m, &format!("/v1/customers/{}", created[3])).await).await;
    assert_eq!(one["id"], created[3].as_str());
    assert_eq!(one["object"], "customer");
    assert_valid(&m);
}

#[tokio::test]
async fn ending_before_returns_the_page_before_the_cursor() {
    let m = mock(config()).await;
    let created: Vec<String> = (0..6).map(|_| create_customer(&m, None)).collect();
    // Newest first: 5 4 3 2 1 0. The page before 1, two at a time, is 3 2.
    let page = json(
        get(
            &m,
            &format!("/v1/customers?limit=2&ending_before={}", created[1]),
        )
        .await,
    )
    .await;
    assert_eq!(
        ids(page["data"].as_array().unwrap()),
        [created[3].clone(), created[2].clone()]
    );
    assert_eq!(page["has_more"], true);
    let page = json(
        get(
            &m,
            &format!("/v1/customers?limit=10&ending_before={}", created[1]),
        )
        .await,
    )
    .await;
    assert_eq!(page["data"].as_array().unwrap().len(), 4);
    assert_eq!(page["has_more"], false);
    // The cursor itself is never listed.
    let page = json(get(&m, &format!("/v1/customers?starting_after={}", created[1])).await).await;
    assert_eq!(ids(page["data"].as_array().unwrap()), [created[0].clone()]);
    assert_eq!(page["has_more"], false);
    assert_valid(&m);
}

#[tokio::test]
async fn filters_and_created_ranges() {
    let m = mock(config()).await;
    let a = create_customer(&m, Some("a@example.com"));
    m.step(Duration::from_secs(10)).await.unwrap();
    let b = create_customer(&m, Some("b@example.com"));
    let page = json(get(&m, "/v1/customers?email=b@example.com").await).await;
    assert_eq!(
        ids(page["data"].as_array().unwrap()),
        std::slice::from_ref(&b)
    );

    let b_created = json(get(&m, &format!("/v1/customers/{b}")).await).await["created"]
        .as_i64()
        .unwrap();
    let a_created = json(get(&m, &format!("/v1/customers/{a}")).await).await["created"]
        .as_i64()
        .unwrap();
    assert!(a_created < b_created);
    let cases = [
        (format!("created[gte]={b_created}"), vec![b.clone()]),
        (format!("created[gt]={b_created}"), vec![]),
        (format!("created[lt]={b_created}"), vec![a.clone()]),
        (
            format!("created[lte]={b_created}"),
            vec![b.clone(), a.clone()],
        ),
        // A bare integer means equality (calibration T.13).
        (format!("created={b_created}"), vec![b.clone()]),
        ("created=1".to_string(), vec![]),
        // A bare integer mixed with bracket forms, and repeated bounds, intersect, in
        // either order.
        (
            format!("created={b_created}&created[gte]={a_created}"),
            vec![b.clone()],
        ),
        (
            format!("created[gte]={a_created}&created={b_created}"),
            vec![b.clone()],
        ),
        (
            format!("created={b_created}&created[lte]={a_created}"),
            vec![],
        ),
        (
            format!("created[lte]={a_created}&created={b_created}"),
            vec![],
        ),
        (
            format!("created[gte]={a_created}&created[gte]={b_created}"),
            vec![b.clone()],
        ),
        (
            format!("created[gte]={b_created}&created[gte]={a_created}"),
            vec![b.clone()],
        ),
        (
            format!("created[lt]={b_created}&created[lt]={a_created}"),
            vec![],
        ),
        (
            format!("created[gt]={a_created}&created[gt]={}", a_created - 1),
            vec![b.clone()],
        ),
    ];
    for (query, want) in cases {
        let page = json(get(&m, &format!("/v1/customers?{query}")).await).await;
        assert_eq!(ids(page["data"].as_array().unwrap()), want, "{query}");
    }
    let r = get(&m, "/v1/customers?created=soon").await;
    assert_eq!(r.status(), 400);
    // `/v1/events` takes it too.
    let events = json(get(&m, &format!("/v1/events?created={b_created}")).await).await;
    let events = events["data"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(events.iter().all(|e| e["created"] == b_created));
    let none = json(get(&m, "/v1/events?created=1").await).await;
    assert_eq!(none["data"], Value::Array(Vec::new()));

    let p1 = create_product(&m, "One");
    let p2 = create_product(&m, "Two");
    m.run(&m.platform(), Flow::ArchiveProduct { id: p1.clone() })
        .unwrap();
    let active = json(get(&m, "/v1/products?active=true").await).await;
    assert_eq!(
        ids(active["data"].as_array().unwrap()),
        std::slice::from_ref(&p2)
    );
    // Archived products stay listed (calibration H.2).
    let all = json(get(&m, "/v1/products").await).await;
    assert_eq!(ids(all["data"].as_array().unwrap()), [p2, p1]);
    assert_valid(&m);
}

#[tokio::test]
async fn deleted_customer_retrieves_as_stub_and_leaves_the_list() {
    let m = mock(config()).await;
    let keep = create_customer(&m, None);
    let gone = create_customer(&m, None);
    m.run(&m.platform(), Flow::DeleteCustomer { id: gone.clone() })
        .unwrap();
    let path = format!("/v1/customers/{gone}");
    let r = get(&m, &path).await;
    assert_eq!(r.status(), 200);
    let stub = json(r).await;
    assert_eq!(stub["id"], gone.as_str());
    assert_eq!(stub["deleted"], true);
    validate_response(ApiVersion::Endive, &path, &stub).expect("a deleted_customer");
    let listed = page_all(&m, "/v1/customers").await;
    assert_eq!(ids(&listed), [keep]);
    assert_valid(&m);
}

#[tokio::test]
async fn deleted_product_is_404_resource_missing() {
    let m = mock(config()).await;
    let id = create_product(&m, "Gone");
    m.run(&m.platform(), Flow::DeleteProduct { id: id.clone() })
        .unwrap();
    let r = get(&m, &format!("/v1/products/{id}")).await;
    assert_eq!(r.status(), 404);
    let body = json(r).await;
    let error = error_of(&body);
    assert_eq!(error["type"], "invalid_request_error");
    assert_eq!(error["code"], "resource_missing");
    assert_eq!(error["message"], format!("No such product: '{id}'"));
    assert_eq!(error["param"], "id");
    assert!(page_all(&m, "/v1/products").await.is_empty());

    let r = get(&m, "/v1/customers/cus_nothing").await;
    assert_eq!(r.status(), 404);
    let body = json(r).await;
    assert_eq!(body["error"]["message"], "No such customer: 'cus_nothing'");
    assert_eq!(body["error"]["code"], "resource_missing");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], "id");
    assert_valid(&m);
}

#[tokio::test]
async fn cursor_naming_a_deleted_customer_still_pages() {
    let m = mock(config()).await;
    let created: Vec<String> = (0..5).map(|_| create_customer(&m, None)).collect();
    m.run(
        &m.platform(),
        Flow::DeleteCustomer {
            id: created[2].clone(),
        },
    )
    .unwrap();
    let after = json(get(&m, &format!("/v1/customers?starting_after={}", created[2])).await).await;
    assert_eq!(
        ids(after["data"].as_array().unwrap()),
        [created[1].clone(), created[0].clone()]
    );
    let before = json(get(&m, &format!("/v1/customers?ending_before={}", created[2])).await).await;
    assert_eq!(
        ids(before["data"].as_array().unwrap()),
        [created[4].clone(), created[3].clone()]
    );
    assert_valid(&m);
}

#[tokio::test]
async fn unknown_cursor_is_400() {
    let m = mock(config()).await;
    create_customer(&m, None);
    let product = create_product(&m, "Not a customer");
    for (param, id) in [
        ("starting_after", "cus_nothing"),
        ("ending_before", "cus_nothing"),
        ("starting_after", product.as_str()),
    ] {
        let r = get(&m, &format!("/v1/customers?{param}={id}")).await;
        // 400, not 404 (calibration T.25).
        assert_eq!(r.status(), 400, "{param}={id}");
        let body = json(r).await;
        let error = error_of(&body);
        assert_eq!(error["code"], "resource_missing");
        assert_eq!(error["type"], "invalid_request_error");
        assert_eq!(error["param"], param);
        assert_eq!(error["message"], format!("No such customer: '{id}'"));
    }
}

#[tokio::test]
async fn limit_is_clamped() {
    let m = mock(config()).await;
    for _ in 0..150 {
        create_customer(&m, None);
    }
    let page = json(get(&m, "/v1/customers?limit=0").await).await;
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    assert_eq!(page["has_more"], true);
    let page = json(get(&m, "/v1/customers?limit=-4").await).await;
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    let page = json(get(&m, "/v1/customers?limit=101").await).await;
    assert_eq!(page["data"].as_array().unwrap().len(), 100);
    assert_eq!(page["has_more"], true);
    assert_valid(&m);
}

#[tokio::test]
async fn malformed_input_is_a_400_not_a_500() {
    let m = mock(config()).await;
    create_product(&m, "Some product");
    let long = "x".repeat(300);
    for query in [
        "limit=abc".to_string(),
        "created[gt]=x".to_string(),
        "nope=1".to_string(),
        format!("starting_after={long}"),
        "active=maybe".to_string(),
        // Listed by the spec but not implemented: refused, never ignored.
        "shippable=true".to_string(),
        // Not an expandable path of a product.
        "expand[]=data.nope".to_string(),
        "starting_after=prod_a&ending_before=prod_b".to_string(),
    ] {
        let r = get(&m, &format!("/v1/products?{query}")).await;
        assert_eq!(r.status(), 400, "{query}");
        error_of(&json(r).await);
    }
    let r = get(&m, "/v1/products?nope=1").await;
    let body = json(r).await;
    assert_eq!(body["error"]["code"], "parameter_unknown");
    assert_eq!(body["error"]["param"], "nope");
    // A retrieve takes `expand[]` and nothing else.
    let r = get(&m, "/v1/customers/cus_x?nope=1").await;
    assert_eq!(r.status(), 400);
    assert_eq!(json(r).await["error"]["code"], "parameter_unknown");
}

#[tokio::test]
async fn a_bad_filter_value_is_400_on_an_empty_list() {
    let m = mock(config()).await;
    for path in [
        "/v1/products?active=maybe",
        "/v1/prices?type=bogus",
        "/v1/prices?active=1",
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 400, "{path}");
        let body = json(r).await;
        let error = error_of(&body);
        assert_eq!(error["type"], "invalid_request_error", "{path}");
        let param = path.split(['?', '=']).nth(1).unwrap();
        assert_eq!(error["param"], param, "{path}");
    }
    // Good values on the same empty lists.
    for path in ["/v1/products?active=false", "/v1/prices?type=recurring"] {
        assert_eq!(get(&m, path).await.status(), 200, "{path}");
    }
}

#[tokio::test]
async fn odd_retrieve_paths_get_an_error_envelope() {
    let m = mock(config()).await;
    // Invalid percent-encoding: the ID does not decode.
    let r = get(&m, "/v1/customers/%FF").await;
    assert_eq!(r.status(), 400);
    assert_eq!(error_of(&json(r).await)["type"], "invalid_request_error");
    // An encoded slash is part of the ID, which names nothing.
    let r = get(&m, "/v1/customers/cus_a%2Fb").await;
    assert_eq!(r.status(), 404);
    let body = json(r).await;
    assert_eq!(error_of(&body)["code"], "resource_missing");
    assert_eq!(body["error"]["message"], "No such customer: 'cus_a/b'");
    // Trailing slashes.
    for path in ["/v1/customers/", "/v1/customers/cus_a/"] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 404, "{path}");
        error_of(&json(r).await);
    }
}

#[tokio::test]
async fn unknown_paths_are_404() {
    let m = mock(config()).await;
    for path in ["/v1/nothing_here", "/v1/disputes", "/"] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 404, "{path}");
        error_of(&json(r).await);
    }
}

#[tokio::test]
async fn every_response_has_a_request_id() {
    let m = mock(config()).await;
    let id = create_customer(&m, None);
    let mut seen = std::collections::BTreeSet::new();
    let responses = [
        get(&m, "/v1/customers").await,
        get(&m, &format!("/v1/customers/{id}")).await,
        get(&m, "/v1/customers/cus_missing").await,
        get(&m, "/v1/customers?nope=1").await,
        get(&m, "/v1/nothing_here").await,
        get_with(&m, "/v1/customers", &[("Authorization", "Bearer nope")]).await,
        get_with(&m, "/v1/customers", &[("Stripe-Version", "nope")]).await,
        send(&m, reqwest::Method::POST, "/v1/customers", &[]).await,
    ];
    for r in responses {
        let rid = r
            .headers()
            .get("Request-Id")
            .unwrap_or_else(|| panic!("no Request-Id on {}", r.url()))
            .to_str()
            .unwrap()
            .to_string();
        let suffix = rid.strip_prefix("req_").expect("req_ prefix");
        assert_eq!(suffix.len(), 14, "{rid}");
        assert!(suffix.bytes().all(|b| b.is_ascii_alphanumeric()), "{rid}");
        assert!(seen.insert(rid.clone()), "{rid} repeated");
    }
}

#[tokio::test]
async fn request_ids_do_not_change_the_world() {
    let quiet = mock(config()).await;
    let busy = mock(config()).await;
    for _ in 0..5 {
        get(&busy, "/v1/customers").await;
    }
    let a = create_customer(&quiet, None);
    let b = create_customer(&busy, None);
    assert_eq!(a, b);
}

#[tokio::test]
async fn clock_misuse_is_an_error() {
    let m = mock(config()).await;
    let now = m.now();
    let err = m
        .advance_to(now.minus(Duration::from_secs(1)))
        .await
        .unwrap_err();
    assert!(matches!(err, MockError::Clock(_)), "{err:?}");
    m.step(Duration::ZERO).await.unwrap();
    assert_eq!(m.now(), now);
    m.step(Duration::from_secs(5)).await.unwrap();
    assert_eq!(m.now(), now.plus(Duration::from_secs(5)));
    m.advance_to(now.plus(Duration::from_secs(60)))
        .await
        .unwrap();
    assert_eq!(m.now(), now.plus(Duration::from_secs(60)));
}

#[tokio::test]
async fn a_step_too_far_is_an_error() {
    let mut c = config();
    c.rates.create_customer = 30.0;
    let m = mock(c).await;
    let now = m.now();
    let err = m.step(Duration::MAX).await.unwrap_err();
    assert!(
        matches!(err, MockError::Clock(ClockError::TooFar { .. })),
        "{err:?}"
    );
    assert_eq!(m.now(), now);
    let err = m.advance_to(SimTime(i64::MAX)).await.unwrap_err();
    assert!(matches!(err, MockError::Clock(ClockError::TooFar { .. })));
    assert_eq!(m.now(), now);
}

#[tokio::test]
async fn wall_clock_catch_up_stops_at_the_limit() {
    let mut c = config();
    c.clock.mode = ClockMode::Wall;
    c.clock.speed = ductkit_stripe_mock::MAX_SPEED;
    // Start a few seconds of real time at full speed short of the 1,000-year limit.
    c.clock.start = SimTime(0);
    let m = mock(c).await;
    let limit = SimTime(0).plus(Duration::from_secs(1_000 * 365 * 86_400));
    m.advance_to(limit.minus(Duration::from_secs(1)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(m.now(), limit);
    let err = m.step(Duration::from_secs(1)).await.unwrap_err();
    assert!(matches!(err, MockError::Clock(ClockError::TooFar { .. })));
}

#[tokio::test]
async fn a_flow_error_is_reported() {
    let m = mock(config()).await;
    let err = m
        .run(
            &m.platform(),
            Flow::DeleteCustomer {
                id: "cus_nothing".into(),
            },
        )
        .unwrap_err();
    assert!(matches!(err, MockError::Flow(_)), "{err:?}");
}

#[tokio::test]
async fn wall_clock_follows_real_time() {
    let mut c = config();
    c.clock.mode = ClockMode::Wall;
    c.clock.speed = 1000.0;
    let m = mock(c).await;
    let start = m.now();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let later = m.now();
    // At least 20 ms of real time at 1000x: 20 simulated seconds.
    assert!(
        later >= start.plus(Duration::from_secs(20)),
        "{start:?} -> {later:?}"
    );
    // A step jumps ahead, and time keeps following real time from there.
    let before = m.now();
    m.step(Duration::from_secs(3600)).await.unwrap();
    assert!(m.now() >= before.plus(Duration::from_secs(3600)));
    let err = m.advance_to(before).await.unwrap_err();
    assert!(matches!(err, MockError::Clock(_)), "{err:?}");
}

#[tokio::test]
async fn generated_customers_are_listed() {
    let mut c = config();
    c.rates.create_customer = 60.0;
    let m = mock(c).await;
    m.step(Duration::from_secs(3600)).await.unwrap();
    let listed = page_all(&m, "/v1/customers?limit=100").await;
    assert!(!listed.is_empty());
    m.update_rates(Rates::default()).unwrap();
    let n = listed.len();
    m.step(Duration::from_secs(3600)).await.unwrap();
    assert_eq!(page_all(&m, "/v1/customers?limit=100").await.len(), n);
    assert_valid(&m);
}

/// The billing types' lists before any billing flow exists: their parameters are judged on
/// empty lists. The behaviour with objects is tested in the world crate
/// (`tests/render_billing.rs`) until the billing flows can make them here.
#[tokio::test]
async fn subscription_items_list_requires_subscription() {
    let m = mock(config()).await;
    let r = get(&m, "/v1/subscription_items").await;
    assert_eq!(r.status(), 400);
    let body = json(r).await;
    let error = error_of(&body);
    assert_eq!(error["code"], "parameter_missing");
    assert_eq!(error["param"], "subscription");
    // The list has no `created`, although its items have one.
    let r = get(
        &m,
        "/v1/subscription_items?subscription=sub_1&created[gt]=1",
    )
    .await;
    assert_eq!(r.status(), 400);
    assert_eq!(json(r).await["error"]["code"], "parameter_unknown");
    assert_valid(&m);
}

#[tokio::test]
async fn billing_lists_judge_status_and_pending_on_empty_lists() {
    let m = mock(config()).await;
    for path in [
        "/v1/subscriptions?status=bogus",
        "/v1/subscriptions?status=",
        "/v1/invoices?status=deleted",
        "/v1/invoiceitems?pending=maybe",
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 400, "{path}");
        let body = json(r).await;
        assert_eq!(error_of(&body)["type"], "invalid_request_error", "{path}");
    }
    for path in [
        "/v1/subscriptions",
        "/v1/subscriptions?status=all",
        "/v1/subscriptions?status=ended",
        "/v1/subscriptions?status=canceled",
        "/v1/subscriptions?status=incomplete_expired",
        "/v1/subscriptions?created[gt]=1",
        // A filter naming an object that does not exist is refused (calibration T.21): see
        // `filters_naming_an_unknown_object_are_refused`.
        "/v1/invoices?status=paid",
        "/v1/invoices?created[lte]=1",
        "/v1/invoiceitems?pending=true",
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 200, "{path}");
        let body = json(r).await;
        assert_eq!(body["data"], Value::Array(Vec::new()), "{path}");
        assert_eq!(body["has_more"], false, "{path}");
    }
    assert_valid(&m);
}

#[tokio::test]
async fn invoiceitems_list_takes_created() {
    let m = mock(config()).await;
    for path in [
        "/v1/invoiceitems?created[gt]=1",
        "/v1/invoiceitems?created[gte]=1&created[lt]=2000000000",
        "/v1/invoiceitems?created=1",
    ] {
        assert_eq!(get(&m, path).await.status(), 200, "{path}");
    }
    for path in [
        "/v1/invoiceitems?created[gt]=soon",
        "/v1/invoiceitems?created[eq]=1",
    ] {
        assert_eq!(get(&m, path).await.status(), 400, "{path}");
    }
    assert_valid(&m);
}

#[tokio::test]
async fn billing_objects_that_do_not_exist_are_404() {
    let m = mock(config()).await;
    for (path, object) in [
        ("/v1/subscriptions/sub_none", "subscription"),
        ("/v1/subscription_items/si_none", "subscription_item"),
        ("/v1/invoices/in_none", "invoice"),
        ("/v1/invoices/in_none/lines", "invoice"),
        ("/v1/invoiceitems/ii_none", "invoiceitem"),
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 404, "{path}");
        let body = json(r).await;
        assert_eq!(error_of(&body)["code"], "resource_missing", "{path}");
        let id = path.split('/').nth(3).unwrap();
        assert_eq!(
            body["error"]["message"],
            format!("No such {object}: '{id}'"),
            "{path}"
        );
    }
    // A sub-list takes paging parameters and nothing else.
    let r = get(&m, "/v1/invoices/in_none/lines?created[gt]=1").await;
    assert_eq!(r.status(), 400);
    assert_valid(&m);
}

/// A child list naming a parent that does not exist is refused, `resource_missing` on the
/// parent (calibration T.8, T.20, T.25): a required parent parameter is 400 and names the
/// parameter; a sub-list path is 404 and names what that sub-list names on Stripe: the
/// parent's object for an invoice's lines, `id` for a customer's payment methods.
#[tokio::test]
async fn child_lists_naming_an_unknown_parent_are_refused() {
    let m = mock(config()).await;
    for (path, status, object, id, param) in [
        (
            "/v1/subscription_items?subscription=sub_unknown",
            400,
            "subscription",
            "sub_unknown",
            "subscription",
        ),
        (
            "/v1/invoices/in_unknown/lines",
            404,
            "invoice",
            "in_unknown",
            "invoice",
        ),
        (
            "/v1/customers/cus_unknown/payment_methods",
            404,
            "customer",
            "cus_unknown",
            "id",
        ),
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), status, "{path}");
        let body = json(r).await;
        let error = error_of(&body);
        assert_eq!(error["type"], "invalid_request_error", "{path}");
        assert_eq!(error["code"], "resource_missing", "{path}");
        assert_eq!(
            error["message"],
            format!("No such {object}: '{id}'"),
            "{path}"
        );
        assert_eq!(error["param"], param, "{path}");
    }
    assert_valid(&m);
}

/// The lines of a new one-off invoice of `lines` lines (paid) for `customer`, in creation
/// order.
fn invoice_lines(m: &MockStripe, customer: &str, price: &str, lines: u32) -> Vec<String> {
    let run = m
        .run(
            &m.platform(),
            Flow::OneOffInvoice {
                customer: customer.to_string(),
                lines: (1..=lines).map(|q| (price.to_string(), q)).collect(),
                outcome: Some(InvoiceOutcome::Paid),
            },
        )
        .expect("invoice run");
    run.created
        .iter()
        .filter(|k| k.ty == ObjectType::InvoiceLineItem)
        .map(|k| k.id.clone())
        .collect()
}

/// An invoice's lines refuse a cursor that is not one of the invoice's lines: a line of
/// another invoice, or an ID naming nothing, is 400 `invalid_request_error` with no `code`,
/// `param` the cursor (calibration T.19).
#[tokio::test]
async fn a_line_cursor_of_another_invoice_is_refused() {
    let m = mock(config()).await;
    let customer = create_customer(&m, None);
    let product = create_product(&m, "Hours");
    let price = m
        .run(
            &m.platform(),
            Flow::CreatePrice {
                product,
                unit_amount: 100,
                currency: "usd".into(),
                recurring: None,
            },
        )
        .unwrap()
        .created[0]
        .id
        .clone();
    let other = invoice_lines(&m, &customer, &price, 2);
    let own = invoice_lines(&m, &customer, &price, 2);
    let invoice = m
        .state(ApiVersion::Endive)
        .into_iter()
        .find_map(|(k, s)| match s {
            TruthState::Live(x) if k.ty == ObjectType::InvoiceLineItem && k.id == own[0] => {
                Some(x["invoice"].as_str().unwrap().to_string())
            }
            _ => None,
        })
        .unwrap();
    // A cursor of the invoice's own works.
    let path = format!("/v1/invoices/{invoice}/lines?starting_after={}", own[1]);
    assert_eq!(get(&m, &path).await.status(), 200, "{path}");
    for cursor in ["starting_after", "ending_before"] {
        for id in [other[0].as_str(), "il_x"] {
            let path = format!("/v1/invoices/{invoice}/lines?{cursor}={id}");
            let r = get(&m, &path).await;
            assert_eq!(r.status(), 400, "{path}");
            let body = json(r).await;
            let error = error_of(&body);
            assert_eq!(error["type"], "invalid_request_error", "{path}");
            assert_eq!(error["code"], Value::Null, "{path}");
            assert_eq!(error["param"], cursor, "{path}");
            assert_eq!(
                error["message"],
                format!("Invoice {invoice} does not have a line item {id}"),
                "{path}"
            );
        }
    }
    assert_valid(&m);
}

/// The payment lists, judged on empty lists. The behaviour with objects is tested in the
/// world crate (`tests/render_payments.rs`) until the payment flows can make them here.
#[tokio::test]
async fn payment_methods_list_refuses_a_created_filter() {
    let m = mock(config()).await;
    // Payment methods have `created`, but their list takes no bounds on it.
    for path in [
        "/v1/payment_methods?created[gt]=1",
        "/v1/payment_methods?customer=cus_1&created[lte]=1",
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 400, "{path}");
        let body = json(r).await;
        assert_eq!(error_of(&body)["code"], "parameter_unknown", "{path}");
        assert!(
            body["error"]["param"]
                .as_str()
                .unwrap()
                .starts_with("created["),
            "{path}"
        );
    }
    assert_valid(&m);
}

#[tokio::test]
async fn payment_lists_judge_their_filters_on_empty_lists() {
    let m = mock(config()).await;
    for (path, param) in [
        ("/v1/payment_methods?type=bogus", "type"),
        ("/v1/payment_methods?customer=", "customer"),
        ("/v1/invoice_payments?payment[type]=charge", "payment[type]"),
        ("/v1/invoice_payments?payment=pi_1", "payment"),
        ("/v1/refunds?payment_intent=", "payment_intent"),
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 400, "{path}");
        let body = json(r).await;
        assert_eq!(error_of(&body)["param"], param, "{path}");
    }
    // `payment` requires `type` (in the specs); a key it does not have is unknown, as is a
    // sub-key on a filter that takes none.
    for (path, code, param) in [
        (
            "/v1/invoice_payments?payment[payment_intent]=pi_1",
            "parameter_missing",
            "payment[type]",
        ),
        (
            "/v1/invoice_payments?payment[payment_record]=pr_1",
            "parameter_missing",
            "payment[type]",
        ),
        (
            "/v1/invoice_payments?payment[bogus]=1",
            "parameter_unknown",
            "payment[bogus]",
        ),
        (
            "/v1/invoices?status[x]=paid",
            "parameter_unknown",
            "status[x]",
        ),
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 400, "{path}");
        let body = json(r).await;
        let error = error_of(&body);
        assert_eq!(error["type"], "invalid_request_error", "{path}");
        assert_eq!(error["code"], code, "{path}");
        assert_eq!(error["param"], param, "{path}");
    }
    for path in [
        // A lookup filter naming an object that does not exist is refused (calibration
        // T.21): see `filters_naming_an_unknown_object_are_refused`.
        // `charges?payment_intent=` is no lookup.
        "/v1/payment_intents?created[gt]=1",
        "/v1/charges?payment_intent=pi_1&created[lte]=1",
        "/v1/refunds?created[gt]=1",
        "/v1/payment_methods?type=card",
        "/v1/payment_methods?type=sepa_debit",
        "/v1/invoice_payments?created[gt]=1",
        "/v1/invoice_payments?payment[type]=payment_intent&payment[payment_intent]=pi_1",
        "/v1/invoice_payments?payment[type]=payment_record",
        "/v1/charges?expand[]=data.refunds.data.payment_intent",
        "/v1/payment_intents?expand[]=data.latest_charge.invoice",
        "/v1/invoice_payments?expand[]=data.payment.payment_intent",
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 200, "{path}");
        let body = json(r).await;
        assert_eq!(body["data"], Value::Array(Vec::new()), "{path}");
    }
    // Below an includable list, paths go through its `data`.
    let r = get(&m, "/v1/charges?expand[]=data.refunds.payment_intent").await;
    assert_eq!(r.status(), 400);
    assert_valid(&m);
}

#[tokio::test]
async fn payment_objects_that_do_not_exist_are_404() {
    let m = mock(config()).await;
    for (path, object) in [
        ("/v1/payment_intents/pi_none", "payment_intent"),
        ("/v1/charges/ch_none", "charge"),
        ("/v1/refunds/re_none", "refund"),
        ("/v1/payment_methods/pm_none", "payment_method"),
        ("/v1/invoice_payments/inpay_none", "invoice_payment"),
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 404, "{path}");
        let body = json(r).await;
        assert_eq!(error_of(&body)["code"], "resource_missing", "{path}");
        let id = path.split('/').nth(3).unwrap();
        assert_eq!(
            body["error"]["message"],
            format!("No such {object}: '{id}'"),
            "{path}"
        );
    }
    assert_valid(&m);
}

/// A refund list naming a charge that does not exist is refused on the charge: 400 for
/// `refunds?charge=`, 404 for the sub-list paths (calibration H.8, T.20, T.25).
#[tokio::test]
async fn payment_lists_naming_an_unknown_object_are_refused() {
    let m = mock(config()).await;
    for (path, status, object, id, param) in [
        (
            "/v1/refunds?charge=ch_unknown",
            400,
            "charge",
            "ch_unknown",
            "charge",
        ),
        // `param` is `id` here (calibration T.20).
        (
            "/v1/customers/cus_unknown/payment_methods",
            404,
            "customer",
            "cus_unknown",
            "id",
        ),
        // The url of a charge's embedded refunds (in the specs).
        (
            "/v1/charges/ch_unknown/refunds",
            404,
            "charge",
            "ch_unknown",
            "charge",
        ),
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), status, "{path}");
        let body = json(r).await;
        let error = error_of(&body);
        assert_eq!(error["code"], "resource_missing", "{path}");
        assert_eq!(
            error["message"],
            format!("No such {object}: '{id}'"),
            "{path}"
        );
        assert_eq!(error["param"], param, "{path}");
    }
    // An intent that does not exist is 404 on it (calibration T.21, T.25).
    let r = get(&m, "/v1/refunds?payment_intent=pi_unknown").await;
    assert_eq!(r.status(), 404);
    assert_valid(&m);
}

#[tokio::test]
async fn a_customers_payment_methods_take_their_own_filters() {
    let m = mock(config()).await;
    let cus = create_customer(&m, None);
    let base = format!("/v1/customers/{cus}/payment_methods");
    for query in ["", "?type=card", "?limit=3"] {
        let path = format!("{base}{query}");
        let r = get(&m, &path).await;
        assert_eq!(r.status(), 200, "{path}");
        let body = json(r).await;
        assert_eq!(body["data"], Value::Array(Vec::new()), "{path}");
        assert_eq!(body["url"], base, "{path}");
    }
    for (query, code) in [
        ("?type=bogus", None),
        ("?customer=cus_1", Some("parameter_unknown")),
        ("?created[gt]=1", Some("parameter_unknown")),
    ] {
        let path = format!("{base}{query}");
        let r = get(&m, &path).await;
        assert_eq!(r.status(), 400, "{path}");
        let body = json(r).await;
        assert_eq!(error_of(&body)["code"].as_str(), code, "{path}");
    }
    assert_valid(&m);
}

/// Invoice payments exist from dahlia (spec 5.3): acacia's spec has neither path.
#[tokio::test]
async fn invoice_payments_are_not_served_at_acacia() {
    let m = mock(config()).await;
    let acacia = [("Stripe-Version", ApiVersion::Acacia.as_str())];
    let dahlia = [("Stripe-Version", ApiVersion::Dahlia.as_str())];
    for path in ["/v1/invoice_payments", "/v1/invoice_payments/inpay_1"] {
        let r = get_with(&m, path, &acacia).await;
        assert_eq!(r.status(), 404, "{path} at acacia");
        let body = json(r).await;
        assert_eq!(
            error_of(&body)["message"],
            format!("Unrecognized request URL (GET: {path})."),
            "{path}"
        );
    }
    let r = get_with(&m, "/v1/invoice_payments", &dahlia).await;
    assert_eq!(r.status(), 200);
    assert_eq!(json(r).await["data"], Value::Array(Vec::new()));
    let r = get_with(&m, "/v1/invoice_payments/inpay_1", &dahlia).await;
    assert_eq!(r.status(), 404);
    assert_eq!(json(r).await["error"]["code"], "resource_missing");
    // The other payment lists are served at acacia.
    for path in [
        "/v1/payment_intents",
        "/v1/charges",
        "/v1/refunds",
        "/v1/payment_methods",
    ] {
        assert_eq!(get_with(&m, path, &acacia).await.status(), 200, "{path}");
    }
    assert_valid(&m);
}

/// A repeated /v1/ list parameter: a paging parameter takes its last value; repeated
/// `created` bounds intersect, in either order, also with a bare `created=`; a repeated
/// filter applies each value, so two different values list nothing. An empty filter value
/// (`email=`) is 400 naming the filter.
#[tokio::test]
async fn repeated_list_parameters_and_an_empty_email() {
    let m = mock(config()).await;
    let a = create_customer(&m, Some("a@example.com"));
    let b = create_customer(&m, Some("b@example.com"));
    let ids = |body: &Value| -> Vec<String> {
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let body = json(get(&m, "/v1/customers?limit=1&limit=2").await).await;
    assert_eq!(ids(&body), vec![b.clone(), a.clone()]);
    let body = json(get(&m, "/v1/customers?limit=2&limit=1").await).await;
    assert_eq!(ids(&body), vec![b.clone()]);
    // The larger lower bound first: under "the last value wins" this would list both.
    let body = json(get(&m, "/v1/customers?created[gt]=99999999999&created[gt]=0").await).await;
    assert_eq!(ids(&body), Vec::<String>::new());
    let body = json(get(&m, "/v1/customers?created[gt]=0&created[gt]=99999999999").await).await;
    assert_eq!(ids(&body), Vec::<String>::new());
    // The smaller upper bound first: under "the last value wins" this would list both.
    let body = json(get(&m, "/v1/customers?created[lt]=1&created[lt]=99999999999").await).await;
    assert_eq!(ids(&body), Vec::<String>::new());
    let body = json(get(&m, "/v1/customers?created[lt]=99999999999").await).await;
    assert_eq!(
        ids(&body),
        vec![b.clone(), a.clone()],
        "the larger bound alone"
    );
    // `/v1/events` too: a bare `created=` after a larger lower bound does not lower it.
    let b_created = json(get(&m, &format!("/v1/customers/{b}")).await).await["created"]
        .as_i64()
        .unwrap();
    let at_b = json(get(&m, &format!("/v1/events?created={b_created}")).await).await;
    assert!(!ids(&at_b).is_empty());
    for query in [
        format!("created[gte]={}&created={b_created}", b_created + 1),
        format!("created={b_created}&created[gte]={}", b_created + 1),
    ] {
        let body = json(get(&m, &format!("/v1/events?{query}")).await).await;
        assert_eq!(ids(&body), Vec::<String>::new(), "{query}");
    }
    let body = json(get(&m, "/v1/customers?email=a@example.com&email=a@example.com").await).await;
    assert_eq!(ids(&body), vec![a.clone()]);
    let body = json(get(&m, "/v1/customers?email=a@example.com&email=b@example.com").await).await;
    assert_eq!(ids(&body), Vec::<String>::new());
    let r = get(&m, "/v1/customers?email=").await;
    assert_eq!(r.status(), 400);
    let body = json(r).await;
    let error = error_of(&body);
    assert_eq!(error["type"], "invalid_request_error");
    assert_eq!(error["param"], "email");
    assert_eq!(error["code"], Value::Null);
    assert_valid(&m);
}

/// The `param` and message of a `resource_missing` error at `path`, which must have the
/// HTTP status `status`.
async fn missing(m: &MockStripe, path: &str, status: u16) -> (String, String) {
    let r = get(m, path).await;
    assert_eq!(r.status(), status, "{path}");
    let body = json(r).await;
    let error = error_of(&body);
    assert_eq!(error["code"], "resource_missing", "{path}");
    assert_eq!(error["type"], "invalid_request_error", "{path}");
    (
        error["param"].as_str().unwrap_or_default().to_string(),
        error["message"].as_str().unwrap().to_string(),
    )
}

/// A list filter that names an object that does not exist is refused, `resource_missing` on
/// that filter, as on Stripe (calibration T.21, T.25): 400, but 404 for
/// `invoices?subscription=`, which names `id`, and for `refunds?payment_intent=`.
#[tokio::test]
async fn filters_naming_an_unknown_object_are_refused() {
    let m = mock(config()).await;
    for (path, status, param, message) in [
        (
            "/v1/subscriptions?customer=cus_x",
            400,
            "customer",
            "No such customer: 'cus_x'",
        ),
        (
            "/v1/subscriptions?price=price_x",
            400,
            "price",
            "No such price: 'price_x'",
        ),
        (
            "/v1/invoices?customer=cus_x",
            400,
            "customer",
            "No such customer: 'cus_x'",
        ),
        (
            "/v1/invoices?subscription=sub_x",
            404,
            "id",
            "No such subscription: 'sub_x'",
        ),
        (
            "/v1/invoiceitems?customer=cus_x",
            400,
            "customer",
            "No such customer: 'cus_x'",
        ),
        (
            "/v1/invoiceitems?invoice=in_x",
            400,
            "invoice",
            "No such invoice: 'in_x'",
        ),
        (
            "/v1/charges?customer=cus_x",
            400,
            "customer",
            "No such customer: 'cus_x'",
        ),
        (
            "/v1/payment_intents?customer=cus_x",
            400,
            "customer",
            "No such customer: 'cus_x'",
        ),
        (
            "/v1/payment_methods?customer=cus_x",
            400,
            "customer",
            "No such customer: 'cus_x'",
        ),
        (
            "/v1/prices?product=prod_x",
            400,
            "product",
            "No such product: 'prod_x'",
        ),
        (
            "/v1/refunds?charge=ch_x",
            400,
            "charge",
            "No such charge: 'ch_x'",
        ),
        (
            "/v1/refunds?payment_intent=pi_x",
            404,
            "payment_intent",
            "No such payment_intent: 'pi_x'",
        ),
        (
            "/v1/invoice_payments?invoice=in_x",
            400,
            "invoice",
            "No such invoice: 'in_x'",
        ),
        (
            "/v1/checkout/sessions?customer=cus_x",
            400,
            "customer",
            "No such customer: 'cus_x'",
        ),
    ] {
        assert_eq!(
            missing(&m, path, status).await,
            (param.to_string(), message.to_string()),
            "{path}"
        );
    }
    assert_valid(&m);
}

/// A deleted product as `prices?product=` is refused as an unknown one: 400
/// `resource_missing` on `product` (calibration T.27).
#[tokio::test]
async fn a_deleted_product_as_a_filter_is_refused() {
    let m = mock(config()).await;
    let product = create_product(&m, "Gone");
    m.run(
        &m.platform(),
        Flow::DeleteProduct {
            id: product.clone(),
        },
    )
    .unwrap();
    let path = format!("/v1/prices?product={product}");
    assert_eq!(
        missing(&m, &path, 400).await,
        (
            "product".to_string(),
            format!("No such product: '{product}'")
        ),
        "{path}"
    );
    assert_valid(&m);
}

/// The filters that Stripe does not judge: one naming an object that does not exist lists
/// nothing, 200 (calibration T.21).
#[tokio::test]
async fn filters_that_do_not_judge_their_object_list_nothing() {
    let m = mock(config()).await;
    for path in [
        "/v1/charges?payment_intent=pi_x",
        "/v1/checkout/sessions?payment_intent=pi_x",
        "/v1/checkout/sessions?subscription=sub_x",
        "/v1/invoice_payments?payment[type]=payment_intent&payment[payment_intent]=pi_x",
    ] {
        let r = get(&m, path).await;
        assert_eq!(r.status(), 200, "{path}");
        assert!(
            json(r).await["data"].as_array().unwrap().is_empty(),
            "{path}"
        );
    }
    assert_valid(&m);
}

/// A deleted customer as a filter: the payment methods and Checkout Sessions lists answer
/// 400 on it; the other lists filter by it as usual (calibration T.22, T.25, T.1).
#[tokio::test]
async fn a_deleted_customer_as_a_filter() {
    let m = mock(config()).await;
    let customer = create_customer(&m, None);
    m.run(
        &m.platform(),
        Flow::DeleteCustomer {
            id: customer.clone(),
        },
    )
    .unwrap();
    for list in ["/v1/payment_methods", "/v1/checkout/sessions"] {
        let path = format!("{list}?customer={customer}");
        assert_eq!(
            missing(&m, &path, 400).await,
            (
                "customer".to_string(),
                format!("No such customer: '{customer}'")
            ),
            "{path}"
        );
    }
    for list in [
        "/v1/invoices",
        "/v1/charges",
        "/v1/subscriptions",
        "/v1/invoiceitems",
        "/v1/payment_intents",
    ] {
        let path = format!("{list}?customer={customer}");
        assert_eq!(get(&m, &path).await.status(), 200, "{path}");
    }
    // The customer's payment methods sub-list is 404 on `id`, as for an unknown customer
    // (T.20); an unknown cursor is judged first, 400 (T.23, T.25).
    let path = format!("/v1/customers/{customer}/payment_methods");
    assert_eq!(
        missing(&m, &path, 404).await,
        ("id".to_string(), format!("No such customer: '{customer}'")),
        "{path}"
    );
    let path = format!("/v1/customers/{customer}/payment_methods?starting_after=pm_x");
    assert_eq!(
        missing(&m, &path, 400).await,
        (
            "starting_after".to_string(),
            "No such PaymentMethod: 'pm_x'".to_string()
        ),
        "{path}"
    );
    assert_valid(&m);
}

/// When the parent (or a filter's object) and the cursor both name nothing, the error names
/// the one that Stripe checks first (calibration T.23).
#[tokio::test]
async fn the_parent_or_the_cursor_is_named_first_as_on_stripe() {
    let m = mock(config()).await;
    for (path, status, param) in [
        (
            "/v1/subscriptions?customer=cus_x&starting_after=sub_x",
            400,
            "customer",
        ),
        (
            "/v1/subscriptions?price=price_x&starting_after=sub_x",
            400,
            "price",
        ),
        (
            "/v1/subscription_items?subscription=sub_x&starting_after=si_x",
            400,
            "subscription",
        ),
        (
            "/v1/invoices/in_x/lines?starting_after=il_x",
            404,
            "invoice",
        ),
        (
            "/v1/charges/ch_x/refunds?starting_after=re_x",
            404,
            "charge",
        ),
        (
            "/v1/customers/cus_x/payment_methods?starting_after=pm_x",
            400,
            "starting_after",
        ),
        (
            "/v1/invoices?customer=cus_x&starting_after=in_x",
            400,
            "starting_after",
        ),
        (
            "/v1/invoices?subscription=sub_x&starting_after=in_x",
            400,
            "starting_after",
        ),
        (
            "/v1/invoiceitems?invoice=in_x&starting_after=ii_x",
            400,
            "starting_after",
        ),
        (
            "/v1/charges?customer=cus_x&starting_after=ch_x",
            400,
            "starting_after",
        ),
        (
            "/v1/payment_intents?customer=cus_x&starting_after=pi_x",
            400,
            "starting_after",
        ),
        (
            "/v1/payment_methods?customer=cus_x&starting_after=pm_x",
            400,
            "starting_after",
        ),
        (
            "/v1/prices?product=prod_x&starting_after=price_x",
            400,
            "starting_after",
        ),
        (
            "/v1/refunds?charge=ch_x&starting_after=re_x",
            400,
            "starting_after",
        ),
        (
            "/v1/checkout/sessions?customer=cus_x&starting_after=cs_x",
            400,
            "starting_after",
        ),
        (
            "/v1/invoice_payments?invoice=in_x&starting_after=inpay_x",
            404,
            "invoice_payment",
        ),
    ] {
        assert_eq!(missing(&m, path, status).await.0, param, "{path}");
    }
    assert_valid(&m);
}

/// An unknown cursor names the cursor, except on invoice payments; the noun of its message
/// is Stripe's (calibration T.24).
#[tokio::test]
async fn an_unknown_cursor_names_its_param_and_noun() {
    let m = mock(config()).await;
    for (path, status, param, message) in [
        (
            "/v1/invoice_payments?starting_after=inpay_x",
            404,
            "invoice_payment",
            "No such invoice_payment: 'inpay_x'",
        ),
        (
            "/v1/invoice_payments?ending_before=inpay_x",
            404,
            "invoice_payment",
            "No such invoice_payment: 'inpay_x'",
        ),
        (
            "/v1/payment_methods?customer=cus_x&starting_after=pm_x",
            400,
            "starting_after",
            "No such PaymentMethod: 'pm_x'",
        ),
        (
            "/v1/payment_intents?starting_after=pi_x",
            400,
            "starting_after",
            "No such paymentintent: 'pi_x'",
        ),
        (
            "/v1/invoiceitems?starting_after=ii_x",
            400,
            "starting_after",
            "No such invoice item: 'ii_x'",
        ),
        (
            "/v1/checkout/sessions?ending_before=cs_x",
            400,
            "ending_before",
            "No such checkout session: 'cs_x'",
        ),
        (
            "/v1/invoices?starting_after=in_x",
            400,
            "starting_after",
            "No such invoice: 'in_x'",
        ),
        (
            "/v1/accounts?starting_after=acct_x",
            400,
            "starting_after",
            "No such account: 'acct_x'",
        ),
        (
            "/v1/refunds?starting_after=re_x",
            400,
            "starting_after",
            "No such refund: 're_x'",
        ),
    ] {
        assert_eq!(
            missing(&m, path, status).await,
            (param.to_string(), message.to_string()),
            "{path}"
        );
    }
    assert_valid(&m);
}
