//! The payment flows (spec 8.4): a one-off payment, a refund, detaching a payment method,
//! and the fill-ins they queue. `create_intent` and `attempt_payment` are the primitives
//! the invoice and subscription flows share; they know nothing of one-off payments.
//!
//! Amounts are in the minor unit; no charge is above 99,999,999 (spec 8.4, value rules).

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Datelike};

use super::{Ev, Flow, FlowDecl, FlowError, Outcome, Request, Run, StepDecl};
use crate::id::new_id;
use crate::registry::ObjectType;
use crate::tags::{Claim, Tag};
use crate::tasks::TaskClass;
use crate::time::SimTime;
use crate::truth::Origin;
use crate::types::charge::{Charge, ChargeStatus};
use crate::types::customer::Customer;
use crate::types::payment_intent::{PaymentError, PaymentIntent, PiStatus};
use crate::types::payment_method::PaymentMethod;
use crate::types::refund::{Refund, RefundStatus};
use crate::write::{Announce, Evidence, Step, WhenOff};

/// The largest amount a charge may have, in the minor unit.
pub(crate) const MAX_AMOUNT: i64 = 99_999_999;

/// With the switch off, a payment attaches a card to its customer first, if it has none.
const ATTACHED: Ev = Ev::Opt("payment_method.attached");

/// One request (A.13, L.1: create and confirm in one call), modelled as two steps so that
/// `payment_intent.created`, rendered at the end of its step (D.2), shows the intent
/// `requires_payment_method`: the create, then the confirm, which carries the create's
/// request ID.
pub(crate) static ONE_OFF_PAYMENT: FlowDecl = FlowDecl {
    name: "one_off_payment",
    steps: &[
        StepDecl {
            name: "create",
            origin: Origin::Request,
            request: Request::Own,
            events: &[ATTACHED, Ev::One("payment_intent.created")],
            tag: Tag::Calibrated("A.13"),
            otherwise: &[],
        },
        StepDecl {
            name: "confirm (succeeded)",
            origin: Origin::Request,
            request: Request::SameAsPrevious,
            events: &[
                Ev::One("charge.succeeded"),
                Ev::One("payment_intent.succeeded"),
            ],
            tag: Tag::Calibrated("A.13"),
            otherwise: &[Outcome {
                name: "confirm (declined)",
                events: &[
                    Ev::One("charge.failed"),
                    Ev::One("payment_intent.payment_failed"),
                ],
                tag: Tag::Assumed(
                    "A.13 lists charge.failed, payment_intent.payment_failed, but its run \
                     declined no card; A.6 saw charge.failed before \
                     payment_intent.payment_failed in an invoice's payment",
                ),
            }],
        },
    ],
};

/// About a second later, `RefundFillIn`.
pub(crate) static REFUND: FlowDecl = FlowDecl {
    name: "refund",
    steps: &[StepDecl {
        name: "refund",
        origin: Origin::Request,
        request: Request::Own,
        events: &[Ev::One("refund.created"), Ev::One("charge.refunded")],
        tag: Tag::Calibrated("A.14"),
        otherwise: &[],
    }],
};

pub(crate) static DETACH_PAYMENT_METHOD: FlowDecl = FlowDecl {
    name: "detach_payment_method",
    steps: &[StepDecl {
        name: "detach",
        origin: Origin::Request,
        request: Request::Own,
        events: &[Ev::One("payment_method.detached")],
        tag: Tag::Calibrated("A.17"),
        otherwise: &[],
    }],
};

/// Queued about 3 s after a charge succeeds, as a fill-in.
pub(crate) static CHARGE_FILL_IN: FlowDecl = FlowDecl {
    name: "charge_fill_in",
    steps: &[StepDecl {
        name: "fill in the balance transaction",
        origin: Origin::Time,
        request: Request::Own,
        events: &[Ev::One("charge.updated")],
        tag: Tag::Calibrated("B.6"),
        otherwise: &[],
    }],
};

