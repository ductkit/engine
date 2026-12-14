//! The subscription flows (spec 8.4): starting, renewing, collecting, dunning, canceling and
//! updating a subscription, and the customer-delete cascade.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::{Datelike, Months, NaiveDate, TimeZone, Utc};
use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::testing::{
    BillingReason, Charge, Customer, Finalized, InpayStatus, InvStatus, Invoice, InvoiceItem,
    InvoiceLineItem, InvoicePayment, NewLine, PaymentIntent, PaymentMethod, PiStatus, SubStatus,
    Subscription, SubscriptionItem, draft_invoice, finalize, pending_tasks, queue, state,
    with_step,
};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, Announced, ChangeKind, Entry, ExpandTree, Flow, FlowError, FlowRun,
    Found, Interval, InvoiceOutcome, ObjectKey, ObjectType, Origin, Rates, Recurring, SimTime,
    Subject, TaskClass, World, WorldConfig, render, render_upcoming,
};
use serde_json::Value;

/// 2026-01-01T00:00:00Z.
const START: SimTime = SimTime(1_767_225_600_000);
const SECOND: Duration = Duration::from_secs(1);
const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(24 * 3600);

/// Midnight UTC on the given day.
fn day(y: i32, m: u32, d: u32) -> SimTime {
    let date = NaiveDate::from_ymd_opt(y, m, d).unwrap();
    SimTime(
        Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
            .timestamp_millis(),
    )
}

fn config_at(start: SimTime, silent_changes: bool, rates: Rates) -> WorldConfig {
    WorldConfig {
        seed: 7,
        start,
        silent_changes,
        accounts: AccountsConfig {
            platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
            ..AccountsConfig::default()
        },
        nested_list_page_size: 10,
        rates,
        history: None,
    }
}

/// A world whose payments succeed unless a flow names its outcome.
fn world() -> World {
    world_with(Rates {
        payment_failure_probability: 0.0,
        ..Rates::default()
    })
}

fn world_with(rates: Rates) -> World {
    World::new(config_at(START, true, rates))
}

/// A world whose drawn payments always fail, with `retry_schedule`.
fn failing_world(retry_schedule: Vec<Duration>) -> World {
    world_with(Rates {
        payment_failure_probability: 1.0,
        retry_schedule,
        ..Rates::default()
    })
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

fn product(w: &mut World) -> String {
    let r = run(
        w,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
    )
    .unwrap();
    one(&r.created, ObjectType::Product)
}

/// A price of `unit_amount` in `currency`, billed every `interval` (`None`: one-time).
fn price_of(w: &mut World, unit_amount: i64, currency: &str, interval: Option<Interval>) -> String {
    let product = product(w);
    let r = run(
        w,
        Flow::CreatePrice {
            product,
            unit_amount,
            currency: currency.into(),
            recurring: interval.map(|interval| Recurring {
                interval,
                interval_count: 1,
            }),
        },
    )
    .unwrap();
    one(&r.created, ObjectType::Price)
}

fn monthly(w: &mut World, unit_amount: i64) -> String {
    price_of(w, unit_amount, "usd", Some(Interval::Month))
}

fn start_flow(customer: &str, items: &[(&str, u32)], fail: Option<bool>) -> Flow {
    Flow::StartSubscription {
        customer: customer.to_owned(),
        items: items.iter().map(|(p, q)| ((*p).to_owned(), *q)).collect(),
        fail,
    }
}

/// Starts a subscription; returns its run.
fn start(w: &mut World, customer: &str, items: &[(&str, u32)], fail: Option<bool>) -> FlowRun {
    run(w, start_flow(customer, items, fail)).expect("the subscription starts")
}

/// A new customer's paid monthly subscription of one item of 1,000 usd; (customer,
/// subscription).
fn paid_subscription(w: &mut World) -> (String, String) {
    let cus = customer(w);
    let price = monthly(w, 1000);
    let r = start(w, &cus, &[(&price, 1)], Some(false));
    (cus, one(&r.created, ObjectType::Subscription))
}

fn key(w: &World, ty: ObjectType, id: &str) -> ObjectKey {
    ObjectKey {
        scope: w.platform().clone(),
        ty,
        id: id.to_owned(),
    }
}

fn latest_entry<'w>(w: &'w World, ty: ObjectType, id: &str) -> &'w Entry {
    w.latest(&key(w, ty, id)).expect("the object exists")
}

fn latest_of<T: Clone>(w: &World, ty: ObjectType, id: &str, of: fn(&Entry) -> Option<&T>) -> T {
    of(latest_entry(w, ty, id)).expect("of its type").clone()
}

/// `latest!(w, Invoice, id)`: the object's latest state.
macro_rules! latest {
    ($w:expr, $t:ident, $id:expr) => {
        latest_of(&$w, ObjectType::$t, $id, state::<$t>)
    };
}

/// Every live object of type `T`, latest states, in key order.
fn all<T: Clone>(w: &World, ty: ObjectType, of: fn(&Entry) -> Option<&T>) -> Vec<T> {
    w.keys()
        .filter(|k| k.ty == ty)
        .filter_map(|k| w.latest(k))
        .filter(|e| e.kind != ChangeKind::Deleted)
        .filter_map(|e| of(e).cloned())
        .collect()
}

/// The subscription's items, in creation order.
fn items_of(w: &World, sub: &str) -> Vec<SubscriptionItem> {
    let mut items: Vec<(u64, SubscriptionItem)> = w
        .keys()
        .filter(|k| k.ty == ObjectType::SubscriptionItem)
        .filter_map(|k| {
            let first = w
                .entries(0..w.truth_len())
                .iter()
                .find(|e| e.key == *k)
                .unwrap()
                .seq;
            let item = state::<SubscriptionItem>(w.latest(k)?)?.clone();
            (item.subscription == sub).then_some((first, item))
        })
        .collect();
    items.sort_by_key(|(seq, _)| *seq);
    items.into_iter().map(|(_, i)| i).collect()
}

/// The subscription's invoices, in creation order.
fn invoices_of(w: &World, sub: &str) -> Vec<Invoice> {
    let mut invoices: Vec<Invoice> = all(w, ObjectType::Invoice, state::<Invoice>)
        .into_iter()
        .filter(|i| i.subscription.as_deref() == Some(sub))
        .collect();
    invoices.sort_by_key(|i| (i.created, i.id.clone()));
    invoices
}

fn advance(w: &mut World, by: Duration) {
    let t = w.now().plus(by);
    w.advance_to(t).unwrap();
}

/// The events from `from` on, each with the cause step of the step that emitted it (read
/// from the step's last write, as an event with no write of its own has none).
fn events_by_step(w: &World, from: usize) -> Vec<(&'static str, u32)> {
    w.events()[from..]
        .iter()
        .map(|e| (e.ty, w.entries(e.seq - 1..e.seq)[0].cause.step))
        .collect()
}

fn names(w: &World, from: usize) -> Vec<&'static str> {
    w.events()[from..].iter().map(|e| e.ty).collect()
}

fn rendered_at(w: &World, v: ApiVersion, ty: ObjectType, id: &str) -> Value {
    let view = w.view(w.platform().clone(), v, w.truth_len());
    match view.find(ty, id) {
        Some(Found::Live(obj)) => render(&view, &obj, &ExpandTree::default()),
        _ => panic!("{id} is not live"),
    }
}

/// A subscription's state, for short assertions.
fn sub(w: &World, id: &str) -> Subscription {
    latest!(w, Subscription, id)
}

