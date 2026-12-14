//! The subscription flows (spec 8.4): a subscription's start, its renewals, the collection of
//! each renewal's invoice and its retries (dunning), the expiry of an incomplete one, its
//! cancellation (now or at its period end) and its metadata, and the customer-delete cascade.
//!
//! Every renewal, collection, retry and end is a task the step before it queued, continuing
//! the run that started the subscription. A task decides whether it still applies before
//! its first write: a subscription that ended, an invoice no longer a draft or open, or a
//! deleted customer make it `Stale`, which the queue drops. So canceling a subscription
//! needs no removal from the queue: its renewal comes due and is dropped.
//!
//! Periods follow `billing_cycle_anchor`: the `k`th period ends at the anchor plus `k`
//! intervals, by calendar months (a year is twelve) with the day kept, or the month's last
//! day when the month is shorter, so a period never drifts (31 January, 28 February, 31
//! March).

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Months, TimeDelta};

use super::invoices::{
    Finalized, NewLine, PayEvents, draft_invoice_as, finalize_as, mark_uncollectible, pay_as,
    payable, void, when_queued,
};
use super::payments::MAX_AMOUNT;
use super::{Ev, FROM_V1, Flow, FlowDecl, FlowError, Outcome, Request, Run, StepDecl};
use crate::events::Subject;
use crate::registry::ObjectType;
use crate::tags::{Claim, Tag};
use crate::tasks::TaskClass;
use crate::time::{SimTime, until};
use crate::truth::Origin;
use crate::types::customer::Customer;
use crate::types::invoice::{BillingReason, InvStatus, Invoice};
use crate::types::payment_intent::PaymentIntent;
use crate::types::price::{Interval, Price, Recurring};
use crate::types::subscription::{SubStatus, Subscription};
use crate::types::subscription_item::SubscriptionItem;
use crate::write::{Announce, Step};

/// How long an incomplete subscription waits for its first payment before it expires
/// (Stripe's documentation: 23 hours).
const INCOMPLETE_WINDOW: Duration = Duration::from_secs(23 * 3600);

/// How long a renewal's draft waits before it is finalized and collected (A.5: about an
/// hour).
const DRAFT_WAIT: Duration = Duration::from_secs(3600);

/// The cancellation reason of a requested cancel, and of the end of dunning.
const REQUESTED: &str = "cancellation_requested";
const PAYMENT_FAILED: &str = "payment_failed";

/// A customer's first subscription sets its currency (A.4); a later one does not.
const CURRENCY_SET: Ev = Ev::Opt("customer.updated");
/// A subscription that ends stops each of its drafts advancing (see `stop_drafts`).
const DRAFTS_STOPPED: Ev = Ev::Each("invoice.updated");
/// A card is attached when the customer has none (a first payment, or a card detached
/// since).
const CARD_ATTACHED: Ev = Ev::Opt("payment_method.attached");

/// A.4: one step, `customer.subscription.created` last, the subscription already active.
/// A declined first payment leaves it incomplete; a free one pays its invoice when
/// finalized, with no payment objects (A.12).
pub(crate) static START_SUBSCRIPTION: FlowDecl = FlowDecl {
    name: "start_subscription",
    steps: &[StepDecl {
        name: "start (active)",
        origin: Origin::Request,
        request: Request::Own,
        events: &[
            CARD_ATTACHED,
            Ev::One("payment_intent.created"),
            Ev::One("charge.succeeded"),
            Ev::One("payment_intent.succeeded"),
            CURRENCY_SET,
            Ev::One("invoice.created"),
            Ev::One("invoice.finalized"),
            Ev::One("invoice_payment.paid"),
            Ev::One("invoice.paid"),
            Ev::One("invoice.payment_succeeded"),
            Ev::One("customer.subscription.created"),
        ],
        tag: Tag::Calibrated("A.4"),
        otherwise: &[
            Outcome {
                name: "start (incomplete)",
                events: &[
                    CARD_ATTACHED,
                    Ev::One("payment_intent.created"),
                    Ev::One("charge.failed"),
                    Ev::One("payment_intent.payment_failed"),
                    CURRENCY_SET,
                    Ev::One("invoice.created"),
                    Ev::One("invoice.finalized"),
                    Ev::One("invoice.payment_failed"),
                    Ev::One("customer.subscription.created"),
                ],
                tag: Tag::Assumed(
                    "A.4's order with the payment declined: no declined first payment was \
                     recorded",
                ),
            },
            Outcome {
                name: "start (zero amount)",
                events: &[
                    CURRENCY_SET,
                    Ev::One("invoice.created"),
                    Ev::One("invoice.finalized"),
                    Ev::One("invoice.paid"),
                    Ev::One("invoice.payment_succeeded"),
                    Ev::One("customer.subscription.created"),
                ],
                tag: Tag::Assumed(
                    "A.4's order without payment objects, which A.12 saw a zero-total invoice \
                     go without; no free subscription was started",
                ),
            },
        ],
    }],
};

/// A.5: at the period end, the preview, the next period's draft and the subscription's new
/// period, in one step; the draft waits about an hour.
pub(crate) static RENEW_SUBSCRIPTION: FlowDecl = FlowDecl {
    name: "renew_subscription",
    steps: &[StepDecl {
        name: "renew",
        origin: Origin::Time,
        request: Request::Own,
        events: &[
            Ev::One("invoice.upcoming"),
            Ev::One("invoice.created"),
            Ev::One("customer.subscription.updated"),
        ],
        tag: Tag::Calibrated("A.5"),
        otherwise: &[],
    }],
};

