//! Checkout sessions (calibration A.15, B.12, K.10, L.5): opened silently, then completed in
//! payment or subscription mode, or expired.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::BTreeSet;
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::schema_fields;
use ductkit_stripe_schema::validator::validate_schema;
use ductkit_stripe_world::testing::{
    Charge, CheckoutSession, CsPaymentStatus, CsStatus, InvStatus, Invoice, InvoiceItem,
    InvoiceLineItem, PaymentIntent, PaymentMethod, PiStatus, SubStatus, Subscription,
    pending_flows, state, streams,
};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, Announced, ChangeKind, CheckoutMode, Entry, ExpandTree, Flow,
    FlowError, FlowRun, Found, Interval, ObjectKey, ObjectType, Origin, Presence, Rates, Recurring,
    SimTime, TaskClass, World, WorldConfig, field_presence, render,
};
use serde_json::Value;

const START: SimTime = SimTime(1_767_225_600_000);
const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(24 * 3600);

fn world_with(silent_changes: bool, rates: Rates) -> World {
    World::new(WorldConfig {
        seed: 7,
        start: START,
        silent_changes,
        accounts: AccountsConfig {
            platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
            ..AccountsConfig::default()
        },
        nested_list_page_size: 10,
        rates,
        history: None,
    })
}

fn world(silent_changes: bool) -> World {
    world_with(silent_changes, Rates::default())
}

fn run(w: &mut World, flow: Flow) -> Result<FlowRun, FlowError> {
    let scope = w.platform().clone();
    w.run(&scope, flow)
}

fn one(created: &[ObjectKey], ty: ObjectType) -> String {
    let ids: Vec<&ObjectKey> = created.iter().filter(|k| k.ty == ty).collect();
    assert_eq!(ids.len(), 1, "one {ty:?} created: {created:?}");
    ids[0].id.clone()
}

fn customer(w: &mut World) -> String {
    let r = run(
        w,
        Flow::CreateCustomer {
            email: Some("jo@example.com".into()),
            name: Some("Jo".into()),
        },
    )
    .unwrap();
    one(&r.created, ObjectType::Customer)
}

/// A usd price of `unit_amount`, of a new product, billed monthly or once.
fn price(w: &mut World, unit_amount: i64, monthly: bool) -> String {
    let r = run(
        w,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
    )
    .unwrap();
    let product = one(&r.created, ObjectType::Product);
    let r = run(
        w,
        Flow::CreatePrice {
            product,
            unit_amount,
            currency: "usd".into(),
            recurring: monthly.then_some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
    )
    .unwrap();
    one(&r.created, ObjectType::Price)
}

fn open(w: &mut World, customer: &str, mode: CheckoutMode, completes: bool) -> FlowRun {
    run(
        w,
        Flow::Checkout {
            customer: customer.to_owned(),
            mode: Some(mode),
            completes: Some(completes),
        },
    )
    .expect("the session opens")
}

/// The session a queued checkout task carries, and when the task is due.
fn queued(w: &World) -> (SimTime, CheckoutSession) {
    let found: Vec<(SimTime, CheckoutSession)> = pending_flows(w)
        .into_iter()
        .filter_map(|(at, class, flow)| match flow {
            Flow::CompleteCheckout { session } | Flow::ExpireCheckout { session } => {
                assert_eq!(class, TaskClass::Scheduled);
                Some((at, *session))
            }
            _ => None,
        })
        .collect();
    assert_eq!(found.len(), 1, "one checkout task");
    found.into_iter().next().unwrap()
}

fn key(w: &World, ty: ObjectType, id: &str) -> ObjectKey {
    ObjectKey {
        scope: w.platform().clone(),
        ty,
        id: id.to_owned(),
    }
}

fn latest_of<T: Clone>(w: &World, ty: ObjectType, id: &str, of: fn(&Entry) -> Option<&T>) -> T {
    of(w.latest(&key(w, ty, id)).expect("the object exists"))
        .expect("of its type")
        .clone()
}

macro_rules! latest {
    ($w:expr, $t:ident, $id:expr) => {
        latest_of(&$w, ObjectType::$t, $id, state::<$t>)
    };
}

/// Every object of type `T` ever written, latest states.
fn all<T: Clone>(w: &World, ty: ObjectType, of: fn(&Entry) -> Option<&T>) -> Vec<T> {
    w.keys()
        .filter(|k| k.ty == ty)
        .filter_map(|k| w.latest(k))
        .filter(|e| e.kind != ChangeKind::Deleted)
        .filter_map(|e| of(e).cloned())
        .collect()
}

fn session(w: &World, id: &str) -> CheckoutSession {
    latest!(w, CheckoutSession, id)
}

fn names(w: &World, from: usize) -> Vec<&'static str> {
    w.events()[from..].iter().map(|e| e.ty).collect()
}

fn advance(w: &mut World, by: Duration) {
    let t = w.now().plus(by);
    w.advance_to(t).unwrap();
}

/// Moves the clock until the queued checkout task has run.
fn until_done(w: &mut World) {
    let (at, _) = queued(w);
    w.advance_to(at).unwrap();
}

fn rendered(w: &World, v: ApiVersion, ty: ObjectType, id: &str, paths: &[&str]) -> Value {
    let view = w.view(w.platform().clone(), v, w.truth_len());
    let paths: Vec<String> = paths.iter().map(|&p| p.to_owned()).collect();
    let expand = ExpandTree::parse(ty, &paths, false).unwrap();
    match view.find(ty, id) {
        Some(Found::Live(obj)) => render(&view, &obj, &expand),
        _ => panic!("{id} is not live"),
    }
}

fn valid(v: ApiVersion, body: &Value) {
    if let Err(violations) = validate_schema(v, "checkout.session", body) {
        panic!(
            "checkout.session at {}: {violations:#?}\n{body:#}",
            v.as_str()
        );
    }
}

