//! The payment flows (spec 8.4): one-off payment, refund, detaching a payment method, and
//! the fill-ins they queue.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::testing::{
    Charge, ChargeStatus, PaymentIntent, PaymentMethod, PiStatus, Refund, state,
};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, Announced, Entry, ExpandTree, Flow, FlowError, Found, ObjectKey,
    ObjectType, Origin, Rates, RngStreams, SimTime, World, WorldConfig, render,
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

fn run(w: &mut World, flow: Flow) -> Result<Vec<ObjectKey>, FlowError> {
    let scope = w.platform().clone();
    w.run(&scope, flow).map(|r| r.created)
}

/// The ID of the one object of type `ty` among `created`.
fn one(created: &[ObjectKey], ty: ObjectType) -> String {
    let ids: Vec<&ObjectKey> = created.iter().filter(|k| k.ty == ty).collect();
    assert_eq!(ids.len(), 1, "one {ty:?} created: {created:?}");
    ids[0].id.clone()
}

fn customer(w: &mut World) -> String {
    let created = run(
        w,
        Flow::CreateCustomer {
            email: None,
            name: Some("Jo".into()),
        },
    )
    .unwrap();
    one(&created, ObjectType::Customer)
}

fn pay(customer: Option<&str>, amount: i64, fail: Option<bool>) -> Flow {
    Flow::OneOffPayment {
        customer: customer.map(str::to_owned),
        amount,
        currency: "usd".into(),
        fail,
    }
}

/// Runs a succeeded one-off payment of `amount`; returns the charge's ID.
fn charge(w: &mut World, amount: i64) -> String {
    let created = run(w, pay(None, amount, Some(false))).unwrap();
    one(&created, ObjectType::Charge)
}

fn key(w: &World, ty: ObjectType, id: &str) -> ObjectKey {
    ObjectKey {
        scope: w.platform().clone(),
        ty,
        id: id.to_owned(),
    }
}

/// The latest state of the object of type `ty` with `id`, read with `of`.
fn latest_of<T: Clone>(w: &World, ty: ObjectType, id: &str, of: fn(&Entry) -> Option<&T>) -> T {
    let entry = w.latest(&key(w, ty, id)).expect("the object exists");
    of(entry).expect("of its type").clone()
}

/// `latest!(w, Charge, id)`: the charge's latest state.
macro_rules! latest {
    ($w:expr, $t:ident, $id:expr) => {
        latest_of(&$w, ObjectType::$t, $id, state::<$t>)
    };
}

fn event_names(w: &World, from: usize) -> Vec<&'static str> {
    w.events()[from..].iter().map(|e| e.ty).collect()
}

/// The object rendered at endive as of truth `seq`.
fn rendered(w: &World, ty: ObjectType, id: &str, seq: u64) -> Value {
    let view = w.view(w.platform().clone(), ApiVersion::Endive, seq);
    match view.find(ty, id) {
        Some(Found::Live(obj)) => render(&view, &obj, &ExpandTree::default()),
        _ => panic!("{id} is not live as of {seq}"),
    }
}

fn advance(w: &mut World, by: Duration) {
    let t = w.now().plus(by);
    w.advance_to(t).unwrap();
}

#[test]
fn charge_succeeded_shows_no_balance_transaction_until_the_fill_in() {
    let mut w = world();
    let scope = w.platform().clone();
    let paid = w.run(&scope, pay(None, 1999, Some(false))).unwrap();
    let ch = one(&paid.created, ObjectType::Charge);
    let succeeded = w
        .events()
        .iter()
        .find(|e| e.ty == "charge.succeeded")
        .unwrap()
        .clone();
    assert_eq!(
        rendered(&w, ObjectType::Charge, &ch, succeeded.seq)["balance_transaction"],
        Value::Null
    );
    assert_eq!(latest!(w, Charge, &ch).balance_transaction, None);

    // Not yet a moment before 3 s.
    advance(&mut w, 3 * SECOND - Duration::from_millis(1));
    assert_eq!(w.events().len(), 3);
    advance(&mut w, Duration::from_millis(1));
    assert_eq!(event_names(&w, 3), ["charge.updated"]);
    let txn = latest!(w, Charge, &ch)
        .balance_transaction
        .expect("filled in");
    assert!(txn.starts_with("txn_") && txn.len() == 4 + 24, "{txn}");
    let updated = &w.events()[3];
    assert_eq!(updated.created, START.plus(3 * SECOND));
    assert_eq!(updated.origin, Origin::Time);
    assert_eq!(updated.request_id, None);
    assert_eq!(
        rendered(&w, ObjectType::Charge, &ch, updated.seq)["balance_transaction"],
        txn.as_str()
    );
    // The fill-in is the next step of the payment's run, after its create and confirm.
    let entry = &w.entries(updated.seq - 1..updated.seq)[0];
    assert_eq!(entry.key, key(&w, ObjectType::Charge, &ch));
    assert_eq!(entry.cause.flow, "one_off_payment");
    assert_eq!(entry.cause.run, paid.run);
    assert_eq!(entry.cause.step, 3);
    assert_eq!(entry.cause.origin, Origin::Time);
    // Nothing more is queued.
    assert_eq!(w.next_due(), None);
}

