//! Checkout (spec 8.4, calibration A.15): a hosted card session for an existing customer,
//! opened with no event, then, 1 to 30 minutes later, completed (payment mode: the one-off
//! payment's sequence; subscription mode: the subscription start's; then
//! `checkout.session.completed`), or expired at `expires_at`, 24 hours after it opened.
//!
//! The open step decides everything the session is: its mode, its line items (and so
//! `amount_total` and `currency`), its ID, `created` and `expires_at`, and whether it will
//! complete. It queues one task, `CompleteCheckout` or `ExpireCheckout`, which carries the
//! open session whole. With silent changes on, the open step also writes the session,
//! silently (no `checkout.session.created` exists). With them off it writes nothing: the
//! session is first written by the task's step, already complete or expired, announced by
//! that step's `checkout.session.*` event, and the same in every field as it is with the
//! switch on, because both write the session the task carries.
//!
//! A session never both completes and expires: only one task is queued per session, and a
//! completion that can no longer happen queues the expiry in its place. A task decides
//! before its first write: a session already complete or expired makes it `Stale`.

use std::time::Duration;

use super::payments::{MAX_AMOUNT, attempt_payment, create_intent, ensure_attached_card};
use super::subscriptions::{NewSubscription, check_currency, check_items, start_in};
use super::{Ev, Flow, FlowDecl, FlowError, Request, Run, StepDecl};
use crate::id::new_id;
use crate::registry::ObjectType;
use crate::tags::{Claim, Tag};
use crate::tasks::TaskClass;
use crate::time::until;
use crate::truth::Origin;
use crate::types::checkout_session::{
    CheckoutLine, CheckoutMode, CheckoutSession, CsPaymentStatus, CsStatus, CustomerDetails,
};
use crate::types::customer::Customer;
use crate::types::price::Price;
use crate::types::product::Product;
use crate::write::{Announce, Evidence, Step, WhenOff};

/// The ID prefix of a session's line item (an `item`).
const LINE_ITEM_PREFIX: &str = "li_";
/// How long a session stays open (A.15).
const EXPIRES_AFTER: Duration = Duration::from_secs(24 * 3600);
/// The chance that a session's customer pays.
const COMPLETES_PROBABILITY: f64 = 0.7;
/// The chance that a drawn session is in subscription mode (it needs an active recurring
/// price).
const SUBSCRIPTION_PROBABILITY: f64 = 0.3;
/// The time from opening to paying, in seconds: uniform from 1 to 30 minutes.
const TIME_TO_PAY: std::ops::RangeInclusive<u64> = 60..=1800;

/// A card attached to the customer: in payment mode only with the switch off (as
/// `one_off_payment`); in subscription mode when the customer has no attached card yet
/// (the subscription start pays with the customer's attached card, attaching one first).
const ATTACHED: Ev = Ev::Opt("payment_method.attached");
/// The customer's currency, set by the first invoice it has (see `invoices::draft_invoice_as`).
const CURRENCY_SET: Ev = Ev::Opt("customer.updated");

/// B.12, A.15: opening a session sends no event and creates no payment intent.
pub(crate) static CHECKOUT: FlowDecl = FlowDecl {
    name: "checkout",
    steps: &[StepDecl {
        name: "open",
        origin: Origin::Request,
        request: Request::Own,
        events: &[],
        tag: Tag::Calibrated("A.15"),
        otherwise: &[],
    }],
};