#[test]
fn open_session_has_no_event_and_is_listed() {
    let mut w = world(true);
    let cus = customer(&mut w);
    let price = price(&mut w, 1500, false);
    let from = w.events().len();
    let r = open(&mut w, &cus, CheckoutMode::Payment, true);
    // B.12, A.15: no event, no payment intent.
    assert_eq!(names(&w, from), Vec::<&str>::new());
    assert_eq!(r.steps, [1]);
    let id = one(&r.created, ObjectType::CheckoutSession);
    assert!(id.starts_with("cs_test_") && id.len() == "cs_test_".len() + 14);
    let entry = w
        .latest(&key(&w, ObjectType::CheckoutSession, &id))
        .unwrap();
    assert_eq!(entry.announced, Announced::Silent);
    assert_eq!(entry.cause.origin, Origin::Request);
    let s = session(&w, &id);
    assert_eq!(s.status, CsStatus::Open);
    assert_eq!(s.payment_status, CsPaymentStatus::Unpaid);
    assert_eq!(s.mode, CheckoutMode::Payment);
    assert_eq!(s.created, START);
    assert_eq!(s.expires_at, START.plus(DAY));
    assert_eq!(
        (&s.payment_intent, &s.subscription, &s.invoice),
        (&None, &None, &None)
    );
    assert_eq!(s.line_items.len(), 1);
    assert_eq!(s.line_items[0].price, price);
    assert_eq!(s.amount_total, 1500 * i64::from(s.line_items[0].quantity));
    assert!(all(&w, ObjectType::PaymentIntent, state::<PaymentIntent>).is_empty());
    // Listed, open, with its hosted page.
    let view = w.view(w.platform().clone(), ApiVersion::Endive, w.truth_len());
    let listed: Vec<String> = view
        .all(ObjectType::CheckoutSession)
        .iter()
        .filter(|o| o.passes(&view, "status", "open") == Some(true))
        .map(|o| o.key().id)
        .collect();
    assert_eq!(listed, std::slice::from_ref(&id));
    let body = rendered(
        &w,
        ApiVersion::Endive,
        ObjectType::CheckoutSession,
        &id,
        &[],
    );
    assert_eq!(body["status"], "open");
    assert_eq!(body["payment_status"], "unpaid");
    assert_eq!(body["payment_intent"], Value::Null);
    assert_eq!(body["customer"], cus.as_str());
    assert_eq!(body["customer_details"], Value::Null);
    assert_eq!(
        body["url"],
        format!("https://checkout.stripe.com/c/pay/{id}").as_str()
    );
    assert_eq!(
        body["expires_at"],
        body["created"].as_i64().unwrap() + 86_400
    );
    // The completion is queued 1 to 30 minutes on.
    let (at, carried) = queued(&w);
    assert!(
        at >= START.plus(MINUTE) && at <= START.plus(30 * MINUTE),
        "{at:?}"
    );
    assert_eq!(carried, s);
}

#[test]
fn completed_payment_session_links_its_intent() {
    let mut w = world(true);
    let cus = customer(&mut w);
    price(&mut w, 1500, false);
    let id = one(
        &open(&mut w, &cus, CheckoutMode::Payment, true).created,
        ObjectType::CheckoutSession,
    );
    let (at, _) = queued(&w);
    let from = w.events().len();
    w.advance_to(at).unwrap();
    // A.15: the payment's events, then the session's; no card attached, no invoice.
    assert_eq!(
        names(&w, from),
        [
            "payment_intent.created",
            "charge.succeeded",
            "payment_intent.succeeded",
            "checkout.session.completed",
        ]
    );
    // `payment_intent.created` shows the intent before payment: two steps, time caused.
    let steps: Vec<(u32, Origin, Option<String>)> = w.events()[from..]
        .iter()
        .map(|e| {
            let entry = &w.entries(e.seq - 1..e.seq)[0];
            (entry.cause.step, entry.cause.origin, e.request_id.clone())
        })
        .collect();
    assert_eq!(steps[0].0 + 1, steps[1].0);
    assert!(
        steps
            .iter()
            .all(|(_, o, r)| *o == Origin::Time && r.is_none())
    );
    let s = session(&w, &id);
    assert_eq!(s.status, CsStatus::Complete);
    assert_eq!(s.payment_status, CsPaymentStatus::Paid);
    let pi = latest!(w, PaymentIntent, s.payment_intent.as_deref().unwrap());
    assert_eq!(pi.status, PiStatus::Succeeded);
    assert_eq!(pi.customer.as_deref(), Some(cus.as_str()));
    assert_eq!(pi.invoice, None);
    let card = latest!(w, PaymentMethod, pi.payment_method.as_deref().unwrap());
    assert_eq!(card.customer, None, "the card is not attached");
    assert!(all(&w, ObjectType::Invoice, state::<Invoice>).is_empty());
    assert_eq!((&s.subscription, &s.invoice), (&None, &None));
    let details = s.customer_details.unwrap();
    assert_eq!(details.email.as_deref(), Some("jo@example.com"));
    assert_eq!(details.name.as_deref(), Some("Jo"));
    let body = rendered(
        &w,
        ApiVersion::Endive,
        ObjectType::CheckoutSession,
        &id,
        &[],
    );
    assert_eq!(body["url"], Value::Null);
    assert_eq!(body["status"], "complete");
    assert_eq!(body["payment_status"], "paid");
    assert_eq!(body["customer_details"]["email"], "jo@example.com");
    // The charge's balance transaction follows about 3 s later.
    let from = w.events().len();
    advance(&mut w, 3 * SECOND);
    assert_eq!(names(&w, from), ["charge.updated"]);
}