#[test]
fn start_subscription_pays_its_first_invoice_in_one_step() {
    let mut w = world();
    let cus = customer(&mut w);
    let a = monthly(&mut w, 1000);
    let b = monthly(&mut w, 250);
    let from = w.events().len();
    let r = start(&mut w, &cus, &[(&a, 1), (&b, 2)], Some(false));
    // A.4: one second, `customer.subscription.created` last, already active.
    assert_eq!(
        names(&w, from),
        [
            "payment_method.attached",
            "payment_intent.created",
            "charge.succeeded",
            "payment_intent.succeeded",
            "customer.updated",
            "invoice.created",
            "invoice.finalized",
            "invoice_payment.paid",
            "invoice.paid",
            "invoice.payment_succeeded",
            "customer.subscription.created",
        ]
    );
    assert_eq!(r.steps, [1]);
    let requests: BTreeSet<Option<String>> = w.events()[from..]
        .iter()
        .map(|e| e.request_id.clone())
        .collect();
    assert_eq!(requests.len(), 1, "one request");
    assert!(requests.iter().all(Option::is_some));

    let id = one(&r.created, ObjectType::Subscription);
    let s = sub(&w, &id);
    assert_eq!(s.status, SubStatus::Active);
    assert_eq!(s.billing_cycle_anchor, START);
    assert_eq!(s.start_date, START);
    assert_eq!(s.currency, "usd");
    let invoice = one(&r.created, ObjectType::Invoice);
    assert_eq!(s.latest_invoice.as_deref(), Some(invoice.as_str()));
    let inv = latest!(w, Invoice, &invoice);
    assert_eq!(inv.status, InvStatus::Paid);
    assert_eq!(inv.billing_reason, BillingReason::SubscriptionCreate);
    assert_eq!(inv.subscription.as_deref(), Some(id.as_str()));
    assert_eq!(
        rendered_at(&w, ApiVersion::Endive, ObjectType::Invoice, &invoice)["total"],
        1500
    );
    // Each item bills its price for the first month.
    let items = items_of(&w, &id);
    assert_eq!(items.len(), 2);
    for item in &items {
        assert_eq!(
            (item.period_start, item.period_end),
            (START, day(2026, 2, 1))
        );
    }
    assert_eq!(items[1].quantity, 2);
    // The items and the lines are announced by their parents' events.
    for e in w.entries(0..w.truth_len()) {
        let child = matches!(
            e.key.ty,
            ObjectType::SubscriptionItem | ObjectType::InvoiceLineItem
        ) || (e.key.ty == ObjectType::InvoicePayment && e.kind == ChangeKind::Created);
        if child {
            assert_eq!(e.announced, Announced::ByParent, "{:?}", e.key);
        }
    }
    let lines: Vec<InvoiceLineItem> =
        all(&w, ObjectType::InvoiceLineItem, state::<InvoiceLineItem>)
            .into_iter()
            .filter(|l| l.invoice == invoice)
            .collect();
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|l| l.period_end == day(2026, 2, 1)));
    let billed: BTreeSet<Option<String>> =
        lines.iter().map(|l| l.subscription_item.clone()).collect();
    let item_ids: BTreeSet<Option<String>> = items.iter().map(|i| Some(i.id.clone())).collect();
    assert_eq!(billed, item_ids);
    // The customer's currency is set; a second subscription does not set it again.
    assert_eq!(latest!(w, Customer, &cus).currency.as_deref(), Some("usd"));
    let from = w.events().len();
    start(&mut w, &cus, &[(&b, 1)], Some(false));
    assert!(!names(&w, from).contains(&"customer.updated"));
    // Nor is a second card attached.
    assert!(!names(&w, from).contains(&"payment_method.attached"));
}

#[test]
fn renewal_draft_waits_one_hour_then_collects() {
    let mut w = world();
    let (_, id) = paid_subscription(&mut w);
    let end = day(2026, 2, 1);
    w.advance_to(end.minus(SECOND)).unwrap();
    assert_eq!(
        invoices_of(&w, &id).len(),
        1,
        "nothing before the period end"
    );
    let from = w.events().len();
    w.advance_to(end).unwrap();
    // A.5: `invoice.upcoming`, `invoice.created` (draft), `customer.subscription.updated`.
    assert_eq!(
        names(&w, from),
        [
            "invoice.upcoming",
            "invoice.created",
            "customer.subscription.updated"
        ]
    );
    assert!(w.events()[from..].iter().all(|e| e.origin == Origin::Time));
    assert!(w.events()[from..].iter().all(|e| e.request_id.is_none()));
    let invoices = invoices_of(&w, &id);
    let renewal = invoices[1].clone();
    assert_eq!(renewal.status, InvStatus::Draft);
    assert_eq!(renewal.billing_reason, BillingReason::SubscriptionCycle);
    assert_eq!(renewal.automatically_finalizes_at, Some(end.plus(HOUR)));
    // T.15: a renewal invoice covers the period just ended; the first invoice's period is
    // its creation time.
    let first = invoices[0].clone();
    assert_eq!(first.billing_reason, BillingReason::SubscriptionCreate);
    assert_eq!(
        (first.period_start, first.period_end),
        (first.created, first.created)
    );
    assert_eq!(
        (renewal.period_start, renewal.period_end),
        (first.created, end)
    );
    let body = rendered_at(&w, ApiVersion::Endive, ObjectType::Invoice, &renewal.id);
    assert_eq!(body["period_start"], first.created.unix_seconds());
    assert_eq!(body["period_end"], end.unix_seconds());
    // T.15: a paid invoice no longer advances.
    assert!(!first.auto_advance);
    assert_eq!(
        sub(&w, &id).latest_invoice.as_deref(),
        Some(renewal.id.as_str())
    );
    w.advance_to(end.plus(HOUR).minus(SECOND)).unwrap();
    assert_eq!(latest!(w, Invoice, &renewal.id).status, InvStatus::Draft);
    let from = w.events().len();
    w.advance_to(end.plus(HOUR)).unwrap();
    // A.5's log: one step that finalizes and pays; the card is already attached.
    assert_eq!(
        names(&w, from),
        [
            "invoice.updated",
            "invoice.finalized",
            "payment_intent.created",
            "charge.succeeded",
            "payment_intent.succeeded",
            "invoice_payment.paid",
            "invoice.paid",
            "invoice.payment_succeeded",
        ]
    );
    let paid = latest!(w, Invoice, &renewal.id);
    assert_eq!(paid.status, InvStatus::Paid);
    assert_eq!(paid.paid_at, Some(end.plus(HOUR)));
    assert_eq!(sub(&w, &id).status, SubStatus::Active);
}

#[test]
fn invoice_upcoming_has_no_truth_entry_and_no_id() {
    let mut w = world();
    let (_, id) = paid_subscription(&mut w);
    w.advance_to(day(2026, 2, 1)).unwrap();
    let upcoming: Vec<_> = w
        .events()
        .iter()
        .filter(|e| e.ty == "invoice.upcoming")
        .cloned()
        .collect();
    assert_eq!(upcoming.len(), 1);
    let e = &upcoming[0];
    assert_eq!(
        e.subject,
        Subject::UpcomingInvoice {
            subscription: id.clone()
        }
    );
    assert_eq!(e.write_seq, None);
    assert!(!e.thin && e.thin_id.is_none(), "snapshot-only");
    // No truth entry names it.
    for entry in w.entries(0..w.truth_len()) {
        if let Announced::Events(ordinals) = &entry.announced {
            assert!(!ordinals.contains(&e.ordinal), "{:?} names it", entry.key);
        }
    }
    // Its payload: the renewal's invoice as of the event, without an ID.
    let renewal = invoices_of(&w, &id)[1].id.clone();
    for v in ApiVersion::ALL {
        let view = w.view(w.platform().clone(), v, e.seq);
        let preview = render_upcoming(&view, &id).expect("a preview");
        assert!(preview.get("id").is_none(), "{preview}");
        assert_eq!(preview["object"], "invoice");
        assert_eq!(preview["status"], "draft");
        let Some(Found::Live(obj)) = view.find(ObjectType::Invoice, &renewal) else {
            panic!("the renewal is live at the event");
        };
        // It names no invoice anywhere: not in its lines' url, nor as their invoice.
        assert!(
            !preview.to_string().contains(&renewal),
            "at {}: {preview}",
            v.as_str()
        );
        assert_eq!(
            preview["lines"]["url"],
            format!("/v1/invoices/upcoming/lines?subscription={id}")
        );
        assert!(
            preview["lines"]["data"]
                .as_array()
                .unwrap()
                .iter()
                .all(|l| l["invoice"].is_null())
        );
        // Otherwise it is the draft.
        let mut draft = render(&view, &obj, &ExpandTree::default());
        let fields = draft.as_object_mut().unwrap();
        fields.remove("id");
        fields["lines"]["url"] = preview["lines"]["url"].clone();
        for line in fields["lines"]["data"].as_array_mut().unwrap() {
            line["invoice"] = serde_json::Value::Null;
        }
        assert_eq!(preview, draft, "at {}", v.as_str());
    }
}