/// Queued by `checkout`, 1 to 30 minutes after it opened. Payment mode is two steps, as
/// `one_off_payment` is (A.13, L.1), so that `payment_intent.created` shows the intent
/// `requires_payment_method`, as the A.15 log saw it. Subscription mode is one step, the
/// subscription start's writes, its events declared in the order the A.15 log saw them
/// (a step's events are sorted into its declared order, whatever the write order).
pub(crate) static COMPLETE_CHECKOUT: FlowDecl = FlowDecl {
    name: "complete_checkout",
    steps: &[
        StepDecl {
            name: "pay (intent created)",
            origin: Origin::Time,
            request: Request::Own,
            // `payment_method.attached` only with silent changes off (see the claims).
            events: &[ATTACHED, Ev::One("payment_intent.created")],
            tag: Tag::Calibrated("A.15"),
            otherwise: &[],
        },
        StepDecl {
            name: "complete (payment)",
            origin: Origin::Time,
            request: Request::Own,
            events: &[
                Ev::One("charge.succeeded"),
                Ev::One("payment_intent.succeeded"),
                Ev::One("checkout.session.completed"),
            ],
            tag: Tag::Calibrated("A.15"),
            otherwise: &[],
        },
        StepDecl {
            name: "complete (subscription)",
            origin: Origin::Time,
            request: Request::Own,
            events: &[
                Ev::One("payment_intent.created"),
                Ev::One("charge.succeeded"),
                ATTACHED,
                Ev::One("payment_intent.succeeded"),
                CURRENCY_SET,
                Ev::One("invoice.created"),
                Ev::One("invoice.finalized"),
                Ev::One("invoice.paid"),
                Ev::One("invoice.payment_succeeded"),
                Ev::One("customer.subscription.created"),
                Ev::One("checkout.session.completed"),
                Ev::One("invoice_payment.paid"),
            ],
            tag: Tag::Calibrated("A.15"),
            otherwise: &[],
        },
        StepDecl {
            name: "cannot complete",
            origin: Origin::Time,
            request: Request::Own,
            events: &[],
            tag: Tag::Assumed(
                "no session whose customer was deleted, or whose price was archived, while \
                 it was open was completed: the mock lets it expire at expires_at, buying \
                 nothing",
            ),
            otherwise: &[],
        },
    ],
};

/// Queued by `checkout` at `expires_at`, or by a completion that cannot happen.
pub(crate) static EXPIRE_CHECKOUT: FlowDecl = FlowDecl {
    name: "expire_checkout",
    steps: &[StepDecl {
        name: "expire",
        origin: Origin::Time,
        request: Request::Own,
        events: &[Ev::One("checkout.session.expired")],
        tag: Tag::Calibrated("A.15"),
        otherwise: &[],
    }],
};

