//! The invoice and invoice item flows (spec 8.4): a one-off invoice and each of its outcomes,
//! pending invoice items and their joining, metadata updates, and the
//! `webhooks_delivered_at` fill-in.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::BTreeMap;
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::testing::{
    Announce, CancellationReason, Charge, ChargeStatus, Customer, Finalized, InpayStatus,
    InvStatus, Invoice, InvoiceItem, InvoiceLineItem, InvoicePayment, NewLine, PaymentIntent,
    PiStatus, draft_invoice, finalize, mark_uncollectible, pay, queue, state, void, with_step,
};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, Announced, ChangeKind, Entry, ExpandTree, Flow, FlowError, FlowRun,
    Found, InvoiceOutcome, ObjectKey, ObjectType, Origin, Rates, RngStreams, SimTime, TaskClass,
    World, WorldConfig, render,
};
use serde_json::Value;

const START: SimTime = SimTime(1_767_225_600_000);
const SECOND: Duration = Duration::from_secs(1);

fn config(silent_changes: bool) -> WorldConfig {
    WorldConfig {
        seed: 7,
        start: START,
        silent_changes,
        accounts: AccountsConfig {
            platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
            ..AccountsConfig::default()
        },
        nested_list_page_size: 10,
        rates: Rates::default(),
        history: None,
    }
}

fn world_with(silent_changes: bool) -> World {
    World::new(config(silent_changes))
}

fn world() -> World {
    world_with(true)
}

fn run(w: &mut World, flow: Flow) -> Result<FlowRun, FlowError> {
    let scope = w.platform().clone();
    w.run(&scope, flow)
}

/// The IDs of the objects of type `ty` among `created`, in creation order.
fn all_of(created: &[ObjectKey], ty: ObjectType) -> Vec<String> {
    created
        .iter()
        .filter(|k| k.ty == ty)
        .map(|k| k.id.clone())
        .collect()
}

