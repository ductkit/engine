//! Flows (spec 8.3): the only code that writes to the world. Each flow is one named function
//! for one thing that happens in Stripe, run in one scope as one or more steps, with a
//! declaration of each step's events in the order Stripe lists them.

mod accounts;
mod catalog;
mod checkout;
mod customers;
mod invoices;
mod payments;
mod subscriptions;

use std::fmt;

use crate::events::EventRecord;
use crate::id::{AccountId, new_id};
use crate::registry::{Model, ObjectKey, ObjectType, descriptor};
use crate::rng::{RngStreams, SimRng};
use crate::tags::Tag;
use crate::time::SimTime;
use crate::truth::{Announced, Cause, ChangeKind, Origin};
use crate::types::checkout_session::{CheckoutMode, CheckoutSession};
use crate::types::price::Recurring;
use crate::world::{Continued, StepRecord, World};
use crate::write::{Announce, Evidence, Step};

pub(crate) use checkout::claims as checkout_claims;
pub use customers::CustomerChange;
pub use invoices::InvoiceOutcome;
pub(crate) use invoices::claims as invoice_claims;
#[cfg(feature = "testing")]
pub use invoices::{Finalized, NewLine};
#[cfg(feature = "testing")]
pub(crate) use invoices::{draft_invoice, finalize, mark_uncollectible, pay, void};
pub(crate) use payments::{MAX_AMOUNT, claims as payment_claims};
pub(crate) use subscriptions::claims as subscription_claims;

/// One event of a step's declaration.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ev {
    /// Exactly once.
    One(&'static str),
    /// Zero or once.
    Opt(&'static str),
    /// Zero or more.
    Each(&'static str),
}

impl Ev {
    pub fn name(self) -> &'static str {
        match self {
            Ev::One(n) | Ev::Opt(n) | Ev::Each(n) => n,
        }
    }
}

/// One step of a flow: what one Stripe request or one piece of time-driven work does.
#[derive(Debug)]
pub struct StepDecl {
    pub name: &'static str,
    pub origin: Origin,
    /// Which request a request-caused step's events carry.
    pub request: Request,
    /// The step's events, in the order Stripe lists them.
    pub events: &'static [Ev],
    /// The evidence for that order.
    pub tag: Tag,
    /// The step's other outcomes (a declined payment), each with its own events and
    /// evidence. A run of the step emits what `events` or exactly one of these declares.
    pub otherwise: &'static [Outcome],
}

/// Which request a request-caused step is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Request {
    /// A request of its own, with its own request ID.
    Own,
    /// Part of the previous step's request, with its request ID: one Stripe call the mock
    /// models as several steps, so that an event can show the state part-way through it.
    SameAsPrevious,
}

/// One outcome of a step: what it is called, its events in the order Stripe lists them, and
/// the evidence for that order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Outcome {
    pub name: &'static str,
    pub events: &'static [Ev],
    pub tag: Tag,
}

impl StepDecl {
    /// Every outcome of the step: the first is `events` under the step's own name.
    pub fn outcomes(&self) -> Vec<Outcome> {
        let first = Outcome {
            name: self.name,
            events: self.events,
            tag: self.tag,
        };
        std::iter::once(first)
            .chain(self.otherwise.iter().copied())
            .collect()
    }
}

#[derive(Debug)]
pub struct FlowDecl {
    pub name: &'static str,
    /// The steps a run may take; declared step `n` (from 1) is `steps[n - 1]`. A run takes
    /// some of them, in an order of its own, some more than once (an invoice's line per
    /// item): `FlowRun::steps` says which.
    pub steps: &'static [StepDecl],
}

/// The tag of an event order carried from v1's code and not yet checked against Stripe.
pub(crate) const FROM_V1: Tag = Tag::Assumed("carried from v1");

/// One declared silent write (spec 8.6): a write that emits no event, with its evidence.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SilentWrite {
    /// The flow that makes the write.
    pub area: &'static str,
    /// What is written.
    pub what: &'static str,
    /// The written object's event prefix (`invoiceitem.`, `checkout.session.`).
    pub event_prefix: &'static str,
    /// The kind of change, as an event name ends (`created`, `updated`).
    pub change: &'static str,
    pub evidence: Evidence,
}

/// The evidence of a silent announcement.
const fn evidence(a: Announce) -> Evidence {
    match a {
        Announce::Silent { evidence, .. } => evidence,
        _ => panic!("not a silent announcement"),
    }
}

/// Every `Announce::Silent` the flows use, each with its evidence: the table of spec 8.6.
pub fn silent_writes() -> Vec<SilentWrite> {
    vec![
        SilentWrite {
            area: "webhooks_delivered",
            what: "an invoice's webhooks_delivered_at is set",
            event_prefix: "invoice.",
            change: "updated",
            evidence: evidence(invoices::DELIVERED),
        },
        SilentWrite {
            area: "one_off_invoice",
            what: "a pending invoice item's invoice is set as it joins an invoice",
            event_prefix: "invoiceitem.",
            change: "updated",
            evidence: evidence(invoices::ITEM_JOINED),
        },
        SilentWrite {
            area: "checkout",
            what: "a Checkout session is opened",
            event_prefix: "checkout.session.",
            change: "created",
            evidence: evidence(checkout::OPENED),
        },
        SilentWrite {
            area: "one_off_payment",
            what: "an unattached card is created for a payment",
            event_prefix: "payment_method.",
            change: "created",
            evidence: evidence(payments::PM_UNATTACHED),
        },
    ]
}