#[test]
fn one_off_payment_does_not_attach_its_card() {
    let mut w = world();
    let cus = customer(&mut w);
    let from = w.events().len();
    let created = run(&mut w, pay(Some(&cus), 2500, Some(false))).unwrap();
    assert_eq!(
        event_names(&w, from),
        [
            "payment_intent.created",
            "charge.succeeded",
            "payment_intent.succeeded"
        ]
    );
    let pm = one(&created, ObjectType::PaymentMethod);
    let pi = one(&created, ObjectType::PaymentIntent);
    let ch = one(&created, ObjectType::Charge);
    let card = latest!(w, PaymentMethod, &pm);
    assert_eq!(card.customer, None);
    // The card's creation is silent.
    let entry = w.latest(&key(&w, ObjectType::PaymentMethod, &pm)).unwrap();
    assert_eq!(entry.announced, Announced::Silent);
    let intent = latest!(w, PaymentIntent, &pi);
    assert_eq!(intent.status, PiStatus::Succeeded);
    assert_eq!(intent.customer.as_deref(), Some(cus.as_str()));
    assert_eq!(intent.payment_method.as_deref(), Some(pm.as_str()));
    assert_eq!(intent.latest_charge.as_deref(), Some(ch.as_str()));
    assert_eq!(intent.last_payment_error, None);
    let c = latest!(w, Charge, &ch);
    assert_eq!(c.status, ChargeStatus::Succeeded);
    assert_eq!(c.customer.as_deref(), Some(cus.as_str()));
    assert_eq!(c.payment_method, pm);
    assert_eq!(c.amount, 2500);
    // A second payment creates another card, still unattached.
    let again = run(&mut w, pay(Some(&cus), 100, Some(false))).unwrap();
    assert_ne!(one(&again, ObjectType::PaymentMethod), pm);
    assert!(!w.events().iter().any(|e| e.ty == "payment_method.attached"));
}

#[test]
fn with_silent_off_it_attaches_and_announces() {
    let mut w = world_with(false);
    // With no customer to pay for, a payment is refused.
    assert_eq!(
        run(&mut w, pay(None, 100, Some(false))),
        Err(FlowError::Refused(
            "a payment needs a customer while silent changes are off"
        ))
    );
    assert_eq!(w.truth_len(), 0);
    let cus = customer(&mut w);
    let from = w.events().len();
    let first_seq = w.truth_len();
    // No customer named: one is drawn.
    let created = run(&mut w, pay(None, 2500, Some(false))).unwrap();
    assert_eq!(
        event_names(&w, from),
        [
            "payment_method.attached",
            "payment_intent.created",
            "charge.succeeded",
            "payment_intent.succeeded"
        ]
    );
    let pm = one(&created, ObjectType::PaymentMethod);
    let card = latest!(w, PaymentMethod, &pm);
    assert_eq!(card.customer.as_deref(), Some(cus.as_str()));
    let pi = one(&created, ObjectType::PaymentIntent);
    let intent = latest!(w, PaymentIntent, &pi);
    assert_eq!(intent.customer.as_deref(), Some(cus.as_str()));
    // Every write is announced.
    for e in w.entries(first_seq..w.truth_len()) {
        assert!(
            matches!(&e.announced, Announced::Events(o) if !o.is_empty()),
            "{:?} is not announced",
            e.key
        );
    }
    // The next payment uses the attached card and attaches nothing.
    let from = w.events().len();
    let again = run(&mut w, pay(Some(&cus), 700, Some(true))).unwrap();
    assert_eq!(
        event_names(&w, from),
        [
            "payment_intent.created",
            "charge.failed",
            "payment_intent.payment_failed"
        ]
    );
    assert!(again.iter().all(|k| k.ty != ObjectType::PaymentMethod));
    let ch = one(&again, ObjectType::Charge);
    assert_eq!(latest!(w, Charge, &ch).payment_method, pm);
}

