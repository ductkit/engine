//! Every event type a flow declares, produced by running every flow, then read through both
//! event APIs at every version and received at a snapshot destination per version and a
//! thin destination. The types come from the flows' declarations, so a flow added later
//! fails this test until its scenario is added here.

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{Receiver, get_with, json, mock, page_all};
use ductkit_stripe_mock::{
    ApiVersion, Config, DestinationConfig, Flow, InvoiceOutcome, MockStripe, ObjectType,
    PayloadFormat, Rates, SimTime, thin_event_types,
};
use ductkit_stripe_world::{CustomerChange, Interval, REGISTRY, Recurring, flow_decls};
use serde_json::Value;

/// Every event type some outcome of some flow step declares.
fn declared_types() -> BTreeSet<&'static str> {
    flow_decls()
        .iter()
        .flat_map(|d| d.steps)
        .flat_map(|s| s.outcomes())
        .flat_map(|o| o.events.iter().map(|e| e.name()))
        .collect()
}

/// Runs `flow` in the platform scope; the ID of the object of type `ty` it created.
fn created(m: &MockStripe, flow: Flow, ty: ObjectType) -> String {
    let run = m.run(&m.platform(), flow).expect("the flow runs");
    run.created
        .iter()
        .find(|k| k.ty == ty)
        .unwrap_or_else(|| panic!("no {ty:?} created"))
        .id
        .clone()
}

fn run(m: &MockStripe, flow: Flow) {
    m.run(&m.platform(), flow).expect("the flow runs");
}

/// Runs every flow at least once, with silent changes off so that a card is attached.
fn every_flow(m: &MockStripe) {
    let customer = || Flow::CreateCustomer {
        email: None,
        name: Some("Jo".into()),
    };
    let cus = created(m, customer(), ObjectType::Customer);
    run(
        m,
        Flow::UpdateCustomer {
            id: cus.clone(),
            change: CustomerChange {
                name: Some(Some("Jo Example".into())),
                ..CustomerChange::default()
            },
        },
    );
    let product = |name: &str| Flow::CreateProduct { name: name.into() };
    let prod = created(m, product("Plan"), ObjectType::Product);
    run(
        m,
        Flow::UpdateProduct {
            id: prod.clone(),
            name: "Pro plan".into(),
        },
    );
    let price = created(
        m,
        Flow::CreatePrice {
            product: prod.clone(),
            unit_amount: 999,
            currency: "usd".into(),
            recurring: None,
        },
        ObjectType::Price,
    );
    run(
        m,
        Flow::UpdatePrice {
            id: price.clone(),
            nickname: "Launch".into(),
        },
    );
    run(m, Flow::ArchivePrice { id: price });
    run(m, Flow::ArchiveProduct { id: prod });
    let gone = created(m, product("Gone"), ObjectType::Product);
    run(m, Flow::DeleteProduct { id: gone });

    let pay = |fail| Flow::OneOffPayment {
        customer: Some(cus.clone()),
        amount: 2500,
        currency: "usd".into(),
        fail: Some(fail),
    };
    let run_paid = m.run(&m.platform(), pay(false)).unwrap();
    let id_of = |ty| {
        run_paid
            .created
            .iter()
            .find(|k| k.ty == ty)
            .unwrap()
            .id
            .clone()
    };
    let (charge, card) = (id_of(ObjectType::Charge), id_of(ObjectType::PaymentMethod));
    run(m, pay(true));
    run(
        m,
        Flow::Refund {
            charge,
            amount: Some(500),
        },
    );
    run(m, Flow::DetachPaymentMethod { id: card });
    let other = created(m, customer(), ObjectType::Customer);
    run(m, Flow::DeleteCustomer { id: other });
    invoices(m);
}

