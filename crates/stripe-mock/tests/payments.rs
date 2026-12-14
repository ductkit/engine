//! Payment objects over HTTP, made by the payment flows (spec 5.3, 8.4): rendering and
//! validation at every version, list filters and order, cursor confinement, embedded
//! refunds, the customer's payment methods, expansion, and payment events on both event
//! APIs and in webhooks.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::{Receiver, get, get_with, json, mock, page_all};
use ductkit_stripe_mock::{
    ApiVersion, Config, DestinationConfig, Flow, FlowError, MockError, MockStripe, ObjectType,
    PayloadFormat,
};
use serde_json::Value;

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

/// A config whose payments attach their cards (spec 8.6), so that a customer has payment
/// methods to list and detach.
fn attaching_config() -> Config {
    Config {
        silent_changes: false,
        ..config()
    }
}

fn create_customer(m: &MockStripe) -> String {
    let run = m
        .run(
            &m.platform(),
            Flow::CreateCustomer {
                email: None,
                name: Some("Jo".into()),
            },
        )
        .expect("customer created");
    run.created[0].id.clone()
}

/// The IDs a succeeded one-off payment created.
struct Paid {
    intent: String,
    charge: String,
    card: Option<String>,
}

fn pay(m: &MockStripe, customer: Option<&str>, amount: i64) -> Paid {
    let run = m
        .run(
            &m.platform(),
            Flow::OneOffPayment {
                customer: customer.map(str::to_owned),
                amount,
                currency: "usd".into(),
                fail: Some(false),
            },
        )
        .expect("payment runs");
    let id = |ty: ObjectType| {
        run.created
            .iter()
            .find(|k| k.ty == ty)
            .map(|k| k.id.clone())
    };
    Paid {
        intent: id(ObjectType::PaymentIntent).unwrap(),
        charge: id(ObjectType::Charge).unwrap(),
        card: id(ObjectType::PaymentMethod),
    }
}

fn refund(m: &MockStripe, charge: &str, amount: i64) -> String {
    let run = m
        .run(
            &m.platform(),
            Flow::Refund {
                charge: charge.to_owned(),
                amount: Some(amount),
            },
        )
        .expect("refund runs");
    run.created[0].id.clone()
}

fn ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .map(|o| o["id"].as_str().unwrap().to_string())
        .collect()
}

/// `GET path` at version `v`, asserting 200; the body.
async fn ok_at(m: &MockStripe, v: ApiVersion, path: &str) -> Value {
    let r = get_with(m, path, &[("Stripe-Version", v.as_str())]).await;
    let status = r.status();
    let body = json(r).await;
    assert_eq!(status, 200, "GET {path} at {}: {body}", v.as_str());
    body
}