/// The ID of the one object of type `ty` among `created`.
fn one(created: &[ObjectKey], ty: ObjectType) -> String {
    let ids = all_of(created, ty);
    assert_eq!(ids.len(), 1, "one {ty:?} created: {created:?}");
    ids[0].clone()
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

/// A one-time price of `unit_amount` in `currency`, of a new product.
fn price(w: &mut World, unit_amount: i64, currency: &str) -> String {
    let product = run(
        w,
        Flow::CreateProduct {
            name: "Widget".into(),
        },
    )
    .unwrap();
    let product = one(&product.created, ObjectType::Product);
    let r = run(
        w,
        Flow::CreatePrice {
            product,
            unit_amount,
            currency: currency.into(),
            recurring: None,
        },
    )
    .unwrap();
    one(&r.created, ObjectType::Price)
}

fn invoice_flow(customer: &str, lines: &[(&str, u32)], outcome: InvoiceOutcome) -> Flow {
    Flow::OneOffInvoice {
        customer: customer.to_owned(),
        lines: lines.iter().map(|(p, q)| ((*p).to_owned(), *q)).collect(),
        outcome: Some(outcome),
    }
}

/// Runs a one-off invoice; returns the run.
fn invoice_run(w: &mut World, customer: &str, lines: &[(&str, u32)], o: InvoiceOutcome) -> FlowRun {
    run(w, invoice_flow(customer, lines, o)).expect("the invoice runs")
}

/// Creates a pending invoice item; returns its ID.
fn item(w: &mut World, customer: &str, price: &str, quantity: u32) -> String {
    let r = run(
        w,
        Flow::CreateInvoiceItem {
            customer: customer.to_owned(),
            price: price.to_owned(),
            quantity,
        },
    )
    .unwrap();
    one(&r.created, ObjectType::InvoiceItem)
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

fn event_names(w: &World, from: usize) -> Vec<&'static str> {
    w.events()[from..].iter().map(|e| e.ty).collect()
}

/// The events from `from` on, each with the step of the write that emitted it.
fn events_by_step(w: &World, from: usize) -> Vec<(&'static str, u32)> {
    w.events()[from..]
        .iter()
        .map(|e| {
            let seq = e.write_seq.unwrap();
            (e.ty, w.entries(seq - 1..seq)[0].cause.step)
        })
        .collect()
}

/// The object rendered at `v` as of the latest `seq`.
fn rendered_at(w: &World, v: ApiVersion, ty: ObjectType, id: &str) -> Value {
    let view = w.view(w.platform().clone(), v, w.truth_len());
    match view.find(ty, id) {
        Some(Found::Live(obj)) => render(&view, &obj, &ExpandTree::default()),
        _ => panic!("{id} is not live"),
    }
}

fn rendered(w: &World, ty: ObjectType, id: &str) -> Value {
    rendered_at(w, ApiVersion::Endive, ty, id)
}

/// The invoice item each line of the invoice bills, in list order (newest first).
fn listed_items(w: &World, invoice: &str) -> Vec<String> {
    rendered(w, ObjectType::Invoice, invoice)["lines"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            l["parent"]["invoice_item_details"]["invoice_item"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn advance(w: &mut World, by: Duration) {
    let t = w.now().plus(by);
    w.advance_to(t).unwrap();
}

/// The steps a run took, as (cause step, request ID of its first event).
fn requests_of(w: &World, from: usize) -> BTreeMap<u32, Option<String>> {
    w.events()[from..]
        .iter()
        .map(|e| {
            let seq = e.write_seq.unwrap();
            (w.entries(seq - 1..seq)[0].cause.step, e.request_id.clone())
        })
        .collect()
}

#[test]
fn one_off_invoice_lists_invoice_created_before_its_items() {
    let mut w = world();
    let cus = customer(&mut w);
    let small = price(&mut w, 500, "usd");
    let large = price(&mut w, 1200, "usd");
    let from = w.events().len();
    let paid = invoice_run(
        &mut w,
        &cus,
        &[(&small, 2), (&large, 1)],
        InvoiceOutcome::Paid,
    );
    assert_eq!(
        events_by_step(&w, from),
        [
            ("customer.updated", 1),
            ("invoice.created", 1),
            ("invoiceitem.created", 2),
            ("invoice.updated", 2),
            ("invoiceitem.created", 3),
            ("invoice.updated", 3),
            ("payment_intent.created", 4),
            ("invoice.updated", 4),
            ("invoice.finalized", 4),
            ("payment_method.attached", 5),
            ("charge.succeeded", 5),
            ("payment_intent.succeeded", 5),
            ("invoice_payment.paid", 5),
            ("invoice.updated", 5),
            ("invoice.paid", 5),
            ("invoice.payment_succeeded", 5),
        ]
    );
    // Every step is a request of its own (A.9: each is its own API call).
    let requests = requests_of(&w, from);
    let ids: Vec<&String> = requests.values().map(|r| r.as_ref().unwrap()).collect();
    assert_eq!(ids.len(), 5);
    for (i, id) in ids.iter().enumerate() {
        assert!(id.starts_with("req_"), "{id}");
        assert!(!ids[..i].contains(id), "step {} reuses a request ID", i + 1);
    }
    let inv = one(&paid.created, ObjectType::Invoice);
    // The items were created on the draft, `invoice` already set (A.9).
    let items = all_of(&paid.created, ObjectType::InvoiceItem);
    assert_eq!(items.len(), 2);
    for (id, entry_kind) in items
        .iter()
        .map(|id| (id, latest_entry(&w, ObjectType::InvoiceItem, id).version))
    {
        assert_eq!(entry_kind, 1, "{id} is written once");
        assert_eq!(
            latest!(w, InvoiceItem, id).invoice.as_deref(),
            Some(inv.as_str())
        );
    }
    let invoice = latest!(w, Invoice, &inv);
    assert_eq!(invoice.status, InvStatus::Paid);
    assert_eq!(invoice.currency, "usd");
    assert_eq!(invoice.paid_at, Some(START));
    assert_eq!(invoice.finalized_at, Some(START));
    assert_eq!(invoice.attempt_count, 1);
    let prefix = latest!(w, Customer, &cus).invoice_prefix;
    assert_eq!(invoice.number, Some(format!("{prefix}-0001")));
    assert_eq!(latest!(w, Customer, &cus).currency.as_deref(), Some("usd"));
    let body = rendered(&w, ObjectType::Invoice, &inv);
    assert_eq!(body["total"], 2200);
    assert_eq!(body["amount_paid"], 2200);
    assert_eq!(body["amount_remaining"], 0);
    assert_eq!(body["lines"]["data"].as_array().unwrap().len(), 2);
    // The newest line first: the second item's.
    assert_eq!(listed_items(&w, &inv), [items[1].clone(), items[0].clone()]);
    // The intent, the charge and the invoice payment name the invoice.
    let pi = latest!(
        w,
        PaymentIntent,
        &one(&paid.created, ObjectType::PaymentIntent)
    );
    assert_eq!((pi.amount, pi.status), (2200, PiStatus::Succeeded));
    assert_eq!(pi.invoice.as_deref(), Some(inv.as_str()));
    let ch = latest!(w, Charge, &one(&paid.created, ObjectType::Charge));
    assert_eq!((ch.amount, ch.status), (2200, ChargeStatus::Succeeded));
    assert_eq!(ch.invoice.as_deref(), Some(inv.as_str()));
    let inpay = latest!(
        w,
        InvoicePayment,
        &one(&paid.created, ObjectType::InvoicePayment)
    );
    assert_eq!(inpay.status, InpayStatus::Paid);
    assert_eq!(
        (inpay.amount_requested, inpay.amount_paid),
        (2200, Some(2200))
    );
    assert_eq!(inpay.payment_intent, pi.id);
    // The invoice payment's creation is announced by its invoice.
    let created = w
        .entries(0..w.truth_len())
        .iter()
        .find(|e| e.key.ty == ObjectType::InvoicePayment)
        .unwrap();
    assert_eq!(created.announced, Announced::ByParent);
    // Acacia names the paying intent and its charge.
    let acacia = rendered_at(&w, ApiVersion::Acacia, ObjectType::Invoice, &inv);
    assert_eq!(acacia["payment_intent"], pi.id.as_str());
    assert_eq!(acacia["charge"], ch.id.as_str());
    assert_eq!(acacia["paid"], true);
    // A second invoice of the customer gets the next number.
    let again = invoice_run(&mut w, &cus, &[(&small, 1)], InvoiceOutcome::Uncollectible);
    let second = latest!(w, Invoice, &one(&again.created, ObjectType::Invoice));
    assert_eq!(second.number, Some(format!("{prefix}-0002")));
    // The customer's currency is set once.
    let customer_updates = w
        .events()
        .iter()
        .filter(|e| e.ty == "customer.updated")
        .count();
    assert_eq!(customer_updates, 1);
}

/// A one-off invoice takes up none of the customer's pending items (T.9): they stay pending
/// for the customer's next subscription invoice.
#[test]
fn a_one_off_invoice_takes_up_no_pending_items() {
    let mut w = world();
    let cus = customer(&mut w);
    let a = price(&mut w, 100, "usd");
    let b = price(&mut w, 300, "usd");
    let first = item(&mut w, &cus, &a, 1);
    advance(&mut w, SECOND);
    let second = item(&mut w, &cus, &b, 2);
    let from = w.events().len();
    let paid = invoice_run(&mut w, &cus, &[(&a, 5)], InvoiceOutcome::Paid);
    let inv = one(&paid.created, ObjectType::Invoice);
    assert_eq!(
        event_names(&w, from),
        [
            "invoice.created",
            "invoiceitem.created",
            "invoice.updated",
            "payment_intent.created",
            "invoice.updated",
            "invoice.finalized",
            "payment_method.attached",
            "charge.succeeded",
            "payment_intent.succeeded",
            "invoice_payment.paid",
            "invoice.updated",
            "invoice.paid",
            "invoice.payment_succeeded",
        ]
    );
    for id in [&first, &second] {
        assert_eq!(
            latest!(w, InvoiceItem, id).invoice,
            None,
            "{id} stays pending"
        );
    }
    let own = one(&paid.created, ObjectType::InvoiceItem);
    assert_eq!(listed_items(&w, &inv), [own]);
    assert_eq!(rendered(&w, ObjectType::Invoice, &inv)["total"], 500);
    let pi = latest!(
        w,
        PaymentIntent,
        &one(&paid.created, ObjectType::PaymentIntent)
    );
    assert_eq!(pi.amount, 500);
}

#[test]
fn item_that_would_exceed_the_maximum_stays_pending() {
    let mut w = world();
    let cus = customer(&mut w);
    let fifty = price(&mut w, 50_000_000, "usd");
    let thirty = price(&mut w, 30_000_000, "usd");
    let small = price(&mut w, 100, "usd");
    let joins = item(&mut w, &cus, &fifty, 1);
    let too_much = item(&mut w, &cus, &thirty, 1);
    let too_much_again = item(&mut w, &cus, &fifty, 1);
    let later = item(&mut w, &cus, &small, 1);
    // A subscription invoice's draft joins them (`draft_invoice` with `join`).
    let inv = with_step(&mut w, |s| {
        draft_invoice(s, &cus, None, "usd", Vec::new(), true)
    });
    assert_eq!(
        latest!(w, InvoiceItem, &joins).invoice.as_deref(),
        Some(inv.as_str())
    );
    assert_eq!(
        latest!(w, InvoiceItem, &too_much).invoice.as_deref(),
        Some(inv.as_str())
    );
    // 50M + 30M + 50M is above 99,999,999: joining stops there, oldest first.
    assert_eq!(latest!(w, InvoiceItem, &too_much_again).invoice, None);
    assert_eq!(latest!(w, InvoiceItem, &later).invoice, None);
    assert_eq!(rendered(&w, ObjectType::Invoice, &inv)["total"], 80_000_000);
    // An invoice whose own lines are above the maximum is refused before any write.
    let before = (w.truth_len(), w.events().len());
    assert_eq!(
        run(
            &mut w,
            invoice_flow(&cus, &[(&fifty, 2)], InvoiceOutcome::Paid)
        ),
        Err(FlowError::Refused("the invoice total is above 99,999,999"))
    );
    assert_eq!(
        run(
            &mut w,
            Flow::CreateInvoiceItem {
                customer: cus.clone(),
                price: fifty.clone(),
                quantity: 2,
            }
        ),
        Err(FlowError::Refused("the amount is above 99,999,999"))
    );
    assert_eq!((w.truth_len(), w.events().len()), before);
}

#[test]
fn with_silent_off_pending_items_never_join() {
    let mut w = world_with(false);
    let cus = customer(&mut w);
    let p = price(&mut w, 400, "usd");
    let pending = item(&mut w, &cus, &p, 1);
    let first_seq = w.truth_len();
    let paid = invoice_run(&mut w, &cus, &[(&p, 1)], InvoiceOutcome::Paid);
    let inv = one(&paid.created, ObjectType::Invoice);
    assert_eq!(latest!(w, InvoiceItem, &pending).invoice, None);
    assert_eq!(rendered(&w, ObjectType::Invoice, &inv)["total"], 400);
    // Every write is announced, by its own event or its parent's.
    for e in w.entries(first_seq..w.truth_len()) {
        assert!(
            matches!(&e.announced, Announced::Events(o) if !o.is_empty())
                || e.announced == Announced::ByParent,
            "{:?} is not announced",
            e.key
        );
    }
}

#[test]
fn webhooks_delivered_at_is_set_silently_after_5s() {
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 400, "usd");
    let r = invoice_run(&mut w, &cus, &[(&p, 1)], InvoiceOutcome::Uncollectible);
    let inv = one(&r.created, ObjectType::Invoice);
    assert_eq!(latest!(w, Invoice, &inv).webhooks_delivered_at, None);
    let events = w.events().len();
    let last_step = w.entries(w.truth_len() - 1..w.truth_len())[0].cause.step;
    advance(&mut w, 5 * SECOND - Duration::from_millis(1));
    assert_eq!(latest!(w, Invoice, &inv).webhooks_delivered_at, None);
    advance(&mut w, Duration::from_millis(1));
    assert_eq!(
        latest!(w, Invoice, &inv).webhooks_delivered_at,
        Some(START.plus(5 * SECOND))
    );
    let entry = latest_entry(&w, ObjectType::Invoice, &inv);
    assert_eq!(entry.announced, Announced::Silent);
    assert_eq!(entry.cause.flow, "one_off_invoice");
    assert_eq!(entry.cause.run, r.run);
    assert_eq!(entry.cause.step, last_step + 1);
    assert_eq!(entry.cause.origin, Origin::Time);
    assert_eq!(w.events().len(), events);

    // Paid: queued after `invoice.finalized` and after `invoice.paid`; the second finds the
    // work done.
    let r = invoice_run(&mut w, &cus, &[(&p, 1)], InvoiceOutcome::Paid);
    let inv = one(&r.created, ObjectType::Invoice);
    let before = w.truth_len();
    advance(&mut w, 10 * SECOND);
    let writes: Vec<(ObjectType, Announced)> = w
        .entries(before..w.truth_len())
        .iter()
        .map(|e| (e.key.ty, e.announced.clone()))
        .collect();
    // The charge's balance transaction (3 s), then the invoice's delivery time, once.
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(writes[1], (ObjectType::Invoice, Announced::Silent));
    assert!(latest!(w, Invoice, &inv).webhooks_delivered_at.is_some());
    assert_eq!(w.next_due(), None);
}

#[test]
fn with_silent_off_it_is_announced_by_invoice_updated() {
    let mut w = world_with(false);
    let cus = customer(&mut w);
    let p = price(&mut w, 400, "usd");
    let r = invoice_run(&mut w, &cus, &[(&p, 1)], InvoiceOutcome::Paid);
    let inv = one(&r.created, ObjectType::Invoice);
    let from = w.events().len();
    advance(&mut w, 10 * SECOND);
    assert_eq!(event_names(&w, from), ["charge.updated", "invoice.updated"]);
    let updated = &w.events()[from + 1];
    assert_eq!(updated.origin, Origin::Time);
    assert_eq!(updated.request_id, None);
    assert_eq!(updated.created, START.plus(5 * SECOND));
    let entry = &w.entries(updated.seq - 1..updated.seq)[0];
    assert_eq!(entry.key, key(&w, ObjectType::Invoice, &inv));
    assert!(
        state::<Invoice>(entry)
            .unwrap()
            .webhooks_delivered_at
            .is_some()
    );
}

/// The fill-in tolerates what happened to its invoice meanwhile: a voided invoice still gets
/// its delivery time; a deleted one, or one that already has it, is dropped.
#[test]
fn webhooks_delivered_tolerates_a_voided_deleted_or_done_invoice() {
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 400, "usd");
    let voided = invoice_run(&mut w, &cus, &[(&p, 1)], InvoiceOutcome::FailedThenVoid);
    let voided = one(&voided.created, ObjectType::Invoice);
    let deleted = invoice_run(&mut w, &cus, &[(&p, 1)], InvoiceOutcome::DeletedDraft);
    let deleted = one(&deleted.created, ObjectType::Invoice);
    queue(
        &mut w,
        SECOND,
        TaskClass::FillIn,
        Flow::WebhooksDelivered {
            invoice: deleted.clone(),
        },
    );
    advance(&mut w, 10 * SECOND);
    let v = latest!(w, Invoice, &voided);
    assert_eq!(v.status, InvStatus::Void);
    assert_eq!(v.webhooks_delivered_at, Some(START.plus(5 * SECOND)));
    assert_eq!(
        latest_entry(&w, ObjectType::Invoice, &deleted).kind,
        ChangeKind::Deleted
    );
    // Done already: dropped.
    let before = w.truth_len();
    queue(
        &mut w,
        SECOND,
        TaskClass::FillIn,
        Flow::WebhooksDelivered { invoice: voided },
    );
    advance(&mut w, 10 * SECOND);
    assert_eq!(w.truth_len(), before);
    // Only the queue runs it.
    assert_eq!(
        run(
            &mut w,
            Flow::WebhooksDelivered {
                invoice: "in_nope".into()
            }
        ),
        Err(FlowError::Continuation("webhooks_delivered"))
    );
}

#[test]
fn voiding_leaves_the_invoice_payment_open_and_cancels_the_intent() {
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 900, "eur");
    let from = w.events().len();
    let r = invoice_run(&mut w, &cus, &[(&p, 3)], InvoiceOutcome::FailedThenVoid);
    let steps = events_by_step(&w, from);
    let last_two: Vec<(&str, u32)> = steps.iter().filter(|(_, s)| *s >= 4).copied().collect();
    // The customer has no card yet: the pay step attaches one first.
    assert_eq!(
        last_two,
        [
            ("payment_method.attached", 4),
            ("charge.failed", 4),
            ("payment_intent.payment_failed", 4),
            ("invoice.updated", 4),
            ("invoice.payment_failed", 4),
            ("invoice.updated", 5),
            ("invoice.voided", 5),
            ("payment_intent.canceled", 5),
        ]
    );
    let inv = latest!(w, Invoice, &one(&r.created, ObjectType::Invoice));
    assert_eq!(inv.status, InvStatus::Void);
    assert_eq!(inv.voided_at, Some(START));
    assert_eq!(inv.attempt_count, 1);
    let pi = latest!(
        w,
        PaymentIntent,
        &one(&r.created, ObjectType::PaymentIntent)
    );
    assert_eq!(pi.status, PiStatus::Canceled);
    assert_eq!(pi.canceled_at, Some(START));
    assert_eq!(
        pi.cancellation_reason,
        Some(CancellationReason::VoidInvoice)
    );
    let body = rendered(&w, ObjectType::PaymentIntent, &pi.id);
    assert_eq!(body["cancellation_reason"], "void_invoice");
    let inpay = latest!(
        w,
        InvoicePayment,
        &one(&r.created, ObjectType::InvoicePayment)
    );
    assert_eq!(inpay.status, InpayStatus::Open);
    assert_eq!((inpay.amount_requested, inpay.amount_paid), (2700, None));
    let ch = latest!(w, Charge, &one(&r.created, ObjectType::Charge));
    assert_eq!(ch.status, ChargeStatus::Failed);
    let body = rendered(&w, ObjectType::Invoice, &inv.id);
    assert_eq!(body["amount_paid"], 0);
    assert_eq!(body["amount_remaining"], 2700);

    // Marking it uncollectible leaves the invoice payment and the intent open (A.11).
    let from = w.events().len();
    let r = invoice_run(&mut w, &cus, &[(&p, 1)], InvoiceOutcome::Uncollectible);
    let tail: Vec<&str> = events_by_step(&w, from)
        .iter()
        .filter(|(_, s)| *s >= 4)
        .map(|(t, _)| *t)
        .collect();
    assert_eq!(tail, ["invoice.updated", "invoice.marked_uncollectible"]);
    let inv = latest!(w, Invoice, &one(&r.created, ObjectType::Invoice));
    assert_eq!(inv.status, InvStatus::Uncollectible);
    assert_eq!(inv.marked_uncollectible_at, Some(START));
    let pi = latest!(
        w,
        PaymentIntent,
        &one(&r.created, ObjectType::PaymentIntent)
    );
    assert_eq!(pi.status, PiStatus::RequiresPaymentMethod);
    assert_eq!(pi.cancellation_reason, None);
    let inpay = latest!(
        w,
        InvoicePayment,
        &one(&r.created, ObjectType::InvoicePayment)
    );
    assert_eq!(inpay.status, InpayStatus::Open);
    assert!(all_of(&r.created, ObjectType::Charge).is_empty());
}

#[test]
fn zero_amount_invoice_creates_no_payment_objects() {
    let mut w = world();
    let cus = customer(&mut w);
    let free = price(&mut w, 0, "usd");
    let from = w.events().len();
    let r = invoice_run(&mut w, &cus, &[(&free, 2)], InvoiceOutcome::Paid);
    assert_eq!(
        events_by_step(&w, from),
        [
            ("customer.updated", 1),
            ("invoice.created", 1),
            ("invoiceitem.created", 2),
            ("invoice.updated", 2),
            // Finalizing pays it: no pay step (A.12).
            ("invoice.updated", 3),
            ("invoice.finalized", 3),
            ("invoice.paid", 3),
            ("invoice.payment_succeeded", 3),
        ]
    );
    assert_eq!(r.steps, [1, 2, 3]);
    for ty in [
        ObjectType::PaymentIntent,
        ObjectType::Charge,
        ObjectType::InvoicePayment,
        ObjectType::PaymentMethod,
    ] {
        assert!(all_of(&r.created, ty).is_empty(), "{ty:?} created");
    }
    let inv = latest!(w, Invoice, &one(&r.created, ObjectType::Invoice));
    assert_eq!(inv.status, InvStatus::Paid);
    assert_eq!((inv.finalized_at, inv.paid_at), (Some(START), Some(START)));
    let prefix = latest!(w, Customer, &cus).invoice_prefix;
    assert_eq!(inv.number, Some(format!("{prefix}-0001")));
    // No charge attempted it.
    assert_eq!(inv.attempt_count, 0);
    // One write took it from draft to paid: it was never open.
    let versions: Vec<InvStatus> = w
        .entries(0..w.truth_len())
        .iter()
        .filter(|e| e.key.id == inv.id)
        .map(|e| state::<Invoice>(e).unwrap().status)
        .collect();
    assert_eq!(
        versions,
        [InvStatus::Draft, InvStatus::Draft, InvStatus::Paid]
    );
    let body = rendered(&w, ObjectType::Invoice, &inv.id);
    assert_eq!(body["total"], 0);
    assert_eq!(body["amount_paid"], 0);
    assert_eq!(body["amount_remaining"], 0);
    assert_eq!(body["status_transitions"]["paid_at"], START.unix_seconds());
    let acacia = rendered_at(&w, ApiVersion::Acacia, ObjectType::Invoice, &inv.id);
    assert_eq!(acacia["payment_intent"], Value::Null);
    assert_eq!(acacia["charge"], Value::Null);
    // Its delivery time is set once.
    advance(&mut w, 10 * SECOND);
    assert!(latest!(w, Invoice, &inv.id).webhooks_delivered_at.is_some());
    assert_eq!(w.next_due(), None);
    // A zero-amount invoice is never open: it can be neither failed nor uncollectible.
    let before = (w.truth_len(), w.events().len());
    for outcome in [
        InvoiceOutcome::FailedThenVoid,
        InvoiceOutcome::Uncollectible,
    ] {
        assert_eq!(
            run(&mut w, invoice_flow(&cus, &[(&free, 1)], outcome)),
            Err(FlowError::Refused(
                "a zero-amount invoice is paid when it is finalized"
            ))
        );
    }
    assert_eq!((w.truth_len(), w.events().len()), before);
}

/// A drawn outcome that needs an open invoice is drawn as paid for a zero-amount invoice,
/// and pending items do not count: they never join a one-off invoice (T.9).
#[test]
fn a_zero_amount_invoice_drawn_to_fail_or_be_uncollectible_is_paid() {
    let mut w = world();
    let cus = customer(&mut w);
    let free = price(&mut w, 0, "usd");
    let stream = format!("{}/one_off_invoice/outcome", w.platform().as_str());
    let mut expected = RngStreams::new(7).stream(&stream);
    let mut converted = 0;
    for _ in 0..40 {
        let u = expected.uniform();
        let r = run(
            &mut w,
            Flow::OneOffInvoice {
                customer: cus.clone(),
                lines: vec![(free.clone(), 1)],
                outcome: None,
            },
        )
        .unwrap();
        let e = latest_entry(
            &w,
            ObjectType::Invoice,
            &one(&r.created, ObjectType::Invoice),
        );
        if u >= 0.9 {
            assert_eq!(e.kind, ChangeKind::Deleted);
            continue;
        }
        assert_eq!(
            state::<Invoice>(e).unwrap().status,
            InvStatus::Paid,
            "u = {u}"
        );
        if u >= 0.7 {
            converted += 1;
        }
    }
    assert!(converted > 0, "no draw needed converting");
    // A pending item does not join it (T.9): it stays zero, and a named outcome that needs
    // an open invoice is refused.
    let p = price(&mut w, 300, "usd");
    let pending = item(&mut w, &cus, &p, 1);
    assert_eq!(
        run(
            &mut w,
            invoice_flow(&cus, &[(&free, 1)], InvoiceOutcome::Uncollectible)
        ),
        Err(FlowError::Refused(
            "a zero-amount invoice is paid when it is finalized"
        ))
    );
    assert_eq!(latest!(w, InvoiceItem, &pending).invoice, None);
}

#[test]
fn deleting_a_draft_deletes_its_items() {
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 250, "usd");
    let pending = item(&mut w, &cus, &p, 1);
    let from = w.events().len();
    let r = invoice_run(
        &mut w,
        &cus,
        &[(&p, 1), (&p, 2)],
        InvoiceOutcome::DeletedDraft,
    );
    let tail: Vec<(&str, u32)> = events_by_step(&w, from)
        .into_iter()
        .filter(|(_, s)| *s == 4)
        .collect();
    assert_eq!(
        tail,
        [
            ("invoiceitem.deleted", 4),
            ("invoiceitem.deleted", 4),
            ("invoice.deleted", 4),
        ]
    );
    let inv = one(&r.created, ObjectType::Invoice);
    assert_eq!(
        latest_entry(&w, ObjectType::Invoice, &inv).kind,
        ChangeKind::Deleted
    );
    for id in all_of(&r.created, ObjectType::InvoiceItem) {
        assert_eq!(
            latest_entry(&w, ObjectType::InvoiceItem, &id).kind,
            ChangeKind::Deleted
        );
    }
    let lines = all_of(&r.created, ObjectType::InvoiceLineItem);
    assert_eq!(lines.len(), 2);
    for id in &lines {
        let e = latest_entry(&w, ObjectType::InvoiceLineItem, id);
        assert_eq!(
            (e.kind, e.announced.clone()),
            (ChangeKind::Deleted, Announced::ByParent)
        );
    }
    // A draft is never finalized here: the pending item does not join it.
    assert_eq!(latest!(w, InvoiceItem, &pending).invoice, None);
    assert!(all_of(&r.created, ObjectType::PaymentIntent).is_empty());
    assert_eq!(w.next_due(), None);
}

