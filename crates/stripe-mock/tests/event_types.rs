//! Every event type a flow declares, produced by running every flow, then read through both
//! event APIs at every version and received at a snapshot destination per version and a
//! thin destination. The types come from the flows' declarations, so a flow added later
//! fails this test until its scenario is added here. A connected account runs the
//! scenarios' flows too, and its events are read under its scope and delivered to the
//! destinations that take connected accounts' events.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::BTreeSet;
use std::ops::Deref;
use std::time::Duration;

use common::{Receiver, get_with, json, mock, page_all};
use ductkit_stripe_mock::{
    AccountId, ApiVersion, Config, DestinationConfig, EventInfo, Flow, InvoiceOutcome, MockStripe,
    ObjectType, PayloadFormat, Rates, SimTime, thin_event_types,
};
use ductkit_stripe_world::{
    CheckoutMode, CustomerChange, Interval, REGISTRY, Recurring, flow_decls,
};
use serde_json::Value;

const DAY: Duration = Duration::from_secs(24 * 3600);
const HOUR: Duration = Duration::from_secs(3600);

/// Every event type some outcome of some flow step declares.
fn declared_types() -> BTreeSet<&'static str> {
    flow_decls()
        .iter()
        .flat_map(|d| d.steps)
        .flat_map(|s| s.outcomes())
        .flat_map(|o| o.events.iter().map(|e| e.name()))
        .collect()
}

/// The mock, and the scope the scenarios run their flows in.
struct Scoped<'a> {
    m: &'a MockStripe,
    scope: AccountId,
}

impl Deref for Scoped<'_> {
    type Target = MockStripe;
    fn deref(&self) -> &MockStripe {
        self.m
    }
}

impl Scoped<'_> {
    /// The header selecting the scope; none for the platform.
    fn headers(&self) -> Vec<(&'static str, &str)> {
        if self.scope == self.m.platform() {
            Vec::new()
        } else {
            vec![("Stripe-Account", self.scope.as_str())]
        }
    }
}

/// Runs `flow` in `m`'s scope; the ID of the object of type `ty` it created.
fn created(m: &Scoped, flow: Flow, ty: ObjectType) -> String {
    let run = m.run(&m.scope, flow).expect("the flow runs");
    run.created
        .iter()
        .find(|k| k.ty == ty)
        .unwrap_or_else(|| panic!("no {ty:?} created"))
        .id
        .clone()
}

fn run(m: &Scoped, flow: Flow) {
    m.m.run(&m.scope, flow).expect("the flow runs");
}