#[test]
fn failed_renewal_makes_customer_delinquent_and_subscription_past_due() {
    let mut w = failing_world(vec![3 * DAY]);
    let (cus, id) = paid_subscription(&mut w);
    let end = day(2026, 2, 1);
    w.advance_to(end).unwrap();
    let from = w.events().len();
    w.advance_to(end.plus(HOUR)).unwrap();
    // A.6: one step, `payment_intent.created` after the failure.
    assert_eq!(
        events_by_step(&w, from)
            .iter()
            .map(|(n, _)| *n)
            .collect::<Vec<_>>(),
        [
            "charge.failed",
            "payment_intent.payment_failed",
            "payment_intent.created",
            "invoice.updated",
            "invoice.finalized",
            "customer.updated",
            "customer.subscription.updated",
            "invoice.updated",
            "invoice.payment_failed",
        ]
    );
    let steps: BTreeSet<u32> = events_by_step(&w, from).iter().map(|(_, s)| *s).collect();
    assert_eq!(steps.len(), 1, "one step");
    assert!(latest!(w, Customer, &cus).delinquent);
    assert_eq!(sub(&w, &id).status, SubStatus::PastDue);
    let renewal = invoices_of(&w, &id)[1].clone();
    assert_eq!(renewal.status, InvStatus::Open);
    assert_eq!(renewal.attempt_count, 1);
    // A.6: the declined attempt's invoice.updated sets next_payment_attempt to the retry.
    assert_eq!(
        renewal.next_payment_attempt,
        Some(end.plus(HOUR).plus(3 * DAY))
    );
    let body = rendered_at(&w, ApiVersion::Endive, ObjectType::Invoice, &renewal.id);
    assert_eq!(
        body["next_payment_attempt"],
        end.plus(HOUR).plus(3 * DAY).unix_seconds()
    );
    // The retry waits for the schedule.
    let from = w.events().len();
    w.advance_to(end.plus(HOUR).plus(3 * DAY).minus(SECOND))
        .unwrap();
    assert_eq!(names(&w, from), Vec::<&str>::new());
}

#[test]
fn successful_retry_clears_both() {
    let mut w = failing_world(vec![3 * DAY]);
    let (cus, id) = paid_subscription(&mut w);
    let collected = day(2026, 2, 1).plus(HOUR);
    w.advance_to(collected).unwrap();
    assert_eq!(sub(&w, &id).status, SubStatus::PastDue);
    w.set_rates(Rates {
        payment_failure_probability: 0.0,
        ..Rates::default()
    });
    let from = w.events().len();
    w.advance_to(collected.plus(3 * DAY)).unwrap();
    // A.7: the same intent, a new charge; recovery clears `delinquent` and `past_due`, in
    // A.7's logged order.
    assert_eq!(
        names(&w, from),
        [
            "customer.updated",
            "charge.succeeded",
            "payment_intent.succeeded",
            "invoice_payment.paid",
            "invoice.updated",
            "invoice.paid",
            "invoice.payment_succeeded",
            "customer.subscription.updated",
        ]
    );
    assert!(!latest!(w, Customer, &cus).delinquent);
    assert_eq!(sub(&w, &id).status, SubStatus::Active);
    let renewal = invoices_of(&w, &id)[1].clone();
    assert_eq!(renewal.status, InvStatus::Paid);
    assert_eq!(renewal.attempt_count, 2);
    // Paid: no next attempt, and no longer advancing (T.15).
    assert_eq!(renewal.next_payment_attempt, None);
    assert!(!renewal.auto_advance);
    let charges: Vec<Charge> = all(&w, ObjectType::Charge, state::<Charge>)
        .into_iter()
        .filter(|c| c.invoice.as_deref() == Some(renewal.id.as_str()))
        .collect();
    assert_eq!(charges.len(), 2, "a new charge per attempt");
    assert_eq!(charges[0].payment_intent, charges[1].payment_intent);
    // The renewals go on.
    w.advance_to(day(2026, 3, 1).plus(HOUR)).unwrap();
    assert_eq!(invoices_of(&w, &id).len(), 3);
    assert_eq!(invoices_of(&w, &id)[2].status, InvStatus::Paid);
}

#[test]
fn end_of_dunning_cancels_with_payment_failed_and_leaves_the_invoice_open() {
    let mut w = failing_world(vec![DAY, 2 * DAY]);
    let (cus, id) = paid_subscription(&mut w);
    let collected = day(2026, 2, 1).plus(HOUR);
    w.advance_to(collected.plus(DAY)).unwrap();
    // The first retry fails and waits for the next: A.7's two invoice.updated, the
    // attempt count and then the next attempt.
    let retry_failed = [
        "charge.failed",
        "payment_intent.payment_failed",
        "invoice.updated",
        "invoice.updated",
        "invoice.payment_failed",
    ];
    let renewal = invoices_of(&w, &id)[1].clone();
    assert_eq!(renewal.next_payment_attempt, Some(collected.plus(3 * DAY)));
    assert!(renewal.auto_advance);
    let from = w.events().len();
    w.advance_to(collected.plus(3 * DAY).minus(SECOND)).unwrap();
    assert_eq!(names(&w, from), Vec::<&str>::new());
    assert_eq!(sub(&w, &id).status, SubStatus::PastDue);
    let from = w.events().len();
    w.advance_to(collected.plus(3 * DAY)).unwrap();
    // No retry left: the subscription is canceled in the same step (A.7).
    let mut want = retry_failed.to_vec();
    want.push("customer.subscription.deleted");
    assert_eq!(names(&w, from), want);
    let s = sub(&w, &id);
    assert_eq!(s.status, SubStatus::Canceled);
    assert_eq!(s.cancellation_reason.as_deref(), Some("payment_failed"));
    assert_eq!(s.canceled_at, Some(collected.plus(3 * DAY)));
    assert_eq!(s.ended_at, Some(collected.plus(3 * DAY)));
    let renewal = invoices_of(&w, &id)[1].clone();
    assert_eq!(renewal.status, InvStatus::Open);
    assert_eq!(renewal.attempt_count, 3);
    // A.7: only auto_advance turns false, next_payment_attempt null.
    assert!(!renewal.auto_advance);
    assert_eq!(renewal.next_payment_attempt, None);
    let payment = all(&w, ObjectType::InvoicePayment, state::<InvoicePayment>)
        .into_iter()
        .find(|p| p.invoice == renewal.id)
        .unwrap();
    assert_eq!(payment.status, InpayStatus::Open);
    assert!(latest!(w, Customer, &cus).delinquent);
    let body = rendered_at(&w, ApiVersion::Endive, ObjectType::Subscription, &id);
    assert_eq!(body["cancellation_details"]["reason"], "payment_failed");
    assert_quiet_for(&mut w, 70 * DAY);
}

#[test]
fn incomplete_subscription_expires_after_23h() {
    let mut w = world();
    let cus = customer(&mut w);
    let price = monthly(&mut w, 1000);
    let from = w.events().len();
    let r = start(&mut w, &cus, &[(&price, 1)], Some(true));
    assert_eq!(
        names(&w, from),
        [
            "payment_method.attached",
            "payment_intent.created",
            "charge.failed",
            "payment_intent.payment_failed",
            "customer.updated",
            "invoice.created",
            "invoice.finalized",
            "invoice.payment_failed",
            "customer.subscription.created",
        ]
    );
    let id = one(&r.created, ObjectType::Subscription);
    assert_eq!(sub(&w, &id).status, SubStatus::Incomplete);
    let invoice = one(&r.created, ObjectType::Invoice);
    assert_eq!(latest!(w, Invoice, &invoice).status, InvStatus::Open);
    assert!(!latest!(w, Customer, &cus).delinquent);
    w.advance_to(START.plus(23 * HOUR).minus(SECOND)).unwrap();
    assert_eq!(sub(&w, &id).status, SubStatus::Incomplete);
    let from = w.events().len();
    w.advance_to(START.plus(23 * HOUR)).unwrap();
    assert_eq!(
        names(&w, from),
        [
            "customer.subscription.updated",
            "invoice.updated",
            "invoice.voided",
            "payment_intent.canceled",
        ]
    );
    let s = sub(&w, &id);
    assert_eq!(s.status, SubStatus::IncompleteExpired);
    assert_eq!(s.ended_at, Some(START.plus(23 * HOUR)));
    assert_eq!(latest!(w, Invoice, &invoice).status, InvStatus::Void);
    let pi = one(&r.created, ObjectType::PaymentIntent);
    assert_eq!(latest!(w, PaymentIntent, &pi).status, PiStatus::Canceled);
    assert_quiet_for(&mut w, 70 * DAY);
}