#[test]
fn a_customer_s_first_item_sets_its_currency() {
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 333, "gbp");
    let from = w.events().len();
    let first = item(&mut w, &cus, &p, 3);
    assert_eq!(
        event_names(&w, from),
        ["customer.updated", "invoiceitem.created"]
    );
    assert_eq!(latest!(w, Customer, &cus).currency.as_deref(), Some("gbp"));
    let i = latest!(w, InvoiceItem, &first);
    assert_eq!((i.amount, i.quantity, i.unit_amount), (999, 3, 333));
    assert_eq!((i.currency.as_str(), i.invoice.clone()), ("gbp", None));
    assert_eq!(i.date, START);
    let from = w.events().len();
    item(&mut w, &cus, &p, 1);
    assert_eq!(event_names(&w, from), ["invoiceitem.created"]);
    // Another currency does not change the customer's.
    let usd = price(&mut w, 100, "usd");
    item(&mut w, &cus, &usd, 1);
    assert_eq!(latest!(w, Customer, &cus).currency.as_deref(), Some("gbp"));
}

#[test]
fn refused_invoices_write_nothing() {
    let mut w = world();
    let cus = customer(&mut w);
    let usd = price(&mut w, 100, "usd");
    let eur = price(&mut w, 100, "eur");
    let archived = price(&mut w, 100, "usd");
    run(
        &mut w,
        Flow::ArchivePrice {
            id: archived.clone(),
        },
    )
    .unwrap();
    let product = run(&mut w, Flow::CreateProduct { name: "Sub".into() }).unwrap();
    let recurring = run(
        &mut w,
        Flow::CreatePrice {
            product: one(&product.created, ObjectType::Product),
            unit_amount: 100,
            currency: "usd".into(),
            recurring: Some(ductkit_stripe_world::Recurring {
                interval: ductkit_stripe_world::Interval::Month,
                interval_count: 1,
            }),
        },
    )
    .unwrap();
    let recurring = one(&recurring.created, ObjectType::Price);
    let gone = customer(&mut w);
    run(&mut w, Flow::DeleteCustomer { id: gone.clone() }).unwrap();
    let before = (w.truth_len(), w.events().len(), w.next_due());
    let paid = InvoiceOutcome::Paid;
    for (flow, want) in [
        (
            invoice_flow(&cus, &[(&usd, 1), (&eur, 1)], paid),
            FlowError::Refused("the lines' prices differ in currency"),
        ),
        (
            invoice_flow(&cus, &[], paid),
            FlowError::Refused("a one-off invoice needs a line"),
        ),
        (
            invoice_flow(&cus, &[(&archived, 1)], paid),
            FlowError::Refused("the price is not active"),
        ),
        (
            invoice_flow(&cus, &[(&recurring, 1)], paid),
            FlowError::Refused("the price is recurring"),
        ),
        (
            invoice_flow(&gone, &[(&usd, 1)], paid),
            FlowError::Deleted(key(&w, ObjectType::Customer, &gone)),
        ),
        (
            invoice_flow(&cus, &[(&usd, 1), ("price_nope", 1)], paid),
            FlowError::NoSuchObject(key(&w, ObjectType::Price, "price_nope")),
        ),
        (
            Flow::CreateInvoiceItem {
                customer: cus.clone(),
                price: recurring.clone(),
                quantity: 1,
            },
            FlowError::Refused("the price is recurring"),
        ),
        (
            Flow::CreateInvoiceItem {
                customer: gone.clone(),
                price: usd.clone(),
                quantity: 1,
            },
            FlowError::Deleted(key(&w, ObjectType::Customer, &gone)),
        ),
    ] {
        assert_eq!(run(&mut w, flow.clone()), Err(want), "{flow:?}");
    }
    assert_eq!((w.truth_len(), w.events().len(), w.next_due()), before);
}