/// Every flow's declaration.
pub fn flow_decls() -> Vec<&'static FlowDecl> {
    vec![
        &customers::CREATE_CUSTOMER,
        &customers::UPDATE_CUSTOMER,
        &customers::DELETE_CUSTOMER,
        &catalog::CREATE_PRODUCT,
        &catalog::UPDATE_PRODUCT,
        &catalog::ARCHIVE_PRODUCT,
        &catalog::DELETE_PRODUCT,
        &catalog::CREATE_PRICE,
        &catalog::UPDATE_PRICE,
        &catalog::ARCHIVE_PRICE,
        &payments::ONE_OFF_PAYMENT,
        &payments::REFUND,
        &payments::DETACH_PAYMENT_METHOD,
        &payments::CHARGE_FILL_IN,
        &payments::REFUND_FILL_IN,
        &invoices::CREATE_INVOICE_ITEM,
        &invoices::DELETE_INVOICE_ITEM,
        &invoices::ONE_OFF_INVOICE,
        &invoices::UPDATE_INVOICE,
        &invoices::WEBHOOKS_DELIVERED,
        &subscriptions::START_SUBSCRIPTION,
        &subscriptions::CANCEL_SUBSCRIPTION,
        &subscriptions::UPDATE_SUBSCRIPTION,
        &subscriptions::RENEW_SUBSCRIPTION,
        &subscriptions::COLLECT_INVOICE,
        &subscriptions::RETRY_PAYMENT,
        &subscriptions::EXPIRE_INCOMPLETE,
        &subscriptions::END_AT_PERIOD_END,
        &checkout::CHECKOUT,
        &checkout::COMPLETE_CHECKOUT,
        &checkout::EXPIRE_CHECKOUT,
        &accounts::CONNECT_ACCOUNT,
        &accounts::DISCONNECT_ACCOUNT,
    ]
}

/// A flow and its parameters.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Flow {
    CreateCustomer {
        email: Option<String>,
        name: Option<String>,
    },
    UpdateCustomer {
        id: String,
        change: CustomerChange,
    },
    DeleteCustomer {
        id: String,
    },
    CreateProduct {
        name: String,
    },
    UpdateProduct {
        id: String,
        name: String,
    },
    /// Sets `active: false`; the product stays and stays listed.
    ArchiveProduct {
        id: String,
    },
    DeleteProduct {
        id: String,
    },
    CreatePrice {
        product: String,
        unit_amount: i64,
        currency: String,
        recurring: Option<Recurring>,
    },
    UpdatePrice {
        id: String,
        nickname: String,
    },
    /// Sets `active: false`; the price stays and stays listed.
    ArchivePrice {
        id: String,
    },
    /// A payment intent created and confirmed in one call, with no invoice. `customer:
    /// None` pays without a customer, unless silent changes are off (the payment then draws
    /// one). `amount` is in the minor unit, at most 99,999,999. `fail: None` draws the
    /// outcome from `Rates::payment_failure_probability`.
    OneOffPayment {
        customer: Option<String>,
        amount: i64,
        currency: String,
        fail: Option<bool>,
    },
    /// Refunds a succeeded charge. `amount: None` refunds everything left with probability
    /// 0.7, else a uniform part of it.
    Refund {
        charge: String,
        amount: Option<i64>,
    },
    /// Clears an attached payment method's `customer`.
    DetachPaymentMethod {
        id: String,
    },
    /// Internal: fills in a succeeded charge's `balance_transaction`, about 3 s after it
    /// succeeded. Only the task queue runs it; `World::run` refuses it.
    ChargeFillIn {
        charge: String,
    },
    /// Internal: fills in a refund's network `reference`, about 1 s after it was created.
    /// Only the task queue runs it; `World::run` refuses it.
    RefundFillIn {
        refund: String,
    },
    /// A pending invoice item of `quantity` of an active one-time price. The customer's
    /// first item (or invoice) sets its `currency`.
    CreateInvoiceItem {
        customer: String,
        price: String,
        quantity: u32,
    },
    /// Deletes an invoice item that is pending or on a draft; on a draft its line goes too.
    DeleteInvoiceItem {
        id: String,
    },
    /// A draft invoice, then one item per line (each `(price, quantity)`, active one-time
    /// prices of one currency, at most 99,999,999 in all), then `outcome`. `outcome: None`
    /// draws it: paid 0.7, failed then voided 0.1, uncollectible 0.1, deleted draft 0.1. A
    /// finalized invoice is joined by the customer's pending items in its currency, while
    /// silent changes are on.
    OneOffInvoice {
        customer: String,
        lines: Vec<(String, u32)>,
        outcome: Option<InvoiceOutcome>,
    },
    /// Sets the invoice's `metadata.note`.
    UpdateInvoice {
        id: String,
        note: String,
    },
    /// Internal: sets an invoice's `webhooks_delivered_at`, about 5 s after
    /// `invoice.finalized` or `invoice.paid`. Only the task queue runs it; `World::run`
    /// refuses it.
    WebhooksDelivered {
        invoice: String,
    },
    /// A subscription of `items` (each `(price, quantity)`: distinct active recurring prices
    /// of one currency and interval, quantities at least 1, at most 99,999,999 in all), its
    /// first invoice paid in the same request. `fail: None` draws the payment's outcome from
    /// `payment_failure_probability`; a declined one leaves the subscription incomplete.
    StartSubscription {
        customer: String,
        items: Vec<(String, u32)>,
        fail: Option<bool>,
    },
    /// Cancels an active or past due subscription now, or at its period end.
    CancelSubscription {
        id: String,
        at_period_end: bool,
    },
    /// Sets the subscription's `metadata.note`.
    UpdateSubscription {
        id: String,
        note: String,
    },
    /// Internal: at the period end, the next period's draft. Only the task queue runs it.
    Renew {
        subscription: String,
    },
    /// Internal: an hour after a renewal, finalizes and pays its draft. Only the task queue
    /// runs it.
    Collect {
        invoice: String,
    },
    /// Internal: retry `attempt` (from 0) of a declined renewal's payment. Only the task
    /// queue runs it.
    RetryPayment {
        invoice: String,
        attempt: u32,
    },
    /// Internal: an incomplete subscription expires 23 hours after it started. Only the task
    /// queue runs it.
    ExpireIncomplete {
        subscription: String,
    },
    /// Internal: a subscription set to cancel at its period end ends. Only the task queue
    /// runs it.
    EndAtPeriodEnd {
        subscription: String,
    },
    /// Opens a hosted Checkout session for `customer`, silently, selling one line of an
    /// active price with a positive unit amount, and queues its completion or expiry. `mode:
    /// None` draws it: subscription with probability 0.3 when an active recurring price
    /// exists, else payment. `completes: None` draws it: 0.7. A completion comes 1 to 30
    /// minutes later, an expiry at `expires_at`, 24 hours after opening.
    Checkout {
        customer: String,
        mode: Option<CheckoutMode>,
        completes: Option<bool>,
    },
    /// Internal: the customer pays the open `session` (as `Checkout` opened it). Only the
    /// task queue runs it.
    CompleteCheckout {
        session: Box<CheckoutSession>,
    },
    /// Internal: the open `session` expires. Only the task queue runs it.
    ExpireCheckout {
        session: Box<CheckoutSession>,
    },
    /// A new account connects to the platform (`World::connect_account`). Runs in the
    /// platform's scope only.
    ConnectAccount,
    /// A connected account disconnects (`World::disconnect_account`). Runs in the
    /// platform's scope only.
    DisconnectAccount {
        id: AccountId,
    },
}