#[test]
fn completed_subscription_session_links_subscription_and_invoice() {
    let mut w = world(true);
    let cus = customer(&mut w);
    let price = price(&mut w, 2000, true);
    // A pending item of the customer's (K.10): the Checkout subscription's first invoice
    // does not take it.
    let one_time = self::price(&mut w, 300, false);
    let item = one(
        &run(
            &mut w,
            Flow::CreateInvoiceItem {
                customer: cus.clone(),
                price: one_time,
                quantity: 1,
            },
        )
        .unwrap()
        .created,
        ObjectType::InvoiceItem,
    );
    let id = one(
        &open(&mut w, &cus, CheckoutMode::Subscription, true).created,
        ObjectType::CheckoutSession,
    );
    let from = w.events().len();
    until_done(&mut w);
    assert_eq!(
        names(&w, from),
        // The A.15 log's order. The customer's currency was set by its pending item, so
        // no customer.updated.
        [
            "payment_intent.created",
            "charge.succeeded",
            "payment_method.attached",
            "payment_intent.succeeded",
            "invoice.created",
            "invoice.finalized",
            "invoice.paid",
            "invoice.payment_succeeded",
            "customer.subscription.created",
            "checkout.session.completed",
            "invoice_payment.paid",
        ]
    );
    let steps: BTreeSet<u32> = w.events()[from..]
        .iter()
        .map(|e| w.entries(e.seq - 1..e.seq)[0].cause.step)
        .collect();
    assert_eq!(steps.len(), 1, "one step");
    let s = session(&w, &id);
    assert_eq!(s.status, CsStatus::Complete);
    assert_eq!(s.payment_status, CsPaymentStatus::Paid);
    assert_eq!(s.payment_intent, None);
    let sub = latest!(w, Subscription, s.subscription.as_deref().unwrap());
    assert_eq!(sub.status, SubStatus::Active);
    assert_eq!(sub.customer, cus);
    let invoice = latest!(w, Invoice, s.invoice.as_deref().unwrap());
    assert_eq!(invoice.status, InvStatus::Paid);
    assert_eq!(invoice.subscription.as_deref(), Some(sub.id.as_str()));
    assert_eq!(sub.latest_invoice.as_deref(), Some(invoice.id.as_str()));
    // A.15: as sent, the invoice events show the invoice paid and
    // customer.subscription.created shows the subscription active.
    for e in &w.events()[from..] {
        let (ty, obj_id, want) = match e.ty {
            "invoice.created"
            | "invoice.finalized"
            | "invoice.paid"
            | "invoice.payment_succeeded" => (ObjectType::Invoice, invoice.id.as_str(), "paid"),
            "customer.subscription.created" => {
                (ObjectType::Subscription, sub.id.as_str(), "active")
            }
            _ => continue,
        };
        let view = w.view(w.platform().clone(), ApiVersion::Endive, e.seq);
        let Some(Found::Live(obj)) = view.find(ty, obj_id) else {
            panic!("{} has no live object", e.ty);
        };
        let body = render(
            &view,
            &obj,
            &ExpandTree::parse(ty, &Vec::<String>::new(), false).unwrap(),
        );
        assert_eq!(body["status"], want, "{}", e.ty);
    }
    // The card that paid is the subscription's default, attached to the customer.
    let card = sub.default_payment_method.clone().expect("a default card");
    assert_eq!(
        latest!(w, PaymentMethod, &card).customer.as_deref(),
        Some(cus.as_str())
    );
    let charge = all(&w, ObjectType::Charge, state::<Charge>);
    assert_eq!(charge.len(), 1);
    assert_eq!(charge[0].payment_method, card);
    // The customer's own default is unchanged.
    let customer = rendered(&w, ApiVersion::Endive, ObjectType::Customer, &cus, &[]);
    assert_eq!(
        customer["invoice_settings"]["default_payment_method"],
        Value::Null
    );
    // One line, the subscription's; the pending item stays pending.
    let lines: Vec<InvoiceLineItem> =
        all(&w, ObjectType::InvoiceLineItem, state::<InvoiceLineItem>)
            .into_iter()
            .filter(|l| l.invoice == invoice.id)
            .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].price, price);
    assert_eq!(latest!(w, InvoiceItem, &item).invoice, None);
    // The links render and expand.
    let body = rendered(
        &w,
        ApiVersion::Endive,
        ObjectType::CheckoutSession,
        &id,
        &["subscription", "invoice", "customer"],
    );
    assert_eq!(body["subscription"]["id"], sub.id.as_str());
    assert_eq!(body["invoice"]["id"], invoice.id.as_str());
    assert_eq!(body["customer"]["id"], cus.as_str());
    assert_eq!(body["payment_intent"], Value::Null);
    valid(ApiVersion::Endive, &body);
    // The subscription renews like any other.
    w.advance_to(START.plus(32 * DAY)).unwrap();
    assert_eq!(
        all(&w, ObjectType::Invoice, state::<Invoice>)
            .iter()
            .filter(|i| i.subscription.as_deref() == Some(sub.id.as_str()))
            .count(),
        2
    );
}

/// `amount_total`, fixed at opening, is what the customer pays: the intent's amount, or the
/// subscription's first invoice's total.
#[test]
fn amount_total_equals_the_first_invoice_total() {
    for mode in [CheckoutMode::Payment, CheckoutMode::Subscription] {
        for seed_price in [700, 33_333_334] {
            let mut w = world(true);
            let cus = customer(&mut w);
            price(&mut w, seed_price, mode == CheckoutMode::Subscription);
            let id = one(
                &open(&mut w, &cus, mode, true).created,
                ObjectType::CheckoutSession,
            );
            let total = session(&w, &id).amount_total;
            assert!(total <= 99_999_999, "{total}");
            until_done(&mut w);
            let s = session(&w, &id);
            assert_eq!(s.amount_total, total);
            let paid = match mode {
                CheckoutMode::Payment => {
                    latest!(w, PaymentIntent, s.payment_intent.as_deref().unwrap()).amount
                }
                CheckoutMode::Subscription => {
                    let inv = s.invoice.as_deref().unwrap();
                    rendered(&w, ApiVersion::Endive, ObjectType::Invoice, inv, &[])["total"]
                        .as_i64()
                        .unwrap()
                }
            };
            assert_eq!(paid, total, "{mode:?}");
            let body = rendered(
                &w,
                ApiVersion::Endive,
                ObjectType::CheckoutSession,
                &id,
                &[],
            );
            assert_eq!(body["amount_total"], total);
            assert_eq!(body["amount_subtotal"], total);
        }
    }
}