/// An hour after the renewal, the draft is finalized and paid in one step (A.5). A declined
/// payment makes the customer delinquent and the subscription past due, in the order A.6
/// recorded, the intent created after the failure.
pub(crate) static COLLECT_INVOICE: FlowDecl = FlowDecl {
    name: "collect_invoice",
    steps: &[StepDecl {
        name: "collect (paid)",
        origin: Origin::Time,
        request: Request::Own,
        events: &[
            Ev::One("invoice.updated"),
            Ev::One("invoice.finalized"),
            Ev::One("payment_intent.created"),
            CARD_ATTACHED,
            Ev::One("charge.succeeded"),
            Ev::One("payment_intent.succeeded"),
            Ev::One("invoice_payment.paid"),
            Ev::One("invoice.paid"),
            Ev::One("invoice.payment_succeeded"),
        ],
        tag: Tag::Calibrated("A.5"),
        otherwise: &[
            Outcome {
                name: "collect (declined)",
                events: &[
                    CARD_ATTACHED,
                    Ev::One("charge.failed"),
                    Ev::One("payment_intent.payment_failed"),
                    Ev::One("payment_intent.created"),
                    Ev::One("invoice.updated"),
                    Ev::One("invoice.finalized"),
                    // Already delinquent, or already past due: no change, no event.
                    Ev::Opt("customer.updated"),
                    Ev::Opt("customer.subscription.updated"),
                    Ev::One("invoice.updated"),
                    Ev::One("invoice.payment_failed"),
                ],
                tag: Tag::Calibrated("A.6"),
            },
            Outcome {
                name: "collect (zero amount)",
                events: &[
                    Ev::One("invoice.updated"),
                    Ev::One("invoice.finalized"),
                    Ev::One("invoice.paid"),
                    Ev::One("invoice.payment_succeeded"),
                ],
                tag: Tag::Assumed(
                    "A.12 recorded a zero-total invoice paid when finalized, with no payment \
                     objects; no free renewal was recorded",
                ),
            },
        ],
    }],
};

/// A.7: a retry confirms the invoice's intent again, with a new charge; success clears
/// `delinquent` and `past_due`. A declined retry waits for the next entry of
/// `retry_schedule`; with none left, the subscription is canceled in the same step.
pub(crate) static RETRY_PAYMENT: FlowDecl = FlowDecl {
    name: "retry_payment",
    steps: &[StepDecl {
        name: "retry (paid)",
        origin: Origin::Time,
        request: Request::Own,
        events: &[
            CARD_ATTACHED,
            Ev::Opt("customer.updated"),
            Ev::One("charge.succeeded"),
            Ev::One("payment_intent.succeeded"),
            Ev::One("invoice_payment.paid"),
            Ev::One("invoice.updated"),
            Ev::One("invoice.paid"),
            Ev::One("invoice.payment_succeeded"),
            Ev::Opt("customer.subscription.updated"),
        ],
        // A.7's logged recovery, event for event. The optional card attach first is not in
        // it (A.7's card was attached before the retry); that has its own claim.
        tag: Tag::Calibrated("A.7"),
        otherwise: &[
            Outcome {
                name: "retry (declined)",
                events: &[
                    CARD_ATTACHED,
                    Ev::One("charge.failed"),
                    Ev::One("payment_intent.payment_failed"),
                    // The attempt count, then the next attempt's time (absent only for a
                    // retry run off its schedule, whose next attempt's time is unchanged).
                    Ev::One("invoice.updated"),
                    Ev::Opt("invoice.updated"),
                    Ev::One("invoice.payment_failed"),
                ],
                // The log of A.7's end of dunning records each declined retry, event for
                // event (the optional card attach first aside, as for the paid retry).
                tag: Tag::Calibrated("A.7"),
            },
            Outcome {
                name: "retry (declined, end of dunning)",
                events: &[
                    CARD_ATTACHED,
                    Ev::One("charge.failed"),
                    Ev::One("payment_intent.payment_failed"),
                    // The attempt count, then auto_advance false and no next attempt
                    // (absent if neither changes).
                    Ev::One("invoice.updated"),
                    Ev::Opt("invoice.updated"),
                    Ev::One("invoice.payment_failed"),
                    DRAFTS_STOPPED,
                    Ev::One("customer.subscription.deleted"),
                ],
                tag: Tag::Assumed(
                    "A.7 recorded each retry's events, the open invoice's auto_advance turning \
                     false with next_payment_attempt null, and the end of dunning canceling \
                     the subscription after the last; that the last retry's second \
                     invoice.updated carries the auto_advance change, and the place of the \
                     drafts' updates and the cancel after its events, are assumed",
                ),
            },
        ],
    }],
};

/// An incomplete subscription whose first payment never succeeded expires after 23 hours;
/// its open invoice is voided in the same step.
pub(crate) static EXPIRE_INCOMPLETE: FlowDecl = FlowDecl {
    name: "expire_incomplete",
    steps: &[StepDecl {
        name: "expire",
        origin: Origin::Time,
        request: Request::Own,
        events: &[
            Ev::One("customer.subscription.updated"),
            Ev::One("invoice.updated"),
            Ev::One("invoice.voided"),
            Ev::One("payment_intent.canceled"),
        ],
        tag: Tag::Assumed(
            "Stripe's documentation names the 23 hours and incomplete_expired; the voided \
             invoice's events are the void step's (A.11), their order after the subscription's \
             is assumed",
        ),
        otherwise: &[],
    }],
};

/// Canceled now: `customer.subscription.deleted`. At the period end:
/// `customer.subscription.updated` now, then `customer.subscription.deleted` at the end.
pub(crate) static CANCEL_SUBSCRIPTION: FlowDecl = FlowDecl {
    name: "cancel_subscription",
    steps: &[StepDecl {
        name: "cancel now",
        origin: Origin::Request,
        request: Request::Own,
        events: &[DRAFTS_STOPPED, Ev::One("customer.subscription.deleted")],
        tag: Tag::Calibrated("A.8"),
        otherwise: &[Outcome {
            name: "cancel at period end",
            events: &[Ev::One("customer.subscription.updated")],
            tag: Tag::Calibrated("A.8"),
        }],
    }],
};

/// The end of a subscription set to cancel at its period end.
pub(crate) static END_AT_PERIOD_END: FlowDecl = FlowDecl {
    name: "end_at_period_end",
    steps: &[StepDecl {
        name: "end",
        origin: Origin::Time,
        request: Request::Own,
        events: &[DRAFTS_STOPPED, Ev::One("customer.subscription.deleted")],
        tag: Tag::Calibrated("A.8"),
        otherwise: &[],
    }],
};

/// Sets `metadata.note`; the same note again changes nothing and emits nothing.
pub(crate) static UPDATE_SUBSCRIPTION: FlowDecl = FlowDecl {
    name: "update_subscription",
    steps: &[StepDecl {
        name: "update",
        origin: Origin::Request,
        request: Request::Own,
        events: &[Ev::Opt("customer.subscription.updated")],
        tag: FROM_V1,
        otherwise: &[],
    }],
};