#[test]
fn failed_attempt_resets_the_intent() {
    let mut w = world();
    let cus = customer(&mut w);
    let from = w.events().len();
    let created = run(&mut w, pay(Some(&cus), 4200, Some(true))).unwrap();
    assert_eq!(
        event_names(&w, from),
        [
            "payment_intent.created",
            "charge.failed",
            "payment_intent.payment_failed"
        ]
    );
    let (pm, pi, ch) = (
        one(&created, ObjectType::PaymentMethod),
        one(&created, ObjectType::PaymentIntent),
        one(&created, ObjectType::Charge),
    );
    let c = latest!(w, Charge, &ch);
    assert_eq!(c.status, ChargeStatus::Failed);
    assert_eq!(c.failure_code.as_deref(), Some("card_declined"));
    assert!(c.failure_message.is_some());
    let intent = latest!(w, PaymentIntent, &pi);
    assert_eq!(intent.status, PiStatus::RequiresPaymentMethod);
    assert_eq!(intent.payment_method, None);
    assert_eq!(intent.latest_charge.as_deref(), Some(ch.as_str()));
    let error = intent.last_payment_error.expect("the decline is recorded");
    assert_eq!(error.payment_method, pm);
    assert_eq!(error.charge, ch);
    assert_eq!(error.code, "card_declined");
    // A failed charge gets no balance transaction: nothing is queued.
    assert_eq!(w.next_due(), None);
    advance(&mut w, 10 * SECOND);
    assert_eq!(w.events().len(), from + 3);
    // It cannot be refunded.
    assert_eq!(
        run(
            &mut w,
            Flow::Refund {
                charge: ch,
                amount: None
            }
        ),
        Err(FlowError::Refused("the charge did not succeed"))
    );
}

/// The refunds of `ch`.
fn refunds_of(w: &World, ch: &str) -> Vec<Refund> {
    w.keys()
        .filter(|k| k.ty == ObjectType::Refund)
        .map(|k| state::<Refund>(w.latest(k).unwrap()).unwrap().clone())
        .filter(|r| r.charge == ch)
        .collect()
}

fn refund(charge: &str, amount: Option<i64>) -> Flow {
    Flow::Refund {
        charge: charge.to_owned(),
        amount,
    }
}

#[test]
fn refund_cannot_exceed_what_is_left() {
    let mut w = world();
    let ch = charge(&mut w, 1000);
    run(&mut w, refund(&ch, Some(600))).unwrap();
    let before = w.truth_len();
    assert_eq!(
        run(&mut w, refund(&ch, Some(500))),
        Err(FlowError::Refused(
            "the amount is more than is left to refund"
        ))
    );
    for bad in [0, -5] {
        assert_eq!(
            run(&mut w, refund(&ch, Some(bad))),
            Err(FlowError::Refused("the amount must be positive"))
        );
    }
    assert_eq!(w.truth_len(), before);
    run(&mut w, refund(&ch, Some(400))).unwrap();
    for amount in [None, Some(1)] {
        assert_eq!(
            run(&mut w, refund(&ch, amount)),
            Err(FlowError::Refused("nothing is left to refund"))
        );
    }
    assert_eq!(
        run(&mut w, refund("ch_nope", None)),
        Err(FlowError::NoSuchObject(key(
            &w,
            ObjectType::Charge,
            "ch_nope"
        )))
    );
}