/// Every invoice flow and outcome, and a zero-amount invoice. With silent changes off, as
/// here, `webhooks_delivered_at` is announced by `invoice.updated`; with them on, the
/// invoice flows emit a subset of these types (the fill-in and joining are silent), so this
/// one position covers both.
fn invoices(m: &MockStripe) {
    let cus = created(
        m,
        Flow::CreateCustomer {
            email: None,
            name: Some("Billed".into()),
        },
        ObjectType::Customer,
    );
    let prod = created(
        m,
        Flow::CreateProduct {
            name: "Consulting".into(),
        },
        ObjectType::Product,
    );
    let price = |unit_amount| {
        created(
            m,
            Flow::CreatePrice {
                product: prod.clone(),
                unit_amount,
                currency: "usd".into(),
                recurring: None,
            },
            ObjectType::Price,
        )
    };
    let (hour, free) = (price(15_000), price(0));
    let item = created(
        m,
        Flow::CreateInvoiceItem {
            customer: cus.clone(),
            price: hour.clone(),
            quantity: 2,
        },
        ObjectType::InvoiceItem,
    );
    run(m, Flow::DeleteInvoiceItem { id: item });
    let invoice = |lines: Vec<(String, u32)>, outcome| Flow::OneOffInvoice {
        customer: cus.clone(),
        lines,
        outcome: Some(outcome),
    };
    for outcome in [
        InvoiceOutcome::Paid,
        InvoiceOutcome::FailedThenVoid,
        InvoiceOutcome::Uncollectible,
        InvoiceOutcome::DeletedDraft,
    ] {
        let id = created(
            m,
            invoice(vec![(hour.clone(), 3)], outcome),
            ObjectType::Invoice,
        );
        if outcome == InvoiceOutcome::Paid {
            run(
                m,
                Flow::UpdateInvoice {
                    id,
                    note: "Thanks".into(),
                },
            );
        }
    }
    run(m, invoice(vec![(free, 1)], InvoiceOutcome::Paid));
}

const DAY: Duration = Duration::from_secs(24 * 3600);
const HOUR: Duration = Duration::from_secs(3600);

/// Every subscription flow and outcome: a start paid, declined (it expires after 23 hours)
/// and free; an update; a cancel now and one at the period end; a renewal whose collection
/// fails and whose one retry fails, ending dunning; a free renewal; and a customer deleted
/// while its renewal is a draft (the cascade). `invoice.upcoming` comes with each renewal.
async fn subscriptions(m: &MockStripe) {
    let customer = |name: &str| {
        created(
            m,
            Flow::CreateCustomer {
                email: None,
                name: Some(name.into()),
            },
            ObjectType::Customer,
        )
    };
    let prod = created(
        m,
        Flow::CreateProduct {
            name: "Subscription".into(),
        },
        ObjectType::Product,
    );
    let monthly = |unit_amount| {
        created(
            m,
            Flow::CreatePrice {
                product: prod.clone(),
                unit_amount,
                currency: "usd".into(),
                recurring: Some(Recurring {
                    interval: Interval::Month,
                    interval_count: 1,
                }),
            },
            ObjectType::Price,
        )
    };
    let (paid, free) = (monthly(1000), monthly(0));
    let start = |cus: &str, price: &str, fail| {
        created(
            m,
            Flow::StartSubscription {
                customer: cus.to_owned(),
                items: vec![(price.to_owned(), 1)],
                fail,
            },
            ObjectType::Subscription,
        )
    };
    let at_end = start(&customer("At end"), &paid, Some(false));
    start(&customer("Declined"), &paid, Some(true));
    let dunned = start(&customer("Dunned"), &paid, Some(false));
    let deleted = customer("Deleted");
    let cascaded = start(&deleted, &paid, Some(false));
    let now = start(&customer("Now"), &paid, Some(false));
    start(&customer("Free"), &free, None);
    run(
        m,
        Flow::UpdateSubscription {
            id: dunned.clone(),
            note: "vip".into(),
        },
    );
    run(
        m,
        Flow::CancelSubscription {
            id: now,
            at_period_end: false,
        },
    );
    run(
        m,
        Flow::CancelSubscription {
            id: at_end,
            at_period_end: true,
        },
    );
    // Every renewal's collection and retry is declined; one retry.
    m.update_rates(Rates {
        payment_failure_probability: 1.0,
        retry_schedule: vec![DAY],
        ..Rates::default()
    });
    // The period end, from acacia's `current_period_end`.
    let r = get_with(
        m,
        &format!("/v1/subscriptions/{cascaded}"),
        &[("Stripe-Version", ApiVersion::Acacia.as_str())],
    )
    .await;
    let end = json(r).await["current_period_end"].as_i64().unwrap();
    m.advance_to(SimTime(end * 1000)).await.unwrap();
    // The renewal is a draft: deleting its customer marks it uncollectible.
    run(m, Flow::DeleteCustomer { id: deleted });
    m.step(HOUR + DAY).await.unwrap();
}