#[test]
fn deleted_customer_session_expires() {
    for silent_changes in [true, false] {
        for mode in [CheckoutMode::Payment, CheckoutMode::Subscription] {
            let mut w = world(silent_changes);
            let cus = customer(&mut w);
            price(&mut w, 1500, mode == CheckoutMode::Subscription);
            open(&mut w, &cus, mode, true);
            let (_, carried) = queued(&w);
            run(&mut w, Flow::DeleteCustomer { id: cus.clone() }).unwrap();
            let from = w.events().len();
            let truth = w.truth_len();
            until_done(&mut w);
            // Nothing is bought; the expiry is queued at `expires_at`.
            assert_eq!(names(&w, from), Vec::<&str>::new());
            assert_eq!(w.truth_len(), truth);
            let (at, again) = queued(&w);
            assert_eq!(at, carried.expires_at);
            assert_eq!(again, carried);
            assert!(matches!(
                pending_flows(&w).last().unwrap().2,
                Flow::ExpireCheckout { .. }
            ));
            w.advance_to(at).unwrap();
            assert_eq!(names(&w, from), ["checkout.session.expired"]);
            let s = session(&w, &carried.id);
            assert_eq!(s.status, CsStatus::Expired);
            assert_eq!(s.payment_status, CsPaymentStatus::Unpaid);
            assert!(all(&w, ObjectType::PaymentIntent, state::<PaymentIntent>).is_empty());
            assert!(all(&w, ObjectType::Subscription, state::<Subscription>).is_empty());
            let steps: Vec<&str> = w
                .steps()
                .iter()
                .filter(|s| s.flow != "create_customer" && s.flow != "delete_customer")
                .filter(|s| s.cause.flow == "checkout")
                .map(|s| s.outcome)
                .collect();
            assert_eq!(steps, ["open", "cannot complete", "expire"]);
        }
    }
}

/// An archived price can no longer be bought: the session expires instead (a modelling
/// choice, see the claims).
#[test]
fn a_session_whose_price_was_archived_expires() {
    let mut w = world(true);
    let cus = customer(&mut w);
    let price = price(&mut w, 1500, false);
    let id = one(
        &open(&mut w, &cus, CheckoutMode::Payment, true).created,
        ObjectType::CheckoutSession,
    );
    run(&mut w, Flow::ArchivePrice { id: price }).unwrap();
    until_done(&mut w);
    assert_eq!(session(&w, &id).status, CsStatus::Open);
    until_done(&mut w);
    assert_eq!(session(&w, &id).status, CsStatus::Expired);
    assert_eq!(w.now(), START.plus(DAY));
}

#[test]
fn an_abandoned_session_expires_at_expires_at_with_one_event() {
    let mut w = world(true);
    let cus = customer(&mut w);
    price(&mut w, 1500, true);
    let id = one(
        &open(&mut w, &cus, CheckoutMode::Subscription, false).created,
        ObjectType::CheckoutSession,
    );
    let from = w.events().len();
    w.advance_to(START.plus(DAY).minus(SECOND)).unwrap();
    assert_eq!(session(&w, &id).status, CsStatus::Open);
    w.advance_to(START.plus(DAY)).unwrap();
    assert_eq!(names(&w, from), ["checkout.session.expired"]);
    let s = session(&w, &id);
    assert_eq!(s.status, CsStatus::Expired);
    assert_eq!(s.customer_details, None);
    let body = rendered(
        &w,
        ApiVersion::Endive,
        ObjectType::CheckoutSession,
        &id,
        &[],
    );
    assert_eq!(body["status"], "expired");
    assert_eq!(body["url"], Value::Null);
    assert_eq!(body["payment_status"], "unpaid");
    assert_eq!(pending_flows(&w).len(), 0);
}

#[test]
fn with_silent_off_the_session_first_appears_with_its_event() {
    for completes in [true, false] {
        let mut w = world(false);
        let cus = customer(&mut w);
        price(&mut w, 1500, false);
        let truth = w.truth_len();
        let from = w.events().len();
        let r = open(&mut w, &cus, CheckoutMode::Payment, completes);
        // The open step writes nothing and only queues.
        assert_eq!(r.steps, [1]);
        assert!(r.created.is_empty());
        assert_eq!(w.truth_len(), truth);
        assert_eq!(names(&w, from), Vec::<&str>::new());
        let (_, carried) = queued(&w);
        until_done(&mut w);
        let k = key(&w, ObjectType::CheckoutSession, &carried.id);
        let entries: Vec<&Entry> = w
            .entries(0..w.truth_len())
            .iter()
            .filter(|e| e.key == k)
            .collect();
        assert_eq!(entries.len(), 1, "one entry, its creation");
        assert_eq!(entries[0].kind, ChangeKind::Created);
        let expected = if completes {
            "checkout.session.completed"
        } else {
            "checkout.session.expired"
        };
        let event = w
            .events()
            .iter()
            .find(|e| e.ty == expected)
            .expect("the session's event");
        assert!(event.before_seq < entries[0].seq && entries[0].seq <= event.seq);
        let s = state::<CheckoutSession>(entries[0]).unwrap();
        assert_eq!(s.created, START);
        assert_eq!(
            s.status,
            if completes {
                CsStatus::Complete
            } else {
                CsStatus::Expired
            }
        );
    }
}

/// With silent changes off, a payment-mode completion pays with the customer's attached
/// card, attaching one first, in its first step (spec 8.6: no card is made silently).
#[test]
fn with_silent_off_a_payment_attaches_the_customer_s_card() {
    let mut w = world(false);
    let cus = customer(&mut w);
    price(&mut w, 1500, false);
    open(&mut w, &cus, CheckoutMode::Payment, true);
    let from = w.events().len();
    until_done(&mut w);
    assert_eq!(
        names(&w, from),
        [
            "payment_method.attached",
            "payment_intent.created",
            "charge.succeeded",
            "payment_intent.succeeded",
            "checkout.session.completed",
        ]
    );
}