impl Flow {
    /// The flow's name: its declaration's.
    pub fn name(&self) -> &'static str {
        self.decl().name
    }

    /// Whether the flow only continues a run, queued by the step it completes: such a flow
    /// is run by the task queue alone.
    pub fn is_continuation(&self) -> bool {
        matches!(
            self,
            Flow::ChargeFillIn { .. }
                | Flow::RefundFillIn { .. }
                | Flow::WebhooksDelivered { .. }
                | Flow::Renew { .. }
                | Flow::Collect { .. }
                | Flow::RetryPayment { .. }
                | Flow::ExpireIncomplete { .. }
                | Flow::EndAtPeriodEnd { .. }
                | Flow::CompleteCheckout { .. }
                | Flow::ExpireCheckout { .. }
        )
    }

    fn decl(&self) -> &'static FlowDecl {
        match self {
            Flow::CreateCustomer { .. } => &customers::CREATE_CUSTOMER,
            Flow::UpdateCustomer { .. } => &customers::UPDATE_CUSTOMER,
            Flow::DeleteCustomer { .. } => &customers::DELETE_CUSTOMER,
            Flow::CreateProduct { .. } => &catalog::CREATE_PRODUCT,
            Flow::UpdateProduct { .. } => &catalog::UPDATE_PRODUCT,
            Flow::ArchiveProduct { .. } => &catalog::ARCHIVE_PRODUCT,
            Flow::DeleteProduct { .. } => &catalog::DELETE_PRODUCT,
            Flow::CreatePrice { .. } => &catalog::CREATE_PRICE,
            Flow::UpdatePrice { .. } => &catalog::UPDATE_PRICE,
            Flow::ArchivePrice { .. } => &catalog::ARCHIVE_PRICE,
            Flow::OneOffPayment { .. } => &payments::ONE_OFF_PAYMENT,
            Flow::Refund { .. } => &payments::REFUND,
            Flow::DetachPaymentMethod { .. } => &payments::DETACH_PAYMENT_METHOD,
            Flow::ChargeFillIn { .. } => &payments::CHARGE_FILL_IN,
            Flow::RefundFillIn { .. } => &payments::REFUND_FILL_IN,
            Flow::CreateInvoiceItem { .. } => &invoices::CREATE_INVOICE_ITEM,
            Flow::DeleteInvoiceItem { .. } => &invoices::DELETE_INVOICE_ITEM,
            Flow::OneOffInvoice { .. } => &invoices::ONE_OFF_INVOICE,
            Flow::UpdateInvoice { .. } => &invoices::UPDATE_INVOICE,
            Flow::WebhooksDelivered { .. } => &invoices::WEBHOOKS_DELIVERED,
            Flow::StartSubscription { .. } => &subscriptions::START_SUBSCRIPTION,
            Flow::CancelSubscription { .. } => &subscriptions::CANCEL_SUBSCRIPTION,
            Flow::UpdateSubscription { .. } => &subscriptions::UPDATE_SUBSCRIPTION,
            Flow::Renew { .. } => &subscriptions::RENEW_SUBSCRIPTION,
            Flow::Collect { .. } => &subscriptions::COLLECT_INVOICE,
            Flow::RetryPayment { .. } => &subscriptions::RETRY_PAYMENT,
            Flow::ExpireIncomplete { .. } => &subscriptions::EXPIRE_INCOMPLETE,
            Flow::EndAtPeriodEnd { .. } => &subscriptions::END_AT_PERIOD_END,
            Flow::Checkout { .. } => &checkout::CHECKOUT,
            Flow::CompleteCheckout { .. } => &checkout::COMPLETE_CHECKOUT,
            Flow::ExpireCheckout { .. } => &checkout::EXPIRE_CHECKOUT,
            Flow::ConnectAccount => &accounts::CONNECT_ACCOUNT,
            Flow::DisconnectAccount { .. } => &accounts::DISCONNECT_ACCOUNT,
        }
    }
}

/// A finished flow run.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FlowRun {
    pub flow: &'static str,
    pub run: u64,
    /// The objects the run created, in creation order.
    pub created: Vec<ObjectKey>,
    /// The declared step (from 1, an index into `FlowDecl::steps`) of each step the run
    /// took, in order: the run's `i`th step (from 0) is its writes' cause step
    /// `i + 1` past the step it continues, if it continues one.
    pub steps: Vec<u32>,
}