/// The claims of these flows beyond their steps' event orders.
pub(crate) fn claims() -> Vec<Claim> {
    vec![
        Claim {
            area: "start_subscription",
            what: "a subscription is created active when its first invoice is paid in the \
                   same request",
            tag: Tag::Calibrated("A.4"),
        },
        Claim {
            area: "start_subscription",
            what: "a subscription's first invoice has billing_reason subscription_create",
            tag: Tag::Assumed("A.4 did not record billing_reason"),
        },
        Claim {
            area: "start_subscription",
            what: "when the customer has no attached card, the start step attaches one first: \
                   payment_method.attached is listed before payment_intent.created",
            tag: Tag::Assumed(
                "A.4's customer had a default card, so no attach was observed; the A.15 log's \
                 Checkout subscription listed payment_method.attached after charge.succeeded",
            ),
        },
        Claim {
            area: "start_subscription",
            what: "a declined first payment leaves the subscription incomplete and its invoice \
                   open; it expires after 23 hours, its invoice voided",
            tag: Tag::Documented(
                "https://docs.stripe.com/billing/subscriptions/overview#payment-window",
            ),
        },
        Claim {
            area: "start_subscription",
            what: "a subscription's items share one currency and one interval, and are \
                   distinct active recurring prices of a quantity of at least 1; the first \
                   invoice is at most 99,999,999; pending invoice items do not join it",
            tag: Tag::Assumed("not tried in calibration"),
        },
        Claim {
            area: "start_subscription",
            what: "a customer with an active subscription in one currency is refused a \
                   subscription in another, before any write (Stripe: 400, \"You cannot \
                   combine currencies on a single customer. This customer has an active \
                   subscription, subscription schedule, discount, quote, or invoice item with \
                   currency eur.\")",
            tag: Tag::Calibrated("T.10"),
        },
        Claim {
            area: "create_invoice_item",
            what: "a customer may hold pending invoice items in two currencies: an item in \
                   another currency than its pending one is accepted",
            tag: Tag::Calibrated("T.10"),
        },
        Claim {
            area: "create_invoice_item",
            what: "an invoice item in another currency than the customer's leaves the \
                   customer's currency as the first item set it",
            tag: Tag::Assumed("T.10 did not read the customer's currency after the second item"),
        },
        Claim {
            area: "start_subscription",
            what: "a past due subscription counts as active for the currency rule; an \
                   incomplete one, a pending invoice item and a Checkout session do not; a \
                   subscription-mode Checkout session that would break the rule when it \
                   completes buys nothing and expires at its expires_at",
            tag: Tag::Assumed(
                "T.10 tried an active subscription only; Stripe's message names invoice items, \
                 yet T.10 saw a customer hold pending items of two currencies",
            ),
        },
        Claim {
            area: "start_subscription",
            what: "a subscription of free prices has no payment objects and its invoices are \
                   paid when finalized; a named declined payment of one is refused",
            tag: Tag::Assumed("follows from A.12: a zero-amount invoice is never open"),
        },
        Claim {
            area: "renew_subscription",
            what: "periods follow billing_cycle_anchor by calendar months, the day clamped to \
                   the month's end, so they never drift",
            tag: Tag::Documented("https://docs.stripe.com/billing/subscriptions/billing-cycle"),
        },
        Claim {
            area: "renew_subscription",
            what: "invoice.upcoming is sent at the renewal, its payload the renewal's draft \
                   without an ID, its lines' invoice null and its lines' url \
                   /v1/invoices/upcoming/lines?subscription=..., so it names no invoice; it \
                   has no truth entry and no thin twin",
            tag: Tag::Assumed(
                "A.5 saw invoice.upcoming in the renewal's second; its payload was not read, \
                 and Stripe sends it days before a renewal by default",
            ),
        },
        Claim {
            area: "renew_subscription",
            what: "the renewal's draft is finalized about an hour later \
                   (automatically_finalizes_at), billing the new period; the customer's \
                   pending items in its currency join it",
            tag: Tag::Calibrated("A.5, K.10"),
        },
        Claim {
            area: "renew_subscription",
            what: "a renewal falling due while activity is off happens on resume; the periods \
                   still follow the anchor",
            tag: Tag::Assumed("spec 8.5 freezes scheduled tasks"),
        },
        Claim {
            area: "collect_invoice",
            what: "a declined renewal makes the customer delinquent and the subscription \
                   past_due",
            tag: Tag::Calibrated("A.6"),
        },
        Claim {
            area: "collect_invoice",
            what: "a declined renewal queues its first retry after retry_schedule's first entry",
            tag: Tag::Assumed("spec 8.4 decides it; A.6 did not record when Stripe retries"),
        },
        Claim {
            area: "collect_invoice",
            what: "when the customer has no attached card, the collecting step attaches one: \
                   payment_method.attached is listed after payment_intent.created when the \
                   payment succeeds, first when it is declined",
            tag: Tag::Assumed(
                "A.5 and A.6 collected from customers with a card: no attach was observed in a \
                 collection",
            ),
        },
        Claim {
            area: "retry_payment",
            what: "retry_schedule defaults to one retry, 3 days after the declined renewal",
            tag: Tag::Assumed(
                "known deviation: A.7's sandbox made 9 attempts over about 14 days; Stripe's \
                 schedule depends on account settings, and the mock keeps one retry after 3 \
                 days by default",
            ),
        },
        Claim {
            area: "collect_invoice",
            what: "with an empty retry_schedule a declined renewal is never retried: the \
                   subscription stays past_due and the invoice open",
            tag: Tag::Assumed("a configuration Stripe's Smart Retries do not offer"),
        },
        Claim {
            area: "retry_payment",
            what: "each entry of retry_schedule is the wait after the attempt before it",
            tag: Tag::Assumed("spec 8.4 decides it"),
        },
        Claim {
            area: "retry_payment",
            what: "a successful retry of a customer's only failed invoice clears its \
                   delinquent and makes the subscription active again",
            tag: Tag::Calibrated("A.7"),
        },
        Claim {
            area: "retry_payment",
            what: "with several failed invoices, a successful retry clears delinquent only \
                   when the customer has no other open renewal invoice whose collection \
                   failed, and makes the subscription active only when it has no other such \
                   invoice; a declined first invoice of an incomplete subscription made the \
                   customer neither delinquent nor its subscription past due, and does not \
                   count",
            tag: Tag::Assumed("A.7 recorded one failed invoice"),
        },
        Claim {
            area: "cancel_subscription",
            what: "a subscription ending by a cancel, at its period end or by the end of \
                   dunning stops its drafts advancing (auto_advance false, \
                   automatically_finalizes_at null, invoice.updated); they stay drafts and \
                   its open invoices stay open",
            tag: Tag::Assumed(
                "Stripe documents that a canceled subscription's unpaid invoices stop \
                 advancing; not observed in calibration",
            ),
        },
        Claim {
            area: "cancel_subscription",
            what: "cancel_at is null until the subscription is set to cancel at its period end; \
                   then it is the current period's end, at acacia and the newest version (the \
                   two T.14 read), and canceled_at the time of the request; that \
                   customer.subscription.updated's previous_attributes names cancel_at, \
                   cancel_at_period_end, canceled_at and cancellation_details",
            tag: Tag::Calibrated("T.14, A.8"),
        },
        Claim {
            area: "cancel_subscription",
            what: "at dahlia, cancel_at is rendered as at the other versions",
            tag: Tag::Assumed("T.14 read acacia and the newest version; dahlia was not observed"),
        },
        Claim {
            area: "cancel_subscription",
            what: "no flow clears cancel_at_period_end, so cancel_at is never cleared once set \
                   (Stripe clears it and canceled_at when cancel_at_period_end is cleared, T.14)",
            tag: Tag::Assumed("the mock has no flow that undoes a cancel at the period end"),
        },
        Claim {
            area: "end_at_period_end",
            what: "a subscription set to cancel at its period end ends at the period end: run \
                   late (activity was off), ended_at is still the period end",
            tag: Tag::Assumed("spec 8.5 freezes scheduled tasks; the timestamp is decided"),
        },
        Claim {
            area: "retry_payment",
            what: "when the last retry is declined the subscription is canceled with \
                   cancellation_details.reason payment_failed; the invoice stays open and the \
                   customer delinquent",
            tag: Tag::Calibrated("A.7"),
        },
        Claim {
            area: "retry_payment",
            what: "at the end of dunning the invoice stays open, its auto_advance turned false \
                   and its next_payment_attempt null",
            tag: Tag::Calibrated("A.7"),
        },
        Claim {
            area: "retry_payment",
            what: "the end of dunning's change to the invoice is announced by the last retry's \
                   second invoice.updated",
            tag: Tag::Assumed(
                "A.7's log records the fields' values after the last retry and two \
                 invoice.updated per retry, not which event carries the change",
            ),
        },
        Claim {
            area: "retry_payment",
            what: "a declined retry's two invoice.updated events carry the same body and the \
                   same previous_attributes (attempt_count and next_payment_attempt together)",
            tag: Tag::Assumed(
                "known deviation: A.7's log names one change per event (attempt_count, then \
                 next_payment_attempt); the mock writes both in one step",
            ),
        },
        Claim {
            area: "collect_invoice",
            what: "a declined renewal whose retry is queued sets the invoice's \
                   next_payment_attempt, announced by an invoice.updated; a declined retry \
                   with another queued sends two invoice.updated and sets the field",
            tag: Tag::Calibrated("A.6, A.7"),
        },
        Claim {
            area: "collect_invoice",
            what: "next_payment_attempt, once set, is the queued retry's time",
            tag: Tag::Assumed("A.6 and A.7 recorded that the field is set, not its value"),
        },
        Claim {
            area: "collect_invoice",
            what: "next_payment_attempt is null until a declined attempt queues a retry (it is \
                   not set at finalization), and null again once the invoice is paid; an \
                   invoice no retry is queued for (a first invoice, a one-off invoice, an empty \
                   retry_schedule) never has one",
            tag: Tag::Assumed(
                "A.6 and A.7 recorded the invoice.updated that sets it and its null at the end \
                 of dunning; its value before the first attempt and after payment were not read",
            ),
        },
        Claim {
            area: "cancel_subscription",
            what: "an open renewal invoice in dunning whose subscription ends otherwise (a \
                   cancel, its period end, its customer's deletion) keeps next_payment_attempt \
                   and auto_advance, though no retry follows",
            tag: Tag::Assumed("not observed; the mock writes nothing to the open invoice"),
        },
        Claim {
            area: "retry_payment",
            what: "a card is attached first when the customer has none (one detached since the \
                   last attempt)",
            tag: Tag::Assumed("the pay step's rule; its place was not observed"),
        },
        Claim {
            area: "cancel_subscription",
            what: "an incomplete subscription cannot be canceled (it expires), nor an ended \
                   one; one already set to cancel at its period end cannot be set again",
            tag: Tag::Assumed("not tried in calibration"),
        },
        Claim {
            area: "cancel_subscription",
            what: "a canceled subscription keeps its items, and is never renewed",
            tag: Tag::Calibrated("A.8, B.8"),
        },
        Claim {
            area: "update_subscription",
            what: "an ended subscription's metadata cannot change",
            tag: Tag::Assumed("not tried in calibration"),
        },
        Claim {
            area: "delete_customer",
            what: "deleting a customer cancels each of its live subscriptions, one step each \
                   in the same request, after customer.deleted; each one's drafts become \
                   uncollectible first",
            tag: Tag::Calibrated("A.3"),
        },
        Claim {
            area: "delete_customer",
            what: "an incomplete subscription of a deleted customer expires \
                   (customer.subscription.updated) instead",
            tag: Tag::Assumed("A.3 deleted a customer with an active subscription only"),
        },
        Claim {
            area: "delete_customer",
            what: "a subscription canceled by its customer's deletion has no cancellation \
                   reason, unless a cancel at its period end was requested before: that \
                   request's reason and canceled_at are kept",
            tag: Tag::Assumed("A.3 did not read cancellation_details"),
        },
        Claim {
            area: "delete_customer",
            what: "a deleted customer's open invoices, of a subscription or one-off, stay open \
                   and its one-off drafts stay drafts; their queued attempts are dropped",
            tag: Tag::Assumed(
                "A.3 recorded no event for them and that a hand-made draft stays a draft; the \
                 state of an open invoice was not read",
            ),
        },
        Claim {
            area: "delete_customer",
            what: "a deleted customer's payment methods keep its ID",
            tag: Tag::Calibrated("A.3"),
        },
        Claim {
            area: "delete_customer",
            what: "a deleted customer's pending invoice items are left as they are",
            tag: Tag::Calibrated("T.1"),
        },
    ]
}