#[test]
fn an_invoice_item_is_deleted_while_pending_or_on_a_draft() {
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 100, "usd");
    let pending = item(&mut w, &cus, &p, 1);
    let from = w.events().len();
    run(
        &mut w,
        Flow::DeleteInvoiceItem {
            id: pending.clone(),
        },
    )
    .unwrap();
    assert_eq!(event_names(&w, from), ["invoiceitem.deleted"]);
    assert_eq!(
        latest_entry(&w, ObjectType::InvoiceItem, &pending).kind,
        ChangeKind::Deleted
    );
    assert_eq!(
        run(
            &mut w,
            Flow::DeleteInvoiceItem {
                id: pending.clone()
            }
        ),
        Err(FlowError::Deleted(key(
            &w,
            ObjectType::InvoiceItem,
            &pending
        )))
    );

    // On a draft, its line goes too and the draft is updated.
    let (draft, on_draft, line) = draft_with_item(&mut w, &cus, &p);
    let from = w.events().len();
    run(&mut w, Flow::DeleteInvoiceItem { id: on_draft }).unwrap();
    assert_eq!(
        event_names(&w, from),
        ["invoiceitem.deleted", "invoice.updated"]
    );
    let e = latest_entry(&w, ObjectType::InvoiceLineItem, &line);
    assert_eq!(
        (e.kind, e.announced.clone()),
        (ChangeKind::Deleted, Announced::ByParent)
    );
    assert_eq!(rendered(&w, ObjectType::Invoice, &draft)["total"], 0);

    // On a finalized invoice it is refused.
    let r = invoice_run(&mut w, &cus, &[(&p, 1)], InvoiceOutcome::Paid);
    let billed = one(&r.created, ObjectType::InvoiceItem);
    let before = w.truth_len();
    assert_eq!(
        run(&mut w, Flow::DeleteInvoiceItem { id: billed }),
        Err(FlowError::Refused(
            "the invoice item's invoice is finalized"
        ))
    );
    assert_eq!(w.truth_len(), before);
}

