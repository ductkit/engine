//! Checkout sessions over HTTP, made by the checkout flows: list and retrieve at every
//! version, the list's filters, expansion of the session's links, and when an open session
//! first appears in each switch position.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{get, get_with, json, mock, page_all};
use ductkit_stripe_mock::{ApiVersion, CheckoutMode, Config, Flow, MockStripe, ObjectType};
use ductkit_stripe_world::{Interval, Recurring};
use serde_json::Value;

const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(24 * 3600);

fn created(m: &MockStripe, flow: Flow, ty: ObjectType) -> String {
    m.run(&m.platform(), flow)
        .expect("the flow runs")
        .created
        .iter()
        .find(|k| k.ty == ty)
        .unwrap_or_else(|| panic!("no {ty:?} created"))
        .id
        .clone()
}

fn customer(m: &MockStripe, name: &str) -> String {
    created(
        m,
        Flow::CreateCustomer {
            email: Some(format!("{}@example.com", name.to_lowercase())),
            name: Some(name.into()),
        },
        ObjectType::Customer,
    )
}

/// A one-time and a monthly usd price.
fn prices(m: &MockStripe) {
    let product = created(
        m,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    for recurring in [
        None,
        Some(Recurring {
            interval: Interval::Month,
            interval_count: 1,
        }),
    ] {
        m.run(
            &m.platform(),
            Flow::CreatePrice {
                product: product.clone(),
                unit_amount: 1200,
                currency: "usd".into(),
                recurring,
            },
        )
        .unwrap();
    }
}

fn open(m: &MockStripe, customer: &str, mode: CheckoutMode, completes: bool) {
    m.run(
        &m.platform(),
        Flow::Checkout {
            customer: customer.to_owned(),
            mode: Some(mode),
            completes: Some(completes),
        },
    )
    .expect("the session opens");
}

fn ids(list: &[Value]) -> BTreeSet<String> {
    list.iter()
        .map(|o| o["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Sessions in every end state: (payment-mode complete, subscription-mode complete,
/// expired) and the customers' IDs, with silent changes on.
async fn ended() -> (MockStripe, Vec<Value>, Vec<String>) {
    let m = mock(Config::new(7, ApiVersion::Endive)).await;
    prices(&m);
    let customers: Vec<String> = ["Pays", "Subscribes", "Leaves"]
        .iter()
        .map(|n| customer(&m, n))
        .collect();
    open(&m, &customers[0], CheckoutMode::Payment, true);
    open(&m, &customers[1], CheckoutMode::Subscription, true);
    open(&m, &customers[2], CheckoutMode::Payment, false);
    m.step(DAY + MINUTE).await.unwrap();
    let mut sessions = page_all(&m, "/v1/checkout/sessions").await;
    sessions.sort_by_key(|s| {
        let c = s["customer"].as_str().unwrap().to_owned();
        customers.iter().position(|x| *x == c).unwrap()
    });
    (m, sessions, customers)
}

#[tokio::test]
async fn sessions_list_and_retrieve_at_every_version() {
    let (m, sessions, _) = ended().await;
    assert_eq!(sessions.len(), 3);
    for v in ApiVersion::ALL {
        let h = [("Stripe-Version", v.as_str())];
        let r = get_with(&m, "/v1/checkout/sessions?limit=10", &h).await;
        assert_eq!(r.status(), 200, "{}", v.as_str());
        let page = json(r).await;
        assert_eq!(ids(page["data"].as_array().unwrap()), ids(&sessions));
        for s in page["data"].as_array().unwrap() {
            let id = s["id"].as_str().unwrap();
            assert!(id.starts_with("cs_test_"));
            let r = get_with(&m, &format!("/v1/checkout/sessions/{id}"), &h).await;
            assert_eq!(r.status(), 200);
            let body = json(r).await;
            assert_eq!(&body, s, "{id} at {}", v.as_str());
            assert_eq!(body["object"], "checkout.session");
            let ui = if v == ApiVersion::Acacia {
                "hosted"
            } else {
                "hosted_page"
            };
            assert_eq!(body["ui_mode"], ui);
        }
    }
    let r = get(&m, "/v1/checkout/sessions/cs_test_nothing").await;
    assert_eq!(r.status(), 404);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn session_filters() {
    let (m, sessions, customers) = ended().await;
    let listed = |q: String| {
        let m = &m;
        async move { ids(&page_all(m, &format!("/v1/checkout/sessions?{q}")).await) }
    };
    let id = |i: usize| BTreeSet::from([sessions[i]["id"].as_str().unwrap().to_owned()]);
    assert_eq!(listed(format!("customer={}", customers[1])).await, id(1));
    let pi = sessions[0]["payment_intent"].as_str().unwrap();
    assert_eq!(listed(format!("payment_intent={pi}")).await, id(0));
    let sub = sessions[1]["subscription"].as_str().unwrap();
    assert_eq!(listed(format!("subscription={sub}")).await, id(1));
    assert_eq!(listed("status=expired".into()).await, id(2));
    assert_eq!(listed("status=complete".into()).await.len(), 2);
    assert!(listed("status=open".into()).await.is_empty());
    let created = sessions[0]["created"].as_i64().unwrap();
    assert_eq!(listed(format!("created[gte]={created}")).await.len(), 3);
    assert!(listed(format!("created[gt]={created}")).await.is_empty());
    for bad in [
        "status=paid",
        "status=",
        "created[gt]=soon",
        "customer=",
        "payment_intent=",
        "subscription=",
    ] {
        let r = get(&m, &format!("/v1/checkout/sessions?{bad}")).await;
        assert_eq!(r.status(), 400, "{bad}");
    }
}

#[tokio::test]
async fn session_links_expand() {
    let (m, sessions, customers) = ended().await;
    let expand = "expand[]=customer&expand[]=payment_intent&expand[]=subscription&expand[]=invoice";
    for v in ApiVersion::ALL {
        let h = [("Stripe-Version", v.as_str())];
        for (i, s) in sessions.iter().enumerate() {
            let id = s["id"].as_str().unwrap();
            let r = get_with(&m, &format!("/v1/checkout/sessions/{id}?{expand}"), &h).await;
            assert_eq!(r.status(), 200);
            let body = json(r).await;
            assert_eq!(body["customer"]["id"], customers[i].as_str());
            assert_eq!(body["customer"]["object"], "customer");
            for (field, object) in [
                ("payment_intent", "payment_intent"),
                ("subscription", "subscription"),
                ("invoice", "invoice"),
            ] {
                match s[field].as_str() {
                    Some(linked) => {
                        assert_eq!(body[field]["id"], linked, "{field}");
                        assert_eq!(body[field]["object"], object, "{field}");
                    }
                    None => assert_eq!(body[field], Value::Null, "{field}"),
                }
            }
        }
    }
    // Every link is set on some session.
    assert!(sessions[0]["payment_intent"].is_string());
    assert!(sessions[1]["subscription"].is_string() && sessions[1]["invoice"].is_string());
    // Expanded in a list too.
    let page = json(get(&m, "/v1/checkout/sessions?expand[]=data.customer").await).await;
    assert!(
        page["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["customer"]["object"] == "customer")
    );
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// With silent changes on, an open session is listed at once, with no event; with them off,
/// it is absent until its completing step, which names it in `checkout.session.completed`.
#[tokio::test]
async fn an_open_session_appears_as_the_switch_says() {
    for silent_changes in [true, false] {
        let m = mock(Config {
            silent_changes,
            ..Config::new(7, ApiVersion::Endive)
        })
        .await;
        prices(&m);
        let cus = customer(&m, "Jo");
        let events = json(get(&m, "/v1/events?limit=100").await).await["data"]
            .as_array()
            .unwrap()
            .len();
        open(&m, &cus, CheckoutMode::Payment, true);
        let listed = page_all(&m, "/v1/checkout/sessions").await;
        let now = json(get(&m, "/v1/events?limit=100").await).await["data"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(
            now, events,
            "opening sends no event (silent {silent_changes})"
        );
        if silent_changes {
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0]["status"], "open");
            assert!(listed[0]["url"].is_string());
        } else {
            assert!(listed.is_empty(), "listed before its event");
        }
        m.step(30 * MINUTE).await.unwrap();
        let listed = page_all(&m, "/v1/checkout/sessions").await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["status"], "complete");
        let completed = json(get(&m, "/v1/events?type=checkout.session.completed").await).await;
        let data = completed["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["data"]["object"]["id"], listed[0]["id"]);
        assert_eq!(m.validation_failures(), Vec::<String>::new());
    }
}

/// The item list that `expand[]=line_items` embeds and the sub-list serves, for the session
/// `s` as an unexpanded read renders it: one item per line, in the order of the lines.
fn check_items(v: ApiVersion, s: &Value, items: &[Value]) {
    let id = s["id"].as_str().unwrap();
    assert_eq!(items.len(), 1, "{id}: the checkout flow sells one line");
    let item = &items[0];
    // `li_` and 24 letters or digits (calibration T.28).
    let item_id = item["id"].as_str().unwrap();
    let rest = item_id.strip_prefix("li_").expect("the prefix li_");
    assert_eq!(rest.len(), 24, "{item_id}");
    assert!(rest.bytes().all(|b| b.is_ascii_alphanumeric()), "{item_id}");
    assert_eq!(item["object"], "item");
    assert_eq!(item["currency"], s["currency"]);
    assert_eq!(item["description"], "Plan", "the product's name");
    assert_eq!(item["amount_discount"], 0);
    assert_eq!(item["amount_tax"], 0);
    assert_eq!(item["amount_subtotal"], s["amount_total"]);
    assert_eq!(item["amount_total"], s["amount_total"]);
    let quantity = item["quantity"].as_i64().unwrap();
    assert!((1..=5).contains(&quantity), "{item}");
    assert_eq!(item["price"]["object"], "price");
    assert_eq!(item["price"]["unit_amount"], 1200);
    assert_eq!(
        item["amount_total"].as_i64().unwrap(),
        1200 * quantity,
        "{item}"
    );
    assert!(item["price"]["product"].is_string(), "not expanded: {item}");
    assert!(item.get("discounts").is_none() && item.get("taxes").is_none());
    if v == ApiVersion::Acacia {
        assert!(item.get("metadata").is_none() && item.get("adjustable_quantity").is_none());
    } else {
        assert_eq!(item["metadata"], serde_json::json!({}), "{item}");
        assert_eq!(item["adjustable_quantity"], Value::Null, "{item}");
    }
}

/// `expand[]=line_items` on retrieve and `expand[]=data.line_items` on the list embed the
/// session's items at every version; without it the field is absent.
#[tokio::test]
async fn line_items_expand_on_retrieve_and_list() {
    let (m, sessions, _) = ended().await;
    for v in ApiVersion::ALL {
        let h = [("Stripe-Version", v.as_str())];
        let list =
            json(get_with(&m, "/v1/checkout/sessions?expand[]=data.line_items", &h).await).await;
        let listed = list["data"].as_array().expect("a list");
        assert_eq!(listed.len(), sessions.len(), "{}", v.as_str());
        for s in &sessions {
            let id = s["id"].as_str().unwrap();
            let plain = json(get_with(&m, &format!("/v1/checkout/sessions/{id}"), &h).await).await;
            assert!(plain.get("line_items").is_none(), "{}: {plain}", v.as_str());
            let r = get_with(
                &m,
                &format!("/v1/checkout/sessions/{id}?expand[]=line_items"),
                &h,
            )
            .await;
            assert_eq!(r.status(), 200, "{}", v.as_str());
            let body = json(r).await;
            let from_list = listed.iter().find(|x| x["id"] == id).expect("listed");
            for embedded in [&body["line_items"], &from_list["line_items"]] {
                assert_eq!(embedded["object"], "list", "{}: {embedded}", v.as_str());
                assert_eq!(embedded["has_more"], false);
                // Stripe sends no total_count on this list (calibration T.28).
                assert!(embedded.get("total_count").is_none(), "{embedded}");
                assert_eq!(
                    embedded["url"],
                    format!("/v1/checkout/sessions/{id}/line_items")
                );
                check_items(v, &plain, embedded["data"].as_array().unwrap());
            }
            // The sub-list serves the same items.
            let r = get_with(&m, &format!("/v1/checkout/sessions/{id}/line_items"), &h).await;
            assert_eq!(r.status(), 200, "{}", v.as_str());
            let page = json(r).await;
            assert_eq!(page["object"], "list");
            assert_eq!(page["has_more"], false);
            assert_eq!(
                page["url"],
                format!("/v1/checkout/sessions/{id}/line_items")
            );
            assert_eq!(page["data"], body["line_items"]["data"], "{}", v.as_str());
        }
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// The item's price expands its product, below the embedded list and on the sub-list.
#[tokio::test]
async fn line_item_price_product_expands() {
    let (m, sessions, _) = ended().await;
    let id = sessions[0]["id"].as_str().unwrap();
    for path in [
        format!("/v1/checkout/sessions/{id}?expand[]=line_items.data.price.product"),
        "/v1/checkout/sessions?expand[]=data.line_items.data.price.product".to_string(),
        format!("/v1/checkout/sessions/{id}/line_items?expand[]=data.price.product"),
    ] {
        let r = get(&m, &path).await;
        assert_eq!(r.status(), 200, "{path}");
        let body = json(r).await;
        let items = if body["object"] == "list" && body["url"] == "/v1/checkout/sessions" {
            body["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["id"] == id)
                .unwrap()["line_items"]["data"]
                .clone()
        } else if body["object"] == "list" {
            body["data"].clone()
        } else {
            body["line_items"]["data"].clone()
        };
        assert_eq!(items[0]["price"]["product"]["object"], "product", "{path}");
        assert_eq!(items[0]["price"]["product"]["name"], "Plan", "{path}");
    }
    // A path that names no field of an item is refused.
    let r = get(
        &m,
        &format!("/v1/checkout/sessions/{id}/line_items?expand[]=data.bogus"),
    )
    .await;
    assert_eq!(r.status(), 400);
    // Stripe's error (calibration T.28): no code, no param.
    let error = &json(r).await["error"];
    assert_eq!(error["type"], "invalid_request_error");
    assert_eq!(
        error["message"],
        "This property cannot be expanded (data.bogus)."
    );
    assert!(error.get("code").is_none_or(Value::is_null), "{error}");
    assert!(error.get("param").is_none_or(Value::is_null), "{error}");
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// `discounts` and `taxes` of an item are includable: absent by default, and empty lists
/// (the mock has no discounts and no tax) when `expand[]` names them, on the session, on the
/// list and on the sub-list. Any other path below `line_items` is refused on each route.
#[tokio::test]
async fn line_item_discounts_and_taxes_are_includable() {
    let (m, sessions, _) = ended().await;
    let id = sessions[0]["id"].as_str().unwrap();
    for v in ApiVersion::ALL {
        let h = [("Stripe-Version", v.as_str())];
        for path in [
            format!(
                "/v1/checkout/sessions/{id}?expand[]=line_items.data.discounts&expand[]=line_items.data.taxes"
            ),
            "/v1/checkout/sessions?expand[]=data.line_items.data.discounts&expand[]=data.line_items.data.taxes"
                .to_string(),
            format!(
                "/v1/checkout/sessions/{id}/line_items?expand[]=data.discounts&expand[]=data.taxes"
            ),
        ] {
            let r = get_with(&m, &path, &h).await;
            assert_eq!(r.status(), 200, "{} {path}", v.as_str());
            let body = json(r).await;
            let items = if body["url"] == "/v1/checkout/sessions" {
                body["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|s| s["id"] == id)
                    .unwrap()["line_items"]["data"]
                    .clone()
            } else if body["object"] == "list" {
                body["data"].clone()
            } else {
                body["line_items"]["data"].clone()
            };
            let item = &items[0];
            assert_eq!(item["object"], "item", "{path}");
            assert_eq!(item["discounts"], serde_json::json!([]), "{path}");
            assert_eq!(item["taxes"], serde_json::json!([]), "{path}");
        }
        // Paths below `discounts` and `taxes` (Stripe expands an item's
        // `discounts[].discount` and `taxes[].rate`) are accepted on each route. The lists
        // are empty, so they expand nothing.
        for path in [
            format!(
                "/v1/checkout/sessions/{id}?expand[]=line_items.data.discounts.discount&expand[]=line_items.data.taxes.rate"
            ),
            format!(
                "/v1/checkout/sessions/{id}/line_items?expand[]=data.discounts.discount&expand[]=data.taxes.rate"
            ),
        ] {
            let r = get_with(&m, &path, &h).await;
            assert_eq!(r.status(), 200, "{} {path}", v.as_str());
            let body = json(r).await;
            let items = if body["object"] == "list" {
                body["data"].clone()
            } else {
                body["line_items"]["data"].clone()
            };
            assert_eq!(items[0]["discounts"], serde_json::json!([]), "{path}");
            assert_eq!(items[0]["taxes"], serde_json::json!([]), "{path}");
        }
        // One of the two alone.
        let body = json(
            get_with(
                &m,
                &format!("/v1/checkout/sessions/{id}?expand[]=line_items.data.taxes"),
                &h,
            )
            .await,
        )
        .await;
        let item = &body["line_items"]["data"][0];
        assert_eq!(item["taxes"], serde_json::json!([]));
        assert!(item.get("discounts").is_none(), "{item}");
    }
    for path in [
        format!("/v1/checkout/sessions/{id}?expand[]=line_items.data.bogus"),
        format!("/v1/checkout/sessions/{id}?expand[]=line_items.foo"),
        format!("/v1/checkout/sessions/{id}?expand[]=line_items.data"),
        "/v1/checkout/sessions?expand[]=data.line_items.data.bogus".to_string(),
    ] {
        let r = get(&m, &path).await;
        assert_eq!(r.status(), 400, "{path}");
        let body = json(r).await;
        assert_eq!(body["error"]["param"], "expand", "{path}");
    }
    // The sub-list's other refusals keep the mock's error (assumed).
    for bad in ["nonsense", "data.price.bogus", "data.price.product.a.b.c"] {
        let path = format!("/v1/checkout/sessions/{id}/line_items?expand[]={bad}");
        let r = get(&m, &path).await;
        assert_eq!(r.status(), 400, "{path}");
        let body = json(r).await;
        assert_eq!(body["error"]["param"], "expand", "{path}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("Invalid expand path: "),
            "{path}: {body}"
        );
    }
    // The sub-list answers as Stripe does (calibration T.28): 400 with no param.
    let path = format!("/v1/checkout/sessions/{id}/line_items?expand[]=data.bogus");
    let r = get(&m, &path).await;
    assert_eq!(r.status(), 400, "{path}");
    let body = json(r).await;
    assert_eq!(
        body["error"]["message"], "This property cannot be expanded (data.bogus).",
        "{path}"
    );
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// The sub-list pages with `limit`, `starting_after` and `ending_before`; a cursor that is
/// no item of the session is 400, an unknown session 404, and a session of another scope is
/// unknown.
#[tokio::test]
async fn line_items_sub_list_pages_and_refuses() {
    let (m, sessions, _) = ended().await;
    let id = sessions[0]["id"].as_str().unwrap();
    let path = format!("/v1/checkout/sessions/{id}/line_items");
    let all = json(get(&m, &path).await).await;
    let item = all["data"][0]["id"].as_str().unwrap().to_owned();
    let page = json(get(&m, &format!("{path}?limit=1")).await).await;
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    assert_eq!(page["has_more"], false);
    for cursor in ["starting_after", "ending_before"] {
        let r = get(&m, &format!("{path}?{cursor}={item}")).await;
        assert_eq!(r.status(), 200, "{cursor}");
        let page = json(r).await;
        assert_eq!(page["data"], serde_json::json!([]), "{cursor}");
        assert_eq!(page["has_more"], false, "{cursor}");
    }
    // An item of another session is no position in this one.
    let other = sessions[1]["id"].as_str().unwrap();
    let other_item = json(get(&m, &format!("/v1/checkout/sessions/{other}/line_items")).await)
        .await["data"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for bad in ["li_nothing", other_item.as_str()] {
        let r = get(&m, &format!("{path}?starting_after={bad}")).await;
        assert_eq!(r.status(), 400, "{bad}");
        let body = json(r).await;
        assert_eq!(body["error"]["code"], "resource_missing", "{bad}");
        assert_eq!(body["error"]["param"], "starting_after", "{bad}");
        assert_eq!(
            body["error"]["message"],
            format!("No such lineitem: '{bad}'"),
            "{bad}"
        );
    }
    let r = get(&m, &format!("{path}?bogus=1")).await;
    assert_eq!(r.status(), 400);
    assert_eq!(json(r).await["error"]["code"], "parameter_unknown");
    // An unknown session is 404 on `session` (calibration T.28).
    let r = get(&m, "/v1/checkout/sessions/cs_test_nothing/line_items").await;
    assert_eq!(r.status(), 404);
    let body = json(r).await;
    assert_eq!(body["error"]["code"], "resource_missing");
    assert_eq!(body["error"]["param"], "session");
    assert_eq!(
        body["error"]["message"],
        "No such checkout session: 'cs_test_nothing'"
    );
    // An unknown session with a cursor that names nothing: the cursor is judged first (T.28).
    for cursor in ["starting_after", "ending_before"] {
        let r = get(
            &m,
            &format!("/v1/checkout/sessions/cs_test_nothing/line_items?{cursor}=li_nothing"),
        )
        .await;
        assert_eq!(r.status(), 400, "{cursor}");
        let body = json(r).await;
        assert_eq!(body["error"]["code"], "resource_missing", "{cursor}");
        assert_eq!(body["error"]["param"], cursor);
        assert_eq!(body["error"]["message"], "No such lineitem: 'li_nothing'");
    }
    // A connected account sees its own sessions and none of the platform's.
    let acct = m.connect_account().unwrap();
    let r = get_with(&m, &path, &[("Stripe-Account", acct.as_str())]).await;
    assert_eq!(r.status(), 404);
    let product = m
        .run(
            &acct,
            Flow::CreateProduct {
                name: "Plan".into(),
            },
        )
        .unwrap()
        .created[0]
        .id
        .clone();
    m.run(
        &acct,
        Flow::CreatePrice {
            product,
            unit_amount: 1200,
            currency: "usd".into(),
            recurring: None,
        },
    )
    .unwrap();
    let cus = m
        .run(
            &acct,
            Flow::CreateCustomer {
                email: None,
                name: Some("Connected".into()),
            },
        )
        .unwrap()
        .created[0]
        .id
        .clone();
    let session = m
        .run(
            &acct,
            Flow::Checkout {
                customer: cus,
                mode: Some(CheckoutMode::Payment),
                completes: Some(false),
            },
        )
        .unwrap();
    let session = session
        .created
        .iter()
        .find(|k| k.ty == ObjectType::CheckoutSession)
        .map(|k| k.id.clone());
    // With silent changes on, the open session is written at once.
    let session = session.expect("an open session is created");
    let in_acct = format!("/v1/checkout/sessions/{session}/line_items");
    let h = [("Stripe-Account", acct.as_str())];
    let r = get_with(&m, &in_acct, &h).await;
    assert_eq!(r.status(), 200);
    let page = json(r).await;
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    let r = get_with(
        &m,
        &format!("/v1/checkout/sessions/{session}?expand[]=line_items"),
        &h,
    )
    .await;
    assert_eq!(r.status(), 200);
    assert_eq!(json(r).await["line_items"]["data"], page["data"]);
    assert_eq!(get(&m, &in_acct).await.status(), 404, "not the platform's");
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}
