//! Checkout sessions over HTTP, made by the checkout flows: list and retrieve at every
//! version, the list's filters, expansion of the session's links, and when an open session
//! first appears in each switch position.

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
