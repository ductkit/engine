//! The invoice flows (spec 8.4): pending invoice items, a one-off invoice and its outcomes,
//! an invoice's metadata, and the `webhooks_delivered_at` fill-in.
//!
//! `draft_invoice`, `finalize`, `pay`, `void` and `mark_uncollectible` are the primitives the
//! subscription flows share: each writes inside its caller's step and knows nothing of
//! one-off invoices. An invoice's amounts are not stored but summed over its live lines
//! (spec 6.1), so every step that changes its lines also writes the invoice, after them.
//!
//! Amounts are in the minor unit; no invoice totals more than 99,999,999 (spec 8.4, value
//! rules).

use std::collections::BTreeMap;
use std::time::Duration;

use super::payments::{MAX_AMOUNT, attempt_payment, create_intent};
use super::{Ev, FROM_V1, Flow, FlowDecl, FlowError, Outcome, Request, Run, StepDecl};
use crate::registry::ObjectType;
use crate::rng::SimRng;
use crate::tags::{Claim, Tag};
use crate::tasks::TaskClass;
use crate::time::SimTime;
use crate::truth::Origin;
use crate::types::customer::Customer;
use crate::types::invoice::{BillingReason, CollectionMethod, InvStatus, Invoice};
use crate::types::invoice_item::InvoiceItem;
use crate::types::invoice_line_item::InvoiceLineItem;
use crate::types::invoice_payment::{InpayStatus, InvoicePayment};
use crate::types::payment_intent::{CancellationReason, PaymentIntent, PiStatus};
use crate::types::price::Price;
use crate::write::{Announce, Evidence, Step, WhenOff};

/// How a one-off invoice ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InvoiceOutcome {
    /// Finalized, then paid.
    Paid,
    /// Finalized, its payment declined, then voided.
    FailedThenVoid,
    /// Finalized, then marked uncollectible.
    Uncollectible,
    /// Deleted while a draft, with its items.
    DeletedDraft,
}

/// A customer's first invoice or invoice item sets its currency, announced first (T.3, A.4).
const CURRENCY_SET: Ev = Ev::Opt("customer.updated");

/// The customer's first pending item sets its currency: `customer.updated` first (T.3).
pub(crate) static CREATE_INVOICE_ITEM: FlowDecl = FlowDecl {
    name: "create_invoice_item",
    steps: &[StepDecl {
        name: "create",
        origin: Origin::Request,
        request: Request::Own,
        events: &[CURRENCY_SET, Ev::One("invoiceitem.created")],
        tag: Tag::Calibrated("T.3"),
        otherwise: &[],
    }],
};

/// A pending item, or one on a draft; on a draft its line goes too and the draft is updated
/// (A.9's log).
pub(crate) static DELETE_INVOICE_ITEM: FlowDecl = FlowDecl {
    name: "delete_invoice_item",
    steps: &[StepDecl {
        name: "delete",
        origin: Origin::Request,
        request: Request::Own,
        events: &[Ev::One("invoiceitem.deleted"), Ev::Opt("invoice.updated")],
        tag: Tag::Calibrated("A.9, A.24"),
        otherwise: &[],
    }],
};

// The one-off invoice's declared steps; a run takes `ADD_ITEM` once per line.
const CREATE: u32 = 1;
const ADD_ITEM: u32 = 2;
const FINALIZE: u32 = 3;
const PAY: u32 = 4;
const VOID: u32 = 5;
const UNCOLLECTIBLE: u32 = 6;
const DELETE_DRAFT: u32 = 7;

/// Each step is a request of its own, as each is its own API call (A.9): create the draft,
/// add each item, then by outcome finalize and pay; finalize, fail and void; finalize and
/// mark uncollectible; or delete the draft. A zero-amount invoice has no intent, invoice
/// payment or charge, and finalizing it pays it (A.12): its run takes no pay step.
pub(crate) static ONE_OFF_INVOICE: FlowDecl = FlowDecl {
    name: "one_off_invoice",
    steps: &[
        StepDecl {
            name: "create",
            origin: Origin::Request,
            request: Request::Own,
            events: &[CURRENCY_SET, Ev::One("invoice.created")],
            // A.9 records `invoice.created` first; the customer's currency, set by a first
            // invoice, is a claim of its own (assumed).
            tag: Tag::Calibrated("A.9"),
            otherwise: &[],
        },
        StepDecl {
            name: "add item",
            origin: Origin::Request,
            request: Request::Own,
            events: &[Ev::One("invoiceitem.created"), Ev::One("invoice.updated")],
            tag: Tag::Calibrated("A.9"),
            otherwise: &[],
        },
        StepDecl {
            name: "finalize",
            origin: Origin::Request,
            request: Request::Own,
            events: &[
                Ev::One("payment_intent.created"),
                Ev::One("invoice.updated"),
                Ev::One("invoice.finalized"),
            ],
            tag: Tag::Calibrated("A.9"),
            otherwise: &[Outcome {
                name: "finalize (zero amount)",
                events: &[
                    Ev::One("invoice.updated"),
                    Ev::One("invoice.finalized"),
                    Ev::One("invoice.paid"),
                    Ev::One("invoice.payment_succeeded"),
                ],
                tag: Tag::Assumed(
                    "A.12 recorded a zero-total invoice paid directly when finalized \
                     (invoice.updated, invoice.paid, invoice.payment_succeeded, no payment \
                     objects); whether invoice.finalized is sent, and where, was not recorded",
                ),
            }],
        },
        StepDecl {
            name: "pay (paid)",
            origin: Origin::Request,
            request: Request::Own,
            events: &[
                Ev::Opt("payment_method.attached"),
                Ev::One("charge.succeeded"),
                Ev::One("payment_intent.succeeded"),
                Ev::One("invoice_payment.paid"),
                Ev::One("invoice.updated"),
                Ev::One("invoice.paid"),
                Ev::One("invoice.payment_succeeded"),
            ],
            tag: Tag::Calibrated("A.9"),
            otherwise: &[Outcome {
                name: "pay (declined)",
                events: &[
                    Ev::Opt("payment_method.attached"),
                    Ev::One("charge.failed"),
                    Ev::One("payment_intent.payment_failed"),
                    Ev::One("invoice.updated"),
                    Ev::One("invoice.payment_failed"),
                ],
                tag: Tag::Assumed(
                    "A.6 saw charge.failed, payment_intent.payment_failed, ..., \
                     invoice.updated, invoice.payment_failed for a renewal's payment, with \
                     subscription events between; A.9 declined no card",
                ),
            }],
        },
        StepDecl {
            name: "void",
            origin: Origin::Request,
            request: Request::Own,
            events: &[
                Ev::One("invoice.updated"),
                Ev::One("invoice.voided"),
                Ev::One("payment_intent.canceled"),
            ],
            tag: Tag::Calibrated("A.11"),
            otherwise: &[],
        },
        StepDecl {
            name: "mark uncollectible",
            origin: Origin::Request,
            request: Request::Own,
            events: &[
                Ev::One("invoice.updated"),
                Ev::One("invoice.marked_uncollectible"),
            ],
            // A.3 recorded this order when a subscription's drafts became uncollectible;
            // A.11 marked an open invoice uncollectible.
            tag: Tag::Calibrated("A.3, A.11"),
            otherwise: &[],
        },
        StepDecl {
            name: "delete the draft",
            origin: Origin::Request,
            request: Request::Own,
            events: &[Ev::Each("invoiceitem.deleted"), Ev::One("invoice.deleted")],
            tag: Tag::Calibrated("A.10"),
            otherwise: &[],
        },
    ],
};