#[test]
fn partial_refunds_add_up() {
    let mut w = world();
    let ch = charge(&mut w, 1000);
    advance(&mut w, 10 * SECOND);
    for amount in [300, 700] {
        let from = w.events().len();
        let created = run(&mut w, refund(&ch, Some(amount))).unwrap();
        let re = one(&created, ObjectType::Refund);
        assert_eq!(event_names(&w, from), ["refund.created", "charge.refunded"]);
        let r = latest!(w, Refund, &re);
        assert_eq!((r.amount, r.reference.clone()), (amount, None));
        // About a second later the network's reference arrives.
        advance(&mut w, SECOND);
        assert_eq!(
            event_names(&w, from + 2),
            ["refund.updated", "charge.refund.updated"]
        );
        let reference = latest!(w, Refund, &re).reference;
        assert!(reference.is_some());
        let fill = &w.events()[from + 2];
        let entry = &w.entries(fill.seq - 1..fill.seq)[0];
        assert_eq!(entry.cause.flow, "refund");
        assert_eq!(entry.cause.step, 2);
        assert_eq!(entry.cause.origin, Origin::Time);
    }
    let body = rendered(&w, ObjectType::Charge, &ch, w.truth_len());
    assert_eq!(body["amount_refunded"], 1000);
    assert_eq!(body["refunded"], true);
    let amounts: Vec<i64> = refunds_of(&w, &ch).iter().map(|r| r.amount).collect();
    assert_eq!(amounts.iter().sum::<i64>(), 1000);
}

#[test]
fn a_refund_with_no_amount_refunds_all_or_part_of_what_is_left() {
    let mut full = 0;
    for seed in 0..40 {
        let mut w = World::new(WorldConfig {
            seed,
            ..config(true)
        });
        let ch = charge(&mut w, 1000);
        run(&mut w, refund(&ch, Some(200))).unwrap();
        let re = one(&run(&mut w, refund(&ch, None)).unwrap(), ObjectType::Refund);
        let amount = latest!(w, Refund, &re).amount;
        assert!((1..=800).contains(&amount), "{amount}");
        if amount == 800 {
            full += 1;
        }
    }
    // Everything left with probability 0.7.
    assert!((18..=38).contains(&full), "{full} of 40 refunded in full");
}

#[test]
fn amount_above_the_maximum_is_refused() {
    let mut w = world();
    for bad in [100_000_000, 0, -1] {
        assert!(
            matches!(
                run(&mut w, pay(None, bad, Some(false))),
                Err(FlowError::Refused(_))
            ),
            "{bad}"
        );
    }
    assert_eq!(
        run(&mut w, pay(None, 100_000_000, None)),
        Err(FlowError::Refused("the amount is above 99,999,999"))
    );
    assert_eq!(w.truth_len(), 0);
    assert!(w.events().is_empty());
    let ch = charge(&mut w, 99_999_999);
    assert_eq!(latest!(w, Charge, &ch).amount, 99_999_999);
    // A customer that does not exist, or is deleted, is refused before any write.
    let before = w.truth_len();
    assert!(matches!(
        run(&mut w, pay(Some("cus_nope"), 100, None)),
        Err(FlowError::NoSuchObject(_))
    ));
    let cus = customer(&mut w);
    run(&mut w, Flow::DeleteCustomer { id: cus.clone() }).unwrap();
    assert!(matches!(
        run(&mut w, pay(Some(&cus), 100, None)),
        Err(FlowError::Deleted(_))
    ));
    assert_eq!(w.truth_len(), before + 2);
}

#[test]
fn detach_clears_the_customer_and_announces_it() {
    let mut w = world_with(false);
    let cus = customer(&mut w);
    let created = run(&mut w, pay(Some(&cus), 500, Some(false))).unwrap();
    let pm = one(&created, ObjectType::PaymentMethod);
    let from = w.events().len();
    run(&mut w, Flow::DetachPaymentMethod { id: pm.clone() }).unwrap();
    assert_eq!(event_names(&w, from), ["payment_method.detached"]);
    let card = latest!(w, PaymentMethod, &pm);
    assert_eq!(card.customer, None);
    assert_eq!(
        run(&mut w, Flow::DetachPaymentMethod { id: pm }),
        Err(FlowError::Refused("the payment method is not attached"))
    );
    // The next payment attaches a new card.
    let from = w.events().len();
    run(&mut w, pay(Some(&cus), 500, Some(false))).unwrap();
    assert_eq!(event_names(&w, from)[0], "payment_method.attached");
}

#[test]
fn a_payment_draws_its_outcome_from_the_failure_probability() {
    let outcomes = |p: f64| {
        let mut w = World::new(WorldConfig {
            rates: Rates {
                payment_failure_probability: p,
                ..Rates::default()
            },
            ..config(true)
        });
        (0..50)
            .map(|_| {
                let created = run(&mut w, pay(None, 100, None)).unwrap();
                let ch = one(&created, ObjectType::Charge);
                latest!(w, Charge, &ch).status == ChargeStatus::Failed
            })
            .filter(|&failed| failed)
            .count()
    };
    assert_eq!(outcomes(0.0), 0);
    assert_eq!(outcomes(1.0), 50);
    let some = outcomes(0.5);
    assert!((10..=40).contains(&some), "{some} of 50 failed");
}