const CUSTOMER_UPDATED: Announce = Announce::Events(&["customer.updated"]);
const SUB_CREATED: Announce = Announce::Events(&["customer.subscription.created"]);
const SUB_UPDATED: Announce = Announce::Events(&["customer.subscription.updated"]);
const SUB_DELETED: Announce = Announce::Events(&["customer.subscription.deleted"]);
const INVOICE_UPDATED: Announce = Announce::Events(&["invoice.updated"]);

/// `anchor` plus `k` times `every`: calendar months (a year is twelve) with the day kept or
/// clamped to the month's last day, or days (a week is seven). Keeps the time of day.
fn nth_period_end(anchor: SimTime, every: Recurring, k: u32) -> SimTime {
    let start = DateTime::from_timestamp_millis(anchor.0)
        .expect("SimTime out of chrono range")
        .naive_utc();
    let n = k.saturating_mul(every.interval_count.max(1));
    let end = match every.interval {
        Interval::Month => start.checked_add_months(Months::new(n)),
        Interval::Year => start.checked_add_months(Months::new(n.saturating_mul(12))),
        Interval::Week => start.checked_add_signed(TimeDelta::days(7 * i64::from(n))),
        Interval::Day => start.checked_add_signed(TimeDelta::days(i64::from(n))),
    }
    .expect("a period end within chrono's range");
    SimTime(end.and_utc().timestamp_millis())
}