/// The session's ID, `created` and contents are fixed when it opens, so it renders the same
/// in both switch positions, wherever its links' IDs agree.
#[test]
fn the_session_renders_the_same_in_both_switch_positions() {
    for (mode, completes) in [
        (CheckoutMode::Payment, true),
        (CheckoutMode::Subscription, true),
        (CheckoutMode::Payment, false),
    ] {
        let bodies: Vec<Vec<Value>> = [true, false]
            .into_iter()
            .map(|silent| {
                let mut w = world(silent);
                let cus = customer(&mut w);
                price(&mut w, 1500, mode == CheckoutMode::Subscription);
                open(&mut w, &cus, mode, completes);
                let (_, carried) = queued(&w);
                until_done(&mut w);
                ApiVersion::ALL
                    .into_iter()
                    .map(|v| rendered(&w, v, ObjectType::CheckoutSession, &carried.id, &[]))
                    .collect()
            })
            .collect();
        // With the switch off, a payment-mode customer's card is attached first, which
        // draws a payment method ID before the intent's; the intent's ID is drawn from its
        // own stream, so it agrees too.
        assert_eq!(bodies[0], bodies[1], "{mode:?} completes {completes}");
    }
}

/// A session never both completes and expires: with activity off past both due times, the
/// queued task decides, and a completion still completes.
#[test]
fn a_late_completion_still_completes_and_never_expires() {
    let mut w = world(true);
    let cus = customer(&mut w);
    price(&mut w, 1500, false);
    let id = one(
        &open(&mut w, &cus, CheckoutMode::Payment, true).created,
        ObjectType::CheckoutSession,
    );
    w.set_activity(false);
    w.advance_to(START.plus(2 * DAY)).unwrap();
    assert_eq!(session(&w, &id).status, CsStatus::Open);
    let from = w.events().len();
    w.set_activity(true);
    w.advance_to(START.plus(3 * DAY)).unwrap();
    let ended: Vec<&str> = names(&w, from)
        .into_iter()
        .filter(|n| n.starts_with("checkout.session."))
        .collect();
    assert_eq!(ended, ["checkout.session.completed"]);
    assert_eq!(session(&w, &id).status, CsStatus::Complete);
    // And an abandoned one, late, only expires.
    let id = one(
        &open(&mut w, &cus, CheckoutMode::Payment, false).created,
        ObjectType::CheckoutSession,
    );
    w.set_activity(false);
    w.advance_to(START.plus(6 * DAY)).unwrap();
    let from = w.events().len();
    w.set_activity(true);
    w.advance_to(START.plus(6 * DAY).plus(HOUR)).unwrap();
    assert_eq!(names(&w, from), ["checkout.session.expired"]);
    assert_eq!(session(&w, &id).status, CsStatus::Expired);
}

/// A completing customer's payment is never declined, and its outcome is not drawn: the
/// shared payment-outcome streams of the one-off payment and the subscription start stay
/// untouched, and so does any of the checkout flows' own.
#[test]
fn checkout_draws_no_payment_outcome() {
    for mode in [CheckoutMode::Payment, CheckoutMode::Subscription] {
        let mut w = world_with(
            true,
            Rates {
                payment_failure_probability: 1.0,
                ..Rates::default()
            },
        );
        let cus = customer(&mut w);
        price(&mut w, 1500, mode == CheckoutMode::Subscription);
        let id = one(
            &open(&mut w, &cus, mode, true).created,
            ObjectType::CheckoutSession,
        );
        until_done(&mut w);
        assert_eq!(session(&w, &id).status, CsStatus::Complete, "{mode:?}");
        let drawn = streams(&w);
        assert!(
            !drawn.iter().any(|s| s.ends_with("payment_outcome")),
            "{mode:?}: {drawn:?}"
        );
    }
}

/// The open step's draws each come from a stream of the checkout flow's own.
#[test]
fn checkout_draws_from_its_own_streams() {
    let mut w = world(true);
    let cus = customer(&mut w);
    price(&mut w, 1500, false);
    price(&mut w, 900, true);
    let before: BTreeSet<String> = streams(&w).into_iter().collect();
    run(
        &mut w,
        Flow::Checkout {
            customer: cus,
            mode: None,
            completes: None,
        },
    )
    .unwrap();
    let new: BTreeSet<String> = streams(&w)
        .into_iter()
        .filter(|s| !before.contains(s))
        .collect();
    let scope = w.platform().as_str().to_owned();
    let expected: BTreeSet<String> = [
        "checkout/mode",
        "checkout/line",
        "checkout/completes",
        "checkout/time_to_pay",
        "ids/checkout.session",
        "ids/item",
    ]
    .iter()
    .map(|s| format!("{scope}/{s}"))
    .collect();
    assert_eq!(new, expected);
}

#[test]
fn checkout_refuses_what_it_cannot_sell() {
    let mut w = world(true);
    let cus = customer(&mut w);
    let flow = |mode| Flow::Checkout {
        customer: cus.clone(),
        mode,
        completes: Some(true),
    };
    let truth = w.truth_len();
    let before: Vec<String> = streams(&w);
    // With nothing to sell, every refusal draws nothing: not even the mode.
    for mode in [
        None,
        Some(CheckoutMode::Payment),
        Some(CheckoutMode::Subscription),
    ] {
        assert!(
            matches!(run(&mut w, flow(mode)), Err(FlowError::Refused(_))),
            "{mode:?}"
        );
    }
    assert_eq!(streams(&w), before, "a refusal draws nothing");
    assert_eq!(w.truth_len(), truth);
    price(&mut w, 1500, false);
    let truth_with_price = w.truth_len();
    assert!(truth_with_price > truth);
    let before: Vec<String> = streams(&w);
    assert!(matches!(
        run(&mut w, flow(Some(CheckoutMode::Subscription))),
        Err(FlowError::Refused(_))
    ));
    assert_eq!(streams(&w), before, "a refusal draws nothing");
    // A mode not named, with no recurring price, is payment, and is not drawn.
    for _ in 0..20 {
        let r = run(&mut w, flow(None)).unwrap();
        let id = one(&r.created, ObjectType::CheckoutSession);
        assert_eq!(session(&w, &id).mode, CheckoutMode::Payment);
    }
    let mode_stream = format!("{}/checkout/mode", w.platform().as_str());
    assert!(!streams(&w).contains(&mode_stream));
    // A free or archived price is not sold.
    let free = price(&mut w, 0, true);
    assert!(matches!(
        run(&mut w, flow(Some(CheckoutMode::Subscription))),
        Err(FlowError::Refused(_))
    ));
    run(&mut w, Flow::ArchivePrice { id: free }).unwrap();
    // A deleted customer opens nothing.
    run(&mut w, Flow::DeleteCustomer { id: cus.clone() }).unwrap();
    assert!(matches!(
        run(&mut w, flow(Some(CheckoutMode::Payment))),
        Err(FlowError::Deleted(_))
    ));
    // The continuations are the queue's.
    let (_, carried) = queued_any(&w);
    assert!(matches!(
        run(
            &mut w,
            Flow::CompleteCheckout {
                session: Box::new(carried.clone())
            }
        ),
        Err(FlowError::Continuation("complete_checkout"))
    ));
    assert!(matches!(
        run(
            &mut w,
            Flow::ExpireCheckout {
                session: Box::new(carried)
            }
        ),
        Err(FlowError::Continuation("expire_checkout"))
    ));
}