/// A draft invoice with one item and its line, written directly: no flow leaves a draft
/// (a one-off invoice is finalized or deleted in its run). Returns the invoice, item and
/// line IDs.
fn draft_with_item(w: &mut World, customer: &str, price: &str) -> (String, String, String) {
    let now = w.now();
    let (customer, price) = (customer.to_owned(), price.to_owned());
    with_step(w, |s| {
        let invoice = Invoice {
            id: "in_draft".into(),
            created: now,
            customer: customer.clone(),
            subscription: None,
            status: InvStatus::Draft,
            number: None,
            currency: "usd".into(),
            collection_method: ductkit_stripe_world::testing::CollectionMethod::ChargeAutomatically,
            auto_advance: false,
            automatically_finalizes_at: None,
            finalized_at: None,
            paid_at: None,
            voided_at: None,
            marked_uncollectible_at: None,
            webhooks_delivered_at: None,
            attempt_count: 0,
            next_payment_attempt: None,
            period_start: now,
            period_end: now,
            billing_reason: ductkit_stripe_world::testing::BillingReason::Manual,
            metadata: BTreeMap::new(),
            customer_email: None,
            customer_name: None,
        };
        s.create(
            invoice.id.clone(),
            invoice,
            Announce::Events(&["invoice.created"]),
        );
        let item = InvoiceItem {
            id: "ii_draft".into(),
            date: now,
            customer: customer.clone(),
            invoice: Some("in_draft".into()),
            amount: 100,
            currency: "usd".into(),
            description: None,
            quantity: 1,
            price: price.clone(),
            unit_amount: 100,
            period_start: now,
            period_end: now,
            metadata: BTreeMap::new(),
        };
        s.create(
            item.id.clone(),
            item,
            Announce::Events(&["invoiceitem.created"]),
        );
        let line = InvoiceLineItem {
            id: "il_draft".into(),
            invoice: "in_draft".into(),
            amount: 100,
            currency: "usd".into(),
            description: None,
            quantity: 1,
            unit_amount: 100,
            price,
            subscription_item: None,
            invoice_item: Some("ii_draft".into()),
            period_start: now,
            period_end: now,
        };
        s.create(line.id.clone(), line, Announce::ByParent);
    });
    ("in_draft".into(), "ii_draft".into(), "il_draft".into())
}