/// Why a flow did not run. A flow fails before its first write.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum FlowError {
    NoSuchObject(ObjectKey),
    Deleted(ObjectKey),
    /// Stripe would refuse the request; the reason.
    Refused(&'static str),
    /// The object a queued task works on is no longer in the state the task needs (its work
    /// is done, or no longer applies); the reason. The queue drops such a task.
    Stale(&'static str),
    /// The flow, named, continues a run: only the task queue runs it.
    Continuation(&'static str),
    /// The scope is not an account of the world.
    UnknownScope(AccountId),
    /// The scope is an account that disconnected: nothing runs in it any more.
    Disconnected(AccountId),
}

impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlowError::NoSuchObject(k) => {
                write!(f, "no {:?} {} in {}", k.ty, k.id, k.scope.as_str())
            }
            FlowError::Deleted(k) => {
                write!(f, "{:?} {} in {} is deleted", k.ty, k.id, k.scope.as_str())
            }
            FlowError::Refused(reason) => write!(f, "refused: {reason}"),
            FlowError::Stale(reason) => write!(f, "no longer needed: {reason}"),
            FlowError::Continuation(flow) => {
                write!(f, "{flow} continues a run: only the task queue runs it")
            }
            FlowError::UnknownScope(scope) => {
                write!(f, "{} is not an account of the world", scope.as_str())
            }
            FlowError::Disconnected(scope) => {
                write!(f, "{} is disconnected", scope.as_str())
            }
        }
    }
}

impl std::error::Error for FlowError {}

/// The run a queued flow continues: its writes carry this flow name and run number, and
/// its first step is `step + 1` (spec 8.5). When queued, `step` is the step that queued it;
/// when the task runs, the queue sets it to the run's last step so far, so that every
/// continuation of a run gets step numbers of its own, in the order the tasks run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Continues {
    pub(crate) flow: &'static str,
    pub(crate) run: u64,
    pub(crate) step: u32,
}

impl World {
    /// Runs `flow` in `scope` under the next run number. A continuation (a fill-in, or a
    /// subscription's renewal, collection, retry, expiry or end; see `Flow::is_continuation`)
    /// is refused with `FlowError::Continuation`: a step queued it, so only the task queue
    /// runs it.
    pub fn run(&mut self, scope: &AccountId, flow: Flow) -> Result<FlowRun, FlowError> {
        if flow.is_continuation() {
            return Err(FlowError::Continuation(flow.name()));
        }
        self.run_as(scope, flow, None)
    }

    /// Runs `flow` in `scope`: under the next run number, or, for a queued task, as the
    /// later steps of the run it continues, caused by time.
    pub(crate) fn run_as(
        &mut self,
        scope: &AccountId,
        flow: Flow,
        continues: Option<Continues>,
    ) -> Result<FlowRun, FlowError> {
        let rank = self
            .scopes
            .iter()
            .position(|s| s == scope)
            .ok_or_else(|| FlowError::UnknownScope(scope.clone()))?;
        if !self.connected[rank] {
            return Err(FlowError::Disconnected(scope.clone()));
        }
        if rank != 0 && matches!(flow, Flow::ConnectAccount | Flow::DisconnectAccount { .. }) {
            return Err(FlowError::Refused(
                "only the platform connects and disconnects accounts",
            ));
        }
        let decl = flow.decl();
        let (cause_flow, run, first_step, origin) = match continues {
            None => {
                self.runs += 1;
                (decl.name, self.runs, 0, None)
            }
            Some(c) => (c.flow, c.run, c.step, Some(Origin::Time)),
        };
        // Each request-caused step of a new run is one request; a queued task continuing a
        // run is caused by time.
        let requests = continues.is_none();
        let first_seq = self.truth.len();
        let first_event = self.events.len();
        let mut cx = Run {
            world: self,
            scope: scope.clone(),
            decl,
            cause_flow,
            run,
            first_step,
            origin,
            requests,
            last_request: None,
            taken: Vec::new(),
        };
        let result = match flow {
            Flow::CreateCustomer { email, name } => customers::create(&mut cx, email, name),
            Flow::UpdateCustomer { id, change } => customers::update(&mut cx, &id, change),
            Flow::DeleteCustomer { id } => customers::delete(&mut cx, &id),
            Flow::CreateProduct { name } => catalog::create_product(&mut cx, name),
            Flow::UpdateProduct { id, name } => catalog::update_product(&mut cx, &id, name),
            Flow::ArchiveProduct { id } => catalog::archive_product(&mut cx, &id),
            Flow::DeleteProduct { id } => catalog::delete_product(&mut cx, &id),
            Flow::CreatePrice {
                product,
                unit_amount,
                currency,
                recurring,
            } => catalog::create_price(&mut cx, product, unit_amount, currency, recurring),
            Flow::UpdatePrice { id, nickname } => catalog::update_price(&mut cx, &id, nickname),
            Flow::ArchivePrice { id } => catalog::archive_price(&mut cx, &id),
            Flow::OneOffPayment {
                customer,
                amount,
                currency,
                fail,
            } => payments::one_off_payment(&mut cx, customer, amount, currency, fail),
            Flow::Refund { charge, amount } => payments::refund(&mut cx, &charge, amount),
            Flow::DetachPaymentMethod { id } => payments::detach_payment_method(&mut cx, &id),
            Flow::ChargeFillIn { charge } => payments::charge_fill_in(&mut cx, &charge),
            Flow::RefundFillIn { refund } => payments::refund_fill_in(&mut cx, &refund),
            Flow::CreateInvoiceItem {
                customer,
                price,
                quantity,
            } => invoices::create_invoice_item(&mut cx, &customer, &price, quantity),
            Flow::DeleteInvoiceItem { id } => invoices::delete_invoice_item(&mut cx, &id),
            Flow::OneOffInvoice {
                customer,
                lines,
                outcome,
            } => invoices::one_off_invoice(&mut cx, &customer, lines, outcome),
            Flow::UpdateInvoice { id, note } => invoices::update_invoice(&mut cx, &id, note),
            Flow::WebhooksDelivered { invoice } => invoices::webhooks_delivered(&mut cx, &invoice),
            Flow::StartSubscription {
                customer,
                items,
                fail,
            } => subscriptions::start(&mut cx, &customer, items, fail),
            Flow::CancelSubscription { id, at_period_end } => {
                subscriptions::cancel(&mut cx, &id, at_period_end)
            }
            Flow::UpdateSubscription { id, note } => subscriptions::update(&mut cx, &id, note),
            Flow::Renew { subscription } => subscriptions::renew(&mut cx, &subscription),
            Flow::Collect { invoice } => subscriptions::collect(&mut cx, &invoice),
            Flow::RetryPayment { invoice, attempt } => {
                subscriptions::retry_payment(&mut cx, &invoice, attempt)
            }
            Flow::ExpireIncomplete { subscription } => {
                subscriptions::expire_incomplete(&mut cx, &subscription)
            }
            Flow::EndAtPeriodEnd { subscription } => {
                subscriptions::end_at_period_end(&mut cx, &subscription)
            }
            Flow::Checkout {
                customer,
                mode,
                completes,
            } => checkout::checkout(&mut cx, &customer, mode, completes),
            Flow::CompleteCheckout { session } => checkout::complete_checkout(&mut cx, *session),
            Flow::ExpireCheckout { session } => checkout::expire_checkout(&mut cx, *session),
            Flow::ConnectAccount => accounts::connect(&mut cx).map(|_| ()),
            Flow::DisconnectAccount { id } => accounts::disconnect(&mut cx, &id),
        };
        let steps = cx.taken;
        if let Err(e) = result {
            debug_assert!(
                self.truth.len() == first_seq && self.events.len() == first_event,
                "{} failed with {e:?} after it wrote: a flow fails before its first write",
                decl.name
            );
            return Err(e);
        }
        let created = self
            .truth
            .entries(first_seq..self.truth.len())
            .iter()
            .filter(|e| e.kind == ChangeKind::Created)
            .map(|e| e.key.clone())
            .collect();
        Ok(FlowRun {
            flow: decl.name,
            run,
            created,
            steps,
        })
    }
}