#[test]
fn continuations_cannot_be_run_directly() {
    let mut w = world();
    let ch = charge(&mut w, 1000);
    let before = (w.truth_len(), w.events().len());
    assert_eq!(
        run(&mut w, Flow::ChargeFillIn { charge: ch.clone() }),
        Err(FlowError::Continuation("charge_fill_in"))
    );
    let re = one(
        &run(&mut w, refund(&ch, Some(10))).unwrap(),
        ObjectType::Refund,
    );
    let before = (before.0 + 2, before.1 + 2);
    assert_eq!(
        run(&mut w, Flow::RefundFillIn { refund: re }),
        Err(FlowError::Continuation("refund_fill_in"))
    );
    assert_eq!((w.truth_len(), w.events().len()), before);
}

/// A payment is one request (A.13, L.1) modelled as two steps at one instant: the create,
/// whose `payment_intent.created` shows the intent before it is confirmed, then the
/// confirm. Every event carries the one request ID.
#[test]
fn a_payment_is_created_then_confirmed() {
    let mut w = world();
    let scope = w.platform().clone();
    let paid = w.run(&scope, pay(None, 1999, Some(false))).unwrap();
    let pi = one(&paid.created, ObjectType::PaymentIntent);
    let events = w.events().to_vec();
    let steps: Vec<(&str, u32)> = events
        .iter()
        .map(|e| {
            let seq = e.write_seq.unwrap();
            (e.ty, w.entries(seq - 1..seq)[0].cause.step)
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("payment_intent.created", 1),
            ("charge.succeeded", 2),
            ("payment_intent.succeeded", 2)
        ]
    );
    assert!(events.iter().all(|e| e.created == START));
    let created = rendered(&w, ObjectType::PaymentIntent, &pi, events[0].seq);
    assert_eq!(created["status"], "requires_payment_method");
    assert_eq!(created["latest_charge"], Value::Null);
    let succeeded = rendered(&w, ObjectType::PaymentIntent, &pi, events[2].seq);
    assert_eq!(succeeded["status"], "succeeded");
    let request = events[0].request_id.clone().unwrap();
    assert!(request.starts_with("req_"), "{request}");
    for e in &events {
        assert_eq!(e.request_id.as_deref(), Some(request.as_str()), "{}", e.ty);
    }
    // The run's request ID is the one a one-step run would have: the next run's differs.
    run(&mut w, pay(None, 100, Some(true))).unwrap();
    let next = w.events()[3].request_id.clone().unwrap();
    assert_ne!(next, request);
    assert!(
        w.events()[3..]
            .iter()
            .all(|e| e.request_id.as_deref() == Some(next.as_str()))
    );
    // With the switch off, the card is attached in the create step.
    let mut w = world_with(false);
    let cus = customer(&mut w);
    let from = w.events().len();
    run(&mut w, pay(Some(&cus), 100, Some(false))).unwrap();
    let steps: Vec<(&str, u32)> = w.events()[from..]
        .iter()
        .map(|e| {
            let seq = e.write_seq.unwrap();
            (e.ty, w.entries(seq - 1..seq)[0].cause.step)
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("payment_method.attached", 1),
            ("payment_intent.created", 1),
            ("charge.succeeded", 2),
            ("payment_intent.succeeded", 2)
        ]
    );
}

/// A payment's outcome is drawn from the stream of the flow that pays,
/// `"{scope}/one_off_payment/payment_outcome"`: another flow's payments draw from their own,
/// so turning their lane on leaves the one-off payments' outcomes as they were.
#[test]
fn payment_outcomes_draw_from_the_paying_flow_s_own_stream() {
    let p = 0.5;
    let mut w = World::new(WorldConfig {
        rates: Rates {
            payment_failure_probability: p,
            ..Rates::default()
        },
        ..config(true)
    });
    let stream = format!("{}/one_off_payment/payment_outcome", w.platform().as_str());
    let mut expected = RngStreams::new(7).stream(&stream);
    for _ in 0..30 {
        let created = run(&mut w, pay(None, 100, None)).unwrap();
        let ch = one(&created, ObjectType::Charge);
        let failed = latest!(w, Charge, &ch).status == ChargeStatus::Failed;
        assert_eq!(failed, expected.chance(p));
    }
}