#[test]
fn update_invoice_sets_its_note_in_every_status() {
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 100, "usd");
    for outcome in [
        InvoiceOutcome::Paid,
        InvoiceOutcome::FailedThenVoid,
        InvoiceOutcome::Uncollectible,
    ] {
        let r = invoice_run(&mut w, &cus, &[(&p, 1)], outcome);
        let inv = one(&r.created, ObjectType::Invoice);
        let from = w.events().len();
        let update = Flow::UpdateInvoice {
            id: inv.clone(),
            note: "hello".into(),
        };
        run(&mut w, update.clone()).unwrap();
        assert_eq!(event_names(&w, from), ["invoice.updated"]);
        let metadata = latest!(w, Invoice, &inv).metadata;
        assert_eq!(metadata.get("note").map(String::as_str), Some("hello"));
        // The same note again changes nothing and emits nothing.
        run(&mut w, update).unwrap();
        assert_eq!(w.events().len(), from + 1);
    }
    let (draft, ..) = draft_with_item(&mut w, &cus, &p);
    run(
        &mut w,
        Flow::UpdateInvoice {
            id: draft,
            note: "draft".into(),
        },
    )
    .unwrap();
    let r = invoice_run(&mut w, &cus, &[(&p, 1)], InvoiceOutcome::DeletedDraft);
    let deleted = one(&r.created, ObjectType::Invoice);
    assert_eq!(
        run(
            &mut w,
            Flow::UpdateInvoice {
                id: deleted.clone(),
                note: "x".into()
            }
        ),
        Err(FlowError::Deleted(key(&w, ObjectType::Invoice, &deleted)))
    );
}