/// The first queued checkout task's session.
fn queued_any(w: &World) -> (SimTime, CheckoutSession) {
    pending_flows(w)
        .into_iter()
        .find_map(|(at, _, flow)| match flow {
            Flow::CompleteCheckout { session } | Flow::ExpireCheckout { session } => {
                Some((at, *session))
            }
            _ => None,
        })
        .expect("a checkout task")
}

/// A drawn mode is subscription about 0.3 of the time when a recurring price exists, and a
/// drawn session completes about 0.7 of the time, 1 to 30 minutes after it opened.
#[test]
fn drawn_sessions_follow_their_probabilities() {
    let mut w = world(true);
    let cus = customer(&mut w);
    price(&mut w, 1500, false);
    price(&mut w, 900, true);
    let n = 400;
    for _ in 0..n {
        run(
            &mut w,
            Flow::Checkout {
                customer: cus.clone(),
                mode: None,
                completes: None,
            },
        )
        .unwrap();
    }
    let tasks: Vec<(SimTime, Flow)> = pending_flows(&w)
        .into_iter()
        .map(|(at, _, f)| (at, f))
        .collect();
    assert_eq!(tasks.len(), n);
    let mut completes = 0;
    let mut subscriptions = 0;
    for (at, flow) in &tasks {
        match flow {
            Flow::CompleteCheckout { session } => {
                completes += 1;
                assert!(*at >= session.created.plus(MINUTE));
                assert!(*at <= session.created.plus(30 * MINUTE));
                if session.mode == CheckoutMode::Subscription {
                    subscriptions += 1;
                }
            }
            Flow::ExpireCheckout { session } => {
                assert_eq!(*at, session.expires_at);
                if session.mode == CheckoutMode::Subscription {
                    subscriptions += 1;
                }
            }
            other => panic!("{other:?}"),
        }
    }
    let share = |k: usize| k as f64 / n as f64;
    assert!((share(completes) - 0.7).abs() < 0.07, "{completes}");
    assert!((share(subscriptions) - 0.3).abs() < 0.07, "{subscriptions}");
}

/// Every model-optional field, per the presence lists, is set on one session and unset on
/// another.
const MODEL_OPTIONAL: &[&str] = &[
    "customer_details",
    "invoice",
    "invoice_creation",
    "payment_intent",
    "subscription",
    "url",
];

/// Sessions in every state: open, complete in both modes, expired.
fn sessions(silent_changes: bool) -> (World, Vec<String>) {
    let mut w = world(silent_changes);
    let cus = customer(&mut w);
    price(&mut w, 1500, false);
    price(&mut w, 900, true);
    let mut ids = Vec::new();
    for (mode, completes) in [
        (CheckoutMode::Payment, true),
        (CheckoutMode::Subscription, true),
        (CheckoutMode::Payment, false),
    ] {
        open(&mut w, &cus, mode, completes);
        let (_, s) = queued(&w);
        ids.push(s.id.clone());
        until_done(&mut w);
    }
    if silent_changes {
        let r = open(&mut w, &cus, CheckoutMode::Payment, true);
        ids.push(one(&r.created, ObjectType::CheckoutSession));
    }
    (w, ids)
}

#[test]
fn checkout_session_validates_at_every_version() {
    for silent_changes in [true, false] {
        let (w, ids) = sessions(silent_changes);
        for v in ApiVersion::ALL {
            for id in &ids {
                let body = rendered(&w, v, ObjectType::CheckoutSession, id, &[]);
                assert_eq!(body["object"], "checkout.session");
                valid(v, &body);
                let expanded = rendered(
                    &w,
                    v,
                    ObjectType::CheckoutSession,
                    id,
                    &["customer", "payment_intent", "subscription", "invoice"],
                );
                valid(v, &expanded);
            }
        }
    }
}

#[test]
fn ui_mode_is_hosted_at_acacia_and_hosted_page_after() {
    let (w, ids) = sessions(true);
    let ui = |v| rendered(&w, v, ObjectType::CheckoutSession, &ids[0], &[])["ui_mode"].clone();
    assert_eq!(ui(ApiVersion::Acacia), "hosted");
    assert_eq!(ui(ApiVersion::Dahlia), "hosted_page");
    assert_eq!(ui(ApiVersion::Endive), "hosted_page");
}