/// The claims of these flows beyond their steps' event orders. "The A.15 log" is
/// `docs/stripe-mock-calibration-log.md`'s A.15 entries.
pub(crate) fn claims() -> Vec<Claim> {
    vec![
        Claim {
            area: "checkout",
            what: "opening a session sends no event and creates no payment intent \
                   (payment_intent null while open); expires_at is 24 hours after created",
            tag: Tag::Calibrated("A.15, B.12"),
        },
        Claim {
            area: "checkout",
            what: "an open session has status open, payment_status unpaid and its hosted \
                   page's url",
            tag: Tag::Assumed("the A.15 log does not record an open session's fields"),
        },
        Claim {
            area: "checkout",
            what: "in payment mode payment_intent.created shows the intent \
                   requires_payment_method; charge.updated follows about 3 s after \
                   checkout.session.completed; the card is not attached to the customer and \
                   there is no invoice",
            tag: Tag::Calibrated("A.15"),
        },
        Claim {
            area: "checkout",
            what: "payment mode is modelled as two steps, the intent's creation and the \
                   payment, as one_off_payment is",
            tag: Tag::Assumed(
                "a modelling device (A.13, L.1) for the status the A.15 log saw; the log \
                 does not say how many requests Checkout made",
            ),
        },
        Claim {
            area: "checkout",
            what: "in subscription mode the invoice events already show the invoice paid and \
                   customer.subscription.created shows the subscription active; the card is \
                   attached and becomes the subscription's default_payment_method; the \
                   customer's own default is unchanged",
            tag: Tag::Calibrated("A.15"),
        },
        Claim {
            area: "checkout",
            what: "in subscription mode invoice_payment.paid is sent in the completing step, \
                   after checkout.session.completed",
            tag: Tag::Assumed(
                "known deviation: the A.15 log saw it about 20 s after the rest; the delay is not \
                 modelled",
            ),
        },
        Claim {
            area: "checkout",
            what: "in subscription mode payment_method.attached is sent only when the \
                   customer had no attached card: one it has is reused, not attached again",
            tag: Tag::Assumed(
                "the A.15 log's customer had no card; the subscription start reuses an \
                 attached card (A.4)",
            ),
        },
        Claim {
            area: "checkout",
            what: "in subscription mode customer.updated is sent, before invoice.created, \
                   only when the first invoice sets the customer's currency",
            tag: Tag::Assumed(
                "the A.15 log's sequence has no customer.updated: its customer showed no \
                 change; a currency set is announced as for any first invoice (A.4)",
            ),
        },
        Claim {
            area: "checkout",
            what: "a completed session is complete and paid, url null; payment mode links \
                   payment_intent, subscription mode links subscription and invoice with \
                   payment_intent null",
            tag: Tag::Calibrated("A.15, L.5"),
        },
        Claim {
            area: "checkout",
            what: "a completed session's customer_details are filled from its customer",
            tag: Tag::Calibrated("L.5"),
        },
        Claim {
            area: "checkout",
            what: "a completed session's customer_details hold the customer's email, name and \
                   address",
            tag: Tag::Assumed(
                "the L.5 log records customer_details filled from the customer, not which fields",
            ),
        },
        Claim {
            area: "checkout",
            what: "in subscription mode, as for every succeeded charge, charge.updated fills in \
                   the charge's balance_transaction about 3 s later",
            tag: Tag::Assumed(
                "known deviation: the A.15 log saw no charge.updated for a Checkout \
                 subscription's charge a minute or so after payment (B.6 saw one after every \
                 other charge); the mock fills in every succeeded charge alike",
            ),
        },
        Claim {
            area: "checkout",
            what: "with silent changes off, a session is listed by when it is first written \
                   (its completion or expiry), not by its created, which keeps the opening \
                   time: list order and created[...] filters use the time it was written, so \
                   it lists among objects created after it and a consumer that keeps the \
                   newest created it has seen can pass it by",
            tag: Tag::Assumed(
                "the mock's own consequence of spec 8.6; on Stripe a session is written when \
                 it opens",
            ),
        },
        Claim {
            area: "checkout",
            what: "expiring sends checkout.session.expired only, and the session's url is \
                   then null",
            tag: Tag::Calibrated("A.15"),
        },
        Claim {
            area: "checkout",
            what: "an unpaid session expires at expires_at, with status expired and \
                   payment_status unpaid",
            tag: Tag::Assumed(
                "the A.15 log expired its session through the API and recorded the event \
                 and url only",
            ),
        },
        Claim {
            area: "checkout",
            what: "neither a payment-mode session's payment nor a Checkout subscription's \
                   first invoice takes the customer's pending invoice items",
            tag: Tag::Calibrated("A.15, K.10"),
        },
        Claim {
            area: "checkout",
            what: "in payment mode the card is created silently, as a one-off payment's",
            tag: Tag::Assumed("the A.15 log recorded no event for the card; as one_off_payment"),
        },
        Claim {
            area: "checkout",
            what: "a completing customer's card is never declined: a decline in Checkout \
                   leaves the session open on its page, which the mock does not model, so the \
                   payment's outcome is not drawn (the session's own draw decides whether it \
                   is paid)",
            tag: Tag::Assumed("A.15 recorded paid sessions only"),
        },
        Claim {
            area: "checkout",
            what: "with silent changes off, the open session is not written; it is first \
                   written complete or expired by its completing or expiring step, announced \
                   by checkout.session.completed or .expired, with the ID, created and \
                   contents it has with the switch on; a payment-mode completion then pays \
                   with the customer's attached card, attaching one first in its first step \
                   (payment_method.attached, which A.15 did not see with the switch on)",
            tag: Tag::Assumed(
                "spec 8.6 decides silent writes by hand; no checkout.session.created exists",
            ),
        },
        Claim {
            area: "checkout",
            what: "a session whose customer was deleted, or one of whose prices was archived, \
                   deleted or changed in amount, or whose total would exceed 99,999,999, \
                   cannot complete: when its customer would have paid, nothing is bought, and \
                   it expires at expires_at",
            tag: Tag::Assumed("not observed"),
        },
        Claim {
            area: "checkout",
            what: "a session never both completes and expires: its one queued task decides; \
                   a completion run late (activity was off past expires_at) still completes",
            tag: Tag::Assumed("not observed"),
        },
        Claim {
            area: "checkout",
            what: "a session sells one line, of an active price with a positive unit amount \
                   (one-time in payment mode, recurring in subscription mode), of a quantity \
                   from 1 to 5, lowered to keep the total within 99,999,999; so no session \
                   has a zero total",
            tag: Tag::Assumed(
                "a modelling choice: the A.15 log's zero-total session read paid, with no \
                 payment intent and no invoice, and announced customer.discount.created; the \
                 mock does not sell one",
            ),
        },
    ]
}