#[test]
fn items_move_period_on_renewal_and_the_subscription_gets_a_new_version() {
    let mut w = world();
    let (_, id) = paid_subscription(&mut w);
    let version = latest_entry(&w, ObjectType::Subscription, &id).version;
    let item = items_of(&w, &id)[0].clone();
    let item_version = latest_entry(&w, ObjectType::SubscriptionItem, &item.id).version;
    let end = day(2026, 2, 1);
    w.advance_to(end).unwrap();
    let moved = items_of(&w, &id)[0].clone();
    assert_eq!(
        (moved.period_start, moved.period_end),
        (end, day(2026, 3, 1))
    );
    let item_entry = latest_entry(&w, ObjectType::SubscriptionItem, &item.id);
    assert_eq!(item_entry.version, item_version + 1);
    assert_eq!(item_entry.announced, Announced::ByParent);
    let sub_entry = latest_entry(&w, ObjectType::Subscription, &id);
    assert_eq!(sub_entry.version, version + 1);
    assert_eq!(sub_entry.cause, item_entry.cause, "the same step");
    // The renewal's line bills the new period.
    let renewal = invoices_of(&w, &id)[1].id.clone();
    let line = all(&w, ObjectType::InvoiceLineItem, state::<InvoiceLineItem>)
        .into_iter()
        .find(|l| l.invoice == renewal)
        .unwrap();
    assert_eq!((line.period_start, line.period_end), (end, day(2026, 3, 1)));
    // Acacia shows the period on the subscription; the newer versions on its items.
    let acacia = rendered_at(&w, ApiVersion::Acacia, ObjectType::Subscription, &id);
    assert_eq!(acacia["current_period_start"], end.unix_seconds());
    assert_eq!(acacia["current_period_end"], day(2026, 3, 1).unix_seconds());
    for v in [ApiVersion::Dahlia, ApiVersion::Endive] {
        let body = rendered_at(&w, v, ObjectType::Subscription, &id);
        let item = &body["items"]["data"][0];
        assert_eq!(item["current_period_start"], end.unix_seconds());
        assert_eq!(item["current_period_end"], day(2026, 3, 1).unix_seconds());
    }
}

#[test]
fn month_end_anchor_does_not_drift() {
    let anchor = day(2026, 1, 31);
    let mut w = World::new(config_at(
        anchor,
        true,
        Rates {
            payment_failure_probability: 0.0,
            ..Rates::default()
        },
    ));
    let (_, id) = paid_subscription(&mut w);
    let ends = |w: &World| items_of(w, &id)[0].period_end;
    assert_eq!(ends(&w), day(2026, 2, 28));
    w.advance_to(day(2026, 2, 28)).unwrap();
    assert_eq!(ends(&w), day(2026, 3, 31));
    w.advance_to(day(2026, 3, 31)).unwrap();
    assert_eq!(ends(&w), day(2026, 4, 30));
    w.advance_to(day(2026, 4, 30)).unwrap();
    assert_eq!(ends(&w), day(2026, 5, 31));
    let created: Vec<SimTime> = invoices_of(&w, &id).iter().map(|i| i.created).collect();
    assert_eq!(
        created,
        [anchor, day(2026, 2, 28), day(2026, 3, 31), day(2026, 4, 30)]
    );
}