/// One flow run in progress: what a flow function reads and writes through.
pub(crate) struct Run<'w> {
    world: &'w mut World,
    scope: AccountId,
    /// The running flow's declaration, whose steps its events are sorted by.
    decl: &'static FlowDecl,
    /// The flow name the writes' cause carries: `decl.name`, or the flow a task continues.
    cause_flow: &'static str,
    run: u64,
    /// The cause's step number before the flow's step 1: 0, or the step a task continues.
    first_step: u32,
    /// Overrides the declared origin: a queued task's steps are caused by time.
    origin: Option<Origin>,
    /// Whether the run's request-caused steps are requests, whose request IDs their events
    /// carry; `false` for a task.
    requests: bool,
    /// The request ID of the run's last step, which a step declared `SameAsPrevious` carries.
    last_request: Option<String>,
    /// The declared step of each step taken so far, in order.
    taken: Vec<u32>,
}

/// The request ID of step `step` of run `run` in `scope`: `req_` and 14 alphanumerics from a
/// stream keyed by the run (and, for a later step that is a request of its own, the step),
/// so it is fixed by the run and draws from no other stream. The one-off payment's confirm
/// is part of its create's request; each step of a one-off invoice is a request of its own.
fn request_id(seed: u64, scope: &AccountId, run: u64, step: u32) -> String {
    let name = match step {
        1 => format!("{}/requests/{run}", scope.as_str()),
        _ => format!("{}/requests/{run}/{step}", scope.as_str()),
    };
    new_id(&mut RngStreams::new(seed).stream(&name), "req_", 14)
}