/// Queued about 1 s after a refund is created, as a fill-in.
pub(crate) static REFUND_FILL_IN: FlowDecl = FlowDecl {
    name: "refund_fill_in",
    steps: &[StepDecl {
        name: "fill in the network reference",
        origin: Origin::Time,
        request: Request::Own,
        events: &[Ev::One("refund.updated"), Ev::One("charge.refund.updated")],
        tag: Tag::Calibrated("A.14"),
        otherwise: &[],
    }],
};

/// The claims of these flows beyond their steps' event orders: what an event shows, and
/// the silent writes and what the switch does with them.
pub(crate) fn claims() -> Vec<Claim> {
    vec![
        Claim {
            area: "one_off_payment",
            what: "payment_intent.created shows the intent requires_payment_method, though \
                   create and confirm are one call",
            tag: Tag::Calibrated("A.13, L.1"),
        },
        Claim {
            area: "one_off_payment",
            what: "payment_intent.created shows the intent with no latest_charge",
            tag: Tag::Assumed("A.13 and L.1 recorded the status, not latest_charge"),
        },
        Claim {
            area: "one_off_payment",
            what: "the payment is two steps of one request, create then confirm, every event \
                   carrying its request ID",
            tag: Tag::Assumed(
                "a modelling device, not an observation: Stripe's one call is split so that \
                 payment_intent.created, rendered at the end of its step (D.2), shows the \
                 intent before its confirm; one request ID, as one call has",
            ),
        },
        Claim {
            area: "one_off_payment",
            what: "the card is created unattached, with no event (no payment_method.created \
                   exists)",
            tag: Tag::Calibrated("A.13, B.17"),
        },
        Claim {
            area: "one_off_payment",
            what: "with silent changes off, the payment has a customer and pays with its \
                   attached card, attaching one first, in the create step \
                   (payment_method.attached before payment_intent.created)",
            tag: Tag::Assumed(
                "spec 8.6 decides it by hand; the position follows A.4's expected order, \
                 which its run did not contradict",
            ),
        },
    ]
}

const PI_CREATED: Announce = Announce::Events(&["payment_intent.created"]);
const PI_SUCCEEDED: Announce = Announce::Events(&["payment_intent.succeeded"]);
const PI_FAILED: Announce = Announce::Events(&["payment_intent.payment_failed"]);
const CH_SUCCEEDED: Announce = Announce::Events(&["charge.succeeded"]);
const CH_FAILED: Announce = Announce::Events(&["charge.failed"]);
const CH_UPDATED: Announce = Announce::Events(&["charge.updated"]);
const CH_REFUNDED: Announce = Announce::Events(&["charge.refunded"]);
const RE_CREATED: Announce = Announce::Events(&["refund.created"]);
const RE_UPDATED: Announce = Announce::Events(&["refund.updated", "charge.refund.updated"]);
const PM_ATTACHED: Announce = Announce::Events(&["payment_method.attached"]);
const PM_DETACHED: Announce = Announce::Events(&["payment_method.detached"]);
/// A card created for a payment without being attached: no `payment_method.created`
/// exists (A.13, spec 8.6). With the switch off the flow attaches the card instead.
pub(crate) const PM_UNATTACHED: Announce = Announce::Silent {
    evidence: Evidence::NoEventType,
    when_off: WhenOff::ByHand,
};

/// How long after a charge succeeds its balance transaction is filled in (B.6).
const BALANCE_TRANSACTION_DELAY: Duration = Duration::from_secs(3);
/// How long after a refund is created its network reference arrives (A.14).
const REFUND_REFERENCE_DELAY: Duration = Duration::from_secs(1);
/// The chance that a refund with no amount refunds everything left.
const FULL_REFUND_PROBABILITY: f64 = 0.7;
const DECLINE_CODE: &str = "card_declined";
const DECLINE_MESSAGE: &str = "Your card was declined.";

/// One payment attempt: the charge it made and whether it succeeded.
pub(crate) struct Attempt {
    // No caller reads the charge yet: the invoice flows read only the outcome.
    #[expect(dead_code)]
    pub charge: String,
    pub succeeded: bool,
}