/// With no outcome named, the flow draws it from `"{scope}/one_off_invoice/outcome"`: paid
/// 0.7, failed then voided 0.1, uncollectible 0.1, deleted draft 0.1.
#[test]
fn an_unnamed_outcome_is_drawn() {
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 100, "usd");
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for _ in 0..400 {
        let r = run(
            &mut w,
            Flow::OneOffInvoice {
                customer: cus.clone(),
                lines: vec![(p.clone(), 1)],
                outcome: None,
            },
        )
        .unwrap();
        let inv = one(&r.created, ObjectType::Invoice);
        let e = latest_entry(&w, ObjectType::Invoice, &inv);
        let name = if e.kind == ChangeKind::Deleted {
            "deleted"
        } else {
            match state::<Invoice>(e).unwrap().status {
                InvStatus::Paid => "paid",
                InvStatus::Void => "void",
                InvStatus::Uncollectible => "uncollectible",
                s => panic!("{s:?}"),
            }
        };
        *counts.entry(name).or_default() += 1;
    }
    assert!((240..=320).contains(&counts["paid"]), "{counts:?}");
    for o in ["void", "uncollectible", "deleted"] {
        assert!((20..=65).contains(&counts[o]), "{counts:?}");
    }
    // The draws come from the flow's own stream.
    let stream = format!("{}/one_off_invoice/outcome", w.platform().as_str());
    let mut expected = RngStreams::new(7).stream(&stream);
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 100, "usd");
    for _ in 0..30 {
        let r = run(
            &mut w,
            Flow::OneOffInvoice {
                customer: cus.clone(),
                lines: vec![(p.clone(), 1)],
                outcome: None,
            },
        )
        .unwrap();
        let inv = one(&r.created, ObjectType::Invoice);
        let paid = state::<Invoice>(latest_entry(&w, ObjectType::Invoice, &inv))
            .is_some_and(|i| i.status == InvStatus::Paid);
        assert_eq!(paid, expected.uniform() < 0.7);
    }
}

/// A line of `price` (quantity 2) for `draft_invoice`. It bills no item, which the renderer
/// refuses: the tests that use it never render its invoice.
fn new_line(price: &str) -> NewLine {
    NewLine {
        price: price.to_owned(),
        quantity: 2,
        subscription_item: None,
        invoice_item: None,
        period_start: START,
        period_end: START,
    }
}