/// Sets `metadata.note`; the same note again changes nothing and emits nothing.
pub(crate) static UPDATE_INVOICE: FlowDecl = FlowDecl {
    name: "update_invoice",
    steps: &[StepDecl {
        name: "update",
        origin: Origin::Request,
        request: Request::Own,
        events: &[Ev::Opt("invoice.updated")],
        tag: FROM_V1,
        otherwise: &[],
    }],
};

/// Queued about 5 s after `invoice.finalized` and after `invoice.paid`, as a fill-in. Silent
/// (S.d); with the switch off, `invoice.updated`.
pub(crate) static WEBHOOKS_DELIVERED: FlowDecl = FlowDecl {
    name: "webhooks_delivered",
    steps: &[StepDecl {
        name: "set webhooks_delivered_at",
        origin: Origin::Time,
        request: Request::Own,
        events: &[Ev::Opt("invoice.updated")],
        tag: Tag::Calibrated("S.d"),
        otherwise: &[],
    }],
};

/// The claims of these flows beyond their steps' event orders.
pub(crate) fn claims() -> Vec<Claim> {
    vec![
        Claim {
            area: "webhooks_delivered",
            what: "webhooks_delivered_at is set with no event",
            tag: Tag::Calibrated("S.d"),
        },
        Claim {
            area: "webhooks_delivered",
            what: "webhooks_delivered_at is set about 5 s after invoice.finalized or \
                   invoice.paid, once; with silent changes off, invoice.updated announces it",
            tag: Tag::Assumed("spec 8.4 and 8.6: the delay is assumed, the switch rule decided"),
        },
        Claim {
            area: "renew_subscription",
            what: "a joined item's invoice is set with no event (no invoiceitem.updated exists)",
            tag: Tag::Calibrated("B.10"),
        },
        Claim {
            area: "renew_subscription",
            what: "with silent changes off, pending items do not join invoices",
            tag: Tag::Assumed("spec 8.6 decides it by hand"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a one-off invoice takes up none of the customer's pending invoice items: \
                   they stay pending, and its total is its own lines'",
            tag: Tag::Calibrated("T.9"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a one-off draft has auto_advance false and period_start == period_end == \
                   created",
            tag: Tag::Calibrated("T.9"),
        },
        Claim {
            area: "renew_subscription",
            what: "a renewal invoice (subscription_cycle) covers the period just ended: \
                   period_start the old period's start, period_end its end, which is the \
                   invoice's created when the renewal runs on time; a first invoice \
                   (subscription_create) has period_start == period_end == created",
            tag: Tag::Calibrated("T.15"),
        },
        Claim {
            area: "renew_subscription",
            what: "a renewal run late (activity was off) is created when it runs, after its \
                   period_end",
            tag: Tag::Assumed("spec 8.5 freezes scheduled tasks; T.15's renewal ran on time"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a paid invoice has auto_advance false, a subscription's included",
            tag: Tag::Calibrated("T.15"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a subscription invoice's auto_advance turns false in the write that pays it \
                   (announced with invoice.paid, or invoice.finalized for a zero amount)",
            tag: Tag::Assumed(
                "T.15 read the paid invoices afterwards, not when the change happens",
            ),
        },
        Claim {
            area: "renew_subscription",
            what: "pending items in the invoice's currency join a renewal's draft when it is \
                   created, after its own lines, so their lines list first; oldest first, \
                   until the next would take the total above 99,999,999",
            tag: Tag::Assumed(
                "K.10 saw a renewal's pending item join and list first; several items and an \
                 item above the maximum were not run",
            ),
        },
        Claim {
            area: "one_off_invoice",
            what: "the payment intent is created at finalization, and the invoice payment \
                   open with no event of its own",
            tag: Tag::Calibrated("A.9, B.11"),
        },
        Claim {
            area: "one_off_invoice",
            what: "no event payload shows an open invoice payment: the invoice's payments are \
                   only expanded, never in events, and the payment's first event is \
                   invoice_payment.paid; a consumer lists /v1/invoice_payments or expands \
                   payments to see one (a hazard, as on Stripe)",
            tag: Tag::Calibrated("B.11, H.12"),
        },
        Claim {
            area: "one_off_invoice",
            what: "the pay step sends invoice_payment.paid in the same step as the rest, after \
                   payment_intent.succeeded and before invoice.updated",
            tag: Tag::Assumed(
                "known deviation: the A.9 log saw invoice_payment.paid up to 9 s after \
                 invoice.paid (in one run; in the same second in the others), its place \
                 within that second not recorded (A.5 listed it before invoice.paid); the \
                 delay is not modelled",
            ),
        },
        Claim {
            area: "one_off_invoice",
            what: "voiding leaves the invoice payment open and cancels the intent",
            tag: Tag::Calibrated("A.11"),
        },
        Claim {
            area: "one_off_invoice",
            what: "marking an invoice uncollectible leaves its invoice payment and intent open",
            tag: Tag::Calibrated("A.11"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a zero-amount invoice creates no payment intent, invoice payment or charge, \
                   and is paid when it is finalized (invoice.paid, invoice.payment_succeeded)",
            tag: Tag::Calibrated("A.12"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a zero-amount invoice cannot be failed and voided or marked uncollectible: \
                   named, the outcome is refused; drawn, it is paid",
            tag: Tag::Assumed("follows from A.12: an open zero-amount invoice never exists"),
        },
        Claim {
            area: "one_off_invoice",
            what: "an intent canceled by voiding its invoice has cancellation_reason void_invoice",
            tag: Tag::Calibrated("A.11"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a deleted customer's draft can still be finalized, its number prefix, \
                   email and name taken from the customer's last state; its open invoices can \
                   be voided or marked uncollectible but not paid: a request to pay one is \
                   refused and a queued attempt is dropped, and no card is attached to a \
                   deleted customer",
            tag: Tag::Assumed(
                "A.3 recorded only that a hand-made draft stays a draft when its customer is \
                 deleted; finalizing or paying it was not tried",
            ),
        },
        Claim {
            area: "one_off_invoice",
            what: "an invoice's customer email and name follow the customer until it is \
                   finalized, then are frozen",
            tag: Tag::Documented(
                "https://docs.stripe.com/api/invoices/object#invoice_object-customer_email",
            ),
        },
        Claim {
            area: "delete_customer",
            what: "a draft marked uncollectible by the customer-delete cascade freezes its \
                   customer email and name from the customer's last state, so its \
                   invoice.updated does not list them",
            tag: Tag::Assumed(
                "A.3 did not read the copies; finalize's deleted-customer ruling is applied",
            ),
        },
        Claim {
            area: "one_off_invoice",
            what: "a draft shows its customer's current name: a rename of the customer shows \
                   in the draft's customer_name at once",
            tag: Tag::Calibrated("T.11"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a draft's customer_email follows its customer's email in the same way",
            tag: Tag::Assumed(
                "T.11 read customer_name only; the documented rule for customer_email is the \
                 one_off_invoice claim that cites the invoice object's customer_email field",
            ),
        },
        Claim {
            area: "one_off_invoice",
            what: "a draft's customer email and name are read as of the same moment, and a \
                   draft whose customer was deleted shows the customer's last values",
            tag: Tag::Assumed("T.11 renamed a live customer; a deleted one was not tried"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a customer change that changes a draft's customer_name or customer_email \
                   sends no invoice.updated, with silent changes on or off",
            tag: Tag::Assumed("T.11 did not read whether an invoice.updated was sent"),
        },
        Claim {
            area: "one_off_invoice",
            what: "the pay step attaches a card to the customer first if it has none",
            tag: Tag::Assumed("spec 8.4 pay_invoice; the position was not observed"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a customer's first invoice sets its currency, announced by customer.updated \
                   before invoice.created",
            tag: Tag::Assumed(
                "A.4's log saw customer.updated (currency) before a first subscription \
                 invoice's invoice.created",
            ),
        },
        Claim {
            area: "create_invoice_item",
            what: "a customer's first invoice item sets its currency, announced by \
                   customer.updated",
            tag: Tag::Calibrated("T.3"),
        },
        Claim {
            area: "one_off_invoice",
            what: "an invoice's number is its customer's invoice prefix, a hyphen and the \
                   customer's four-digit invoice sequence",
            tag: Tag::Assumed("no calibration row read an invoice number"),
        },
        Claim {
            area: "one_off_invoice",
            what: "a line or invoice item bills an active one-time price, and an invoice's \
                   lines share its currency",
            tag: Tag::Assumed("not tried in calibration"),
        },
        Claim {
            area: "update_invoice",
            what: "an invoice's metadata may change in every status",
            tag: Tag::Assumed(
                "carried from v1 (churn.invoice.update changed any live invoice's \
                 metadata.note); not tried in calibration",
            ),
        },
        Claim {
            area: "delete_invoice_item",
            what: "an invoice item is deleted only while pending or on a draft",
            tag: Tag::Assumed("not tried in calibration"),
        },
    ]
}

const CUSTOMER_UPDATED: Announce = Announce::Events(&["customer.updated"]);
const INVOICE_CREATED: Announce = Announce::Events(&["invoice.created"]);
const INVOICE_UPDATED: Announce = Announce::Events(&["invoice.updated"]);
const INVOICE_FINALIZED: Announce = Announce::Events(&["invoice.updated", "invoice.finalized"]);
const INVOICE_FINALIZED_PAID: Announce = Announce::Events(&[
    "invoice.updated",
    "invoice.finalized",
    "invoice.paid",
    "invoice.payment_succeeded",
]);
const INVOICE_PAID: Announce = Announce::Events(&[
    "invoice.updated",
    "invoice.paid",
    "invoice.payment_succeeded",
]);
const INVOICE_PAYMENT_FAILED: Announce =
    Announce::Events(&["invoice.updated", "invoice.payment_failed"]);
// The same, without `invoice.updated`: the steps whose recorded order lists none (A.4, A.5).
const INVOICE_FINALIZED_BARE: Announce = Announce::Events(&["invoice.finalized"]);
const INVOICE_FINALIZED_PAID_BARE: Announce = Announce::Events(&[
    "invoice.finalized",
    "invoice.paid",
    "invoice.payment_succeeded",
]);
const INVOICE_PAID_BARE: Announce =
    Announce::Events(&["invoice.paid", "invoice.payment_succeeded"]);
const INVOICE_PAYMENT_FAILED_BARE: Announce = Announce::Events(&["invoice.payment_failed"]);
const INVOICE_VOIDED: Announce = Announce::Events(&["invoice.updated", "invoice.voided"]);
const INVOICE_UNCOLLECTIBLE: Announce =
    Announce::Events(&["invoice.updated", "invoice.marked_uncollectible"]);
const INVOICE_DELETED: Announce = Announce::Events(&["invoice.deleted"]);
const ITEM_CREATED: Announce = Announce::Events(&["invoiceitem.created"]);
const ITEM_DELETED: Announce = Announce::Events(&["invoiceitem.deleted"]);
const INPAY_PAID: Announce = Announce::Events(&["invoice_payment.paid"]);
const PI_CANCELED: Announce = Announce::Events(&["payment_intent.canceled"]);
/// A pending item joining an invoice: no `invoiceitem.updated` exists (B.10). With the
/// switch off, pending items do not join (spec 8.6).
pub(crate) const ITEM_JOINED: Announce = Announce::Silent {
    evidence: Evidence::NoEventType,
    when_off: WhenOff::ByHand,
};
/// `webhooks_delivered_at` set with no event (S.d).
pub(crate) const DELIVERED: Announce = Announce::Silent {
    evidence: Evidence::Calibrated("S.d"),
    when_off: WhenOff::Announce("invoice.updated"),
};

/// How long after `invoice.finalized` or `invoice.paid` the invoice's
/// `webhooks_delivered_at` is set (spec 8.4: assumed).
const WEBHOOKS_DELAY: Duration = Duration::from_secs(5);

/// A line to bill on an invoice, at its price's current unit amount.
pub struct NewLine {
    pub price: String,
    pub quantity: u64,
    /// The subscription item billed, for a subscription's line.
    pub subscription_item: Option<String>,
    /// The invoice item billed, for an item's line.
    pub invoice_item: Option<String>,
    pub period_start: SimTime,
    pub period_end: SimTime,
}

/// Creates a draft in `currency` with `lines`, then, with `join` and while silent changes
/// are on, joins the customer's pending invoice items in the invoice's currency, oldest
/// first, while the subtotal stays at most 99,999,999 (see `joining`). The customer's first
/// invoice sets its currency (`customer.updated`). Announced with `invoice.created`; the
/// lines are announced by it. A subscription's invoice bills its cycle and advances on its
/// own; any other is manual.
///
/// Panics if the customer is not live, or a line's price is not live or is in another
/// currency.
pub(crate) fn draft_invoice(
    step: &mut Step,
    customer: &str,
    subscription: Option<&str>,
    currency: &str,
    lines: Vec<NewLine>,
    join: bool,
) -> String {
    let reason = match subscription {
        Some(_) => BillingReason::SubscriptionCycle,
        None => BillingReason::Manual,
    };
    draft_invoice_as(
        step,
        customer,
        subscription,
        currency,
        lines,
        join,
        reason,
        None,
        None,
    )
}

/// `draft_invoice` with its billing reason, `automatically_finalizes_at` and period given: a
/// renewal's invoice covers the period just ended (T.15); with `None`, `period_start` and
/// `period_end` are its creation time, as a first or one-off invoice's are (T.9, T.15).
#[allow(clippy::too_many_arguments)]
pub(crate) fn draft_invoice_as(
    step: &mut Step,
    customer: &str,
    subscription: Option<&str>,
    currency: &str,
    lines: Vec<NewLine>,
    join: bool,
    billing_reason: BillingReason,
    automatically_finalizes_at: Option<SimTime>,
    period: Option<(SimTime, SimTime)>,
) -> String {
    assert!(
        step.get::<Customer>(customer).is_some(),
        "a draft invoice for {customer}, which is not live"
    );
    set_customer_currency(step, customer, currency);
    let id = step.new_id(ObjectType::Invoice);
    let now = step.now();
    let (period_start, period_end) = period.unwrap_or((now, now));
    let invoice = Invoice {
        id: id.clone(),
        created: now,
        customer: customer.to_owned(),
        subscription: subscription.map(str::to_owned),
        status: InvStatus::Draft,
        number: None,
        currency: currency.to_owned(),
        collection_method: CollectionMethod::ChargeAutomatically,
        auto_advance: subscription.is_some(),
        automatically_finalizes_at,
        finalized_at: None,
        paid_at: None,
        voided_at: None,
        marked_uncollectible_at: None,
        webhooks_delivered_at: None,
        attempt_count: 0,
        next_payment_attempt: None,
        period_start,
        period_end,
        billing_reason,
        metadata: BTreeMap::new(),
        // A draft renders its customer's current values (T.11 for the name); the copies are
        // taken when it leaves `draft`.
        customer_email: None,
        customer_name: None,
    };
    step.create(id.clone(), invoice, INVOICE_CREATED);
    for line in lines {
        add_line(step, &id, line);
    }
    if join && step.silent_on() {
        join_pending(step, &id);
    }
    id
}

/// What finalizing left: an open invoice to pay, or a zero-amount invoice already paid.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Finalized {
    Open,
    Paid,
}

/// Draft to open: numbers the invoice, copies the customer's email and name, which are
/// frozen from then on (they follow the customer while a draft: Stripe's API reference),
/// creates its payment intent (`payment_intent.created`) and an open invoice payment,
/// announced by the invoice (B.11). A zero-amount invoice is paid instead, with no payment
/// objects (A.12): it is never open, and the caller must not `pay` it, which the result
/// says. A deleted customer's draft is finalized too, the prefix, email and name taken from
/// the customer's last state (see `claims`). Queues `WebhooksDelivered` 5 s later.
///
/// Panics if the invoice is not a live draft, or its customer never existed.
pub(crate) fn finalize(step: &mut Step, invoice: &str) -> Finalized {
    finalize_as(step, invoice, true)
}

/// `finalize`, its invoice write announced with `invoice.updated` or, without `updated`,
/// with only `invoice.finalized` (and `invoice.paid`, `invoice.payment_succeeded`).
pub(crate) fn finalize_as(step: &mut Step, invoice: &str, updated: bool) -> Finalized {
    let inv = live_invoice(step, invoice);
    assert_eq!(inv.status, InvStatus::Draft, "finalizing {invoice}");
    let total = subtotal(step, invoice);
    let number = next_number(step, &inv.customer);
    let copies = customer_copies(step, &inv.customer);
    let now = step.now();
    // The invoice is written before its intent and payment: an event of this step still
    // shows them, as it shows the state at the end of its step (D.2).
    step.update::<Invoice>(
        invoice,
        |i| {
            i.number = Some(number);
            i.finalized_at = Some(now);
            if let Some((email, name)) = copies {
                i.customer_email = email;
                i.customer_name = name;
            }
            if total == 0 {
                i.status = InvStatus::Paid;
                i.paid_at = Some(now);
                i.auto_advance = false;
            } else {
                i.status = InvStatus::Open;
            }
        },
        match (total == 0, updated) {
            (true, true) => INVOICE_FINALIZED_PAID,
            (true, false) => INVOICE_FINALIZED_PAID_BARE,
            (false, true) => INVOICE_FINALIZED,
            (false, false) => INVOICE_FINALIZED_BARE,
        },
    );
    if total > 0 {
        let intent = create_intent(
            step,
            Some(&inv.customer),
            total,
            &inv.currency,
            Some(invoice),
        );
        let id = step.new_id(ObjectType::InvoicePayment);
        let payment = InvoicePayment {
            id: id.clone(),
            created: now,
            invoice: invoice.to_owned(),
            payment_intent: intent,
            amount_requested: total,
            amount_paid: None,
            currency: inv.currency.clone(),
            status: InpayStatus::Open,
            paid_at: None,
        };
        step.create(id, payment, Announce::ByParent);
    }
    queue_webhooks_delivered(step, invoice);
    if total == 0 {
        Finalized::Paid
    } else {
        Finalized::Open
    }
}

/// Whether the open invoice may be paid now: its customer is live. A deleted customer pays
/// nothing (see `claims`): `Refused` before any write, for a request; a queued task maps it
/// with `when_queued`, so the queue drops it. Every caller of `pay` checks this first.
pub(crate) fn payable(run: &Run, invoice: &str) -> Result<(), FlowError> {
    let inv = run.live::<Invoice>(invoice)?;
    if inv.status != InvStatus::Open {
        return Err(FlowError::Refused("the invoice is not open"));
    }
    match run.live::<Customer>(&inv.customer) {
        Ok(_) => Ok(()),
        Err(FlowError::Deleted(_)) => Err(FlowError::Refused("the invoice's customer is deleted")),
        Err(e) => Err(e),
    }
}

/// A refusal met by a queued task: the world moved on since it was queued, so the task is
/// `Stale`, which the queue drops.
pub(crate) fn when_queued(e: FlowError) -> FlowError {
    match e {
        FlowError::Refused(why) => FlowError::Stale(why),
        other => other,
    }
}

/// One attempt to pay an open invoice; whether it is paid. The customer pays with its
/// attached card, attaching one first if it has none. Every attempt confirms the invoice
/// payment's one intent again, with a new charge (A.7), and counts in `attempt_count`; a
/// declined attempt leaves the invoice payment open. Paid: the invoice payment is paid
/// (`invoice_payment.paid`) and `WebhooksDelivered` is queued 5 s later. `fail: None` draws
/// from `payment_failure_probability`, on the stream of the calling flow.
///
/// The caller must have checked `payable` before its first write: the customer is live.
///
/// Panics if the invoice is not live and open, its customer is not live, or it has no open
/// invoice payment (an open invoice always has one: a zero-amount invoice is paid when
/// finalized).
pub(crate) fn pay(step: &mut Step, invoice: &str, fail: Option<bool>) -> bool {
    pay_as(step, invoice, fail, PayEvents::Updated, None)
}

/// Which of a payment attempt's invoice writes `invoice.updated` announces: the recorded
/// orders differ (A.4 lists none, A.5 none for a paid renewal, A.6 one for a declined one).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PayEvents {
    /// Both outcomes.
    Updated,
    /// Neither.
    Bare,
    /// A declined attempt's only.
    UpdatedOnFailure,
}

/// `pay`, announcing the invoice as `events` says. A declined attempt's invoice write also
/// sets `next_payment_attempt` to `next` when it is given (the retry the caller queues; A.6 records that the field is set, its value is assumed);
/// otherwise it leaves it as it is.
pub(crate) fn pay_as(
    step: &mut Step,
    invoice: &str,
    fail: Option<bool>,
    events: PayEvents,
    next: Option<SimTime>,
) -> bool {
    let inv = live_invoice(step, invoice);
    assert_eq!(inv.status, InvStatus::Open, "paying {invoice}");
    assert!(
        step.get::<Customer>(&inv.customer).is_some(),
        "paying {invoice}, whose customer {} is not live: check `payable` first",
        inv.customer
    );
    let now = step.now();
    let payment = payments_of(step, invoice)
        .into_iter()
        .find(|p| p.status == InpayStatus::Open)
        .unwrap_or_else(|| panic!("{invoice} is open but has no open invoice payment"));
    let attempt = attempt_payment(step, &payment.payment_intent, true, fail);
    if attempt.succeeded {
        debug_assert!(payment.status.can_become(InpayStatus::Paid));
        step.update::<InvoicePayment>(
            &payment.id,
            |p| {
                p.status = InpayStatus::Paid;
                p.amount_paid = Some(p.amount_requested);
                p.paid_at = Some(now);
            },
            INPAY_PAID,
        );
        let how = match events {
            PayEvents::Updated => INVOICE_PAID,
            PayEvents::Bare | PayEvents::UpdatedOnFailure => INVOICE_PAID_BARE,
        };
        mark_paid(step, invoice, how);
    } else {
        let how = match events {
            PayEvents::Updated | PayEvents::UpdatedOnFailure => INVOICE_PAYMENT_FAILED,
            PayEvents::Bare => INVOICE_PAYMENT_FAILED_BARE,
        };
        step.update::<Invoice>(
            invoice,
            |i| {
                i.attempt_count += 1;
                if next.is_some() {
                    i.next_payment_attempt = next;
                }
            },
            how,
        );
    }
    attempt.succeeded
}

/// Open (or uncollectible) to void, whether or not its customer is live. Cancels the intent of each of its payments that is not
/// paid (`payment_intent.canceled`); the invoice payments stay open (A.11).
///
/// Panics if the invoice is not live, or neither open nor uncollectible.
pub(crate) fn void(step: &mut Step, invoice: &str) {
    let inv = live_invoice(step, invoice);
    assert!(
        matches!(inv.status, InvStatus::Open | InvStatus::Uncollectible),
        "voiding {invoice}, which is {:?}",
        inv.status
    );
    let now = step.now();
    for payment in payments_of(step, invoice) {
        let cancels = step
            .get::<PaymentIntent>(&payment.payment_intent)
            .is_some_and(|pi| pi.status.can_become(PiStatus::Canceled));
        if cancels {
            step.update::<PaymentIntent>(
                &payment.payment_intent,
                |pi| {
                    pi.status = PiStatus::Canceled;
                    pi.canceled_at = Some(now);
                    pi.cancellation_reason = Some(CancellationReason::VoidInvoice);
                },
                PI_CANCELED,
            );
        }
    }
    step.update::<Invoice>(
        invoice,
        |i| {
            i.status = InvStatus::Void;
            i.voided_at = Some(now);
        },
        INVOICE_VOIDED,
    );
}

/// Open (or, in the customer-delete cascade, a subscription's draft: A.3) to
/// uncollectible, whether or not its customer is live; its invoice payment and intent stay
/// open (A.11).
///
/// Panics if the invoice is not live, or neither open nor a draft.
pub(crate) fn mark_uncollectible(step: &mut Step, invoice: &str) {
    let inv = live_invoice(step, invoice);
    assert!(
        matches!(inv.status, InvStatus::Open | InvStatus::Draft),
        "marking {invoice} uncollectible, which is {:?}",
        inv.status
    );
    let now = step.now();
    // A draft leaving `draft` freezes its customer copies, as finalizing does.
    let copies = (inv.status == InvStatus::Draft)
        .then(|| customer_copies(step, &inv.customer))
        .flatten();
    step.update::<Invoice>(
        invoice,
        |i| {
            i.status = InvStatus::Uncollectible;
            i.marked_uncollectible_at = Some(now);
            if let Some((email, name)) = copies {
                i.customer_email = email;
                i.customer_name = name;
            }
        },
        INVOICE_UNCOLLECTIBLE,
    );
}

/// The customer's email and name, as a draft leaving `draft` freezes them: from its last
/// state, so a customer deleted in the same step still gives them (see `claims`).
fn customer_copies(step: &Step, customer: &str) -> Option<(Option<String>, Option<String>)> {
    step.last::<Customer>(customer)
        .map(|c| (c.email.clone(), c.name.clone()))
}

/// The open invoice paid by a charge, which counts as an attempt: `invoice.paid`,
/// `invoice.payment_succeeded`.
fn mark_paid(step: &mut Step, invoice: &str, how: Announce) {
    let now = step.now();
    step.update::<Invoice>(
        invoice,
        |i| {
            i.status = InvStatus::Paid;
            i.paid_at = Some(now);
            i.attempt_count += 1;
            // Paid: nothing left to attempt or advance (T.15).
            i.next_payment_attempt = None;
            i.auto_advance = false;
        },
        how,
    );
    queue_webhooks_delivered(step, invoice);
}

fn queue_webhooks_delivered(step: &mut Step, invoice: &str) {
    step.queue(
        WEBHOOKS_DELAY,
        TaskClass::FillIn,
        Flow::WebhooksDelivered {
            invoice: invoice.to_owned(),
        },
    );
}

fn live_invoice(step: &Step, invoice: &str) -> Invoice {
    step.get::<Invoice>(invoice)
        .unwrap_or_else(|| panic!("{invoice} is not a live invoice"))
        .clone()
}

/// The invoice's live lines, in creation order.
fn lines_of(step: &Step, invoice: &str) -> Vec<InvoiceLineItem> {
    step.all_by::<InvoiceLineItem>("invoice", invoice)
        .into_iter()
        .cloned()
        .collect()
}

/// The sum of the invoice's live lines: its subtotal, and with no discount or tax its total.
fn subtotal(step: &Step, invoice: &str) -> i64 {
    lines_of(step, invoice).iter().map(|l| l.amount).sum()
}

/// The invoice's live invoice payments, in creation order.
fn payments_of(step: &Step, invoice: &str) -> Vec<InvoicePayment> {
    step.all_by::<InvoicePayment>("invoice", invoice)
        .into_iter()
        .cloned()
        .collect()
}

/// The customer's next invoice number: its invoice prefix and the count of its numbered
/// invoices so far plus one, in four digits (`A1B2C3D4-0001`). A deleted customer's prefix is
/// read from its last state (see `claims`).
fn next_number(step: &Step, customer: &str) -> String {
    let prefix = step
        .last::<Customer>(customer)
        .map(|c| c.invoice_prefix.clone())
        .unwrap_or_else(|| panic!("numbering an invoice of {customer}, which never existed"));
    let numbered = step
        .all_by::<Invoice>("customer", customer)
        .into_iter()
        .filter(|i| i.number.is_some())
        .count();
    format!("{prefix}-{:04}", numbered + 1)
}

/// Sets the customer's currency, announced, if it has none yet.
fn set_customer_currency(step: &mut Step, customer: &str, currency: &str) {
    if step
        .get::<Customer>(customer)
        .is_some_and(|c| c.currency.is_none())
    {
        step.update::<Customer>(
            customer,
            |c| c.currency = Some(currency.to_owned()),
            CUSTOMER_UPDATED,
        );
    }
}

/// Creates a line of `invoice`, announced by it; returns its ID. It bills the price's unit
/// amount, frozen.
///
/// Panics if the price is not live or is in another currency than the invoice: callers
/// check both before their first write.
fn add_line(step: &mut Step, invoice: &str, line: NewLine) -> String {
    let price = step
        .get::<Price>(&line.price)
        .unwrap_or_else(|| panic!("a line of {}, which is not live", line.price))
        .clone();
    assert_eq!(
        step.get::<Invoice>(invoice).map(|i| i.currency.as_str()),
        Some(price.currency.as_str()),
        "a line of {invoice} in another currency"
    );
    let quantity = i64::try_from(line.quantity).expect("a quantity fits an i64");
    let id = step.new_id(ObjectType::InvoiceLineItem);
    let l = InvoiceLineItem {
        id: id.clone(),
        invoice: invoice.to_owned(),
        amount: price.unit_amount * quantity,
        currency: price.currency.clone(),
        description: None,
        quantity: line.quantity,
        unit_amount: price.unit_amount,
        price: price.id.clone(),
        subscription_item: line.subscription_item,
        invoice_item: line.invoice_item,
        period_start: line.period_start,
        period_end: line.period_end,
    };
    step.create(id.clone(), l, Announce::ByParent);
    id
}

/// Of `items` (live, in creation order), the pending items of `customer` in `currency` that
/// join an invoice whose lines sum to `subtotal`: oldest first, while the subtotal stays at
/// most 99,999,999. The first that would take it above stays pending, and so does every
/// later one.
fn joining<'a>(
    items: Vec<&'a InvoiceItem>,
    customer: &str,
    currency: &str,
    mut subtotal: i64,
) -> Vec<&'a InvoiceItem> {
    let mut joined = Vec::new();
    let pending = items
        .into_iter()
        .filter(|i| i.invoice.is_none() && i.customer == customer && i.currency == currency);
    for item in pending {
        match subtotal.checked_add(item.amount) {
            Some(t) if t <= MAX_AMOUNT => {
                subtotal = t;
                joined.push(item);
            }
            _ => break,
        }
    }
    joined
}

/// Joins the customer's pending items to the invoice (see `joining`): each item's `invoice`
/// is set silently and it gets a line, after the invoice's lines so far, so that it lists
/// before them (lines list newest first; K.10). The caller writes the invoice with an event
/// in the same step.
///
/// Panics while silent changes are off: pending items then do not join (spec 8.6).
fn join_pending(step: &mut Step, invoice: &str) {
    assert!(
        step.silent_on(),
        "pending items join only while silent changes are on"
    );
    let inv = live_invoice(step, invoice);
    let subtotal = subtotal(step, invoice);
    let items: Vec<InvoiceItem> = joining(
        step.all_by::<InvoiceItem>("customer", &inv.customer),
        &inv.customer,
        &inv.currency,
        subtotal,
    )
    .into_iter()
    .cloned()
    .collect();
    for item in items {
        step.update::<InvoiceItem>(
            &item.id,
            |i| i.invoice = Some(invoice.to_owned()),
            ITEM_JOINED,
        );
        item_line(step, invoice, &item);
    }
}

/// Creates the line of `invoice` that bills the invoice item, announced by the invoice: the
/// item's own frozen unit amount, quantity and amount, which the cap was checked against.
fn item_line(step: &mut Step, invoice: &str, item: &InvoiceItem) {
    assert_eq!(
        step.get::<Invoice>(invoice).map(|i| i.currency.as_str()),
        Some(item.currency.as_str()),
        "a line of {invoice} in another currency"
    );
    let id = step.new_id(ObjectType::InvoiceLineItem);
    let line = InvoiceLineItem {
        id: id.clone(),
        invoice: invoice.to_owned(),
        amount: item.amount,
        currency: item.currency.clone(),
        description: item.description.clone(),
        quantity: item.quantity,
        unit_amount: item.unit_amount,
        price: item.price.clone(),
        subscription_item: None,
        invoice_item: Some(item.id.clone()),
        period_start: item.period_start,
        period_end: item.period_end,
    };
    step.create(id, line, Announce::ByParent);
}

/// A one-off invoice's line: an invoice item on the draft, its `invoice` already set (A.9),
/// and its line; the draft is updated.
fn add_item(step: &mut Step, invoice: &str, price: &str, quantity: u64) {
    let inv = live_invoice(step, invoice);
    let p = step
        .get::<Price>(price)
        .unwrap_or_else(|| panic!("an item of {price}, which is not live"))
        .clone();
    let id = step.new_id(ObjectType::InvoiceItem);
    let now = step.now();
    let item = InvoiceItem {
        id: id.clone(),
        date: now,
        customer: inv.customer,
        invoice: Some(invoice.to_owned()),
        amount: p.unit_amount * i64::try_from(quantity).expect("a quantity fits an i64"),
        currency: p.currency.clone(),
        description: None,
        quantity,
        price: p.id.clone(),
        unit_amount: p.unit_amount,
        period_start: now,
        period_end: now,
        metadata: BTreeMap::new(),
    };
    step.create(id, item.clone(), ITEM_CREATED);
    item_line(step, invoice, &item);
    step.touch(ObjectType::Invoice, invoice, INVOICE_UPDATED);
}

/// Deletes a draft: its items (`invoiceitem.deleted` each, A.10), its lines (announced by
/// the invoice), then the invoice.
fn delete_draft(step: &mut Step, invoice: &str) {
    let items: Vec<String> = step
        .all_by::<InvoiceItem>("invoice", invoice)
        .into_iter()
        .map(|i| i.id.clone())
        .collect();
    for id in items {
        step.delete(ObjectType::InvoiceItem, &id, ITEM_DELETED);
    }
    for line in lines_of(step, invoice) {
        step.delete(ObjectType::InvoiceLineItem, &line.id, Announce::ByParent);
    }
    step.delete(ObjectType::Invoice, invoice, INVOICE_DELETED);
}

/// The price, if a line or an invoice item may bill it: active, one-time, not negative.
fn billable<'r>(run: &'r Run, price: &str) -> Result<&'r Price, FlowError> {
    let p = run.live::<Price>(price)?;
    if !p.active {
        return Err(FlowError::Refused("the price is not active"));
    }
    if p.recurring.is_some() {
        return Err(FlowError::Refused("the price is recurring"));
    }
    if p.unit_amount < 0 {
        return Err(FlowError::Refused("the price's unit amount is negative"));
    }
    Ok(p)
}

/// `unit_amount * quantity`; `None` if it overflows.
fn amount(unit_amount: i64, quantity: u32) -> Option<i64> {
    unit_amount.checked_mul(i64::from(quantity))
}

/// Paid 0.7, failed then voided 0.1, uncollectible 0.1, deleted draft 0.1.
fn draw_outcome(rng: &mut SimRng) -> InvoiceOutcome {
    match rng.uniform() {
        u if u < 0.7 => InvoiceOutcome::Paid,
        u if u < 0.8 => InvoiceOutcome::FailedThenVoid,
        u if u < 0.9 => InvoiceOutcome::Uncollectible,
        _ => InvoiceOutcome::DeletedDraft,
    }
}

pub(crate) fn create_invoice_item(
    run: &mut Run,
    customer: &str,
    price: &str,
    quantity: u32,
) -> Result<(), FlowError> {
    run.live::<Customer>(customer)?;
    let p = billable(run, price)?.clone();
    let amount = amount(p.unit_amount, quantity)
        .filter(|&a| a <= MAX_AMOUNT)
        .ok_or(FlowError::Refused("the amount is above 99,999,999"))?;
    let id = run.new_id(ObjectType::InvoiceItem);
    let now = run.now();
    let item = InvoiceItem {
        id: id.clone(),
        date: now,
        customer: customer.to_owned(),
        invoice: None,
        amount,
        currency: p.currency.clone(),
        description: None,
        quantity: u64::from(quantity),
        price: p.id.clone(),
        unit_amount: p.unit_amount,
        period_start: now,
        period_end: now,
        metadata: BTreeMap::new(),
    };
    run.step(1, |s| {
        set_customer_currency(s, customer, &p.currency);
        s.create(id, item, ITEM_CREATED);
    });
    Ok(())
}

pub(crate) fn delete_invoice_item(run: &mut Run, id: &str) -> Result<(), FlowError> {
    let invoice = run.live::<InvoiceItem>(id)?.invoice.clone();
    if let Some(inv) = &invoice
        && run.live::<Invoice>(inv)?.status != InvStatus::Draft
    {
        return Err(FlowError::Refused(
            "the invoice item's invoice is finalized",
        ));
    }
    run.step(1, |s| {
        s.delete(ObjectType::InvoiceItem, id, ITEM_DELETED);
        if let Some(inv) = &invoice {
            for line in lines_of(s, inv) {
                if line.invoice_item.as_deref() == Some(id) {
                    s.delete(ObjectType::InvoiceLineItem, &line.id, Announce::ByParent);
                }
            }
            s.touch(ObjectType::Invoice, inv, INVOICE_UPDATED);
        }
    });
    Ok(())
}

/// Every refusal is decided before step 1, and the outcome is drawn before it too: once the
/// draft is created, no step can fail.
pub(crate) fn one_off_invoice(
    run: &mut Run,
    customer: &str,
    lines: Vec<(String, u32)>,
    outcome: Option<InvoiceOutcome>,
) -> Result<(), FlowError> {
    run.live::<Customer>(customer)?;
    if lines.is_empty() {
        return Err(FlowError::Refused("a one-off invoice needs a line"));
    }
    let mut currency: Option<String> = None;
    let mut total: i64 = 0;
    for (price, quantity) in &lines {
        let p = billable(run, price)?;
        match &currency {
            Some(c) if *c != p.currency => {
                return Err(FlowError::Refused("the lines' prices differ in currency"));
            }
            Some(_) => {}
            None => currency = Some(p.currency.clone()),
        }
        total = amount(p.unit_amount, *quantity)
            .and_then(|a| total.checked_add(a))
            .filter(|&t| t <= MAX_AMOUNT)
            .ok_or(FlowError::Refused("the invoice total is above 99,999,999"))?;
    }
    let currency = currency.expect("an invoice has a line");
    let named = outcome.is_some();
    let mut outcome = match outcome {
        Some(o) => o,
        None => draw_outcome(run.rng("one_off_invoice/outcome")),
    };
    // Finalizing a zero-amount invoice pays it (A.12): it is never open, so it can be
    // neither failed and voided nor marked uncollectible.
    // The customer's pending items do not join a one-off invoice (T.9): its total is its
    // own lines'.
    let zero = total == 0;
    if zero
        && matches!(
            outcome,
            InvoiceOutcome::FailedThenVoid | InvoiceOutcome::Uncollectible
        )
    {
        if named {
            return Err(FlowError::Refused(
                "a zero-amount invoice is paid when it is finalized",
            ));
        }
        outcome = InvoiceOutcome::Paid;
    }

    let invoice = run.step(CREATE, |s| {
        draft_invoice(s, customer, None, &currency, Vec::new(), false)
    });
    for (price, quantity) in lines {
        run.step(ADD_ITEM, |s| {
            add_item(s, &invoice, &price, u64::from(quantity))
        });
    }
    if outcome == InvoiceOutcome::DeletedDraft {
        run.step(DELETE_DRAFT, |s| delete_draft(s, &invoice));
        return Ok(());
    }
    let finalized = run.step(FINALIZE, |s| finalize(s, &invoice));
    // The prediction above decided the refusals; `finalize` decides the rest.
    debug_assert_eq!(
        finalized == Finalized::Paid,
        zero,
        "{invoice}: predicted zero {zero}"
    );
    if finalized == Finalized::Paid {
        // Finalizing paid a zero-amount invoice: no outcome asks for an open one any more.
        debug_assert_eq!(outcome, InvoiceOutcome::Paid);
        return Ok(());
    }
    match outcome {
        InvoiceOutcome::Paid => {
            let paid = run.step(PAY, |s| pay(s, &invoice, Some(false)));
            debug_assert!(paid);
        }
        InvoiceOutcome::FailedThenVoid => {
            run.step(PAY, |s| pay(s, &invoice, Some(true)));
            run.step(VOID, |s| void(s, &invoice));
        }
        InvoiceOutcome::Uncollectible => {
            run.step(UNCOLLECTIBLE, |s| mark_uncollectible(s, &invoice));
        }
        InvoiceOutcome::DeletedDraft => unreachable!("handled above"),
    }
    Ok(())
}

/// Every status accepts a metadata change (see `claims`).
pub(crate) fn update_invoice(run: &mut Run, id: &str, note: String) -> Result<(), FlowError> {
    run.live::<Invoice>(id)?;
    run.step(1, |s| {
        s.update::<Invoice>(
            id,
            |i| {
                i.metadata.insert("note".to_owned(), note);
            },
            INVOICE_UPDATED,
        )
    });
    Ok(())
}

/// A deleted invoice is dropped by the queue (`Deleted`), and one that already has the time
/// (`Stale`); a voided, uncollectible or paid one still gets it: the time says when its
/// earlier events' webhooks went out.
pub(crate) fn webhooks_delivered(run: &mut Run, invoice: &str) -> Result<(), FlowError> {
    if run
        .live::<Invoice>(invoice)?
        .webhooks_delivered_at
        .is_some()
    {
        return Err(FlowError::Stale("webhooks_delivered_at is set"));
    }
    run.step(1, |s| {
        let now = s.now();
        s.update::<Invoice>(invoice, |i| i.webhooks_delivered_at = Some(now), DELIVERED)
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;
    use crate::config::{AccountsConfig, Rates, WorldConfig};
    use crate::id::AccountId;
    use crate::truth::Cause;
    use crate::world::World;

    fn world() -> World {
        World::new(WorldConfig {
            seed: 7,
            start: SimTime(1_767_225_600_000),
            silent_changes: true,
            accounts: AccountsConfig {
                platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
                ..AccountsConfig::default()
            },
            nested_list_page_size: 10,
            rates: Rates::default(),
            history: None,
        })
    }

    fn created(w: &mut World, flow: Flow, ty: ObjectType) -> String {
        let scope = w.platform().clone();
        let run = w.run(&scope, flow).unwrap();
        run.created.iter().find(|k| k.ty == ty).unwrap().id.clone()
    }

    /// An open invoice of a customer that is then deleted.
    fn open_invoice_of_a_deleted_customer(w: &mut World) -> String {
        let customer = created(
            w,
            Flow::CreateCustomer {
                email: None,
                name: None,
            },
            ObjectType::Customer,
        );
        let product = created(
            w,
            Flow::CreateProduct { name: "P".into() },
            ObjectType::Product,
        );
        let price = created(
            w,
            Flow::CreatePrice {
                product,
                unit_amount: 500,
                currency: "usd".into(),
                recurring: None,
            },
            ObjectType::Price,
        );
        created(
            w,
            Flow::CreateInvoiceItem {
                customer: customer.clone(),
                price,
                quantity: 1,
            },
            ObjectType::InvoiceItem,
        );
        let scope = w.platform().clone();
        let cause = Cause {
            flow: "test",
            run: 0,
            step: 0,
            origin: Origin::Request,
        };
        let invoice = w.step(&scope, cause, None, |s| {
            let invoice = draft_invoice(s, &customer, None, "usd", Vec::new(), true);
            assert_eq!(finalize(s, &invoice), Finalized::Open);
            invoice
        });
        let scope = w.platform().clone();
        w.run(&scope, Flow::DeleteCustomer { id: customer })
            .unwrap();
        invoice
    }

    /// A direct run, as a flow or a queued task would make one.
    fn run_of(w: &mut World) -> Run<'_> {
        let scope = w.platform().clone();
        Run {
            world: w,
            scope,
            decl: &ONE_OFF_INVOICE,
            cause_flow: "test",
            run: 1,
            first_step: 0,
            origin: None,
            requests: false,
            last_request: None,
            taken: Vec::new(),
        }
    }

    /// A deleted customer's open invoice is not payable: a request is refused, a queued task
    /// is stale (which the queue drops), and nothing is written.
    #[test]
    fn a_deleted_customer_s_open_invoice_is_not_payable() {
        let mut w = world();
        let invoice = open_invoice_of_a_deleted_customer(&mut w);
        let before = (w.truth_len(), w.events().len());
        let run = run_of(&mut w);
        let refused = payable(&run, &invoice);
        assert_eq!(
            refused,
            Err(FlowError::Refused("the invoice's customer is deleted"))
        );
        assert_eq!(
            refused.map_err(when_queued),
            Err(FlowError::Stale("the invoice's customer is deleted"))
        );
        drop(run);
        assert_eq!((w.truth_len(), w.events().len()), before);
    }

    #[test]
    fn a_live_customer_s_open_invoice_is_payable_and_others_are_not() {
        let mut w = world();
        let customer = created(
            &mut w,
            Flow::CreateCustomer {
                email: None,
                name: None,
            },
            ObjectType::Customer,
        );
        let product = created(
            &mut w,
            Flow::CreateProduct { name: "P".into() },
            ObjectType::Product,
        );
        let price = created(
            &mut w,
            Flow::CreatePrice {
                product,
                unit_amount: 500,
                currency: "usd".into(),
                recurring: None,
            },
            ObjectType::Price,
        );
        let scope = w.platform().clone();
        let paid = created(
            &mut w,
            Flow::OneOffInvoice {
                customer: customer.clone(),
                lines: vec![(price.clone(), 1)],
                outcome: Some(InvoiceOutcome::Paid),
            },
            ObjectType::Invoice,
        );
        created(
            &mut w,
            Flow::CreateInvoiceItem {
                customer: customer.clone(),
                price,
                quantity: 1,
            },
            ObjectType::InvoiceItem,
        );
        let cause = Cause {
            flow: "test",
            run: 0,
            step: 0,
            origin: Origin::Request,
        };
        let open = w.step(&scope, cause, None, |s| {
            let invoice = draft_invoice(s, &customer, None, "usd", Vec::new(), true);
            finalize(s, &invoice);
            invoice
        });
        let run = run_of(&mut w);
        assert_eq!(payable(&run, &open), Ok(()));
        assert_eq!(
            payable(&run, &paid),
            Err(FlowError::Refused("the invoice is not open"))
        );
        assert!(matches!(
            payable(&run, "in_none"),
            Err(FlowError::NoSuchObject(_))
        ));
    }
}