impl Run<'_> {
    pub(crate) fn now(&self) -> SimTime {
        self.world.now
    }

    /// The object's current state, or why there is none.
    pub(crate) fn live<T: Model>(&self, id: &str) -> Result<&T, FlowError> {
        let key = ObjectKey {
            scope: self.scope.clone(),
            ty: T::TYPE,
            id: id.to_owned(),
        };
        match self.world.truth.latest(&key) {
            None => Err(FlowError::NoSuchObject(key)),
            Some(e) if e.kind == ChangeKind::Deleted => Err(FlowError::Deleted(key)),
            Some(e) => Ok(T::of(&e.state).unwrap_or_else(|| panic!("{key:?} holds another type"))),
        }
    }

    /// Whether any object of type `T` in the scope, deleted or not, satisfies `pred`.
    pub(crate) fn any<T: Model + 'static>(&self, pred: impl Fn(&T) -> bool) -> bool {
        self.each::<T>().any(pred)
    }

    /// The latest state of every object of type `T` in the scope, deleted or not, in key
    /// order.
    pub(crate) fn each<T: Model + 'static>(&self) -> impl Iterator<Item = &T> {
        let truth = &self.world.truth;
        truth
            .keys(&self.scope, T::TYPE)
            .filter_map(|k| truth.latest(k).and_then(|e| T::of(&e.state)))
    }

    /// The IDs of the scope's live objects of type `ty`.
    pub(crate) fn live_ids(&self, ty: ObjectType) -> Vec<String> {
        self.world.truth.live_ids(&self.scope, ty).to_vec()
    }

    /// Whether silent writes stay silent in this run.
    pub(crate) fn silent_on(&self) -> bool {
        self.world.config.silent_changes
    }

    /// The generator's rates in force.
    pub(crate) fn rates(&self) -> &crate::config::Rates {
        self.world.generator.rates()
    }

    /// The run's scope's random stream called `name`: the world's stream `"{scope}/{name}"`.
    pub(crate) fn rng(&mut self, name: &str) -> &mut SimRng {
        let name = format!("{}/{name}", self.scope.as_str());
        self.world.rng(&name)
    }

    /// A new ID for an object of type `ty`: its prefix and 14 alphanumerics, as Stripe's.
    /// Drawn from `"{scope}/ids/{object}"`, so creating one type never shifts another's IDs.
    pub(crate) fn new_id(&mut self, ty: ObjectType) -> String {
        let d = descriptor(ty);
        new_id(self.rng(&format!("ids/{}", d.object)), d.prefix, 14)
    }

    /// The current states of the scope's live objects of type `T`, in creation order.
    pub(crate) fn all<T: Model>(&self) -> Vec<&T> {
        self.world.truth.all_live::<T>(&self.scope)
    }

    /// `all`, filtered to those whose field `link` is `owner` (`Truth::live_owned`).
    pub(crate) fn all_by<T: Model>(&self, link: &'static str, owner: &str) -> Vec<&T> {
        self.world.truth.live_owned::<T>(&self.scope, link, owner)
    }

    /// Takes the run's next step as declared step `n` (from 1) of the flow, then sorts the
    /// step's events into the order its declaration lists. The run's steps are numbered in
    /// the order they are taken, whichever declared steps they are.
    pub(crate) fn step<R>(&mut self, n: u32, f: impl FnOnce(&mut Step<'_>) -> R) -> R {
        let decl = &self.decl.steps[n as usize - 1];
        self.taken.push(n);
        let cause = Cause {
            flow: self.cause_flow,
            run: self.run,
            step: self.first_step + self.taken.len() as u32,
            origin: self.origin.unwrap_or(decl.origin),
        };
        // A run with queued tasks numbers their steps after its last.
        if let Some(Continued { last_step, .. }) = self.world.continued.get_mut(&self.run) {
            *last_step = (*last_step).max(cause.step);
        }
        let request_id = match decl.request {
            Request::SameAsPrevious => {
                assert!(
                    self.taken.len() > 1,
                    "{}: its first step has no previous request",
                    self.decl.name
                );
                self.last_request.clone()
            }
            Request::Own => (self.requests && cause.origin == Origin::Request)
                .then(|| request_id(self.world.config.seed, &self.scope, self.run, cause.step)),
        };
        self.last_request.clone_from(&request_id);
        let first_event = self.world.events.len();
        let first_seq = self.world.truth.len();
        let r = self
            .world
            .step_of(&self.scope, self.decl.name, cause, request_id.as_deref(), f);
        let outcome = order_step_events(self.world, first_event, first_seq, self.decl, n);
        let last_seq = self.world.truth.len();
        self.world.steps.push(StepRecord {
            scope: self.scope.clone(),
            flow: self.decl.name,
            step: n,
            outcome,
            cause,
            before_seq: first_seq,
            last_seq,
        });
        r
    }
}

/// Sorts the events step `n` emitted (from `first_event` on; its writes are from `first_seq`
/// on) into the order of the step's declaration and renumbers them, keeping the truth's
/// references to them. The events must fit one of the step's outcomes; the first that fits
/// gives the order, and its name is returned. In debug and test builds, panics if they fit
/// none: `One` exactly once, `Opt` zero or once, `Each` zero or more.
///
/// The events of one name keep their emission order: they fill that name's slots in
/// declaration order, an earlier event never in a later slot than a later event. An `Opt`
/// or `Each` slot takes only as many as the later `One` slots of the name can spare, so with
/// `[Opt(x), One(x)]` a single `x` fills the `One` and two fill both, in order.
fn order_step_events(
    world: &mut World,
    first_event: usize,
    first_seq: u64,
    flow: &FlowDecl,
    n: u32,
) -> &'static str {
    let outcomes = flow.steps[n as usize - 1].outcomes();
    let emitted = &world.events[first_event..];
    let mut fitted = None;
    let mut misfits = Vec::new();
    for outcome in &outcomes {
        match slots_of(outcome.events, emitted) {
            Ok(slots) => {
                fitted = Some((slots, outcome.name));
                break;
            }
            Err((slots, why)) => misfits.push((slots, outcome, why)),
        }
    }
    let (slots, name) = match fitted {
        Some(fitted) => fitted,
        None => {
            if cfg!(debug_assertions) {
                match &misfits[..] {
                    [(_, _, why)] => panic!("{} step {n} {why}", flow.name),
                    _ => {
                        let whys: Vec<String> = misfits
                            .iter()
                            .map(|(_, o, why)| format!("{}: {why}", o.name))
                            .collect();
                        panic!(
                            "{} step {n} fits none of its outcomes: {}",
                            flow.name,
                            whys.join("; ")
                        )
                    }
                }
            }
            let (slots, outcome, _) = misfits.swap_remove(0);
            (slots, outcome.name)
        }
    };
    let mut order: Vec<usize> = (0..slots.len()).collect();
    order.sort_by_key(|&i| slots[i]);
    if order.iter().enumerate().all(|(pos, &i)| pos == i) {
        return name;
    }
    // The ordinal of emitted event `i` after sorting.
    let base = first_event as u64;
    let mut renumbered = vec![0u64; order.len()];
    for (pos, &i) in order.iter().enumerate() {
        renumbered[i] = base + pos as u64 + 1;
    }
    let mut emitted: Vec<Option<EventRecord>> =
        world.events.drain(first_event..).map(Some).collect();
    for &i in &order {
        let mut e = emitted[i].take().expect("each event is moved once");
        e.ordinal = renumbered[i];
        world.events.push(e);
    }
    let last_seq = world.truth.len();
    for entry in world.truth.entries_mut(first_seq..last_seq) {
        if let Announced::Events(ordinals) = &mut entry.announced {
            for o in ordinals {
                *o = renumbered[(*o - base - 1) as usize];
            }
        }
    }
    name
}