#[test]
fn checkout_field_presence_covers_the_schema() {
    let (w, ids) = sessions(true);
    for v in ApiVersion::ALL {
        let at = v.as_str();
        let presence = field_presence(ObjectType::CheckoutSession, v);
        let listed: BTreeSet<&str> = presence.iter().map(|&(name, _)| name).collect();
        assert_eq!(listed.len(), presence.len(), "duplicate at {at}");
        let schema = schema_fields(v, "checkout.session");
        let in_schema: BTreeSet<&str> = schema.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(listed, in_schema, "at {at}");
        let bodies: Vec<Value> = ids
            .iter()
            .map(|id| rendered(&w, v, ObjectType::CheckoutSession, id, &[]))
            .collect();
        for &(name, p) in presence {
            let what = format!("checkout.session.{name} at {at}");
            let set = |b: &Value| b.get(name).is_some_and(|x| !x.is_null());
            if MODEL_OPTIONAL.contains(&name) {
                assert_eq!(p, Presence::Present, "{what} is model-optional");
                assert!(bodies.iter().any(set), "{what}: no session sets it");
                assert!(
                    bodies.iter().any(|b| !set(b)),
                    "{what}: no session leaves it unset"
                );
                continue;
            }
            for body in &bodies {
                let body = body.as_object().unwrap();
                match p {
                    Presence::Present => assert!(set(&Value::Object(body.clone())), "{what}"),
                    Presence::Null => assert_eq!(body.get(name), Some(&Value::Null), "{what}"),
                    Presence::Absent => assert!(!body.contains_key(name), "{what}"),
                }
            }
        }
    }
}

/// The session's filters, as a list applies them.
#[test]
fn session_filters_read_the_session() {
    let (w, ids) = sessions(true);
    let view = w.view(w.platform().clone(), ApiVersion::Endive, w.truth_len());
    let matching = |param: &str, value: &str| -> Vec<String> {
        let mut found: Vec<String> = view
            .all(ObjectType::CheckoutSession)
            .iter()
            .filter(|o| o.passes(&view, param, value) == Some(true))
            .map(|o| o.key().id)
            .collect();
        found.sort();
        found
    };
    let s: Vec<CheckoutSession> = ids.iter().map(|id| session(&w, id)).collect();
    assert_eq!(matching("status", "complete").len(), 2);
    assert_eq!(matching("status", "expired"), [s[2].id.clone()]);
    assert_eq!(matching("status", "open"), [s[3].id.clone()]);
    assert_eq!(matching("customer", &s[0].customer).len(), 4);
    let pi = s[0].payment_intent.clone().unwrap();
    assert_eq!(matching("payment_intent", &pi), [s[0].id.clone()]);
    let sub = s[1].subscription.clone().unwrap();
    assert_eq!(matching("subscription", &sub), [s[1].id.clone()]);
    // `created` reads the session's own.
    let t = s[3].created.unix_seconds();
    assert_eq!(matching("created[gte]", &t.to_string()), [s[3].id.clone()]);
    // A bad status matches nothing.
    let any = view.all(ObjectType::CheckoutSession);
    assert_eq!(any[0].passes(&view, "status", "paid"), None);
}

#[test]
fn a_customer_with_a_session_can_still_be_deleted_and_its_session_stays_listed() {
    let mut w = world(true);
    let cus = customer(&mut w);
    price(&mut w, 1500, false);
    let id = one(
        &open(&mut w, &cus, CheckoutMode::Payment, false).created,
        ObjectType::CheckoutSession,
    );
    run(&mut w, Flow::DeleteCustomer { id: cus.clone() }).unwrap();
    // The session still renders, its customer an ID or the deleted stub when expanded.
    let body = rendered(
        &w,
        ApiVersion::Endive,
        ObjectType::CheckoutSession,
        &id,
        &["customer"],
    );
    assert_eq!(body["customer"]["deleted"], true);
    valid(ApiVersion::Endive, &body);
}

/// A mode not named, with only recurring prices to sell, is subscription, and is not drawn.
#[test]
fn an_unnamed_mode_with_only_recurring_prices_is_subscription() {
    let mut w = world(true);
    let cus = customer(&mut w);
    price(&mut w, 900, true);
    for _ in 0..10 {
        let r = run(
            &mut w,
            Flow::Checkout {
                customer: cus.clone(),
                mode: None,
                completes: Some(false),
            },
        )
        .unwrap();
        let id = one(&r.created, ObjectType::CheckoutSession);
        assert_eq!(session(&w, &id).mode, CheckoutMode::Subscription);
    }
    let mode_stream = format!("{}/checkout/mode", w.platform().as_str());
    assert!(!streams(&w).contains(&mode_stream));
}

/// With silent changes off a session is first written when it completes or expires, so it
/// lists by that time, not by `created`: here the session opened first lists last. With
/// them on, sessions list by when they opened.
#[test]
fn with_the_switch_off_sessions_list_by_when_they_ended() {
    for silent_changes in [true, false] {
        let mut w = world(silent_changes);
        let cus = customer(&mut w);
        price(&mut w, 1500, false);
        let flow = |completes| Flow::Checkout {
            customer: cus.clone(),
            mode: Some(CheckoutMode::Payment),
            completes: Some(completes),
        };
        // Abandoned: it expires 24 hours on.
        run(&mut w, flow(false)).unwrap();
        let abandoned = queued(&w).1;
        advance(&mut w, MINUTE);
        // Paid within 30 minutes.
        run(&mut w, flow(true)).unwrap();
        let paid = pending_flows(&w)
            .into_iter()
            .find_map(|(_, _, f)| match f {
                Flow::CompleteCheckout { session } => Some(*session),
                _ => None,
            })
            .expect("the paid session's completion");
        assert!(abandoned.created < paid.created);
        w.advance_to(START.plus(DAY + HOUR)).unwrap();
        let view = w.view(w.platform().clone(), ApiVersion::Endive, w.truth_len());
        let listed: Vec<String> = view
            .all(ObjectType::CheckoutSession)
            .iter()
            .map(|o| o.key().id)
            .collect();
        let expected = if silent_changes {
            [abandoned.id.clone(), paid.id.clone()]
        } else {
            [paid.id.clone(), abandoned.id.clone()]
        };
        assert_eq!(listed, expected, "silent changes {silent_changes}");
        assert_eq!(session(&w, &abandoned.id).created, abandoned.created);
    }
}