/// The open session: no event exists for its creation (spec 8.6). With the switch off, the
/// flow does not write it (see the module's notes).
pub(crate) const OPENED: Announce = Announce::Silent {
    evidence: Evidence::NoEventType,
    when_off: WhenOff::ByHand,
};
const COMPLETED: Announce = Announce::Events(&["checkout.session.completed"]);
const EXPIRED: Announce = Announce::Events(&["checkout.session.expired"]);

/// Whether a session may sell `p`, in either mode: active, with a positive unit amount a
/// line of quantity 1 keeps within the maximum.
fn sellable(p: &Price) -> bool {
    p.active && p.unit_amount > 0 && p.unit_amount <= MAX_AMOUNT
}

/// Opens a session for `customer`. Every refusal is decided before anything is drawn: the
/// customer must be live, there must be something to sell, subscription mode (named) needs
/// an active recurring price, and payment mode (named) an active one-time price. Then, each
/// from a stream of its own: the mode (when not named, and only when both modes can sell;
/// otherwise the one that can), the line, whether the customer pays (when not named) and
/// when.
pub(crate) fn checkout(
    run: &mut Run,
    customer: &str,
    mode: Option<CheckoutMode>,
    completes: Option<bool>,
) -> Result<(), FlowError> {
    run.live::<Customer>(customer)?;
    let prices = |run: &Run, recurring: bool| -> Vec<Price> {
        run.all::<Price>()
            .into_iter()
            .filter(|p| sellable(p) && p.recurring.is_some() == recurring)
            .cloned()
            .collect()
    };
    let recurring = prices(run, true);
    let one_time = prices(run, false);
    match mode {
        None if recurring.is_empty() && one_time.is_empty() => {
            return Err(FlowError::Refused("a session needs an active price"));
        }
        Some(CheckoutMode::Subscription) if recurring.is_empty() => {
            return Err(FlowError::Refused(
                "subscription mode needs an active recurring price",
            ));
        }
        Some(CheckoutMode::Payment) if one_time.is_empty() => {
            return Err(FlowError::Refused(
                "payment mode needs an active one-time price",
            ));
        }
        _ => {}
    }
    let mode = match mode {
        Some(mode) => mode,
        None if recurring.is_empty() => CheckoutMode::Payment,
        None if one_time.is_empty() => CheckoutMode::Subscription,
        None if run.rng("checkout/mode").chance(SUBSCRIPTION_PROBABILITY) => {
            CheckoutMode::Subscription
        }
        None => CheckoutMode::Payment,
    };
    let candidates = match mode {
        CheckoutMode::Payment => one_time,
        CheckoutMode::Subscription => recurring,
    };
    debug_assert!(!candidates.is_empty(), "every refusal is decided first");
    let rng = run.rng("checkout/line");
    let price = rng.pick(&candidates).clone();
    let wanted = rng.range(1..=5);
    let quantity = wanted.min((MAX_AMOUNT / price.unit_amount) as u64) as u32;
    let completes = match completes {
        Some(c) => c,
        None => run.rng("checkout/completes").chance(COMPLETES_PROBABILITY),
    };
    let pays_after = Duration::from_secs(run.rng("checkout/time_to_pay").range(TIME_TO_PAY));
    let id = run.new_id(ObjectType::CheckoutSession);
    // The item is no object of the registry. Its ID comes from a stream of its own, so it
    // never moves the other IDs.
    // `li_` and 24 letters or digits, as Stripe's (calibration T.28).
    let line_id = new_id(run.rng("ids/item"), LINE_ITEM_PREFIX, 24);
    // `delete_product` refuses a product that a price names, so the product is live.
    let description = run
        .live::<Product>(&price.product)
        .expect("a price's product is live")
        .name
        .clone();
    let now = run.now();
    let session = CheckoutSession {
        id: id.clone(),
        created: now,
        customer: customer.to_owned(),
        mode,
        status: CsStatus::Open,
        payment_status: CsPaymentStatus::Unpaid,
        amount_total: price.unit_amount * i64::from(quantity),
        currency: price.currency.clone(),
        expires_at: now.plus(EXPIRES_AFTER),
        payment_intent: None,
        subscription: None,
        invoice: None,
        line_items: vec![CheckoutLine {
            id: line_id,
            price: price.id.clone(),
            quantity,
            unit_amount: price.unit_amount,
            description,
        }],
        customer_details: None,
    };
    run.step(1, |s| {
        if s.silent_on() {
            s.create(id, session.clone(), OPENED);
        }
        let session = Box::new(session);
        if completes {
            s.queue(
                pays_after,
                TaskClass::Scheduled,
                Flow::CompleteCheckout { session },
            );
        } else {
            s.queue(
                EXPIRES_AFTER,
                TaskClass::Scheduled,
                Flow::ExpireCheckout { session },
            );
        }
    });
    Ok(())
}