/// The declared slot of each of `emitted` in `declared` (see `order_step_events`), or, if
/// they do not fit, the slots as far as they go (`usize::MAX` for an event that fits none)
/// and why not.
fn slots_of(declared: &[Ev], emitted: &[EventRecord]) -> Result<Vec<usize>, (Vec<usize>, String)> {
    let mut slots = vec![usize::MAX; emitted.len()];
    let mut why = None;
    let mut done: Vec<&str> = Vec::new();
    for ev in declared {
        let name = ev.name();
        if done.contains(&name) {
            continue;
        }
        done.push(name);
        let events: Vec<usize> = (0..emitted.len())
            .filter(|&i| emitted[i].ty == name)
            .collect();
        let named: Vec<usize> = (0..declared.len())
            .filter(|&s| declared[s].name() == name)
            .collect();
        let mut next = 0;
        for (j, &s) in named.iter().enumerate() {
            let left = events.len() - next;
            let later_ones = named[j + 1..]
                .iter()
                .filter(|&&t| matches!(declared[t], Ev::One(_)))
                .count();
            let spare = left.saturating_sub(later_ones);
            let take = match declared[s] {
                Ev::One(_) if left == 0 => {
                    why.get_or_insert_with(|| {
                        format!("did not emit {name:?}, which its declaration requires")
                    });
                    0
                }
                Ev::One(_) => 1,
                Ev::Opt(_) => spare.min(1),
                Ev::Each(_) => spare,
            };
            for &i in &events[next..next + take] {
                slots[i] = s;
            }
            next += take;
        }
    }
    if why.is_none()
        && let Some(i) = slots.iter().position(|&s| s == usize::MAX)
    {
        why = Some(format!(
            "emitted {:?}, which its declaration {declared:?} does not allow (again)",
            emitted[i].ty
        ));
    }
    match why {
        None => Ok(slots),
        Some(why) => Err((slots, why)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::{AccountsConfig, Rates, WorldConfig};
    use crate::types::customer::Customer;
    use crate::write::Announce;

    /// `silent_writes` lists every `Announce::Silent` the flows declare: as many entries
    /// as the flow sources have declarations.
    #[test]
    fn silent_writes_lists_every_silent_declaration() {
        let sources = [
            include_str!("accounts.rs"),
            include_str!("catalog.rs"),
            include_str!("checkout.rs"),
            include_str!("customers.rs"),
            include_str!("invoices.rs"),
            include_str!("mod.rs"),
            include_str!("payments.rs"),
            include_str!("subscriptions.rs"),
        ];
        let needle = concat!("Announce::", "Silent {");
        let declared: usize = sources.iter().map(|s| s.matches(needle).count()).sum();
        // `evidence` above matches on the same pattern once.
        assert_eq!(declared - 1, silent_writes().len());
    }

    static SYNTHETIC: FlowDecl = FlowDecl {
        name: "synthetic",
        steps: &[
            StepDecl {
                name: "setup",
                origin: Origin::Request,
                request: Request::Own,
                events: &[Ev::Each("customer.created")],
                tag: FROM_V1,
                otherwise: &[],
            },
            StepDecl {
                name: "mixed",
                origin: Origin::Time,
                request: Request::Own,
                events: &[
                    Ev::One("customer.created"),
                    Ev::Opt("customer.deleted"),
                    Ev::Each("customer.updated"),
                ],
                tag: FROM_V1,
                otherwise: &[],
            },
        ],
    };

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

    /// A direct run of `decl` with run number 1.
    fn run_of<'w>(w: &'w mut World, decl: &'static FlowDecl) -> Run<'w> {
        let scope = w.platform().clone();
        Run {
            world: w,
            scope,
            decl,
            cause_flow: decl.name,
            run: 1,
            first_step: 0,
            origin: None,
            requests: false,
            last_request: None,
            taken: Vec::new(),
        }
    }

    fn customer(id: &str) -> Customer {
        Customer {
            id: id.to_owned(),
            created: SimTime(0),
            email: None,
            name: None,
            description: None,
            metadata: BTreeMap::new(),
            address: None,
            currency: None,
            invoice_prefix: "A1B2C3D4".into(),
            delinquent: false,
            balance: 0,
        }
    }

    const CREATED: Announce = Announce::Events(&["customer.created"]);
    const UPDATED: Announce = Announce::Events(&["customer.updated"]);

    /// Runs `SYNTHETIC` step 1 (creating `cus_a` and `cus_b`), then step 2 with `f`.
    fn run_synthetic(w: &mut World, f: impl FnOnce(&mut Step<'_>)) {
        let mut run = run_of(w, &SYNTHETIC);
        run.step(1, |s| {
            s.create("cus_a".into(), customer("cus_a"), CREATED);
            s.create("cus_b".into(), customer("cus_b"), CREATED);
        });
        run.step(2, f);
    }

    #[test]
    fn a_step_s_events_are_sorted_into_the_declared_order() {
        let mut w = world();
        run_synthetic(&mut w, |s| {
            s.update::<Customer>("cus_a", |c| c.balance = 1, UPDATED);
            s.update::<Customer>("cus_b", |c| c.balance = 1, UPDATED);
            s.create("cus_c".into(), customer("cus_c"), CREATED);
        });
        let events = w.events();
        let types: Vec<&str> = events.iter().map(|e| e.ty).collect();
        assert_eq!(
            types,
            [
                "customer.created",
                "customer.created",
                "customer.created",
                "customer.updated",
                "customer.updated"
            ]
        );
        let ordinals: Vec<u64> = events.iter().map(|e| e.ordinal).collect();
        assert_eq!(ordinals, [1, 2, 3, 4, 5]);
        // The updates keep their write order among themselves.
        let subjects: Vec<u64> = events[3..].iter().map(|e| e.write_seq.unwrap()).collect();
        assert_eq!(subjects, [3, 4]);
        // Each truth entry still names its own event.
        for entry in w.entries(0..w.truth_len()) {
            let Announced::Events(ordinals) = &entry.announced else {
                panic!("announced with events");
            };
            for &o in ordinals {
                assert_eq!(events[o as usize - 1].write_seq, Some(entry.seq));
            }
        }
        let step2: Vec<u32> = w.entries(2..5).iter().map(|e| e.cause.step).collect();
        assert_eq!(step2, [2, 2, 2]);
        assert!(
            w.entries(2..5)
                .iter()
                .all(|e| e.cause.origin == Origin::Time)
        );
    }

    #[test]
    fn a_run_s_request_caused_events_carry_its_request_id() {
        let mut w = world();
        let scope = w.platform().clone();
        let create = Flow::CreateCustomer {
            email: None,
            name: None,
        };
        let id = w.run(&scope, create.clone()).unwrap().created[0].id.clone();
        w.run(
            &scope,
            Flow::UpdateCustomer {
                id,
                change: CustomerChange {
                    name: Some(Some("N".into())),
                    ..CustomerChange::default()
                },
            },
        )
        .unwrap();
        // A task continuing run 1 is caused by time: no request.
        let continues = Continues {
            flow: "create_customer",
            run: 1,
            step: 1,
        };
        w.run_as(&scope, create, Some(continues)).unwrap();
        let ids: Vec<Option<String>> = w.events().iter().map(|e| e.request_id.clone()).collect();
        let (first, second) = (ids[0].clone().unwrap(), ids[1].clone().unwrap());
        for id in [&first, &second] {
            assert!(id.starts_with("req_") && id.len() == 18, "{id}");
        }
        assert_ne!(first, second);
        assert_eq!(ids[2], None);
        assert_eq!(w.events()[2].origin, Origin::Time);
        // Fixed by the seed, the scope and the run.
        assert_eq!(first, request_id(7, &scope, 1, 1));
    }

    #[test]
    #[should_panic(expected = "did not emit \"customer.created\"")]
    fn a_missing_one_panics() {
        let mut w = world();
        run_synthetic(&mut w, |s| {
            s.update::<Customer>("cus_a", |c| c.balance = 1, UPDATED);
        });
    }

    #[test]
    #[should_panic(expected = "does not allow")]
    fn a_one_emitted_twice_panics() {
        let mut w = world();
        run_synthetic(&mut w, |s| {
            s.create("cus_c".into(), customer("cus_c"), CREATED);
            s.create("cus_d".into(), customer("cus_d"), CREATED);
        });
    }

    #[test]
    #[should_panic(expected = "does not allow")]
    fn an_undeclared_event_panics() {
        let mut w = world();
        let mut run = run_of(&mut w, &SYNTHETIC);
        run.step(1, |s| {
            s.create("cus_a".into(), customer("cus_a"), CREATED);
            s.update::<Customer>("cus_a", |c| c.balance = 1, UPDATED);
        });
    }

    const X: &str = "customer.created";

    /// A one-step flow declaring `events`.
    fn one_step(events: &'static [Ev]) -> &'static FlowDecl {
        Box::leak(Box::new(FlowDecl {
            name: "one_step",
            steps: Box::leak(Box::new([StepDecl {
                name: "create",
                origin: Origin::Request,
                request: Request::Own,
                events,
                tag: FROM_V1,
                otherwise: &[],
            }])),
        }))
    }

    /// Runs one step of `decl` creating `k` customers, and returns the `write_seq` of each
    /// event in timeline order.
    fn create_in_one_step(decl: &'static FlowDecl, k: usize) -> Vec<u64> {
        let mut w = world();
        let mut run = run_of(&mut w, decl);
        run.step(1, |s| {
            for i in 0..k {
                let id = format!("cus_{i}");
                s.create(id.clone(), customer(&id), CREATED);
            }
        });
        w.events().iter().map(|e| e.write_seq.unwrap()).collect()
    }

    #[test]
    fn events_of_one_name_keep_their_emission_order() {
        let opt_one = one_step(&[Ev::Opt(X), Ev::One(X)]);
        // A single `x` fills the `One` (otherwise the step would panic as missing it).
        assert_eq!(create_in_one_step(opt_one, 1), [1]);
        assert_eq!(create_in_one_step(opt_one, 2), [1, 2]);
        let each_one = one_step(&[Ev::Each(X), Ev::One(X)]);
        assert_eq!(create_in_one_step(each_one, 3), [1, 2, 3]);
        assert_eq!(create_in_one_step(each_one, 1), [1]);
        let one_each = one_step(&[Ev::One(X), Ev::Each(X)]);
        assert_eq!(create_in_one_step(one_each, 3), [1, 2, 3]);
    }

    #[test]
    fn slots_of_one_name_around_another_name_keep_both_orders() {
        let decl = one_step(&[Ev::Opt(X), Ev::Each("customer.updated"), Ev::One(X)]);
        let mut w = world();
        let mut run = run_of(&mut w, decl);
        run.step(1, |s| {
            s.create("cus_a".into(), customer("cus_a"), CREATED);
            s.create("cus_b".into(), customer("cus_b"), CREATED);
            s.update::<Customer>("cus_a", |c| c.balance = 1, UPDATED);
        });
        let order: Vec<(&str, u64)> = w
            .events()
            .iter()
            .map(|e| (e.ty, e.write_seq.unwrap()))
            .collect();
        assert_eq!(
            order,
            [(X, 1), ("customer.updated", 3), (X, 2)],
            "the first creation fills the Opt, the second the One"
        );
    }

    #[test]
    #[should_panic(expected = "does not allow")]
    fn more_events_than_the_slots_of_their_name_hold_panic() {
        create_in_one_step(one_step(&[Ev::Opt(X), Ev::One(X)]), 3);
    }

    #[test]
    #[should_panic(expected = "did not emit")]
    fn fewer_events_than_the_ones_of_their_name_panic() {
        create_in_one_step(one_step(&[Ev::One(X), Ev::Opt(X), Ev::One(X)]), 1);
    }
}