#[tokio::test]
async fn every_declared_event_type_is_served_and_delivered() {
    let rx = Receiver::ok().await;
    let m = mock(Config {
        silent_changes: false,
        ..Config::new(7, ApiVersion::Endive)
    })
    .await;
    let snapshot = |v: ApiVersion| DestinationConfig {
        name: v.as_str().to_string(),
        url: rx.url(&format!("/{}", v.as_str())),
        payload: PayloadFormat::Snapshot,
        enabled_events: vec!["*".into()],
        secret: "whsec_test_one".into(),
        api_version: Some(v),
        connect: false,
        events_from: Vec::new(),
    };
    for v in ApiVersion::ALL {
        m.add_destination(snapshot(v)).unwrap();
    }
    m.add_destination(DestinationConfig {
        name: "thin".into(),
        url: rx.url("/thin"),
        payload: PayloadFormat::Thin,
        enabled_events: thin_event_types(),
        api_version: None,
        ..snapshot(ApiVersion::Endive)
    })
    .unwrap();

    every_flow(&m);
    subscriptions(&m).await;
    // The fill-ins run, and every event is delivered.
    m.step(Duration::from_secs(10)).await.unwrap();

    let declared = declared_types();
    let timeline = m.event_timeline();
    let emitted: BTreeSet<&str> = timeline.iter().map(|e| e.ty.as_str()).collect();
    assert_eq!(
        emitted, declared,
        "the scenario emits exactly the declared types"
    );
    let got = rx.requests();
    let twins: BTreeSet<String> = thin_event_types().into_iter().collect();
    for ty in &declared {
        // The first version that has the subjects' type: before it, the event is not
        // delivered to a destination pinned to that version (an invoice payment's, before
        // dahlia). `/v1/events` renders at the account's version, whatever the request's.
        let since = timeline
            .iter()
            .filter(|e| e.ty == *ty)
            .filter_map(|e| e.object.as_ref())
            .map(|k| REGISTRY.iter().find(|d| d.ty == k.ty).unwrap().since)
            .max()
            .unwrap_or(ApiVersion::Acacia);
        for v in ApiVersion::ALL.into_iter().filter(|v| *v < since) {
            assert!(
                !got.iter()
                    .filter(|r| r.path == format!("/{}", v.as_str()))
                    .any(|r| r.json()["type"] == *ty),
                "{ty} delivered at {}",
                v.as_str()
            );
        }
        for v in ApiVersion::ALL {
            let r = get_with(
                &m,
                &format!("/v1/events?type={ty}"),
                &[("Stripe-Version", v.as_str())],
            )
            .await;
            assert_eq!(r.status(), 200, "{ty} at {}", v.as_str());
            let page = json(r).await;
            let data = page["data"].as_array().unwrap();
            assert!(!data.is_empty(), "no {ty} listed at {}", v.as_str());
            assert!(data.iter().all(|e| e["type"] == *ty), "{ty}");
            if v < since {
                continue;
            }
            let delivered = got
                .iter()
                .filter(|r| r.path == format!("/{}", v.as_str()))
                .map(|r| r.json())
                .filter(|b| b["type"] == *ty)
                .collect::<Vec<Value>>();
            assert!(
                !delivered.is_empty(),
                "{ty} not delivered at {}",
                v.as_str()
            );
            assert!(delivered.iter().all(|b| b["api_version"] == v.as_str()));
        }
        // Whether the type has a twin is the mock's list, and every record agrees with it.
        let has_twin = twins.contains(&format!("v1.{ty}"));
        for e in timeline.iter().filter(|e| e.ty == *ty) {
            assert_eq!(e.thin_id.is_some(), has_twin, "{ty} {}", e.id);
        }
        if has_twin {
            let thin = format!("v1.{ty}");
            let listed = page_all(&m, &format!("/v2/core/events?types={thin}")).await;
            assert!(!listed.is_empty(), "{thin} not listed");
            assert!(listed.iter().all(|e| e["type"] == thin.as_str()));
            for e in &listed {
                let id = e["id"].as_str().unwrap();
                let r = get_with(&m, &format!("/v2/core/events/{id}"), &[]).await;
                assert_eq!(r.status(), 200, "{id}");
            }
            assert!(
                got.iter()
                    .filter(|r| r.path == "/thin")
                    .any(|r| r.json()["type"] == thin.as_str()),
                "{thin} not delivered"
            );
        }
    }
    // The riskiest shapes: a refund as `charge.refund.updated`'s subject, and a declined
    // intent's `last_payment_error` at acacia.
    let acacia = got
        .iter()
        .filter(|r| r.path == "/2025-02-24.acacia")
        .map(|r| r.json())
        .collect::<Vec<Value>>();
    let of = |ty: &str| acacia.iter().find(|b| b["type"] == ty).unwrap().clone();
    assert_eq!(
        of("charge.refund.updated")["data"]["object"]["object"],
        "refund"
    );
    let error = &of("payment_intent.payment_failed")["data"]["object"]["last_payment_error"];
    assert_eq!(error["code"], "card_declined");
    assert_eq!(error["type"], "card_error");
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}