/// A customer with no currency yet has it set by the Checkout subscription's first invoice:
/// customer.updated, just before invoice.created, which the A.15 log did not see.
#[test]
fn a_checkout_subscription_sets_a_new_customer_s_currency() {
    let mut w = world(true);
    let cus = customer(&mut w);
    price(&mut w, 2000, true);
    open(&mut w, &cus, CheckoutMode::Subscription, true);
    let from = w.events().len();
    until_done(&mut w);
    assert_eq!(
        names(&w, from),
        [
            "payment_intent.created",
            "charge.succeeded",
            "payment_method.attached",
            "payment_intent.succeeded",
            "customer.updated",
            "invoice.created",
            "invoice.finalized",
            "invoice.paid",
            "invoice.payment_succeeded",
            "customer.subscription.created",
            "checkout.session.completed",
            "invoice_payment.paid",
        ]
    );
}

/// A customer that already has an attached card pays with it: it is not attached again.
#[test]
fn a_checkout_subscription_reuses_an_attached_card() {
    let mut w = world(true);
    let cus = customer(&mut w);
    price(&mut w, 2000, true);
    for _ in 0..2 {
        open(&mut w, &cus, CheckoutMode::Subscription, true);
        until_done(&mut w);
    }
    let attached = w
        .events()
        .iter()
        .filter(|e| e.ty == "payment_method.attached")
        .count();
    assert_eq!(attached, 1);
}

/// The currency rule (T.10) at completion: a subscription-mode session whose customer has
/// started an active subscription in another currency meanwhile buys nothing and expires.
#[test]
fn a_subscription_session_in_another_currency_than_an_active_subscription_expires() {
    let mut w = world(true);
    let cus = customer(&mut w);
    // The only recurring price when the session opens: the session bills usd.
    price(&mut w, 1500, true);
    let id = one(
        &open(&mut w, &cus, CheckoutMode::Subscription, true).created,
        ObjectType::CheckoutSession,
    );
    let r = run(
        &mut w,
        Flow::CreateProduct {
            name: "Euro".into(),
        },
    )
    .unwrap();
    let product = one(&r.created, ObjectType::Product);
    let r = run(
        &mut w,
        Flow::CreatePrice {
            product,
            unit_amount: 900,
            currency: "eur".into(),
            recurring: Some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
    )
    .unwrap();
    let eur = one(&r.created, ObjectType::Price);
    run(
        &mut w,
        Flow::StartSubscription {
            customer: cus.clone(),
            items: vec![(eur, 1)],
            fail: Some(false),
        },
    )
    .unwrap();
    let subscriptions = |w: &World| -> BTreeSet<String> {
        all(w, ObjectType::Subscription, state::<Subscription>)
            .into_iter()
            .map(|s| s.id)
            .collect()
    };
    let before = subscriptions(&w);
    until_done(&mut w);
    until_done(&mut w);
    assert_eq!(session(&w, &id).status, CsStatus::Expired);
    assert_eq!(
        subscriptions(&w),
        before,
        "the session started no subscription"
    );
}

/// A session with 12 lines: `expand[]=line_items` embeds the first 10 in the order of the
/// lines, with `has_more` and the url of the sub-list and no `total_count` (calibration
/// T.28), at every version.
/// `checkout_line_items` gives all 12 for the sub-list. The checkout flow sells one line,
/// so the test writes the session itself.
#[test]
fn line_items_embed_the_first_ten_lines() {
    use ductkit_stripe_world::testing::{Announce, CheckoutLine, Evidence, WhenOff, with_step};
    use ductkit_stripe_world::{LineItemExpand, checkout_line_items};
    let mut w = world(true);
    let cus = customer(&mut w);
    let price_id = price(&mut w, 1200, false);
    let lines: Vec<CheckoutLine> = (0..12)
        .map(|i| CheckoutLine {
            id: format!("li_{i:02}"),
            price: price_id.clone(),
            quantity: i + 1,
            unit_amount: 1200,
            description: "Plan".into(),
        })
        .collect();
    let id = "cs_test_twelve".to_owned();
    let session = CheckoutSession {
        id: id.clone(),
        created: w.now(),
        customer: cus,
        mode: CheckoutMode::Payment,
        status: CsStatus::Open,
        payment_status: CsPaymentStatus::Unpaid,
        amount_total: lines.iter().map(|l| 1200 * i64::from(l.quantity)).sum(),
        currency: "usd".into(),
        expires_at: w.now().plus(DAY),
        payment_intent: None,
        subscription: None,
        invoice: None,
        line_items: lines,
        customer_details: None,
    };
    with_step(&mut w, |s| {
        s.create(
            id.clone(),
            session,
            Announce::Silent {
                evidence: Evidence::NoEventType,
                when_off: WhenOff::ByHand,
            },
        )
    });
    let want: Vec<String> = (0..12).map(|i| format!("li_{i:02}")).collect();
    for v in ApiVersion::ALL {
        let body = rendered(&w, v, ObjectType::CheckoutSession, &id, &["line_items"]);
        valid(v, &body);
        let list = &body["line_items"];
        assert_eq!(list["object"], "list");
        assert_eq!(list["has_more"], true, "{v:?}");
        assert!(list.get("total_count").is_none(), "{v:?}");
        assert_eq!(
            list["url"],
            format!("/v1/checkout/sessions/{id}/line_items")
        );
        let data = list["data"].as_array().unwrap();
        let ids: Vec<&str> = data.iter().map(|i| i["id"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            want[..10].iter().map(String::as_str).collect::<Vec<_>>(),
            "{v:?}"
        );
        assert_eq!(data[2]["quantity"], 3);
        assert_eq!(data[2]["amount_subtotal"], 3600);
        assert_eq!(data[2]["amount_total"], 3600);
        assert_eq!(data[2]["price"]["id"], price_id.as_str());

        let view = w.view(w.platform().clone(), v, w.truth_len());
        let all =
            checkout_line_items(&view, &id, &LineItemExpand::default()).expect("the view sees it");
        let ids: Vec<&str> = all.iter().map(|i| i["id"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            want.iter().map(String::as_str).collect::<Vec<_>>(),
            "{v:?}"
        );
        for item in &all {
            if let Err(violations) = validate_schema(v, "item", item) {
                panic!("{v:?}: {violations:?}\n{item:#}");
            }
        }
        assert_eq!(
            checkout_line_items(&view, "cs_test_nothing", &LineItemExpand::default()),
            None
        );
    }
}