/// Creates a payment intent `requires_payment_method` (L.1), announced with
/// `payment_intent.created`; returns its ID.
pub(crate) fn create_intent(
    step: &mut Step,
    customer: Option<&str>,
    amount: i64,
    currency: &str,
    invoice: Option<&str>,
) -> String {
    let id = step.new_id(ObjectType::PaymentIntent);
    let intent = PaymentIntent {
        id: id.clone(),
        created: step.now(),
        customer: customer.map(str::to_owned),
        amount,
        currency: currency.to_owned(),
        status: PiStatus::RequiresPaymentMethod,
        payment_method: None,
        latest_charge: None,
        invoice: invoice.map(str::to_owned),
        last_payment_error: None,
        canceled_at: None,
        cancellation_reason: None,
        metadata: BTreeMap::new(),
    };
    step.create(id.clone(), intent, PI_CREATED);
    id
}

/// Ensures the customer has an attached card (creating and attaching one if not), creates a
/// charge on `intent`, and moves the intent to Succeeded or back to RequiresPaymentMethod.
/// `fail: None` draws from `payment_failure_probability`.
///
/// With `attach_card` the intent's customer pays with its attached card, attaching a new one
/// first (`payment_method.attached`) if it has none; without, a new card is created
/// unattached, silently, and the caller must have checked that silent changes are on. A
/// succeeded charge queues `ChargeFillIn` 3 s later (B.6). A declined one is `failed` with
/// `card_declined`, and the intent loses its payment method and names the card in
/// `last_payment_error` (A.6).
///
/// The caller must have checked that the intent's customer, if it has one, is live: a
/// deleted customer pays nothing (see `invoices::payable`).
///
/// Panics if the intent is not live and `requires_payment_method`, if `attach_card` is set
/// and the intent has no customer, or if its customer is not live.
pub(crate) fn attempt_payment(
    step: &mut Step,
    intent: &str,
    attach_card: bool,
    fail: Option<bool>,
) -> Attempt {
    let pi = step
        .get::<PaymentIntent>(intent)
        .unwrap_or_else(|| panic!("a payment attempt on {intent}, which is not live"))
        .clone();
    assert!(
        pi.status.can_become(PiStatus::Succeeded),
        "a payment attempt on {intent}, which is {:?}",
        pi.status
    );
    if let Some(customer) = &pi.customer {
        assert!(
            step.get::<Customer>(customer).is_some(),
            "a payment attempt on {intent}, whose customer {customer} is not live"
        );
    }
    let card = if attach_card {
        let customer = pi
            .customer
            .as_deref()
            .unwrap_or_else(|| panic!("attaching a card for {intent}, which has no customer"));
        ensure_attached_card(step, customer)
    } else {
        new_card(step, None, PM_UNATTACHED)
    };
    let failed = match fail {
        Some(fail) => fail,
        None => {
            let p = step.rates().payment_failure_probability;
            step.flow_rng("payment_outcome").chance(p)
        }
    };

    let charge = step.new_id(ObjectType::Charge);
    let ch = Charge {
        id: charge.clone(),
        created: step.now(),
        customer: pi.customer.clone(),
        payment_intent: pi.id.clone(),
        payment_method: card.clone(),
        amount: pi.amount,
        currency: pi.currency.clone(),
        status: if failed {
            ChargeStatus::Failed
        } else {
            ChargeStatus::Succeeded
        },
        failure_code: failed.then(|| DECLINE_CODE.to_owned()),
        failure_message: failed.then(|| DECLINE_MESSAGE.to_owned()),
        balance_transaction: None,
        invoice: pi.invoice.clone(),
        metadata: BTreeMap::new(),
    };
    step.create(
        charge.clone(),
        ch,
        if failed { CH_FAILED } else { CH_SUCCEEDED },
    );
    let latest = charge.clone();
    step.update::<PaymentIntent>(
        intent,
        |p| {
            p.latest_charge = Some(latest.clone());
            if failed {
                p.payment_method = None;
                p.last_payment_error = Some(PaymentError {
                    charge: latest,
                    payment_method: card,
                    code: DECLINE_CODE.to_owned(),
                    decline_code: Some("generic_decline".to_owned()),
                    message: DECLINE_MESSAGE.to_owned(),
                });
            } else {
                p.status = PiStatus::Succeeded;
                p.payment_method = Some(card);
                p.last_payment_error = None;
            }
        },
        if failed { PI_FAILED } else { PI_SUCCEEDED },
    );
    if !failed {
        step.queue(
            BALANCE_TRANSACTION_DELAY,
            TaskClass::FillIn,
            Flow::ChargeFillIn {
                charge: charge.clone(),
            },
        );
    }
    Attempt {
        charge,
        succeeded: !failed,
    }
}