/// The first period end after `t` of a subscription anchored at `anchor`.
fn period_end_after(anchor: SimTime, every: Recurring, t: SimTime) -> SimTime {
    (1..)
        .map(|k| nth_period_end(anchor, every, k))
        .find(|&end| end > t)
        .expect("periods end ever later")
}

/// The subscription's live items, in creation order.
fn items_of(all: Vec<&SubscriptionItem>, sub: &str) -> Vec<SubscriptionItem> {
    all.into_iter()
        .filter(|i| i.subscription == sub)
        .cloned()
        .collect()
}

/// The end of the subscription's current period: its items' latest.
fn period_end(items: &[SubscriptionItem]) -> SimTime {
    items
        .iter()
        .map(|i| i.period_end)
        .max()
        .expect("a subscription has an item")
}

/// The subscription, if it is live and not ended: a task's precondition.
fn running(run: &Run, sub: &str) -> Result<Subscription, FlowError> {
    let s = run.live::<Subscription>(sub)?.clone();
    if s.status.ended() {
        return Err(FlowError::Stale("the subscription has ended"));
    }
    Ok(s)
}

/// The customer, live; a deleted one makes a task stale.
fn live_customer(run: &Run, customer: &str) -> Result<(), FlowError> {
    match run.live::<Customer>(customer) {
        Ok(_) => Ok(()),
        Err(FlowError::Deleted(_)) => Err(FlowError::Stale("the customer is deleted")),
        Err(e) => Err(e),
    }
}

/// Every refusal is decided before the step, and the first payment's outcome is drawn
/// before it too (from the flow's `payment_outcome` stream, as a payment step draws it), as
/// it decides the subscription's status.
pub(crate) fn start(
    run: &mut Run,
    customer: &str,
    items: Vec<(String, u32)>,
    fail: Option<bool>,
) -> Result<(), FlowError> {
    run.live::<Customer>(customer)?;
    let checked = check_items(run, &items)?;
    check_currency(run, customer, &checked.currency)?;
    let zero = checked.total == 0;
    if zero && fail == Some(true) {
        return Err(FlowError::Refused(
            "a zero-amount invoice is paid when it is finalized",
        ));
    }
    let failed = !zero
        && match fail {
            Some(fail) => fail,
            None => {
                let p = run.rates().payment_failure_probability;
                run.rng("start_subscription/payment_outcome").chance(p)
            }
        };
    let new = NewSubscription::draw(run, customer, items, checked, failed, false);
    run.step(1, |s| start_in(s, &new));
    Ok(())
}

/// `Refused` if the customer has an active or past due subscription in a currency other
/// than `currency`: Stripe does not combine currencies on a customer's subscriptions (T.10).
pub(crate) fn check_currency(run: &Run, customer: &str, currency: &str) -> Result<(), FlowError> {
    let other = run
        .all_by::<Subscription>("customer", customer)
        .into_iter()
        .any(|s| {
            matches!(s.status, SubStatus::Active | SubStatus::PastDue) && s.currency != currency
        });
    if other {
        return Err(FlowError::Refused(
            "the customer has an active subscription in another currency",
        ));
    }
    Ok(())
}

/// The currency, interval and first invoice's total of a new subscription's items.
pub(crate) struct CheckedItems {
    pub(crate) currency: String,
    pub(crate) every: Recurring,
    pub(crate) total: i64,
}

/// `Refused` unless `items` (each `(price, quantity)`) can start a subscription: at least
/// one, distinct active recurring prices of one currency and interval with no negative unit
/// amount, quantities at least 1, at most 99,999,999 in all.
pub(crate) fn check_items(run: &Run, items: &[(String, u32)]) -> Result<CheckedItems, FlowError> {
    if items.is_empty() {
        return Err(FlowError::Refused("a subscription needs an item"));
    }
    let mut first: Option<(String, Recurring)> = None;
    let mut seen: Vec<&str> = Vec::new();
    let mut total: i64 = 0;
    for (price, quantity) in items {
        if *quantity == 0 {
            return Err(FlowError::Refused("an item's quantity must be at least 1"));
        }
        let p: &Price = run.live::<Price>(price)?;
        if !p.active {
            return Err(FlowError::Refused("the price is not active"));
        }
        let Some(every) = p.recurring else {
            return Err(FlowError::Refused("the price is not recurring"));
        };
        if p.unit_amount < 0 {
            return Err(FlowError::Refused("the price's unit amount is negative"));
        }
        if seen.contains(&price.as_str()) {
            return Err(FlowError::Refused("a price is listed twice"));
        }
        seen.push(price);
        match &first {
            Some((currency, _)) if *currency != p.currency => {
                return Err(FlowError::Refused("the items' prices differ in currency"));
            }
            Some((_, e)) if *e != every => {
                return Err(FlowError::Refused("the items' prices differ in interval"));
            }
            Some(_) => {}
            None => first = Some((p.currency.clone(), every)),
        }
        total = p
            .unit_amount
            .checked_mul(i64::from(*quantity))
            .and_then(|a| total.checked_add(a))
            .filter(|&t| t <= MAX_AMOUNT)
            .ok_or(FlowError::Refused(
                "the subscription's invoice is above 99,999,999",
            ))?;
    }
    let (currency, every) = first.expect("a subscription has an item");
    Ok(CheckedItems {
        currency,
        every,
        total,
    })
}

