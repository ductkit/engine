//! The simulated Stripe world: time, randomness and IDs, the type registry, the truth log
//! and the one write interface; flows, the only writers; views of the world and rendering
//! into Stripe JSON.

mod config;
mod dist;
mod events;
mod flows;
mod generator;
mod id;
mod registry;
mod render;
mod rng;
mod tags;
mod tasks;
mod time;
mod truth;
mod types;
mod view;
mod world;
mod write;

pub use config::{AccountsConfig, HistoryConfig, Rates, WorldConfig, parse_duration};
pub use dist::Distribution;
pub use events::{EventRecord, SNAPSHOT_ONLY, Subject, has_thin_twin};
pub use flows::{
    CustomerChange, Ev, Flow, FlowDecl, FlowError, FlowRun, InvoiceOutcome, Outcome, Request,
    SilentWrite, StepDecl, flow_decls, silent_writes,
};
pub use id::{AccountId, new_id};
pub use registry::{
    CursorRule, CursorScope, DeepFilter, DeleteStyle, Embedded, ExpandPath, ListEndpoint, Lookup,
    ObjectKey, ObjectType, Order, Parent, REGISTRY, SubList, TypeDescriptor, descriptor,
};
pub use render::{
    ExpandError, ExpandTree, Presence, checkout_line_items, field_presence, render,
    render_application, render_deleted, render_platform_account, render_upcoming,
};
pub use rng::{RngStreams, SimRng};
pub use tags::{Claim, Tag, claims};
pub use tasks::{ClockError, TaskClass};
pub use time::SimTime;
pub use truth::{Announced, Cause, ChangeKind, Entry, Origin};
pub use types::checkout_session::{CheckoutMode, LineItemExpand};
pub use types::price::{Interval, Recurring};
pub use view::{Found, Obj, View};
pub use world::{StepRecord, World};
pub use write::{Evidence, WhenOff};

/// For this crate's tests only: reaches the crate-internal write interface.
///
/// Exists only with the `testing` feature, which this crate's tests enable through a
/// dev-dependency on the crate itself. No other crate may enable the feature: it would
/// let that crate write past the announcing interface.
#[cfg(feature = "testing")]
#[doc(hidden)]
pub mod testing {
    use std::time::Duration;

    use crate::flows::{Flow, FlowError, FlowRun};
    use crate::registry::Model;
    use crate::tasks::TaskClass;
    use crate::time::SimTime;
    use crate::truth::{Cause, Entry, Origin};
    use crate::world::World;

    pub use crate::types::account::Account;
    pub use crate::types::charge::{Charge, ChargeStatus};
    pub use crate::types::checkout_session::{
        CheckoutLine, CheckoutSession, CsPaymentStatus, CsStatus, CustomerDetails,
    };
    pub use crate::types::customer::{Address, Customer};
    pub use crate::types::invoice::{BillingReason, CollectionMethod, InvStatus, Invoice};
    pub use crate::types::invoice_item::InvoiceItem;
    pub use crate::types::invoice_line_item::InvoiceLineItem;
    pub use crate::types::invoice_payment::{InpayStatus, InvoicePayment};
    pub use crate::types::payment_intent::{
        CancellationReason, PaymentError, PaymentIntent, PiStatus,
    };
    pub use crate::types::payment_method::PaymentMethod;
    pub use crate::types::price::Price;
    pub use crate::types::product::Product;
    pub use crate::types::refund::{Refund, RefundStatus};
    pub use crate::types::subscription::{SubStatus, Subscription};
    pub use crate::types::subscription_item::SubscriptionItem;
    pub use crate::write::{Announce, Evidence, Step, WhenOff};

    /// Runs `f` as one step in the platform's scope.
    pub fn with_step<R>(world: &mut World, f: impl FnOnce(&mut Step<'_>) -> R) -> R {
        let scope = world.platform().clone();
        let cause = Cause {
            flow: "test",
            run: 0,
            step: 0,
            origin: Origin::Request,
        };
        world.step(&scope, cause, None, f)
    }

    /// Queues `flow` as a task of `class` due `after` from now, from a `with_step` step
    /// (cause `test`, run 0, step 0): the task runs as step 1 of that run.
    pub fn queue(world: &mut World, after: Duration, class: TaskClass, flow: Flow) {
        with_step(world, |s| s.queue(after, class, flow));
    }

    /// Queues every `(after, class, flow)` of `tasks` from one `with_step` step.
    pub fn queue_from_one_step(world: &mut World, tasks: Vec<(Duration, TaskClass, Flow)>) {
        with_step(world, |s| {
            for (after, class, flow) in tasks {
                s.queue(after, class, flow);
            }
        });
    }

    /// Runs `flow` in the platform's scope under the next run number, as `World::run` does,
    /// but without refusing a continuation: it runs as a run of its own.
    pub fn run_unchecked(world: &mut World, flow: Flow) -> Result<FlowRun, FlowError> {
        let scope = world.platform().clone();
        world.run_as(&scope, flow, None)
    }

    pub use crate::flows::{Finalized, NewLine};

    /// The invoice primitives of `flows::invoices`, for tests that need a state no flow
    /// leaves (a draft, an open invoice between attempts); each writes in `step`.
    pub fn draft_invoice(
        step: &mut Step<'_>,
        customer: &str,
        subscription: Option<&str>,
        currency: &str,
        lines: Vec<NewLine>,
        join: bool,
    ) -> String {
        crate::flows::draft_invoice(step, customer, subscription, currency, lines, join)
    }

    /// See `draft_invoice`.
    pub fn finalize(step: &mut Step<'_>, invoice: &str) -> Finalized {
        crate::flows::finalize(step, invoice)
    }

    /// See `draft_invoice`.
    pub fn pay(step: &mut Step<'_>, invoice: &str, fail: Option<bool>) -> bool {
        crate::flows::pay(step, invoice, fail)
    }

    /// See `draft_invoice`.
    pub fn void(step: &mut Step<'_>, invoice: &str) {
        crate::flows::void(step, invoice);
    }

    /// See `draft_invoice`.
    pub fn mark_uncollectible(step: &mut Step<'_>, invoice: &str) {
        crate::flows::mark_uncollectible(step, invoice);
    }

    /// The number of tasks queued and not yet run, of both classes.
    pub fn pending_tasks(world: &World) -> usize {
        world.tasks.len()
    }

    /// Every task queued and not yet run, of both classes, in due order: when it is due, its
    /// class and its flow.
    pub fn pending_flows(world: &World) -> Vec<(SimTime, TaskClass, Flow)> {
        world.tasks.pending()
    }

    /// The names of the random streams the world has drawn from (each is made on its first
    /// draw), in order.
    pub fn streams(world: &World) -> Vec<String> {
        world.rngs.keys().cloned().collect()
    }

    /// The entry's state, if it is a `T`.
    pub fn state<T: Model>(entry: &Entry) -> Option<&T> {
        T::of(&entry.state)
    }
}