/// The customer's attached card, attaching a new one (`payment_method.attached`) if it has
/// none.
///
/// Panics if the customer is not live: a deleted customer gets no card.
pub(crate) fn ensure_attached_card(step: &mut Step, customer: &str) -> String {
    assert!(
        step.get::<Customer>(customer).is_some(),
        "attaching a card to {customer}, which is not live"
    );
    match attached_card(step, customer) {
        Some(card) => card,
        None => new_card(step, Some(customer), PM_ATTACHED),
    }
}

/// The customer's attached card: the oldest, if it has several.
fn attached_card(step: &Step, customer: &str) -> Option<String> {
    step.all_by::<PaymentMethod>("customer", customer)
        .into_iter()
        .min_by_key(|pm| (pm.created, pm.id.clone()))
        .map(|pm| pm.id.clone())
}

/// A new Visa test card, written with `how`; returns its ID.
fn new_card(step: &mut Step, customer: Option<&str>, how: Announce) -> String {
    let id = step.new_id(ObjectType::PaymentMethod);
    let now = step.now();
    let card = PaymentMethod {
        id: id.clone(),
        created: now,
        customer: customer.map(str::to_owned),
        brand: "visa".to_owned(),
        last4: "4242".to_owned(),
        exp_month: 12,
        exp_year: year_of(now) + 3,
    };
    step.create(id.clone(), card, how);
    id
}

fn year_of(t: SimTime) -> u32 {
    DateTime::from_timestamp_millis(t.0)
        .expect("SimTime out of chrono range")
        .year() as u32
}

/// `Refused` unless `amount` is a positive amount a charge may have.
fn check_amount(amount: i64) -> Result<(), FlowError> {
    if amount <= 0 {
        return Err(FlowError::Refused("the amount must be positive"));
    }
    if amount > MAX_AMOUNT {
        return Err(FlowError::Refused("the amount is above 99,999,999"));
    }
    Ok(())
}

pub(crate) fn one_off_payment(
    run: &mut Run,
    customer: Option<String>,
    amount: i64,
    currency: String,
    fail: Option<bool>,
) -> Result<(), FlowError> {
    check_amount(amount)?;
    if let Some(id) = &customer {
        run.live::<Customer>(id)?;
    }
    // With the switch off, the card cannot be created silently: the payment has a customer
    // and pays with its attached card (spec 8.6).
    let attach = !run.silent_on();
    let customer = match customer {
        None if attach => {
            let ids = run.live_ids(ObjectType::Customer);
            if ids.is_empty() {
                return Err(FlowError::Refused(
                    "a payment needs a customer while silent changes are off",
                ));
            }
            Some(run.rng("one_off_payment/customer").pick(&ids).clone())
        }
        customer => customer,
    };
    // With the switch off the card is attached in the create step, before
    // `payment_intent.created` (see `claims`); the confirm then pays with it. With it
    // on, the confirm creates the card unattached and silently, as card details given with
    // a confirmation make one.
    let intent = run.step(1, |s| {
        if attach && let Some(customer) = &customer {
            ensure_attached_card(s, customer);
        }
        create_intent(s, customer.as_deref(), amount, &currency, None)
    });
    run.step(2, |s| attempt_payment(s, &intent, attach, fail));
    Ok(())
}