/// A subscription start decided before its step: its checked items, its payment's outcome,
/// and the IDs of the subscription and its items.
pub(crate) struct NewSubscription {
    customer: String,
    items: Vec<(String, u32)>,
    currency: String,
    every: Recurring,
    failed: bool,
    /// Whether the card that pays the first invoice becomes the subscription's
    /// `default_payment_method` (a Checkout subscription's, calibration A.15).
    default_card: bool,
    sub: String,
    item_ids: Vec<String>,
}

impl NewSubscription {
    /// Draws the subscription's ID, then its items', as `start` always has.
    pub(crate) fn draw(
        run: &mut Run,
        customer: &str,
        items: Vec<(String, u32)>,
        checked: CheckedItems,
        failed: bool,
        default_card: bool,
    ) -> NewSubscription {
        let sub = run.new_id(ObjectType::Subscription);
        let item_ids: Vec<String> = items
            .iter()
            .map(|_| run.new_id(ObjectType::SubscriptionItem))
            .collect();
        NewSubscription {
            customer: customer.to_owned(),
            items,
            currency: checked.currency,
            every: checked.every,
            failed,
            default_card,
            sub,
            item_ids,
        }
    }
}

/// What a started subscription links: its ID and its first invoice's.
pub(crate) struct Started {
    pub(crate) subscription: String,
    pub(crate) invoice: String,
}

/// Starts the subscription `new` in `s` (A.4): its first invoice, drafted without the
/// customer's pending items, finalized and paid (or declined, or paid on finalizing when
/// free), the subscription (`active` or `incomplete`) and its items, and its renewal or
/// expiry queued.
pub(crate) fn start_in(s: &mut Step, new: &NewSubscription) -> Started {
    let NewSubscription {
        customer,
        items,
        currency,
        every,
        failed,
        default_card,
        sub,
        item_ids,
    } = new;
    let now = s.now();
    let end = period_end_after(now, *every, now);
    let lines = items
        .iter()
        .zip(item_ids)
        .map(|((price, quantity), item)| NewLine {
            price: price.clone(),
            quantity: u64::from(*quantity),
            subscription_item: Some(item.clone()),
            invoice_item: None,
            period_start: now,
            period_end: end,
        })
        .collect();
    let invoice = draft_invoice_as(
        s,
        customer,
        Some(sub),
        currency,
        lines,
        false,
        BillingReason::SubscriptionCreate,
        None,
        None,
    );
    // A.4 lists no invoice.updated: the finalize and the payment announce the invoice
    // with their own events only.
    let paid = match finalize_as(s, &invoice, false) {
        Finalized::Paid => true,
        Finalized::Open => pay_as(s, &invoice, Some(*failed), PayEvents::Bare, None),
    };
    debug_assert_eq!(paid, !failed);
    // The card the first invoice was paid with: none for a free one.
    let card = (*default_card && paid)
        .then(|| {
            s.all_by::<PaymentIntent>("invoice", &invoice)
                .into_iter()
                .next()
                .and_then(|pi| pi.payment_method.clone())
        })
        .flatten();
    let subscription = Subscription {
        id: sub.clone(),
        created: now,
        customer: customer.clone(),
        currency: currency.clone(),
        status: if paid {
            SubStatus::Active
        } else {
            SubStatus::Incomplete
        },
        cancel_at_period_end: false,
        cancel_at: None,
        canceled_at: None,
        cancellation_reason: None,
        billing_cycle_anchor: now,
        latest_invoice: Some(invoice.clone()),
        default_payment_method: card,
        metadata: BTreeMap::new(),
        start_date: now,
        ended_at: None,
    };
    s.create(sub.clone(), subscription, SUB_CREATED);
    for ((price, quantity), id) in items.iter().zip(item_ids) {
        let item = SubscriptionItem {
            id: id.clone(),
            created: now,
            subscription: sub.clone(),
            price: price.clone(),
            quantity: u64::from(*quantity),
            period_start: now,
            period_end: end,
            metadata: BTreeMap::new(),
        };
        s.create(id.clone(), item, Announce::ByParent);
    }
    if paid {
        s.queue(
            until(now, end),
            TaskClass::Scheduled,
            Flow::Renew {
                subscription: sub.clone(),
            },
        );
    } else {
        s.queue(
            INCOMPLETE_WINDOW,
            TaskClass::Scheduled,
            Flow::ExpireIncomplete {
                subscription: sub.clone(),
            },
        );
    }
    Started {
        subscription: sub.clone(),
        invoice,
    }
}

/// Stale unless the subscription is active or past due, not set to cancel at its period end,
/// and its period has ended. A renewal run late (activity was off) renews the period that
/// ended, not one from now; the next renewal is due at once if that period has ended too.
pub(crate) fn renew(run: &mut Run, sub: &str) -> Result<(), FlowError> {
    let s = running(run, sub)?;
    if s.status == SubStatus::Incomplete {
        return Err(FlowError::Stale("the subscription is incomplete"));
    }
    if s.cancel_at_period_end {
        return Err(FlowError::Stale("the subscription ends at its period end"));
    }
    live_customer(run, &s.customer)?;
    let items = items_of(run.all_by::<SubscriptionItem>("subscription", sub), sub);
    let start = period_end(&items);
    let ended_from = items
        .iter()
        .map(|i| i.period_start)
        .min()
        .expect("a subscription has an item");
    let now = run.now();
    if now < start {
        return Err(FlowError::Stale("the period has not ended"));
    }
    let every = run
        .live::<Price>(&items[0].price)?
        .recurring
        .expect("a subscription's price is recurring");
    let end = period_end_after(s.billing_cycle_anchor, every, start);
    run.step(1, |st| {
        st.emit(
            "invoice.upcoming",
            Subject::UpcomingInvoice {
                subscription: sub.to_owned(),
            },
        );
        for item in &items {
            st.update::<SubscriptionItem>(
                &item.id,
                |i| {
                    i.period_start = start;
                    i.period_end = end;
                },
                Announce::ByParent,
            );
        }
        let lines = items
            .iter()
            .map(|item| NewLine {
                price: item.price.clone(),
                quantity: item.quantity,
                subscription_item: Some(item.id.clone()),
                invoice_item: None,
                period_start: start,
                period_end: end,
            })
            .collect();
        let invoice = draft_invoice_as(
            st,
            &s.customer,
            Some(sub),
            &s.currency,
            lines,
            true,
            BillingReason::SubscriptionCycle,
            Some(now.plus(DRAFT_WAIT)),
            // The period just ended (T.15).
            Some((ended_from, start)),
        );
        st.update::<Subscription>(
            sub,
            |x| x.latest_invoice = Some(invoice.clone()),
            SUB_UPDATED,
        );
        st.queue(DRAFT_WAIT, TaskClass::Scheduled, Flow::Collect { invoice });
        st.queue(
            until(now, end),
            TaskClass::Scheduled,
            Flow::Renew {
                subscription: sub.to_owned(),
            },
        );
    });
    Ok(())
}