fn assert_valid(m: &MockStripe) {
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn a_payment_is_served_on_both_event_apis_and_delivered() {
    let rx = Receiver::ok().await;
    let m = mock(config()).await;
    let snapshot = |name: &str, version: ApiVersion| DestinationConfig {
        name: name.to_string(),
        url: rx.url(&format!("/{name}")),
        payload: PayloadFormat::Snapshot,
        enabled_events: vec!["charge.succeeded".into(), "charge.updated".into()],
        secret: "whsec_test_one".into(),
        api_version: Some(version),
        connect: false,
        events_from: Vec::new(),
    };
    for v in ApiVersion::ALL {
        m.add_destination(snapshot(v.as_str(), v)).unwrap();
    }
    m.add_destination(DestinationConfig {
        payload: PayloadFormat::Thin,
        enabled_events: vec!["v1.charge.succeeded".into()],
        api_version: None,
        ..snapshot("thin", ApiVersion::Endive)
    })
    .unwrap();
    let paid = pay(&m, None, 1999);

    let timeline = m.event_timeline();
    let succeeded = timeline
        .iter()
        .find(|e| e.ty == "charge.succeeded")
        .expect("charge.succeeded")
        .clone();
    for v in ApiVersion::ALL {
        let page = ok_at(&m, v, "/v1/events?type=charge.succeeded").await;
        let data = page["data"].as_array().unwrap();
        assert_eq!(ids(data), std::slice::from_ref(&succeeded.id));
        assert_eq!(data[0]["data"]["object"]["id"], paid.charge.as_str());
        assert_eq!(
            data[0]["data"]["object"]["balance_transaction"],
            Value::Null
        );
    }
    let thin_id = succeeded.thin_id.clone().expect("a thin twin");
    let thin = ok_at(
        &m,
        ApiVersion::Endive,
        &format!("/v2/core/events/{thin_id}"),
    )
    .await;
    assert_eq!(thin["type"], "v1.charge.succeeded");
    assert_eq!(thin["snapshot_event"], succeeded.id.as_str());
    assert_eq!(thin["related_object"]["id"], paid.charge.as_str());
    let url = thin["related_object"]["url"].as_str().unwrap().to_string();
    assert_eq!(url, format!("/v1/charges/{}", paid.charge));
    ok_at(&m, ApiVersion::Endive, &url).await;
    let listed = ok_at(
        &m,
        ApiVersion::Endive,
        &format!("/v2/core/events?object_id={}", paid.charge),
    )
    .await;
    assert!(ids(listed["data"].as_array().unwrap()).contains(&thin_id));

    // The fill-in 3 s later is an event too; the snapshot destinations get both.
    m.step(Duration::from_secs(5)).await.unwrap();
    let got = rx.requests();
    for v in ApiVersion::ALL {
        let bodies: Vec<Value> = got
            .iter()
            .filter(|r| r.path == format!("/{}", v.as_str()))
            .map(|r| r.json())
            .collect();
        let types: Vec<&str> = bodies.iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(
            types,
            ["charge.succeeded", "charge.updated"],
            "{}",
            v.as_str()
        );
        assert_eq!(bodies[1]["api_version"], v.as_str());
        let txn = bodies[1]["data"]["object"]["balance_transaction"]
            .as_str()
            .unwrap();
        assert!(txn.starts_with("txn_"), "{txn}");
    }
    let thin_got: Vec<Value> = got
        .iter()
        .filter(|r| r.path == "/thin")
        .map(|r| r.json())
        .collect();
    assert_eq!(thin_got.len(), 1);
    assert_eq!(thin_got[0]["id"], thin_id.as_str());

    // Every payment object and list validates at every version.
    for v in ApiVersion::ALL {
        for path in [
            format!("/v1/payment_intents/{}", paid.intent),
            format!("/v1/charges/{}", paid.charge),
            format!("/v1/payment_methods/{}", paid.card.clone().unwrap()),
            "/v1/payment_intents".into(),
            "/v1/charges".into(),
            "/v1/payment_methods".into(),
            "/v1/events".into(),
        ] {
            ok_at(&m, v, &path).await;
        }
    }
    assert_valid(&m);
}

#[tokio::test]
async fn payment_lists_filter_and_order_real_objects() {
    let m = mock(config()).await;
    let (a, b) = (create_customer(&m), create_customer(&m));
    let pa = pay(&m, Some(&a), 1000);
    m.step(Duration::from_secs(10)).await.unwrap();
    let pb = pay(&m, Some(&b), 2000);
    let anon = pay(&m, None, 3000);
    m.step(Duration::from_secs(10)).await.unwrap();
    let r1 = refund(&m, &pa.charge, 100);
    m.step(Duration::from_secs(10)).await.unwrap();
    let r2 = refund(&m, &pa.charge, 200);
    let r3 = refund(&m, &pb.charge, 300);

    for v in ApiVersion::ALL {
        let m = &m;
        let list = |path: String| async move {
            let body = ok_at(m, v, &path).await;
            ids(body["data"].as_array().unwrap())
        };
        assert_eq!(
            list("/v1/payment_intents".into()).await,
            [anon.intent.clone(), pb.intent.clone(), pa.intent.clone()]
        );
        assert_eq!(
            list(format!("/v1/payment_intents?customer={a}")).await,
            std::slice::from_ref(&pa.intent)
        );
        assert_eq!(
            list(format!("/v1/charges?customer={b}")).await,
            std::slice::from_ref(&pb.charge)
        );
        assert_eq!(
            list(format!("/v1/charges?payment_intent={}", anon.intent)).await,
            std::slice::from_ref(&anon.charge)
        );
        // Newest first; at one instant, the later creation first.
        assert_eq!(
            list("/v1/refunds".into()).await,
            [r3.clone(), r2.clone(), r1.clone()]
        );
        assert_eq!(
            list(format!("/v1/refunds?charge={}", pa.charge)).await,
            [r2.clone(), r1.clone()]
        );
        assert_eq!(
            list(format!("/v1/refunds?payment_intent={}", pb.intent)).await,
            std::slice::from_ref(&r3)
        );
        let created = ok_at(m, v, &format!("/v1/refunds/{r2}")).await["created"]
            .as_i64()
            .unwrap();
        assert_eq!(
            list(format!("/v1/refunds?created[gte]={created}")).await,
            [r3.clone(), r2.clone()]
        );
        let body = ok_at(m, v, &format!("/v1/charges/{}", pa.charge)).await;
        assert_eq!(body["amount_refunded"], 300);
        assert_eq!(body["refunded"], false);
        for id in [r1.clone(), r2.clone(), r3.clone()] {
            let body = ok_at(m, v, &format!("/v1/refunds/{id}")).await;
            assert_eq!(body["object"], "refund");
        }
    }
    assert_valid(&m);
}

/// `charge.refunded` carries what the charge showed before (D.4); the refund's events come
/// first (A.14).
#[tokio::test]
async fn charge_refunded_shows_what_was_refunded_before() {
    let m = mock(config()).await;
    let ch = pay(&m, None, 1000).charge;
    refund(&m, &ch, 400);
    refund(&m, &ch, 600);
    let page = ok_at(&m, ApiVersion::Endive, "/v1/events?type=charge.refunded").await;
    let data = page["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    // Newest first.
    let (second, first) = (&data[0]["data"], &data[1]["data"]);
    assert_eq!(first["object"]["amount_refunded"], 400);
    assert_eq!(first["previous_attributes"]["amount_refunded"], 0);
    assert_eq!(second["object"]["amount_refunded"], 1000);
    assert_eq!(second["object"]["refunded"], true);
    assert_eq!(second["previous_attributes"]["amount_refunded"], 400);
    assert_eq!(second["previous_attributes"]["refunded"], false);
    let types: Vec<String> = m.event_timeline().iter().map(|e| e.ty.clone()).collect();
    assert_eq!(
        types[types.len() - 2..],
        ["refund.created".to_string(), "charge.refunded".to_string()]
    );
    assert_valid(&m);
}

/// A refund of another charge is a position in `/v1/refunds?charge=`, as a card of another
/// customer is in a customer's payment methods; `/v1/charges/{id}/refunds` refuses it as one
/// naming nothing, 400 `resource_missing` (calibration T.19, T.25).
#[tokio::test]
async fn refund_cursors_of_another_charge() {
    let m = mock(config()).await;
    let a = pay(&m, None, 1000).charge;
    let b = pay(&m, None, 1000).charge;
    let a1 = refund(&m, &a, 100);
    let b1 = refund(&m, &b, 100);
    let a2 = refund(&m, &a, 100);
    for base in [
        format!("/v1/refunds?charge={a}&"),
        format!("/v1/charges/{a}/refunds?"),
    ] {
        // A cursor of this charge pages.
        let r = get(&m, &format!("{base}starting_after={a2}")).await;
        assert_eq!(r.status(), 200, "{base}");
        assert_eq!(
            ids(json(r).await["data"].as_array().unwrap()),
            std::slice::from_ref(&a1)
        );
        let r = get(&m, &format!("{base}ending_before={a1}")).await;
        assert_eq!(r.status(), 200, "{base}");
        assert_eq!(
            ids(json(r).await["data"].as_array().unwrap()),
            std::slice::from_ref(&a2)
        );
    }
    // A refund of another charge is a position on the filtered list: b1 sorts between a1
    // and a2.
    let base = format!("/v1/refunds?charge={a}&");
    {
        let r = get(&m, &format!("{base}starting_after={b1}")).await;
        assert_eq!(r.status(), 200, "{base}");
        assert_eq!(
            ids(json(r).await["data"].as_array().unwrap()),
            std::slice::from_ref(&a1)
        );
        let r = get(&m, &format!("{base}ending_before={b1}")).await;
        assert_eq!(r.status(), 200, "{base}");
        assert_eq!(
            ids(json(r).await["data"].as_array().unwrap()),
            std::slice::from_ref(&a2)
        );
    }
    // The sub-list refuses it.
    for cursor in ["starting_after", "ending_before"] {
        let path = format!("/v1/charges/{a}/refunds?{cursor}={b1}");
        let r = get(&m, &path).await;
        assert_eq!(r.status(), 400, "{path}");
        let error = &json(r).await["error"];
        assert_eq!(error["code"], "resource_missing", "{path}");
        assert_eq!(error["param"], cursor, "{path}");
        assert_eq!(
            error["message"],
            format!("No such refund: '{b1}'"),
            "{path}"
        );
    }
    // Unconfined, it pages.
    let r = get(&m, &format!("/v1/refunds?starting_after={b1}")).await;
    assert_eq!(
        ids(json(r).await["data"].as_array().unwrap()),
        std::slice::from_ref(&a1)
    );
    assert_valid(&m);
}

/// A deleted customer's charges and payment intents keep their `customer` and still list
/// under `customer=` (calibration T.26).
#[tokio::test]
async fn a_deleted_customers_charges_and_intents_still_list() {
    let m = mock(config()).await;
    let customer = create_customer(&m);
    let paid = pay(&m, Some(&customer), 1000);
    m.run(
        &m.platform(),
        Flow::DeleteCustomer {
            id: customer.clone(),
        },
    )
    .unwrap();
    for (list, id) in [
        ("/v1/charges", &paid.charge),
        ("/v1/payment_intents", &paid.intent),
    ] {
        let path = format!("{list}?customer={customer}");
        let r = get(&m, &path).await;
        assert_eq!(r.status(), 200, "{path}");
        let data = json(r).await["data"].as_array().unwrap().clone();
        assert_eq!(ids(&data), std::slice::from_ref(id), "{path}");
        // Each still names the deleted customer, in the list and on its retrieve.
        assert_eq!(data[0]["customer"], customer.as_str(), "{path}");
        let one = json(get(&m, &format!("{list}/{id}")).await).await;
        assert_eq!(one["customer"], customer.as_str(), "{list}/{id}");
    }
    assert_valid(&m);
}

#[tokio::test]
async fn embedded_refunds_are_the_list_at_their_url() {
    let m = mock(config()).await;
    let ch = pay(&m, None, 1000).charge;
    let refunds: Vec<String> = (0..3).map(|_| refund(&m, &ch, 100)).collect();
    for v in ApiVersion::ALL {
        let plain = ok_at(&m, v, &format!("/v1/charges/{ch}")).await;
        assert!(plain.get("refunds").is_none(), "absent unless expanded");
        let body = ok_at(&m, v, &format!("/v1/charges/{ch}?expand[]=refunds")).await;
        let embedded = &body["refunds"];
        assert_eq!(embedded["object"], "list");
        let url = embedded["url"].as_str().unwrap();
        assert_eq!(url, format!("/v1/charges/{ch}/refunds"));
        let served = ok_at(&m, v, url).await;
        assert_eq!(embedded["data"], served["data"], "{}", v.as_str());
        assert_eq!(embedded["has_more"], served["has_more"]);
        let mut newest_first = refunds.clone();
        newest_first.reverse();
        assert_eq!(ids(served["data"].as_array().unwrap()), newest_first);
        // Expanded in a list too.
        let page = ok_at(&m, v, "/v1/charges?expand[]=data.refunds").await;
        assert_eq!(page["data"][0]["refunds"]["data"], served["data"]);
    }
    assert_valid(&m);
}

#[tokio::test]
async fn a_detached_card_leaves_its_customers_payment_methods() {
    let m = mock(attaching_config()).await;
    let cus = create_customer(&m);
    let card = pay(&m, Some(&cus), 500).card.expect("a card is attached");
    let sub_list = format!("/v1/customers/{cus}/payment_methods");
    let filtered = format!("/v1/payment_methods?customer={cus}");
    for v in ApiVersion::ALL {
        for path in [sub_list.clone(), filtered.clone()] {
            let body = ok_at(&m, v, &path).await;
            assert_eq!(
                ids(body["data"].as_array().unwrap()),
                std::slice::from_ref(&card),
                "{path}"
            );
        }
        let body = ok_at(&m, v, &format!("{sub_list}?type=card")).await;
        assert_eq!(
            ids(body["data"].as_array().unwrap()),
            std::slice::from_ref(&card)
        );
        let body = ok_at(&m, v, &format!("/v1/payment_methods/{card}")).await;
        assert_eq!(body["customer"], cus.as_str());
    }
    // The next payment pays with the same card.
    assert_eq!(pay(&m, Some(&cus), 700).card, None);
    m.run(
        &m.platform(),
        Flow::DetachPaymentMethod { id: card.clone() },
    )
    .unwrap();
    for v in ApiVersion::ALL {
        for path in [sub_list.clone(), filtered.clone()] {
            let body = ok_at(&m, v, &path).await;
            assert_eq!(body["data"], Value::Array(Vec::new()), "{path}");
        }
        // Still retrievable, and listed among all payment methods.
        let body = ok_at(&m, v, &format!("/v1/payment_methods/{card}")).await;
        assert_eq!(body["customer"], Value::Null);
        let all = page_all(&m, "/v1/payment_methods").await;
        assert!(ids(&all).contains(&card));
    }
    let events: Vec<String> = m.event_timeline().iter().map(|e| e.ty.clone()).collect();
    assert_eq!(events.last().unwrap(), "payment_method.detached");
    assert_valid(&m);
}

#[tokio::test]
async fn a_deleted_customers_card_keeps_its_id_and_does_not_expand() {
    let m = mock(attaching_config()).await;
    let cus = create_customer(&m);
    let card = pay(&m, Some(&cus), 500).card.unwrap();
    m.run(&m.platform(), Flow::DeleteCustomer { id: cus.clone() })
        .unwrap();
    for v in ApiVersion::ALL {
        let body = ok_at(
            &m,
            v,
            &format!("/v1/payment_methods/{card}?expand[]=customer"),
        )
        .await;
        assert_eq!(body["customer"], cus.as_str(), "{}", v.as_str());
    }
    assert_valid(&m);
}

#[tokio::test]
async fn payment_links_expand() {
    let m = mock(config()).await;
    let cus = create_customer(&m);
    let paid = pay(&m, Some(&cus), 1500);
    let re = refund(&m, &paid.charge, 500);
    let card = paid.card.clone().unwrap();
    let anon = pay(&m, None, 100).card.unwrap();
    for v in ApiVersion::ALL {
        let pi = ok_at(
            &m,
            v,
            &format!(
                "/v1/payment_intents/{}?expand[]=customer&expand[]=payment_method&expand[]=latest_charge.refunds",
                paid.intent
            ),
        )
        .await;
        assert_eq!(pi["customer"]["id"], cus.as_str());
        assert_eq!(pi["customer"]["object"], "customer");
        assert_eq!(pi["payment_method"]["id"], card.as_str());
        assert_eq!(pi["latest_charge"]["id"], paid.charge.as_str());
        assert_eq!(pi["latest_charge"]["refunds"]["data"][0]["id"], re.as_str());
        let ch = ok_at(
            &m,
            v,
            &format!(
                "/v1/charges/{}?expand[]=customer&expand[]=payment_intent.payment_method",
                paid.charge
            ),
        )
        .await;
        assert_eq!(ch["customer"]["object"], "customer");
        assert_eq!(ch["payment_intent"]["id"], paid.intent.as_str());
        assert_eq!(ch["payment_intent"]["payment_method"]["id"], card.as_str());
        let r = ok_at(
            &m,
            v,
            &format!("/v1/refunds/{re}?expand[]=charge&expand[]=payment_intent"),
        )
        .await;
        assert_eq!(r["charge"]["id"], paid.charge.as_str());
        assert_eq!(r["payment_intent"]["id"], paid.intent.as_str());
        if v != ApiVersion::Acacia {
            // From dahlia a refund names its charge's customer and payment method.
            let r = ok_at(
                &m,
                v,
                &format!("/v1/refunds/{re}?expand[]=customer&expand[]=payment_method"),
            )
            .await;
            assert_eq!(r["customer"]["id"], cus.as_str());
            assert_eq!(r["payment_method"]["id"], card.as_str());
        }
        let page = ok_at(
            &m,
            v,
            "/v1/charges?expand[]=data.payment_intent&expand[]=data.customer",
        )
        .await;
        let listed = page["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == paid.charge.as_str())
            .unwrap();
        assert_eq!(listed["payment_intent"]["id"], paid.intent.as_str());
        assert_eq!(listed["customer"]["id"], cus.as_str());
        // A card with no customer leaves `customer` null.
        let pm = ok_at(
            &m,
            v,
            &format!("/v1/payment_methods/{anon}?expand[]=customer"),
        )
        .await;
        assert_eq!(pm["customer"], Value::Null);
    }
    assert_valid(&m);
}

#[tokio::test]
async fn the_handle_refuses_a_continuation() {
    let m = mock(config()).await;
    let paid = pay(&m, None, 1000);
    let r = m.run(
        &m.platform(),
        Flow::ChargeFillIn {
            charge: paid.charge,
        },
    );
    assert!(
        matches!(
            r,
            Err(MockError::Flow(FlowError::Continuation("charge_fill_in")))
        ),
        "{r:?}"
    );
}

/// A payment is one request (A.13, L.1), modelled as a create step and a confirm step:
/// `payment_intent.created` shows the intent as created, `requires_payment_method` with no
/// charge, and `payment_intent.succeeded` as confirmed. All its events carry one request ID.
#[tokio::test]
async fn payment_intent_created_shows_the_intent_before_its_confirm() {
    let m = mock(config()).await;
    let paid = pay(&m, None, 1999);
    for v in ApiVersion::ALL {
        let event = |ty: &str| {
            let m = &m;
            let ty = ty.to_string();
            async move {
                let page = ok_at(m, v, &format!("/v1/events?type={ty}")).await;
                page["data"][0].clone()
            }
        };
        let created = event("payment_intent.created").await;
        let succeeded = event("payment_intent.succeeded").await;
        assert_eq!(created["data"]["object"]["id"], paid.intent.as_str());
        assert_eq!(
            created["data"]["object"]["status"],
            "requires_payment_method"
        );
        assert_eq!(created["data"]["object"]["latest_charge"], Value::Null);
        assert_eq!(succeeded["data"]["object"]["status"], "succeeded");
        assert_eq!(
            succeeded["data"]["object"]["latest_charge"],
            paid.charge.as_str()
        );
        let charged = event("charge.succeeded").await;
        assert_eq!(charged["data"]["object"]["id"], paid.charge.as_str());
        assert_eq!(created["request"]["id"], succeeded["request"]["id"]);
        assert_eq!(created["request"]["id"], charged["request"]["id"]);
        assert!(
            created["request"]["id"]
                .as_str()
                .unwrap()
                .starts_with("req_")
        );
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}