#[test]
fn deleting_a_customer_cancels_subscriptions_and_keeps_pending_items() {
    let mut w = world();
    let (cus, active) = paid_subscription(&mut w);
    let price = monthly(&mut w, 400);
    let incomplete = one(
        &start(&mut w, &cus, &[(&price, 1)], Some(true)).created,
        ObjectType::Subscription,
    );
    let one_time = price_of(&mut w, 300, "usd", None);
    let pending = one(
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
    let card = all(&w, ObjectType::PaymentMethod, state::<PaymentMethod>)
        .into_iter()
        .find(|pm| pm.customer.as_deref() == Some(cus.as_str()))
        .unwrap()
        .id;
    let from = w.events().len();
    let deleted = run(&mut w, Flow::DeleteCustomer { id: cus.clone() }).unwrap();
    assert_eq!(deleted.steps, [1, 2, 2]);
    // A.3: `customer.deleted` first, then per subscription; an incomplete one expires.
    assert_eq!(
        events_by_step(&w, from),
        [
            ("customer.deleted", 1),
            ("customer.subscription.deleted", 2),
            ("customer.subscription.updated", 3),
        ]
    );
    // One request: the cascade carries the delete's request ID.
    let requests: BTreeSet<Option<String>> = w.events()[from..]
        .iter()
        .map(|e| e.request_id.clone())
        .collect();
    assert_eq!(requests.len(), 1);
    assert!(requests.iter().all(Option::is_some));
    assert_eq!(sub(&w, &active).status, SubStatus::Canceled);
    assert_eq!(sub(&w, &active).ended_at, Some(START));
    assert_eq!(sub(&w, &incomplete).status, SubStatus::IncompleteExpired);
    // Payment methods keep the customer's ID; the pending item is untouched (T.1).
    assert_eq!(
        latest!(w, PaymentMethod, &card).customer.as_deref(),
        Some(cus.as_str())
    );
    let item = latest_entry(&w, ObjectType::InvoiceItem, &pending);
    assert_eq!(item.kind, ChangeKind::Created);
    assert_eq!(state::<InvoiceItem>(item).unwrap().invoice, None);
    // The incomplete subscription's open invoice stays open (see the cascade's claims).
    let first = invoices_of(&w, &incomplete)[0].clone();
    assert_eq!(first.status, InvStatus::Open);
    assert_quiet_for(&mut w, 70 * DAY);
}

/// A live subscription's drafts become uncollectible in the cascade (A.3).
#[test]
fn the_cascade_marks_a_subscription_s_drafts_uncollectible() {
    let mut w = world();
    let (cus, id) = paid_subscription(&mut w);
    w.advance_to(day(2026, 2, 1)).unwrap();
    let draft = invoices_of(&w, &id)[1].clone();
    assert_eq!(draft.status, InvStatus::Draft);
    let from = w.events().len();
    run(&mut w, Flow::DeleteCustomer { id: cus }).unwrap();
    assert_eq!(
        events_by_step(&w, from),
        [
            ("customer.deleted", 1),
            ("invoice.updated", 2),
            ("invoice.marked_uncollectible", 2),
            ("customer.subscription.deleted", 2),
        ]
    );
    let after = latest!(w, Invoice, &draft.id);
    assert_eq!(after.status, InvStatus::Uncollectible);
    assert_eq!(after.marked_uncollectible_at, Some(day(2026, 2, 1)));
    // Its collection an hour later finds nothing to do.
    let before = (w.truth_len(), w.events().len());
    advance(&mut w, 2 * HOUR);
    assert_eq!((w.truth_len(), w.events().len()), before);
    assert_quiet_for(&mut w, 70 * DAY);
}

/// What the cascade leaves: a one-off draft stays a draft (A.3), and open invoices, of a
/// subscription or one-off, stay open; their queued attempts are dropped.
#[test]
fn the_cascade_leaves_open_and_one_off_invoices_as_they_are() {
    let mut w = failing_world(vec![3 * DAY]);
    let (cus, id) = paid_subscription(&mut w);
    w.advance_to(day(2026, 2, 1).plus(HOUR)).unwrap();
    let renewal = invoices_of(&w, &id)[1].clone();
    assert_eq!(renewal.status, InvStatus::Open);
    let one_time = price_of(&mut w, 300, "usd", None);
    let one_off = one(
        &run(
            &mut w,
            Flow::OneOffInvoice {
                customer: cus.clone(),
                lines: vec![(one_time.clone(), 1)],
                outcome: Some(InvoiceOutcome::Uncollectible),
            },
        )
        .unwrap()
        .created,
        ObjectType::Invoice,
    );
    // A one-off draft and an open one-off invoice, written directly: no flow leaves either.
    let now = w.now();
    let line = || NewLine {
        price: one_time.clone(),
        quantity: 1,
        subscription_item: None,
        invoice_item: None,
        period_start: now,
        period_end: now,
    };
    let (draft, open) = with_step(&mut w, |s| {
        let draft = draft_invoice(s, &cus, None, "usd", vec![line()], false);
        let open = draft_invoice(s, &cus, None, "usd", vec![line()], false);
        assert_eq!(finalize(s, &open), Finalized::Open);
        (draft, open)
    });
    let pending = one(
        &run(
            &mut w,
            Flow::CreateInvoiceItem {
                customer: cus.clone(),
                price: one_time.clone(),
                quantity: 1,
            },
        )
        .unwrap()
        .created,
        ObjectType::InvoiceItem,
    );
    let from = w.events().len();
    run(&mut w, Flow::DeleteCustomer { id: cus }).unwrap();
    // The renewal is open, not a draft: the cascade writes no invoice.
    assert_eq!(
        events_by_step(&w, from),
        [
            ("customer.deleted", 1),
            ("customer.subscription.deleted", 2)
        ]
    );
    assert_eq!(latest!(w, Invoice, &renewal.id).status, InvStatus::Open);
    assert_eq!(
        latest!(w, Invoice, &one_off).status,
        InvStatus::Uncollectible
    );
    assert_eq!(latest!(w, Invoice, &draft).status, InvStatus::Draft);
    assert_eq!(latest!(w, Invoice, &open).status, InvStatus::Open);
    assert_eq!(latest!(w, InvoiceItem, &pending).invoice, None);
    // The renewal's retry is dropped: nothing more is written.
    assert_quiet_for(&mut w, 70 * DAY);
}

/// A `Collect` or `RetryPayment` queued for an open invoice whose customer was deleted is
/// stale: the queue drops it and nothing is written; no card is attached to the deleted
/// customer.
#[test]
fn queued_payments_for_a_deleted_customer_are_dropped_and_write_nothing() {
    let mut w = failing_world(vec![3 * DAY]);
    let (cus, id) = paid_subscription(&mut w);
    w.advance_to(day(2026, 2, 1).plus(HOUR)).unwrap();
    let renewal = invoices_of(&w, &id)[1].id.clone();
    assert_eq!(latest!(w, Invoice, &renewal).status, InvStatus::Open);
    // The customer has no card when it is deleted.
    let card = all(&w, ObjectType::PaymentMethod, state::<PaymentMethod>)
        .into_iter()
        .find(|pm| pm.customer.as_deref() == Some(cus.as_str()))
        .unwrap()
        .id;
    // The collection's own fill-ins (the invoice's delivery time) run first.
    advance(&mut w, 10 * SECOND);
    run(&mut w, Flow::DetachPaymentMethod { id: card }).unwrap();
    run(&mut w, Flow::DeleteCustomer { id: cus.clone() }).unwrap();
    // Queued by hand as well, so that both run against the open invoice.
    queue(
        &mut w,
        HOUR,
        TaskClass::Scheduled,
        Flow::Collect {
            invoice: renewal.clone(),
        },
    );
    queue(
        &mut w,
        HOUR,
        TaskClass::Scheduled,
        Flow::RetryPayment {
            invoice: renewal.clone(),
            attempt: 0,
        },
    );
    let before = (w.truth_len(), w.events().len());
    advance(&mut w, 2 * HOUR);
    advance(&mut w, 40 * DAY);
    let late: Vec<String> = w
        .entries(before.0..w.truth_len())
        .iter()
        .map(|e| format!("{:?} {:?} by {}", e.key, e.kind, e.cause.flow))
        .collect();
    assert_eq!((w.truth_len(), w.events().len()), before, "{late:?}");
    assert_eq!(pending_tasks(&w), 0);
    // Run directly, each is refused, before any write.
    for flow in [
        Flow::Collect {
            invoice: renewal.clone(),
        },
        Flow::RetryPayment {
            invoice: renewal.clone(),
            attempt: 0,
        },
    ] {
        let r = ductkit_stripe_world::testing::run_unchecked(&mut w, flow);
        assert!(matches!(r, Err(FlowError::Stale(_))), "{r:?}");
    }
    assert_eq!((w.truth_len(), w.events().len()), before);
    // No card was ever attached to the deleted customer after its deletion.
    let deleted_at = latest_entry(&w, ObjectType::Customer, &cus).seq;
    assert!(!w.entries(deleted_at..w.truth_len()).iter().any(|e| {
        state::<PaymentMethod>(e).is_some_and(|pm| pm.customer.as_deref() == Some(cus.as_str()))
    }));
}

#[test]
fn canceled_subscription_never_renews() {
    let mut w = world();
    let (_, id) = paid_subscription(&mut w);
    advance(&mut w, DAY);
    let from = w.events().len();
    run(
        &mut w,
        Flow::CancelSubscription {
            id: id.clone(),
            at_period_end: false,
        },
    )
    .unwrap();
    assert_eq!(names(&w, from), ["customer.subscription.deleted"]);
    let s = sub(&w, &id);
    assert_eq!(s.status, SubStatus::Canceled);
    assert_eq!(s.canceled_at, Some(START.plus(DAY)));
    assert_eq!(s.ended_at, Some(START.plus(DAY)));
    assert_eq!(
        s.cancellation_reason.as_deref(),
        Some("cancellation_requested")
    );
    // The items stay (B.8).
    assert_eq!(items_of(&w, &id).len(), 1);
    assert_quiet_for(&mut w, 70 * DAY);
    assert_eq!(invoices_of(&w, &id).len(), 1);
    // A second cancel is refused.
    assert_eq!(
        run(
            &mut w,
            Flow::CancelSubscription {
                id,
                at_period_end: false
            }
        ),
        Err(FlowError::Refused("the subscription has ended"))
    );
}

#[test]
fn cancel_at_period_end_ends_the_subscription_at_its_period_end() {
    let mut w = world();
    let (_, id) = paid_subscription(&mut w);
    advance(&mut w, DAY);
    let from = w.events().len();
    run(
        &mut w,
        Flow::CancelSubscription {
            id: id.clone(),
            at_period_end: true,
        },
    )
    .unwrap();
    assert_eq!(names(&w, from), ["customer.subscription.updated"]);
    let s = sub(&w, &id);
    assert_eq!(s.status, SubStatus::Active);
    assert!(s.cancel_at_period_end);
    let end = day(2026, 2, 1);
    w.advance_to(end.minus(SECOND)).unwrap();
    assert_eq!(sub(&w, &id).status, SubStatus::Active);
    let from = w.events().len();
    w.advance_to(end).unwrap();
    // No renewal: only the end.
    assert_eq!(names(&w, from), ["customer.subscription.deleted"]);
    let s = sub(&w, &id);
    assert_eq!(s.status, SubStatus::Canceled);
    assert_eq!(s.ended_at, Some(end));
    assert_eq!(invoices_of(&w, &id).len(), 1);
    assert_quiet_for(&mut w, 70 * DAY);
}

#[test]
fn update_subscription_sets_its_note() {
    let mut w = world();
    let (_, id) = paid_subscription(&mut w);
    let from = w.events().len();
    let update = |note: &str| Flow::UpdateSubscription {
        id: id.clone(),
        note: note.into(),
    };
    run(&mut w, update("vip")).unwrap();
    assert_eq!(names(&w, from), ["customer.subscription.updated"]);
    assert_eq!(sub(&w, &id).metadata["note"], "vip");
    // The same note changes nothing.
    let from = w.events().len();
    run(&mut w, update("vip")).unwrap();
    assert_eq!(names(&w, from), Vec::<&str>::new());
    run(
        &mut w,
        Flow::CancelSubscription {
            id: id.clone(),
            at_period_end: false,
        },
    )
    .unwrap();
    assert_eq!(
        run(&mut w, update("late")),
        Err(FlowError::Refused("the subscription has ended"))
    );
}

/// A free price's subscription has no intent, invoice payment or charge: its invoices are
/// paid when finalized (A.12).
#[test]
fn a_free_subscription_has_no_payment_objects() {
    let mut w = world();
    let cus = customer(&mut w);
    let free = monthly(&mut w, 0);
    let from = w.events().len();
    let r = start(&mut w, &cus, &[(&free, 3)], None);
    assert_eq!(
        names(&w, from),
        [
            "customer.updated",
            "invoice.created",
            "invoice.finalized",
            "invoice.paid",
            "invoice.payment_succeeded",
            "customer.subscription.created",
        ]
    );
    let id = one(&r.created, ObjectType::Subscription);
    assert_eq!(sub(&w, &id).status, SubStatus::Active);
    w.advance_to(day(2026, 2, 1)).unwrap();
    let from = w.events().len();
    w.advance_to(day(2026, 2, 1).plus(HOUR)).unwrap();
    assert_eq!(
        names(&w, from),
        [
            "invoice.updated",
            "invoice.finalized",
            "invoice.paid",
            "invoice.payment_succeeded",
        ]
    );
    assert!(
        invoices_of(&w, &id)
            .iter()
            .all(|i| i.status == InvStatus::Paid)
    );
    for ty in [
        ObjectType::PaymentIntent,
        ObjectType::Charge,
        ObjectType::InvoicePayment,
        ObjectType::PaymentMethod,
    ] {
        assert!(!w.keys().any(|k| k.ty == ty), "a {ty:?}");
    }
    // A named failure of a free subscription is refused: there is no payment to fail.
    assert_eq!(
        run(&mut w, start_flow(&cus, &[(&free, 1)], Some(true))),
        Err(FlowError::Refused(
            "a zero-amount invoice is paid when it is finalized"
        ))
    );
}

/// While activity is off the renewal is frozen; on resume it runs at once, and the periods
/// still follow the anchor, not the resume time.
#[test]
fn a_renewal_due_while_activity_is_off_happens_on_resume() {
    let mut w = world();
    let (_, id) = paid_subscription(&mut w);
    w.set_activity(false);
    let resume = day(2026, 2, 10);
    w.advance_to(resume).unwrap();
    assert_eq!(invoices_of(&w, &id).len(), 1);
    w.set_activity(true);
    let invoices = invoices_of(&w, &id);
    assert_eq!(invoices.len(), 2);
    assert_eq!(invoices[1].created, resume);
    let item = items_of(&w, &id)[0].clone();
    assert_eq!(
        (item.period_start, item.period_end),
        (day(2026, 2, 1), day(2026, 3, 1))
    );
    w.advance_to(day(2026, 3, 1).plus(HOUR)).unwrap();
    let invoices = invoices_of(&w, &id);
    assert_eq!(invoices.len(), 3);
    assert_eq!(invoices[2].created, day(2026, 3, 1));
    assert!(invoices.iter().all(|i| i.status == InvStatus::Paid));
}

/// Monthly and yearly subscriptions anchored on 29 February, over three years: every period
/// follows the anchor (month ends, leap years), and the queue stays small.
#[test]
fn three_years_of_renewals_keep_their_anchor() {
    let anchor = day(2028, 2, 29);
    let mut w = World::new(config_at(
        anchor,
        true,
        Rates {
            payment_failure_probability: 0.0,
            ..Rates::default()
        },
    ));
    let cus = customer(&mut w);
    let month = monthly(&mut w, 1000);
    let year = price_of(&mut w, 9900, "usd", Some(Interval::Year));
    let m = one(
        &start(&mut w, &cus, &[(&month, 1)], None).created,
        ObjectType::Subscription,
    );
    let y = one(
        &start(&mut w, &cus, &[(&year, 1)], None).created,
        ObjectType::Subscription,
    );
    let mut most = 0;
    let mut t = anchor;
    let end = day(2031, 3, 1);
    while t < end {
        t = t.plus(5 * DAY);
        w.advance_to(t).unwrap();
        most = most.max(pending_tasks(&w));
    }
    // A renewal per subscription, and the fill-ins of at most a few payments.
    assert!(most <= 8, "{most} tasks queued at once");
    let monthly_starts: Vec<SimTime> = invoices_of(&w, &m).iter().map(|i| i.created).collect();
    // The 29th of every month, or the month's last day when it is shorter.
    let want: Vec<SimTime> = (0..=36)
        .map(|k| {
            let d = NaiveDate::from_ymd_opt(2028, 2, 29)
                .unwrap()
                .checked_add_months(Months::new(k))
                .unwrap();
            day(d.year(), d.month(), d.day())
        })
        .collect();
    assert_eq!(monthly_starts, want);
    for spot in [
        day(2028, 3, 29),
        day(2029, 2, 28),
        day(2029, 3, 29),
        day(2031, 2, 28),
    ] {
        assert!(monthly_starts.contains(&spot), "no renewal on {spot:?}");
    }
    let yearly: Vec<SimTime> = invoices_of(&w, &y).iter().map(|i| i.created).collect();
    assert_eq!(
        yearly,
        [anchor, day(2029, 2, 28), day(2030, 2, 28), day(2031, 2, 28)]
    );
    assert!(
        invoices_of(&w, &m)
            .iter()
            .chain(invoices_of(&w, &y).iter())
            .all(|i| i.status == InvStatus::Paid)
    );
    let item = items_of(&w, &y)[0].clone();
    assert_eq!(
        (item.period_start, item.period_end),
        (day(2031, 2, 28), day(2032, 2, 29))
    );
}

/// Every refusal is decided before the first write.
#[test]
fn refused_subscription_flows_write_nothing() {
    let mut w = world();
    let cus = customer(&mut w);
    let usd = monthly(&mut w, 1000);
    let eur = price_of(&mut w, 1000, "eur", Some(Interval::Month));
    let yearly = price_of(&mut w, 1000, "usd", Some(Interval::Year));
    let one_time = price_of(&mut w, 1000, "usd", None);
    let negative = monthly(&mut w, -5);
    let big = monthly(&mut w, 60_000_000);
    let archived = monthly(&mut w, 1000);
    run(
        &mut w,
        Flow::ArchivePrice {
            id: archived.clone(),
        },
    )
    .unwrap();
    let gone = customer(&mut w);
    run(&mut w, Flow::DeleteCustomer { id: gone.clone() }).unwrap();
    let before = (w.truth_len(), w.events().len());
    let refused = |w: &mut World, flow: Flow| {
        let r = run(w, flow.clone());
        assert!(
            matches!(
                r,
                Err(FlowError::Refused(_) | FlowError::Deleted(_) | FlowError::NoSuchObject(_))
            ),
            "{flow:?}: {r:?}"
        );
    };
    for items in [
        vec![],
        vec![(usd.as_str(), 1), (eur.as_str(), 1)],
        vec![(usd.as_str(), 1), (yearly.as_str(), 1)],
        vec![(one_time.as_str(), 1)],
        vec![(negative.as_str(), 1)],
        vec![(big.as_str(), 2)],
        vec![(archived.as_str(), 1)],
        vec![(usd.as_str(), 0)],
        vec![(usd.as_str(), 1), (usd.as_str(), 2)],
        vec![("price_none", 1)],
    ] {
        refused(&mut w, start_flow(&cus, &items, None));
    }
    refused(&mut w, start_flow(&gone, &[(&usd, 1)], None));
    refused(
        &mut w,
        Flow::CancelSubscription {
            id: "sub_none".into(),
            at_period_end: false,
        },
    );
    let incomplete = one(
        &start(&mut w, &cus, &[(&usd, 1)], Some(true)).created,
        ObjectType::Subscription,
    );
    let before_incomplete = (w.truth_len(), w.events().len());
    assert!(before_incomplete > before);
    refused(
        &mut w,
        Flow::CancelSubscription {
            id: incomplete.clone(),
            at_period_end: true,
        },
    );
    assert_eq!((w.truth_len(), w.events().len()), before_incomplete);
    let (_, active) = paid_subscription(&mut w);
    run(
        &mut w,
        Flow::CancelSubscription {
            id: active.clone(),
            at_period_end: true,
        },
    )
    .unwrap();
    let before = (w.truth_len(), w.events().len());
    refused(
        &mut w,
        Flow::CancelSubscription {
            id: active,
            at_period_end: true,
        },
    );
    // Continuations are the queue's alone.
    for flow in [
        Flow::Renew {
            subscription: incomplete.clone(),
        },
        Flow::ExpireIncomplete {
            subscription: incomplete.clone(),
        },
        Flow::EndAtPeriodEnd {
            subscription: incomplete.clone(),
        },
        Flow::Collect {
            invoice: "in_none".into(),
        },
        Flow::RetryPayment {
            invoice: "in_none".into(),
            attempt: 0,
        },
    ] {
        assert!(matches!(run(&mut w, flow), Err(FlowError::Continuation(_))));
    }
    assert_eq!((w.truth_len(), w.events().len()), before);
}

/// Each terminal state: nothing further happens over at least two more periods, and every
/// queued task is gone.
fn assert_quiet_for(w: &mut World, span: Duration) {
    // Fill-ins already queued (a charge's balance transaction, delivery times) may still
    // run in the first seconds.
    advance(w, 10 * SECOND);
    let before = (w.truth_len(), w.events().len());
    advance(w, span);
    assert_eq!(
        (w.truth_len(), w.events().len()),
        before,
        "something happened after the subscription ended: {:?}",
        names(w, before.1)
    );
    assert_eq!(pending_tasks(w), 0, "tasks still queued");
}

/// One way a subscription ends: given the world, the customer and the subscription.
type End = dyn Fn(&mut World, &str, &str);

/// Every subscription, whatever its end, has its tasks dropped without a panic.
#[test]
fn every_terminal_state_is_quiet() {
    let ends: Vec<Box<End>> = vec![
        Box::new(|w, _, sub| {
            run(
                w,
                Flow::CancelSubscription {
                    id: sub.into(),
                    at_period_end: false,
                },
            )
            .unwrap();
        }),
        Box::new(|w, _, sub| {
            run(
                w,
                Flow::CancelSubscription {
                    id: sub.into(),
                    at_period_end: true,
                },
            )
            .unwrap();
            w.advance_to(day(2026, 2, 1)).unwrap();
        }),
        Box::new(|w, cus, _| {
            run(w, Flow::DeleteCustomer { id: cus.into() }).unwrap();
        }),
    ];
    for end in ends {
        let mut w = world();
        let (cus, sub_id) = paid_subscription(&mut w);
        advance(&mut w, DAY);
        end(&mut w, &cus, &sub_id);
        assert!(sub(&w, &sub_id).status == SubStatus::Canceled);
        assert_quiet_for(&mut w, 70 * DAY);
    }
}

/// The subscription objects render and validate at every version through their lifecycle.
#[test]
fn subscription_objects_render_at_every_version() {
    let mut w = failing_world(vec![DAY]);
    let (_, id) = paid_subscription(&mut w);
    w.advance_to(day(2026, 2, 3)).unwrap();
    assert_eq!(sub(&w, &id).status, SubStatus::Canceled);
    for v in ApiVersion::ALL {
        let body = rendered_at(&w, v, ObjectType::Subscription, &id);
        ductkit_stripe_schema::validator::validate_schema(v, "subscription", &body)
            .unwrap_or_else(|e| panic!("{}: {e:?}", v.as_str()));
        for item in items_of(&w, &id) {
            let body = rendered_at(&w, v, ObjectType::SubscriptionItem, &item.id);
            ductkit_stripe_schema::validator::validate_schema(v, "subscription_item", &body)
                .unwrap_or_else(|e| panic!("{}: {e:?}", v.as_str()));
        }
        for i in invoices_of(&w, &id) {
            let body = rendered_at(&w, v, ObjectType::Invoice, &i.id);
            ductkit_stripe_schema::validator::validate_schema(v, "invoice", &body)
                .unwrap_or_else(|e| panic!("{}: {e:?}", v.as_str()));
        }
    }
}

/// A recovery clears only what no other failed invoice holds: with two subscriptions of one
/// customer in dunning, the one that recovers is active again, the customer stays
/// delinquent until the other recovers too.
#[test]
fn a_recovery_leaves_the_customer_delinquent_while_another_subscription_is_in_dunning() {
    let mut w = failing_world(vec![3 * DAY]);
    let cus = customer(&mut w);
    let price = monthly(&mut w, 1000);
    let a = one(
        &start(&mut w, &cus, &[(&price, 1)], Some(false)).created,
        ObjectType::Subscription,
    );
    w.advance_to(day(2026, 1, 3)).unwrap();
    let b = one(
        &start(&mut w, &cus, &[(&price, 1)], Some(false)).created,
        ObjectType::Subscription,
    );
    w.advance_to(day(2026, 2, 3).plus(2 * HOUR)).unwrap();
    assert_eq!(sub(&w, &a).status, SubStatus::PastDue);
    assert_eq!(sub(&w, &b).status, SubStatus::PastDue);
    w.set_rates(Rates {
        payment_failure_probability: 0.0,
        retry_schedule: vec![3 * DAY],
        ..Rates::default()
    });
    let from = w.events().len();
    w.advance_to(day(2026, 2, 4).plus(HOUR)).unwrap();
    // The paid retry makes its subscription active; the customer's change is held back.
    assert_eq!(
        names(&w, from),
        [
            "charge.succeeded",
            "payment_intent.succeeded",
            "invoice_payment.paid",
            "invoice.updated",
            "invoice.paid",
            "invoice.payment_succeeded",
            "customer.subscription.updated",
        ]
    );
    assert_eq!(sub(&w, &a).status, SubStatus::Active);
    assert_eq!(sub(&w, &b).status, SubStatus::PastDue);
    assert!(latest!(w, Customer, &cus).delinquent);
    w.advance_to(day(2026, 2, 6).plus(HOUR)).unwrap();
    assert_eq!(sub(&w, &b).status, SubStatus::Active);
    assert!(!latest!(w, Customer, &cus).delinquent);
}

/// A declined first invoice of an incomplete subscription never made the customer
/// delinquent, so it does not hold the flag back: when another subscription's renewal
/// recovers, `delinquent` is cleared while the incomplete subscription is still open, and
/// stays clear after it expires.
#[test]
fn an_incomplete_subscription_s_first_invoice_does_not_keep_the_customer_delinquent() {
    let mut w = failing_world(vec![DAY]);
    let (cus, a) = paid_subscription(&mut w);
    let collected = day(2026, 2, 1).plus(HOUR);
    w.advance_to(collected).unwrap();
    assert_eq!(sub(&w, &a).status, SubStatus::PastDue);
    assert!(latest!(w, Customer, &cus).delinquent);
    // B's first payment is declined: it is incomplete, its first invoice open and attempted.
    w.advance_to(collected.plus(11 * HOUR)).unwrap();
    let price = monthly(&mut w, 700);
    let b = one(
        &start(&mut w, &cus, &[(&price, 1)], Some(true)).created,
        ObjectType::Subscription,
    );
    assert_eq!(sub(&w, &b).status, SubStatus::Incomplete);
    let first = invoices_of(&w, &b)[0].clone();
    assert_eq!((first.status, first.attempt_count), (InvStatus::Open, 1));
    w.set_rates(Rates {
        payment_failure_probability: 0.0,
        retry_schedule: vec![DAY],
        ..Rates::default()
    });
    // A's retry, a day after its collection, is paid while B is still incomplete.
    w.advance_to(collected.plus(DAY)).unwrap();
    assert_eq!(sub(&w, &a).status, SubStatus::Active);
    assert_eq!(sub(&w, &b).status, SubStatus::Incomplete);
    assert!(!latest!(w, Customer, &cus).delinquent);
    // B expires; the flag stays clear.
    w.advance_to(collected.plus(2 * DAY)).unwrap();
    assert_eq!(sub(&w, &b).status, SubStatus::IncompleteExpired);
    assert!(!latest!(w, Customer, &cus).delinquent);
}

/// One subscription with two failed renewals: the older one's recovery leaves it past due;
/// the newer one's makes it active.
#[test]
fn a_recovered_older_renewal_leaves_the_subscription_past_due_while_a_newer_one_failed() {
    let mut w = failing_world(vec![40 * DAY]);
    let (cus, id) = paid_subscription(&mut w);
    w.advance_to(day(2026, 3, 1).plus(2 * HOUR)).unwrap();
    let invoices = invoices_of(&w, &id);
    let (older, newer) = (invoices[1].id.clone(), invoices[2].id.clone());
    assert_eq!(latest!(w, Invoice, &older).status, InvStatus::Open);
    assert_eq!(latest!(w, Invoice, &newer).status, InvStatus::Open);
    w.set_rates(Rates {
        payment_failure_probability: 0.0,
        retry_schedule: vec![40 * DAY],
        ..Rates::default()
    });
    let from = w.events().len();
    // The older one's retry: 40 days after 1 February, 1 h.
    w.advance_to(day(2026, 3, 13).plus(HOUR)).unwrap();
    assert_eq!(latest!(w, Invoice, &older).status, InvStatus::Paid);
    assert!(!names(&w, from).contains(&"customer.subscription.updated"));
    assert!(!names(&w, from).contains(&"customer.updated"));
    assert_eq!(sub(&w, &id).status, SubStatus::PastDue);
    assert!(latest!(w, Customer, &cus).delinquent);
    w.advance_to(day(2026, 4, 10).plus(HOUR)).unwrap();
    assert_eq!(latest!(w, Invoice, &newer).status, InvStatus::Paid);
    assert_eq!(sub(&w, &id).status, SubStatus::Active);
    assert!(!latest!(w, Customer, &cus).delinquent);
}

/// The draft of a subscription that ended stops advancing, stays a draft, and is never
/// collected.
fn assert_stopped(i: &Invoice) {
    assert_eq!(i.status, InvStatus::Draft);
    assert!(!i.auto_advance);
    assert_eq!(i.automatically_finalizes_at, None);
}

#[test]
fn canceling_now_stops_a_renewal_draft() {
    let mut w = world();
    let (_, id) = paid_subscription(&mut w);
    w.advance_to(day(2026, 2, 1)).unwrap();
    let draft = invoices_of(&w, &id)[1].id.clone();
    let from = w.events().len();
    run(
        &mut w,
        Flow::CancelSubscription {
            id: id.clone(),
            at_period_end: false,
        },
    )
    .unwrap();
    assert_eq!(
        names(&w, from),
        ["invoice.updated", "customer.subscription.deleted"]
    );
    assert_stopped(&latest!(w, Invoice, &draft));
    assert_quiet_for(&mut w, 70 * DAY);
    assert_stopped(&latest!(w, Invoice, &draft));
}

#[test]
fn ending_at_the_period_end_stops_a_draft() {
    let mut w = world();
    let (cus, id) = paid_subscription(&mut w);
    advance(&mut w, DAY);
    run(
        &mut w,
        Flow::CancelSubscription {
            id: id.clone(),
            at_period_end: true,
        },
    )
    .unwrap();
    // A draft of the subscription that no flow leaves at its end: written directly.
    let draft = with_step(&mut w, |s| {
        draft_invoice(s, &cus, Some(&id), "usd", Vec::new(), false)
    });
    assert!(latest!(w, Invoice, &draft).auto_advance);
    let from = w.events().len();
    w.advance_to(day(2026, 2, 1)).unwrap();
    assert_eq!(
        names(&w, from),
        ["invoice.updated", "customer.subscription.deleted"]
    );
    assert_stopped(&latest!(w, Invoice, &draft));
    assert_quiet_for(&mut w, 70 * DAY);
}

#[test]
fn the_end_of_dunning_stops_a_renewal_draft() {
    // The one retry falls half an hour into the next renewal's draft hour.
    let mut w = failing_world(vec![28 * DAY - Duration::from_secs(1800)]);
    let (_, id) = paid_subscription(&mut w);
    w.advance_to(day(2026, 3, 1)).unwrap();
    let invoices = invoices_of(&w, &id);
    let (failed, draft) = (invoices[1].id.clone(), invoices[2].id.clone());
    assert_eq!(latest!(w, Invoice, &draft).status, InvStatus::Draft);
    let from = w.events().len();
    w.advance_to(day(2026, 3, 1).plus(Duration::from_secs(1800)))
        .unwrap();
    assert_eq!(
        names(&w, from),
        [
            "charge.failed",
            "payment_intent.payment_failed",
            "invoice.updated",
            "invoice.updated",
            "invoice.payment_failed",
            "invoice.updated",
            "customer.subscription.deleted",
        ]
    );
    assert_eq!(
        sub(&w, &id).cancellation_reason.as_deref(),
        Some("payment_failed")
    );
    assert_eq!(latest!(w, Invoice, &failed).status, InvStatus::Open);
    assert_stopped(&latest!(w, Invoice, &draft));
    assert_quiet_for(&mut w, 70 * DAY);
}

/// The cascade keeps the reason and time of a cancel at the period end requested before;
/// otherwise it gives no reason.
#[test]
fn the_cascade_keeps_an_earlier_request_s_reason_and_time() {
    let mut w = world();
    let (cus, requested) = paid_subscription(&mut w);
    let price = monthly(&mut w, 300);
    let plain = one(
        &start(&mut w, &cus, &[(&price, 1)], Some(false)).created,
        ObjectType::Subscription,
    );
    advance(&mut w, DAY);
    run(
        &mut w,
        Flow::CancelSubscription {
            id: requested.clone(),
            at_period_end: true,
        },
    )
    .unwrap();
    advance(&mut w, DAY);
    run(&mut w, Flow::DeleteCustomer { id: cus }).unwrap();
    let r = sub(&w, &requested);
    assert_eq!(r.status, SubStatus::Canceled);
    assert_eq!(
        r.cancellation_reason.as_deref(),
        Some("cancellation_requested")
    );
    assert_eq!(r.canceled_at, Some(START.plus(DAY)));
    assert_eq!(r.ended_at, Some(START.plus(2 * DAY)));
    let p = sub(&w, &plain);
    assert_eq!(p.cancellation_reason, None);
    assert_eq!(p.canceled_at, Some(START.plus(2 * DAY)));
    assert_quiet_for(&mut w, 70 * DAY);
}

/// An end at the period end that falls while activity is off happens on resume, its
/// `ended_at` the period end.
#[test]
fn an_end_due_while_activity_is_off_ends_at_the_period_end() {
    let mut w = world();
    let (_, id) = paid_subscription(&mut w);
    run(
        &mut w,
        Flow::CancelSubscription {
            id: id.clone(),
            at_period_end: true,
        },
    )
    .unwrap();
    w.set_activity(false);
    w.advance_to(day(2026, 2, 10)).unwrap();
    assert_eq!(sub(&w, &id).status, SubStatus::Active);
    w.set_activity(true);
    let s = sub(&w, &id);
    assert_eq!(s.status, SubStatus::Canceled);
    assert_eq!(s.ended_at, Some(day(2026, 2, 1)));
    let entry = latest_entry(&w, ObjectType::Subscription, &id);
    assert_eq!(entry.at, day(2026, 2, 10), "written on resume");
}

/// A customer with an active or past due subscription in one currency cannot start one in
/// another (T.10), refused before any write; an ended one does not count.
#[test]
fn a_customer_s_subscriptions_share_a_currency() {
    let mut w = world();
    let cus = customer(&mut w);
    let eur = price_of(&mut w, 500, "eur", Some(Interval::Month));
    let usd = monthly(&mut w, 700);
    let first = one(
        &start(&mut w, &cus, &[(&eur, 1)], Some(false)).created,
        ObjectType::Subscription,
    );
    let before = (w.truth_len(), w.events().len());
    assert_eq!(
        run(&mut w, start_flow(&cus, &[(&usd, 1)], Some(false))),
        Err(FlowError::Refused(
            "the customer has an active subscription in another currency"
        ))
    );
    assert_eq!((w.truth_len(), w.events().len()), before);
    // Another eur subscription is fine.
    let eur2 = price_of(&mut w, 300, "eur", Some(Interval::Month));
    start(&mut w, &cus, &[(&eur2, 1)], Some(false));
    // Once both have ended, a usd one starts.
    for id in [first]
        .into_iter()
        .chain(
            all(&w, ObjectType::Subscription, state::<Subscription>)
                .into_iter()
                .filter(|s| s.customer == cus)
                .map(|s| s.id),
        )
        .collect::<BTreeSet<_>>()
    {
        run(
            &mut w,
            Flow::CancelSubscription {
                id,
                at_period_end: false,
            },
        )
        .unwrap();
    }
    start(&mut w, &cus, &[(&usd, 1)], Some(false));
}