/// What is left to refund of `charge`: its amount less its refunds.
fn left_to_refund(run: &Run, charge: &Charge) -> i64 {
    let refunded: i64 = run
        .each::<Refund>()
        .filter(|r| r.charge == charge.id)
        .map(|r| r.amount)
        .sum();
    charge.amount - refunded
}

pub(crate) fn refund(run: &mut Run, charge: &str, amount: Option<i64>) -> Result<(), FlowError> {
    let ch = run.live::<Charge>(charge)?.clone();
    if ch.status != ChargeStatus::Succeeded {
        return Err(FlowError::Refused("the charge did not succeed"));
    }
    let left = left_to_refund(run, &ch);
    if left <= 0 {
        return Err(FlowError::Refused("nothing is left to refund"));
    }
    let amount = match amount {
        Some(a) if a <= 0 => return Err(FlowError::Refused("the amount must be positive")),
        Some(a) if a > left => {
            return Err(FlowError::Refused(
                "the amount is more than is left to refund",
            ));
        }
        Some(a) => a,
        None => {
            let rng = run.rng("refund/amount");
            if rng.chance(FULL_REFUND_PROBABILITY) {
                left
            } else {
                rng.range(1..=left as u64) as i64
            }
        }
    };
    let id = run.new_id(ObjectType::Refund);
    let refund = Refund {
        id: id.clone(),
        created: run.now(),
        charge: ch.id.clone(),
        payment_intent: ch.payment_intent.clone(),
        amount,
        currency: ch.currency.clone(),
        status: RefundStatus::Succeeded,
        reference: None,
        metadata: BTreeMap::new(),
    };
    run.step(1, |s| {
        s.create(id.clone(), refund, RE_CREATED);
        // What the charge shows as refunded is summed over its refunds (spec 6.1).
        s.touch(ObjectType::Charge, charge, CH_REFUNDED);
        s.queue(
            REFUND_REFERENCE_DELAY,
            TaskClass::FillIn,
            Flow::RefundFillIn { refund: id },
        );
    });
    Ok(())
}

pub(crate) fn detach_payment_method(run: &mut Run, id: &str) -> Result<(), FlowError> {
    if run.live::<PaymentMethod>(id)?.customer.is_none() {
        return Err(FlowError::Refused("the payment method is not attached"));
    }
    run.step(1, |s| {
        s.update::<PaymentMethod>(id, |pm| pm.customer = None, PM_DETACHED)
    });
    Ok(())
}

pub(crate) fn charge_fill_in(run: &mut Run, charge: &str) -> Result<(), FlowError> {
    let ch = run.live::<Charge>(charge)?;
    if ch.status != ChargeStatus::Succeeded {
        return Err(FlowError::Refused(
            "only a succeeded charge gets a balance transaction",
        ));
    }
    if ch.balance_transaction.is_some() {
        return Err(FlowError::Stale("the balance transaction is filled in"));
    }
    let txn = new_id(run.rng("ids/balance_transaction"), "txn_", 24);
    run.step(1, |s| {
        s.update::<Charge>(charge, |c| c.balance_transaction = Some(txn), CH_UPDATED)
    });
    Ok(())
}

pub(crate) fn refund_fill_in(run: &mut Run, refund: &str) -> Result<(), FlowError> {
    if run.live::<Refund>(refund)?.reference.is_some() {
        return Err(FlowError::Stale("the refund's reference is filled in"));
    }
    // An acquirer reference number: 23 digits.
    let rng = run.rng("refund/reference");
    let reference: String = (0..23)
        .map(|_| char::from(b'0' + rng.below(10) as u8))
        .collect();
    run.step(1, |s| {
        s.update::<Refund>(refund, |r| r.reference = Some(reference), RE_UPDATED)
    });
    Ok(())
}