/// Stale unless the invoice is still a draft, its subscription active or past due and its
/// customer live.
pub(crate) fn collect(run: &mut Run, invoice: &str) -> Result<(), FlowError> {
    let inv = run.live::<Invoice>(invoice)?.clone();
    if inv.status != InvStatus::Draft {
        return Err(FlowError::Stale("the invoice is no longer a draft"));
    }
    let sub = inv
        .subscription
        .clone()
        .ok_or(FlowError::Stale("the invoice has no subscription"))?;
    let s = running(run, &sub)?;
    if s.status == SubStatus::Incomplete {
        return Err(FlowError::Stale("the subscription is incomplete"));
    }
    live_customer(run, &inv.customer)?;
    run.step(1, |st| {
        // A declined attempt's invoice.updated sets the retry's time (A.6).
        let retry = st.rates().retry_schedule.first().copied();
        let next = retry.map(|wait| st.now().plus(wait));
        let paid = match finalize_as(st, invoice, true) {
            Finalized::Paid => true,
            Finalized::Open => pay_as(st, invoice, None, PayEvents::UpdatedOnFailure, next),
        };
        if !paid {
            fall_past_due(st, &inv.customer, &sub);
            if let Some(wait) = retry {
                st.queue(
                    wait,
                    TaskClass::Scheduled,
                    Flow::RetryPayment {
                        invoice: invoice.to_owned(),
                        attempt: 0,
                    },
                );
            }
        }
    });
    Ok(())
}

/// The customer's open renewal invoices whose collection failed (attempted, still open):
/// the invoices that made it delinquent and their subscription past due. A declined first
/// invoice of an incomplete subscription is not one: it set neither.
fn failed_invoices(st: &Step, customer: &str) -> Vec<Invoice> {
    st.all_by::<Invoice>("customer", customer)
        .into_iter()
        .filter(|i| {
            i.billing_reason == BillingReason::SubscriptionCycle
                && i.status == InvStatus::Open
                && i.attempt_count > 0
        })
        .cloned()
        .collect()
}

/// The customer delinquent and the subscription past due, each announced if it changed.
fn fall_past_due(st: &mut Step, customer: &str, sub: &str) {
    st.update::<Customer>(customer, |c| c.delinquent = true, CUSTOMER_UPDATED);
    st.update::<Subscription>(sub, |s| s.status = SubStatus::PastDue, SUB_UPDATED);
}

/// Retry `attempt` (from 0) of an open renewal invoice. Stale unless the invoice is open and
/// payable (its customer live) and its subscription has not ended.
pub(crate) fn retry_payment(run: &mut Run, invoice: &str, attempt: u32) -> Result<(), FlowError> {
    let inv = run.live::<Invoice>(invoice)?.clone();
    payable(run, invoice).map_err(when_queued)?;
    let sub = inv
        .subscription
        .clone()
        .ok_or(FlowError::Stale("the invoice has no subscription"))?;
    let s = running(run, &sub)?;
    if s.status == SubStatus::Incomplete {
        return Err(FlowError::Stale("the subscription is incomplete"));
    }
    run.step(1, |st| {
        if pay_as(st, invoice, None, PayEvents::Updated, None) {
            // Recovery clears what no other failed invoice still holds (see `claims`).
            let failed = failed_invoices(st, &inv.customer);
            if failed.is_empty() {
                st.update::<Customer>(&inv.customer, |c| c.delinquent = false, CUSTOMER_UPDATED);
            }
            if failed
                .iter()
                .all(|i| i.subscription.as_deref() != Some(&sub))
            {
                st.update::<Subscription>(&sub, |x| x.status = SubStatus::Active, SUB_UPDATED);
            }
            return;
        }
        let next = usize::try_from(attempt)
            .ok()
            .and_then(|a| st.rates().retry_schedule.get(a + 1).copied());
        // A.7: a second invoice.updated after the attempt's: the next attempt's time, or at
        // the end of dunning no next attempt and no more advancing (only auto_advance turns
        // false; the invoice stays open).
        let at = next.map(|wait| st.now().plus(wait));
        st.update::<Invoice>(
            invoice,
            |i| {
                i.next_payment_attempt = at;
                if at.is_none() {
                    i.auto_advance = false;
                }
            },
            INVOICE_UPDATED,
        );
        match next {
            Some(wait) => st.queue(
                wait,
                TaskClass::Scheduled,
                Flow::RetryPayment {
                    invoice: invoice.to_owned(),
                    attempt: attempt + 1,
                },
            ),
            // The end of dunning: the subscription is canceled; the invoice stays open and
            // the customer delinquent.
            None => {
                let now = st.now();
                stop_drafts(st, &sub);
                st.update::<Subscription>(
                    &sub,
                    |x| {
                        x.status = SubStatus::Canceled;
                        x.canceled_at = Some(now);
                        x.ended_at = Some(now);
                        x.cancellation_reason = Some(PAYMENT_FAILED.to_owned());
                    },
                    SUB_DELETED,
                );
            }
        }
    });
    Ok(())
}

/// Stale unless the subscription is still incomplete. Its open first invoice is voided.
pub(crate) fn expire_incomplete(run: &mut Run, sub: &str) -> Result<(), FlowError> {
    let s = run.live::<Subscription>(sub)?.clone();
    if s.status != SubStatus::Incomplete {
        return Err(FlowError::Stale("the subscription is no longer incomplete"));
    }
    let open = s.latest_invoice.clone().filter(|i| {
        run.live::<Invoice>(i)
            .is_ok_and(|i| i.status == InvStatus::Open)
    });
    run.step(1, |st| {
        let now = st.now();
        st.update::<Subscription>(
            sub,
            |x| {
                x.status = SubStatus::IncompleteExpired;
                x.ended_at = Some(now);
            },
            SUB_UPDATED,
        );
        if let Some(invoice) = &open {
            void(st, invoice);
        }
    });
    Ok(())
}