/// `Stale` if the session the task carries is already complete or expired. With the switch
/// on it is in the truth, open; with it off it is not there until the task writes it.
fn still_open(run: &Run, session: &CheckoutSession) -> Result<(), FlowError> {
    match run.live::<CheckoutSession>(&session.id) {
        Ok(s) if s.status != CsStatus::Open => Err(FlowError::Stale("the session has ended")),
        Ok(_) | Err(FlowError::NoSuchObject(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Whether the session can still be paid for: its customer live, each line's price live,
/// active and of its amount when the session opened, its total within the maximum, and, in
/// subscription mode, its prices able to start a subscription for its customer (T.10).
fn can_complete(run: &Run, session: &CheckoutSession) -> bool {
    if run.live::<Customer>(&session.customer).is_err() {
        return false;
    }
    let prices_unchanged = session.line_items.iter().all(|l| {
        run.live::<Price>(&l.price)
            .is_ok_and(|p| p.active && p.unit_amount == l.unit_amount)
    });
    if !prices_unchanged || !(1..=MAX_AMOUNT).contains(&session.amount_total) {
        return false;
    }
    match session.mode {
        CheckoutMode::Payment => true,
        CheckoutMode::Subscription => check_items(run, &items_of(session))
            .and_then(|c| check_currency(run, &session.customer, &c.currency))
            .is_ok(),
    }
}

fn items_of(session: &CheckoutSession) -> Vec<(String, u32)> {
    session
        .line_items
        .iter()
        .map(|l| (l.price.clone(), l.quantity))
        .collect()
}

/// Writes the session complete, linking what it bought, its customer's details copied.
fn complete(
    s: &mut Step,
    session: &CheckoutSession,
    payment_intent: Option<String>,
    subscription: Option<(String, String)>,
) {
    let c = s
        .get::<Customer>(&session.customer)
        .expect("a completing session's customer is live")
        .clone();
    let (subscription, invoice) = subscription.unzip();
    let end = move |x: &mut CheckoutSession| {
        x.status = CsStatus::Complete;
        x.payment_status = CsPaymentStatus::Paid;
        x.payment_intent = payment_intent;
        x.subscription = subscription;
        x.invoice = invoice;
        x.customer_details = Some(CustomerDetails {
            email: c.email,
            name: c.name,
            address: c.address,
        });
    };
    write_ended(s, session, end, COMPLETED);
}

/// Ends the session, announced by `how`. With silent changes on the truth has the open
/// session, and `end` is applied to it there; with them off it does not (see the module's
/// notes), and `end` is applied to the task's carried copy, written as the session's first
/// entry. Nothing changes an open session, so the two agree.
///
/// With the switch off a session's first entry is this one, so it lists (in creation order)
/// by when it completed or expired, not by `created`: a consumer polling with `created[gt]`
/// can miss it, as its `created` is older than sessions it lists after. Event-driven sync is
/// unaffected.
fn write_ended(
    s: &mut Step,
    carried: &CheckoutSession,
    end: impl FnOnce(&mut CheckoutSession),
    how: Announce,
) {
    let id = carried.id.clone();
    match s.get::<CheckoutSession>(&id) {
        Some(open) => {
            debug_assert_eq!(open, carried, "the truth's open session is the carried one");
            s.update::<CheckoutSession>(&id, end, how);
        }
        None => {
            let mut done = carried.clone();
            end(&mut done);
            s.create(id, done, how);
        }
    }
}

/// The customer pays. Decided before the first write: a session that ended makes the task
/// stale; one that can no longer be paid for (see `can_complete`) buys nothing and queues
/// its expiry at `expires_at` (at once if that has passed).
pub(crate) fn complete_checkout(run: &mut Run, session: CheckoutSession) -> Result<(), FlowError> {
    still_open(run, &session)?;
    if !can_complete(run, &session) {
        let wait = until(run.now(), session.expires_at);
        run.step(4, |s| {
            s.queue(
                wait,
                TaskClass::Scheduled,
                Flow::ExpireCheckout {
                    session: Box::new(session),
                },
            );
        });
        return Ok(());
    }
    let customer = session.customer.clone();
    match session.mode {
        CheckoutMode::Payment => {
            // With the switch off, the card cannot be created silently: the customer pays
            // with its attached card, attached first if it has none (as `one_off_payment`).
            let attach = !run.silent_on();
            let intent = run.step(1, |s| {
                if attach {
                    ensure_attached_card(s, &customer);
                }
                create_intent(
                    s,
                    Some(&customer),
                    session.amount_total,
                    &session.currency,
                    None,
                )
            });
            run.step(2, |s| {
                let paid = attempt_payment(s, &intent, attach, Some(false));
                debug_assert!(paid.succeeded);
                complete(s, &session, Some(intent.clone()), None);
            });
        }
        CheckoutMode::Subscription => {
            let items = items_of(&session);
            let checked = check_items(run, &items)?;
            debug_assert_eq!(checked.total, session.amount_total);
            let new = NewSubscription::draw(run, &customer, items, checked, false, true);
            run.step(3, |s| {
                let started = start_in(s, &new);
                complete(
                    s,
                    &session,
                    None,
                    Some((started.subscription, started.invoice)),
                );
            });
        }
    }
    Ok(())
}

/// The session expires. Stale if it already ended.
pub(crate) fn expire_checkout(run: &mut Run, session: CheckoutSession) -> Result<(), FlowError> {
    still_open(run, &session)?;
    run.step(1, |s| {
        write_ended(s, &session, |x| x.status = CsStatus::Expired, EXPIRED);
    });
    Ok(())
}