/// The invoice item each line bills, in list order (newest first); `None` for a line of
/// no item.
fn listed_items_or_none(w: &World, invoice: &str) -> Vec<Option<String>> {
    rendered(w, ObjectType::Invoice, invoice)["lines"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            l["parent"]["invoice_item_details"]["invoice_item"]
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

/// `draft_invoice` with `join`, the path the subscription flows take: the pending items join
/// at once (after the given lines, here none, as a line must bill an item), silently; with the switch off they do not. A joined line
/// bills its item's own frozen amounts, whatever its price says.
#[test]
fn a_draft_joins_pending_items_when_asked() {
    for silent_changes in [true, false] {
        let mut w = world_with(silent_changes);
        let cus = customer(&mut w);
        let p = price(&mut w, 100, "usd");
        let pending = item(&mut w, &cus, &p, 1);
        // An item whose amounts differ from its price's: the line takes the item's.
        let now = w.now();
        with_step(&mut w, |s| {
            let odd = InvoiceItem {
                id: "ii_odd".into(),
                date: now,
                customer: cus.clone(),
                invoice: None,
                amount: 750,
                currency: "usd".into(),
                description: Some("Setup".into()),
                quantity: 3,
                price: p.clone(),
                unit_amount: 250,
                period_start: now,
                period_end: now,
                metadata: BTreeMap::new(),
            };
            s.create(
                "ii_odd".into(),
                odd,
                Announce::Events(&["invoiceitem.created"]),
            );
        });
        let from = w.events().len();
        let inv = with_step(&mut w, |s| {
            draft_invoice(s, &cus, None, "usd", Vec::new(), true)
        });
        assert_eq!(event_names(&w, from), ["invoice.created"]);
        assert_eq!(latest!(w, Invoice, &inv).status, InvStatus::Draft);
        if !silent_changes {
            assert_eq!(listed_items_or_none(&w, &inv), Vec::<Option<String>>::new());
            assert_eq!(latest!(w, InvoiceItem, &pending).invoice, None);
            assert_eq!(rendered(&w, ObjectType::Invoice, &inv)["total"], 0);
            continue;
        }
        // Newest first: the items joined oldest first.
        assert_eq!(
            listed_items_or_none(&w, &inv),
            [Some("ii_odd".to_owned()), Some(pending.clone())]
        );
        assert_eq!(
            latest!(w, InvoiceItem, &pending).invoice.as_deref(),
            Some(inv.as_str())
        );
        let odd = w
            .keys()
            .filter(|k| k.ty == ObjectType::InvoiceLineItem)
            .filter_map(|k| state::<InvoiceLineItem>(w.latest(k).unwrap()))
            .find(|l| l.invoice_item.as_deref() == Some("ii_odd"))
            .unwrap()
            .clone();
        assert_eq!((odd.amount, odd.unit_amount, odd.quantity), (750, 250, 3));
        assert_eq!(odd.description.as_deref(), Some("Setup"));
        assert_eq!(rendered(&w, ObjectType::Invoice, &inv)["total"], 100 + 750);
        for id in [pending.as_str(), "ii_odd"] {
            let e = latest_entry(&w, ObjectType::InvoiceItem, id);
            assert_eq!(e.announced, Announced::Silent);
        }
    }
}

/// A second attempt after a decline confirms the same intent with a new charge (A.7) and
/// counts again; the invoice payment stays open after the decline and is the one paid.
#[test]
fn a_second_attempt_reuses_the_intent_with_a_new_charge() {
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 400, "usd");
    let inv = with_step(&mut w, |s| {
        draft_invoice(s, &cus, None, "usd", vec![new_line(&p)], false)
    });
    with_step(&mut w, |s| finalize(s, &inv));
    assert!(!with_step(&mut w, |s| pay(s, &inv, Some(true))));
    let after_decline = latest!(w, Invoice, &inv);
    assert_eq!(
        (after_decline.status, after_decline.attempt_count),
        (InvStatus::Open, 1)
    );
    let payments: Vec<InvoicePayment> = w
        .keys()
        .filter(|k| k.ty == ObjectType::InvoicePayment)
        .filter_map(|k| state::<InvoicePayment>(w.latest(k).unwrap()).cloned())
        .collect();
    assert_eq!(payments.len(), 1);
    assert_eq!(payments[0].status, InpayStatus::Open);
    let intent = payments[0].payment_intent.clone();
    let first_charge = latest!(w, PaymentIntent, &intent).latest_charge.unwrap();
    assert_eq!(
        latest!(w, Charge, &first_charge).status,
        ChargeStatus::Failed
    );

    let from = w.events().len();
    assert!(with_step(&mut w, |s| pay(s, &inv, Some(false))));
    assert_eq!(
        event_names(&w, from),
        [
            "charge.succeeded",
            "payment_intent.succeeded",
            "invoice_payment.paid",
            "invoice.updated",
            "invoice.paid",
            "invoice.payment_succeeded",
        ]
    );
    let pi = latest!(w, PaymentIntent, &intent);
    assert_eq!(pi.status, PiStatus::Succeeded);
    let second_charge = pi.latest_charge.unwrap();
    assert_ne!(second_charge, first_charge);
    assert_eq!(latest!(w, Charge, &second_charge).payment_intent, intent);
    let paid = latest!(w, Invoice, &inv);
    assert_eq!((paid.status, paid.attempt_count), (InvStatus::Paid, 2));
    let payment = latest!(w, InvoicePayment, &payments[0].id);
    assert_eq!(
        (payment.status, payment.amount_paid),
        (InpayStatus::Paid, Some(800))
    );
    let count = w
        .keys()
        .filter(|k| k.ty == ObjectType::InvoicePayment)
        .count();
    assert_eq!(count, 1);
}

/// A deleted customer's draft stays a draft (A.3) and can still be finalized: the number
/// prefix, email and name come from the customer's last state. Its open invoice can be
/// voided or marked uncollectible (see the unit tests of `payable` for paying).
#[test]
fn a_deleted_customer_s_draft_is_finalized_from_its_last_state() {
    let mut w = world();
    let cus = customer(&mut w);
    let p = price(&mut w, 400, "usd");
    let prefix = latest!(w, Customer, &cus).invoice_prefix;
    let pending = item(&mut w, &cus, &p, 1);
    let drafts: Vec<String> = (0..3)
        .map(|_| {
            with_step(&mut w, |s| {
                draft_invoice(s, &cus, None, "usd", Vec::new(), false)
            })
        })
        .collect();
    // The customer changes after the drafts were made, then is deleted.
    run(
        &mut w,
        Flow::UpdateCustomer {
            id: cus.clone(),
            change: ductkit_stripe_world::CustomerChange {
                name: Some(Some("Jo Renamed".into())),
                email: Some(Some("renamed@example.com".into())),
                ..Default::default()
            },
        },
    )
    .unwrap();
    // Each draft bills the pending item's amount through a joined line, so it is not zero.
    with_step(&mut w, |s| {
        let item = s.get::<InvoiceItem>(&pending).unwrap().clone();
        for (i, d) in drafts.iter().enumerate() {
            let line = InvoiceLineItem {
                id: format!("il_test{i}"),
                invoice: d.clone(),
                amount: item.amount,
                currency: "usd".into(),
                description: None,
                quantity: 1,
                unit_amount: item.amount,
                price: item.price.clone(),
                subscription_item: None,
                invoice_item: Some(item.id.clone()),
                period_start: START,
                period_end: START,
            };
            s.create(line.id.clone(), line, Announce::ByParent);
            s.touch(
                ObjectType::Invoice,
                d,
                Announce::Events(&["invoice.updated"]),
            );
        }
    });
    run(&mut w, Flow::DeleteCustomer { id: cus.clone() }).unwrap();
    for d in &drafts {
        assert_eq!(latest!(w, Invoice, d).status, InvStatus::Draft);
        let finalized = with_step(&mut w, |s| finalize(s, d));
        assert_eq!(finalized, Finalized::Open);
    }
    for (n, d) in drafts.iter().enumerate() {
        let open = latest!(w, Invoice, d);
        assert_eq!(open.status, InvStatus::Open);
        assert_eq!(open.number, Some(format!("{prefix}-{:04}", n + 1)));
        assert_eq!(open.customer_email.as_deref(), Some("renamed@example.com"));
        assert_eq!(open.customer_name.as_deref(), Some("Jo Renamed"));
    }
    // Voided and marked uncollectible, though the customer is deleted.
    with_step(&mut w, |s| void(s, &drafts[0]));
    with_step(&mut w, |s| mark_uncollectible(s, &drafts[1]));
    assert_eq!(latest!(w, Invoice, &drafts[0]).status, InvStatus::Void);
    assert_eq!(
        latest!(w, Invoice, &drafts[1]).status,
        InvStatus::Uncollectible
    );
    // Paying it is a bug in the caller, which must check first: no card is attached.
    let third = drafts[2].clone();
    let attached = w
        .events()
        .iter()
        .filter(|e| e.ty == "payment_method.attached")
        .count();
    let paid = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        with_step(&mut w, |s| pay(s, &third, Some(false)))
    }));
    assert!(
        paid.is_err(),
        "paying a deleted customer's invoice must panic"
    );
    assert_eq!(
        w.events()
            .iter()
            .filter(|e| e.ty == "payment_method.attached")
            .count(),
        attached
    );
}

/// A draft's customer_name is its customer's current name (T.11) and its customer_email the
/// current email (the API reference; otherwise assumed); the mock sends no invoice event for
/// them (assumed: T.11 did not read it); finalizing freezes them.
#[test]
fn a_draft_follows_its_customer_until_finalized() {
    let mut w = world();
    let cus = customer(&mut w);
    let inv = with_step(&mut w, |s| {
        draft_invoice(s, &cus, None, "usd", Vec::new(), false)
    });
    let rename = |w: &mut World, name: &str| {
        run(
            w,
            Flow::UpdateCustomer {
                id: cus.clone(),
                change: ductkit_stripe_world::CustomerChange {
                    name: Some(Some(name.into())),
                    email: Some(Some(format!("{}@example.com", name.to_lowercase()))),
                    ..Default::default()
                },
            },
        )
        .unwrap();
    };
    let from = w.events().len();
    rename(&mut w, "Renamed");
    assert_eq!(event_names(&w, from), ["customer.updated"]);
    for v in ApiVersion::ALL {
        let body = rendered_at(&w, v, ObjectType::Invoice, &inv);
        assert_eq!(body["customer_name"], "Renamed", "{v:?}");
        assert_eq!(body["customer_email"], "renamed@example.com", "{v:?}");
    }
    // A read as of before the rename shows the old values: the same `as_of`.
    let before = w.view(w.platform().clone(), ApiVersion::Endive, w.truth_len() - 1);
    let Some(Found::Live(obj)) = before.find(ObjectType::Invoice, &inv) else {
        panic!("{inv} is live");
    };
    let old = render(&before, &obj, &ExpandTree::default());
    assert_ne!(old["customer_name"], "Renamed");
    with_step(&mut w, |s| finalize(s, &inv));
    rename(&mut w, "Later");
    let body = rendered(&w, ObjectType::Invoice, &inv);
    assert_eq!(body["customer_name"], "Renamed", "frozen at finalization");
    assert_eq!(body["customer_email"], "renamed@example.com");
}