pub(crate) fn cancel(run: &mut Run, id: &str, at_period_end: bool) -> Result<(), FlowError> {
    let s = run.live::<Subscription>(id)?.clone();
    if s.status.ended() {
        return Err(FlowError::Refused("the subscription has ended"));
    }
    if s.status == SubStatus::Incomplete {
        return Err(FlowError::Refused(
            "an incomplete subscription expires rather than being canceled",
        ));
    }
    if at_period_end && s.cancel_at_period_end {
        return Err(FlowError::Refused(
            "the subscription already cancels at its period end",
        ));
    }
    let end = period_end(&items_of(
        run.all_by::<SubscriptionItem>("subscription", id),
        id,
    ));
    let now = run.now();
    run.step(1, |st| {
        if at_period_end {
            st.update::<Subscription>(
                id,
                |x| {
                    x.cancel_at_period_end = true;
                    x.cancel_at = Some(end);
                    x.canceled_at = Some(now);
                    x.cancellation_reason = Some(REQUESTED.to_owned());
                },
                SUB_UPDATED,
            );
            st.queue(
                until(now, end),
                TaskClass::Scheduled,
                Flow::EndAtPeriodEnd {
                    subscription: id.to_owned(),
                },
            );
        } else {
            stop_drafts(st, id);
            st.update::<Subscription>(
                id,
                |x| {
                    x.status = SubStatus::Canceled;
                    x.canceled_at = Some(now);
                    x.ended_at = Some(now);
                    x.cancellation_reason = Some(REQUESTED.to_owned());
                },
                SUB_DELETED,
            );
        }
    });
    Ok(())
}

/// A subscription ending by a cancel, its period end or the end of dunning: each of its
/// drafts stops advancing (`auto_advance: false`, `automatically_finalizes_at` cleared),
/// announced by `invoice.updated`, and stays a draft, so its queued collection is stale.
/// Its open invoices are left as they are. (The customer-delete cascade marks its drafts
/// uncollectible instead: A.3.)
fn stop_drafts(st: &mut Step, sub: &str) {
    let drafts: Vec<String> = st
        .all_by::<Invoice>("subscription", sub)
        .into_iter()
        .filter(|i| i.status == InvStatus::Draft)
        .map(|i| i.id.clone())
        .collect();
    for draft in drafts {
        st.update::<Invoice>(
            &draft,
            |i| {
                i.auto_advance = false;
                i.automatically_finalizes_at = None;
            },
            INVOICE_UPDATED,
        );
    }
}

/// Stale unless the subscription is still set to cancel at its period end and has not
/// ended. It ends at its period end: run late (activity was off), `ended_at` is still the
/// period end.
pub(crate) fn end_at_period_end(run: &mut Run, sub: &str) -> Result<(), FlowError> {
    let s = running(run, sub)?;
    if !s.cancel_at_period_end {
        return Err(FlowError::Stale("the subscription no longer cancels"));
    }
    let end = period_end(&items_of(
        run.all_by::<SubscriptionItem>("subscription", sub),
        sub,
    ))
    .min(run.now());
    run.step(1, |st| {
        stop_drafts(st, sub);
        st.update::<Subscription>(
            sub,
            |x| {
                x.status = SubStatus::Canceled;
                x.ended_at = Some(end);
            },
            SUB_DELETED,
        );
    });
    Ok(())
}

pub(crate) fn update(run: &mut Run, id: &str, note: String) -> Result<(), FlowError> {
    if run.live::<Subscription>(id)?.status.ended() {
        return Err(FlowError::Refused("the subscription has ended"));
    }
    run.step(1, |st| {
        st.update::<Subscription>(
            id,
            |x| {
                x.metadata.insert("note".to_owned(), note);
            },
            SUB_UPDATED,
        )
    });
    Ok(())
}

/// The customer's subscriptions that have not ended, in creation order: what deleting it
/// ends. Read before its deletion's first step.
pub(crate) fn to_end_with(run: &Run, customer: &str) -> Vec<Subscription> {
    run.all_by::<Subscription>("customer", customer)
        .into_iter()
        .filter(|s| !s.status.ended())
        .cloned()
        .collect()
}

/// One step of the customer-delete cascade (A.3): the subscription's drafts become
/// uncollectible, then it is canceled, or, incomplete, expires. Its open invoices stay open.
pub(crate) fn end_with_customer(st: &mut Step, sub: &Subscription) {
    let drafts: Vec<String> = st
        .all_by::<Invoice>("subscription", &sub.id)
        .into_iter()
        .filter(|i| i.status == InvStatus::Draft)
        .map(|i| i.id.clone())
        .collect();
    for draft in drafts {
        mark_uncollectible(st, &draft);
    }
    let now = st.now();
    if sub.status == SubStatus::Incomplete {
        st.update::<Subscription>(
            &sub.id,
            |x| {
                x.status = SubStatus::IncompleteExpired;
                x.ended_at = Some(now);
            },
            SUB_UPDATED,
        );
    } else {
        // A cancel at the period end requested before keeps its reason and time.
        st.update::<Subscription>(
            &sub.id,
            |x| {
                x.status = SubStatus::Canceled;
                x.canceled_at = x.canceled_at.or(Some(now));
                x.ended_at = Some(now);
            },
            SUB_DELETED,
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    fn at(y: i32, m: u32, d: u32) -> SimTime {
        let t = chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(12, 30, 0)
            .unwrap();
        SimTime(t.and_utc().timestamp_millis())
    }

    const MONTHLY: Recurring = Recurring {
        interval: Interval::Month,
        interval_count: 1,
    };

    #[test]
    fn periods_follow_the_anchor_and_keep_the_time_of_day() {
        let anchor = at(2026, 1, 31);
        assert_eq!(nth_period_end(anchor, MONTHLY, 1), at(2026, 2, 28));
        assert_eq!(nth_period_end(anchor, MONTHLY, 2), at(2026, 3, 31));
        assert_eq!(
            period_end_after(anchor, MONTHLY, at(2026, 2, 28)),
            at(2026, 3, 31)
        );
        let yearly = Recurring {
            interval: Interval::Year,
            interval_count: 1,
        };
        let leap = at(2028, 2, 29);
        assert_eq!(nth_period_end(leap, yearly, 1), at(2029, 2, 28));
        assert_eq!(nth_period_end(leap, yearly, 4), at(2032, 2, 29));
        let fortnight = Recurring {
            interval: Interval::Week,
            interval_count: 2,
        };
        assert_eq!(nth_period_end(anchor, fortnight, 1), at(2026, 2, 14));
    }
}