/// Runs every flow at least once, with silent changes off so that a card is attached.
fn every_flow(m: &Scoped) {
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
    let run_paid = m.m.run(&m.scope, pay(false)).unwrap();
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
fn invoices(m: &Scoped) {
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

/// The end of the subscription's current period, from acacia's `current_period_end`.
async fn period_end(m: &Scoped<'_>, sub: &str) -> SimTime {
    let mut headers = m.headers();
    headers.push(("Stripe-Version", ApiVersion::Acacia.as_str()));
    let r = get_with(m, &format!("/v1/subscriptions/{sub}"), &headers).await;
    SimTime(json(r).await["current_period_end"].as_i64().unwrap() * 1000)
}

/// Sets the drawn payment outcome: every attempt declined, or none.
fn declined(m: &MockStripe, all: bool) {
    m.update_rates(Rates {
        payment_failure_probability: if all { 1.0 } else { 0.0 },
        retry_schedule: vec![DAY, DAY],
        ..Rates::default()
    })
    .unwrap();
}

/// Every subscription flow and every outcome of its steps, and the customer-delete
/// cascade's, with the drawn payment outcome switched between steps:
///
/// - day 0: starts paid, declined (it expires after 23 hours) and free; an update; a cancel
///   now and one at the period end (it ends at the period end);
/// - at the first period end, a paid collection and a free renewal and collection;
/// - a day later, a subscription renews and its customer, with an incomplete subscription
///   too, is deleted while the renewal is a draft (the cascade's both outcomes);
/// - another subscription's collection and first retry are declined (a retry left), its
///   second retry paid;
/// - a third's collection and both retries are declined: the end of dunning.
///
/// `invoice.upcoming` comes with each renewal.
async fn subscriptions(m: &Scoped<'_>) {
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
    declined(m, false);
    let collected = start(&customer("Collected"), &paid, Some(false));
    let at_end = start(&customer("At end"), &paid, Some(false));
    start(&customer("Declined"), &paid, Some(true));
    let now = start(&customer("Now"), &paid, Some(false));
    start(&customer("Free"), &free, None);
    run(
        m,
        Flow::UpdateSubscription {
            id: collected.clone(),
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
    m.step(DAY).await.unwrap();
    let deleted = customer("Deleted");
    let cascaded = start(&deleted, &paid, Some(false));
    let recovers = start(&customer("Recovers"), &paid, Some(false));
    m.step(4 * DAY).await.unwrap();
    let dunned = start(&customer("Dunned"), &paid, Some(false));
    // The first period ends, read before any renews.
    let first = period_end(m, &collected).await;
    let cascaded = period_end(m, &cascaded).await;
    let recovers = period_end(m, &recovers).await;
    let dunned = period_end(m, &dunned).await;

    // The first period end: paid and free collections, and the end at the period end.
    m.advance_to(first.plus(HOUR)).await.unwrap();
    // Every attempt from here on is declined, unless switched back.
    declined(m, true);
    // The cascade on a draft, with an incomplete subscription too.
    m.advance_to(cascaded).await.unwrap();
    start(&deleted, &paid, Some(true));
    run(m, Flow::DeleteCustomer { id: deleted });
    // Declined collection, declined first retry; the second retry is paid.
    m.advance_to(recovers.plus(HOUR + DAY)).await.unwrap();
    declined(m, false);
    m.advance_to(recovers.plus(HOUR + 2 * DAY)).await.unwrap();
    // Declined collection and retries: the end of dunning.
    declined(m, true);
    m.advance_to(dunned.plus(HOUR + 2 * DAY)).await.unwrap();
}

/// Every Checkout outcome: a payment-mode and a subscription-mode session paid, one
/// abandoned (it expires at `expires_at`), and one whose customer is deleted while it is open
/// (nothing is bought; it expires). The open step writes the session only with silent
/// changes on; either way the sessions end with the same events, so with them off, as here,
/// every type is covered (`checkout_reaches_every_outcome_with_silent_changes_on` runs the
/// other position).
async fn checkout(m: &Scoped<'_>) {
    let customer = |name: &str| {
        created(
            m,
            Flow::CreateCustomer {
                email: Some(format!("{}@example.com", name.to_lowercase())),
                name: Some(name.into()),
            },
            ObjectType::Customer,
        )
    };
    let prod = created(
        m,
        Flow::CreateProduct {
            name: "Checkout".into(),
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
        run(
            m,
            Flow::CreatePrice {
                product: prod.clone(),
                unit_amount: 1800,
                currency: "usd".into(),
                recurring,
            },
        );
    }
    let open = |cus: String, mode, completes| {
        run(
            m,
            Flow::Checkout {
                customer: cus,
                mode: Some(mode),
                completes: Some(completes),
            },
        )
    };
    open(customer("Buyer"), CheckoutMode::Payment, true);
    open(customer("Subscriber"), CheckoutMode::Subscription, true);
    open(customer("Browser"), CheckoutMode::Payment, false);
    let gone = customer("Gone");
    open(gone.clone(), CheckoutMode::Subscription, true);
    run(m, Flow::DeleteCustomer { id: gone });
    m.step(DAY + HOUR).await.unwrap();
}

/// Every item of the list at `path` in the scope selected by `headers`.
async fn page_all_in(m: &MockStripe, path: &str, headers: &[(&str, &str)]) -> Vec<Value> {
    let mut all: Vec<Value> = Vec::new();
    let mut url = format!("{path}?limit=100");
    loop {
        let r = get_with(m, &url, headers).await;
        assert_eq!(r.status(), 200, "GET {url}");
        let page = json(r).await;
        all.extend(page["data"].as_array().unwrap().iter().cloned());
        if page["has_more"] != true {
            return all;
        }
        let last = all.last().unwrap()["id"].as_str().unwrap();
        url = format!("{path}?limit=100&starting_after={last}");
    }
}

/// The steps `m` took: (flow, step, outcome).
fn reached(m: &MockStripe) -> BTreeSet<(&'static str, u32, &'static str)> {
    m.steps_taken()
        .iter()
        .map(|s| (s.flow, s.step, s.outcome))
        .collect()
}

/// The checkout scenario with silent changes on: every outcome of the checkout flows is
/// reached too, the open sessions are written, and every payload validates.
#[tokio::test]
async fn checkout_reaches_every_outcome_with_silent_changes_on() {
    let m = mock(Config::new(7, ApiVersion::Endive)).await;
    let platform = Scoped {
        m: &m,
        scope: m.platform(),
    };
    checkout(&platform).await;
    m.step(Duration::from_secs(10)).await.unwrap();
    let reached = reached(&m);
    for d in flow_decls() {
        if !d.name.contains("checkout") {
            continue;
        }
        for (i, step) in d.steps.iter().enumerate() {
            for o in step.outcomes() {
                assert!(
                    reached.contains(&(d.name, i as u32 + 1, o.name)),
                    "{} step {} {:?} never reached",
                    d.name,
                    i + 1,
                    o.name
                );
            }
        }
    }
    let sessions = page_all(&m, "/v1/checkout/sessions").await;
    assert_eq!(sessions.len(), 4);
    let statuses: BTreeSet<&str> = sessions
        .iter()
        .map(|s| s["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, BTreeSet::from(["complete", "expired"]));
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn every_declared_event_type_is_served_and_delivered() {
    let rx = Receiver::ok().await;
    let mut c = Config {
        silent_changes: false,
        ..Config::new(7, ApiVersion::Endive)
    };
    // The scenario runs subscriptions through months of renewals: with the default 30 days
    // of retention, the connect's `account.application.authorized` at its start would have
    // left `/v1/events` by the time every type is read back.
    c.events.retention = Duration::from_secs(365 * 86_400);
    let m = mock(c).await;
    let snapshot = |v: ApiVersion| DestinationConfig {
        name: v.as_str().to_string(),
        url: rx.url(&format!("/{}", v.as_str())),
        payload: PayloadFormat::Snapshot,
        enabled_events: vec!["*".into()],
        secret: "whsec_test_one".into(),
        api_version: Some(v),
        connect: true,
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
        connect: false,
        events_from: vec!["@self".into(), "@accounts".into()],
        ..snapshot(ApiVersion::Endive)
    })
    .unwrap();

    // A connected account runs the flows of `every_flow` (and its connect emits
    // `account.application.authorized` in its scope); another connects and disconnects.
    let acct = m.connect_account().unwrap();
    let connected = Scoped {
        m: &m,
        scope: acct.clone(),
    };
    every_flow(&connected);
    let gone = m.connect_account().unwrap();
    m.disconnect_account(&gone).unwrap();
    let platform = Scoped {
        m: &m,
        scope: m.platform(),
    };
    every_flow(&platform);
    subscriptions(&platform).await;
    checkout(&platform).await;
    // The fill-ins run, and every event is delivered.
    m.step(Duration::from_secs(10)).await.unwrap();

    // Every outcome of every declared step was reached: the type set alone cannot show a
    // missing outcome whose types other outcomes emit too.
    let reached = reached(&m);
    let mut missing = Vec::new();
    for d in flow_decls() {
        for (i, step) in d.steps.iter().enumerate() {
            for o in step.outcomes() {
                if !reached.contains(&(d.name, i as u32 + 1, o.name)) {
                    missing.push((d.name, i + 1, o.name));
                }
            }
        }
    }
    assert_eq!(missing, Vec::new(), "outcomes the scenario never reached");

    let declared = declared_types();
    let timeline = m.event_timeline();
    let emitted: BTreeSet<&str> = timeline.iter().map(|e| e.ty.as_str()).collect();
    assert_eq!(
        emitted, declared,
        "the scenario emits exactly the declared types"
    );
    let got = rx.requests();
    let twins: BTreeSet<String> = thin_event_types().into_iter().collect();
    // The first version that has the subjects' type: before it, the event is not delivered
    // to a destination pinned to that version (an invoice payment's, before dahlia).
    // `/v1/events` renders at the account's version, whatever the request's.
    let since_of = |ty: &str| {
        timeline
            .iter()
            .filter(|e| e.ty == ty)
            .filter_map(|e| e.object.as_ref())
            .map(|k| REGISTRY.iter().find(|d| d.ty == k.ty).unwrap().since)
            .max()
            .unwrap_or(ApiVersion::Acacia)
    };
    for ty in &declared {
        let since = since_of(ty);
        for v in ApiVersion::ALL.into_iter().filter(|v| *v < since) {
            assert!(
                !got.iter()
                    .filter(|r| r.path == format!("/{}", v.as_str()))
                    .any(|r| r.json()["type"] == *ty),
                "{ty} delivered at {}",
                v.as_str()
            );
        }
        // Read in a scope the type was emitted in that is still open: the platform's if
        // any, else the connected account's. The disconnected account's scope answers 403,
        // so its `account.application.deauthorized` is checked by its delivery alone.
        let scopes: BTreeSet<&AccountId> = timeline
            .iter()
            .filter(|e| e.ty == *ty)
            .map(|e| &e.scope)
            .collect();
        let reader = if scopes.contains(&m.platform()) {
            &platform
        } else if scopes.contains(&acct) {
            &connected
        } else {
            assert_eq!(scopes, BTreeSet::from([&gone]), "{ty}");
            assert_eq!(*ty, "account.application.deauthorized");
            let r = get_with(&m, "/v1/events", &[("Stripe-Account", gone.as_str())]).await;
            assert_eq!(r.status(), 403);
            assert!(
                got.iter()
                    .filter(|r| r.path.starts_with("/20"))
                    .map(|r| r.json())
                    .any(|b| b["type"] == *ty && b["account"] == gone.as_str()),
                "{ty} not delivered"
            );
            continue;
        };
        for v in ApiVersion::ALL {
            let mut headers = reader.headers();
            headers.push(("Stripe-Version", v.as_str()));
            let r = get_with(&m, &format!("/v1/events?type={ty}"), &headers).await;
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
            let context: Vec<(&str, &str)> = reader
                .headers()
                .into_iter()
                .map(|(_, id)| ("Stripe-Context", id))
                .collect();
            let r = get_with(
                &m,
                &format!("/v2/core/events?types={thin}&limit=100"),
                &context,
            )
            .await;
            assert_eq!(r.status(), 200);
            let listed = json(r).await["data"].as_array().unwrap().clone();
            assert!(!listed.is_empty(), "{thin} not listed");
            assert!(listed.iter().all(|e| e["type"] == thin.as_str()));
            for e in &listed {
                let id = e["id"].as_str().unwrap();
                let r = get_with(&m, &format!("/v2/core/events/{id}"), &context).await;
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
    // The connected account's events, every type it emitted, on every surface:
    // - `/v1/events` and `/v1/events/{id}` under its scope, at every `Stripe-Version`, each
    //   with `account` its ID and `context` the path form (D.6);
    // - `/v2/core/events` and `/v2/core/events/{id}` under `Stripe-Context`, `context` the
    //   path form when listed;
    // - a snapshot delivery at each version's `connect: true` destination (acacia,
    //   dahlia, endive) of every type the version has, with `account`, and `context` at
    //   the versions whose event has it;
    // - the thin delivery from `@accounts`, `context` the bare ID (F.1).
    let acct_events: Vec<&EventInfo> = timeline.iter().filter(|e| e.scope == acct).collect();
    let acct_types: BTreeSet<&str> = acct_events.iter().map(|e| e.ty.as_str()).collect();
    assert!(acct_types.len() > 10, "{acct_types:?}");
    let acct_path = format!("{}/{}", m.platform().as_str(), acct.as_str());
    let snapshot_ids: BTreeSet<&str> = acct_events.iter().map(|e| e.id.as_str()).collect();
    for v in ApiVersion::ALL {
        let mut headers = connected.headers();
        headers.push(("Stripe-Version", v.as_str()));
        let listed = page_all_in(&m, "/v1/events", &headers).await;
        let ids: BTreeSet<&str> = listed.iter().map(|e| e["id"].as_str().unwrap()).collect();
        assert_eq!(ids, snapshot_ids, "/v1/events at {}", v.as_str());
        for e in &listed {
            assert_eq!(e["account"], acct.as_str(), "{e}");
            assert_eq!(e["context"], acct_path.as_str(), "{e}");
            let id = e["id"].as_str().unwrap();
            let r = get_with(&m, &format!("/v1/events/{id}"), &headers).await;
            assert_eq!(r.status(), 200, "{id} at {}", v.as_str());
            assert_eq!(&json(r).await, e, "{id} at {}", v.as_str());
        }
    }
    let context = [("Stripe-Context", acct.as_str())];
    let thin_ids: BTreeSet<&str> = acct_events
        .iter()
        .filter_map(|e| e.thin_id.as_deref())
        .collect();
    let mut thin_listed = Vec::new();
    let mut url = "/v2/core/events?limit=100".to_string();
    loop {
        let r = get_with(&m, &url, &context).await;
        assert_eq!(r.status(), 200, "{url}");
        let page = json(r).await;
        thin_listed.extend(page["data"].as_array().unwrap().iter().cloned());
        match page["next_page_url"].as_str() {
            Some(next) => url = next.to_string(),
            None => break,
        }
    }
    let listed_ids: BTreeSet<&str> = thin_listed
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed_ids, thin_ids,
        "/v2/core/events in the account's scope"
    );
    for e in &thin_listed {
        assert_eq!(e["context"], acct_path.as_str(), "{e}");
        let id = e["id"].as_str().unwrap();
        let r = get_with(&m, &format!("/v2/core/events/{id}"), &context).await;
        assert_eq!(r.status(), 200, "{id}");
        let body = json(r).await;
        assert_eq!(body["context"], acct_path.as_str(), "{body}");
        assert_eq!(body["type"], e["type"], "{body}");
    }
    for v in ApiVersion::ALL {
        let delivered: Vec<Value> = got
            .iter()
            .filter(|r| r.path == format!("/{}", v.as_str()))
            .map(|r| r.json())
            .filter(|b| b["account"] == acct.as_str())
            .collect();
        // `context` is in the event shape of the versions whose spec has it (not acacia's).
        let has_context = v != ApiVersion::Acacia;
        for b in &delivered {
            if has_context {
                assert_eq!(b["context"], acct_path.as_str(), "{b}");
            } else {
                assert!(b.get("context").is_none(), "{b}");
            }
            assert_eq!(b["api_version"], v.as_str(), "{b}");
        }
        let types: BTreeSet<&str> = delivered
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        for ty in acct_types.iter().filter(|ty| since_of(ty) <= v) {
            assert!(
                types.contains(ty),
                "{ty} of the account not delivered at {}",
                v.as_str()
            );
        }
    }
    let thin_delivered: Vec<Value> = got
        .iter()
        .filter(|r| r.path == "/thin")
        .map(|r| r.json())
        .filter(|b| b["context"] == acct.as_str() || b["context"] == acct_path.as_str())
        .collect();
    for b in &thin_delivered {
        assert_eq!(
            b["context"],
            acct.as_str(),
            "a delivery's context is the bare ID: {b}"
        );
    }
    let thin_types: BTreeSet<&str> = thin_delivered
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    for ty in &acct_types {
        if twins.contains(&format!("v1.{ty}")) {
            assert!(
                thin_types.contains(format!("v1.{ty}").as_str()),
                "v1.{ty} of the account not delivered"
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
