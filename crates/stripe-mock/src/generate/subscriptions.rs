//! Subscription lifecycle (spec sections 5.2, 6.1): the start with its first invoice,
//! renewals, dunning and the expiry of unpaid starts.

use crate::engine::events::Related;
use crate::engine::store::StoredObject;
use crate::engine::{Cause, ChangeKind, Engine};
use crate::generate::billing::{
    self, DraftSpec, apply_attempt_failed, apply_finalized, apply_paid, build_draft, delete_draft,
    draw_tax_rate, finalize, mark_uncollectible, record_draft, resolve_customer,
    subscription_tax_rate, void,
};
use crate::generate::catalog::{active_ids, create_product_now, draw_new_product};
use crate::generate::connect::AskedRouting;
use crate::generate::discounts::end_once;
use crate::generate::schedules::{self, RenewStep};
use crate::generate::{Continuation, Ctx, payments, pick};
use crate::model::customer::{deleted_stub, random_metadata_value};
use crate::model::embedded::embedded_list;
use crate::model::invoice::{BillingReason, LineSpec};
use crate::model::subscription::{
    NewItem, NewSubscription, add_intervals, items_url, new_item, new_subscription, period_end,
    price_interval,
};
use crate::rng::SimRng;
use crate::stripe::{
    Expandable, Invoice, InvoiceStatus, List, Price, Subscription, SubscriptionItem,
    SubscriptionStatus as Status,
};
use crate::{MockError, ObjectType, RenewMode, SimTime};

/// How long an unpaid first invoice keeps a subscription `incomplete`.
const INCOMPLETE_EXPIRY_MS: i64 = 23 * 3_600_000;

/// A subscription's status, read without deserializing the whole subscription.
pub(crate) fn sub_status(engine: &Engine, id: &str) -> Option<Status> {
    engine
        .latest(ObjectType::Subscription, id)
        .and_then(|u| serde_json::from_value(u.state["status"].clone()).ok())
}

fn latest_sub(engine: &Engine, id: &str) -> Subscription {
    engine
        .latest_obj(ObjectType::Subscription, id)
        .expect("subscriptions are never hard-deleted")
}

/// Applies `f` to a subscription.
pub(crate) fn update_sub(
    engine: &mut Engine,
    id: &str,
    f: impl FnOnce(&mut Subscription),
    kind: ChangeKind,
    events: &[&str],
    cause: &Cause,
) {
    engine
        .update_obj(ObjectType::Subscription, id, f, cause.clone(), kind, events)
        .expect("subscriptions are never hard-deleted");
}

/// Live items of a subscription, in creation order.
pub(crate) fn items(engine: &Engine, sub: &str) -> Vec<SubscriptionItem> {
    engine
        .store()
        .children(ObjectType::SubscriptionItem, "subscription", sub)
        .into_iter()
        .filter(|o| !o.deleted)
        .map(|o| {
            engine
                .latest_obj(ObjectType::SubscriptionItem, &o.latest.object_id)
                .expect("listed item exists")
        })
        .collect()
}

/// The subscription's `items` list rendered from its item objects.
pub(crate) fn rendered_items(
    engine: &Engine,
    sub: &str,
    page_size: usize,
) -> List<SubscriptionItem> {
    embedded_list(&items(engine, sub), page_size, &items_url(sub))
}

fn price_state(engine: &Engine, id: &str) -> Option<Price> {
    engine.latest_obj(ObjectType::Price, id)
}

fn interval(price: &Price) -> Option<&'static str> {
    price_interval(price)
}

/// Validates named prices: active, recurring, one currency and interval.
fn check_prices(engine: &Engine, ids: &[String]) -> Result<(), MockError> {
    let mut key = None;
    for id in ids {
        let p = price_state(engine, id).ok_or_else(|| MockError::NoSuchObject {
            object_type: ObjectType::Price,
            id: id.clone(),
        })?;
        if !p.active || interval(&p).is_none() {
            return Err(MockError::InvalidAction(format!(
                "price {id} must be active and recurring"
            )));
        }
        let k = (p.currency.clone(), interval(&p));
        if key.get_or_insert(k.clone()) != &k {
            return Err(MockError::InvalidAction(
                "all prices of a subscription need one currency and interval".to_string(),
            ));
        }
    }
    if ids.is_empty() {
        return Err(MockError::InvalidAction(
            "a subscription needs at least one price".to_string(),
        ));
    }
    Ok(())
}

/// Active recurring prices, in creation order.
pub(crate) fn active_recurring_prices(engine: &Engine) -> Vec<String> {
    active_ids(engine, ObjectType::Price)
        .into_iter()
        .filter(|id| price_state(engine, id).is_some_and(|p| interval(&p).is_some()))
        .collect()
}

/// 1-3 prices (or 11-15 with probability 0.05) sharing one currency and interval,
/// distinct while the pool lasts.
fn choose_prices(rng: &mut SimRng, engine: &mut Engine, cause: &Cause) -> Vec<String> {
    let recurring = recurring_pool(rng, engine, cause);
    pick_prices(rng, engine, recurring)
}

/// The active recurring prices, in creation order; with none, a new product's (drawn from
/// `rng` and created now under `cause`), so the pool is never empty.
pub(crate) fn recurring_pool(rng: &mut SimRng, engine: &mut Engine, cause: &Cause) -> Vec<String> {
    let recurring = active_recurring_prices(engine);
    if recurring.is_empty() {
        let np = draw_new_product(rng);
        create_product_now(engine, &np, cause)
            .into_iter()
            .filter(|id| price_state(engine, id).is_some_and(|p| interval(&p).is_some()))
            .collect()
    } else {
        recurring
    }
}

/// Draws the prices of a subscription from `recurring` (active recurring prices, not
/// empty), as [`choose_prices`] describes.
pub(crate) fn pick_prices(
    rng: &mut SimRng,
    engine: &Engine,
    recurring: Vec<String>,
) -> Vec<String> {
    let first = price_state(engine, pick(rng, &recurring)).expect("price");
    let mut pool: Vec<String> = recurring
        .into_iter()
        .filter(|id| {
            price_state(engine, id)
                .is_some_and(|p| p.currency == first.currency && interval(&p) == interval(&first))
        })
        .collect();
    let n = if rng.chance(0.05) {
        11 + rng.below(5)
    } else {
        1 + rng.below(3)
    } as usize;
    let mut chosen = Vec::with_capacity(n);
    let all = pool.clone();
    for _ in 0..n {
        if pool.is_empty() {
            chosen.push(pick(rng, &all).clone());
        } else {
            let i = rng.below(pool.len() as u64) as usize;
            chosen.push(pool.remove(i));
        }
    }
    chosen
}

/// The drawn parts of a new subscription: its ID, and each item's price, ID and quantity.
#[derive(Debug, Clone)]
pub(crate) struct SubscriptionDraw {
    pub id: String,
    pub items: Vec<(String, String, u64)>,
}

/// Draws the subscription and item IDs and the item quantities (1-5) for `prices`. The
/// quantities are then capped so one period's charge stays within Stripe's maximum
/// (see [`payments::fit_quantities`]).
pub(crate) fn draw_subscription(
    rng: &mut SimRng,
    engine: &Engine,
    prices: Vec<String>,
) -> SubscriptionDraw {
    let id = rng.id(ObjectType::Subscription.id_prefix());
    let items = draw_items(rng, engine, prices);
    SubscriptionDraw { id, items }
}

/// Draws an item ID and a quantity (1-5) for each of `prices`, then caps the quantities as
/// [`draw_subscription`] does: `(price, item, quantity)` per price.
pub(crate) fn draw_items(
    rng: &mut SimRng,
    engine: &Engine,
    prices: Vec<String>,
) -> Vec<(String, String, u64)> {
    let mut items: Vec<(String, String, u64)> = prices
        .into_iter()
        .map(|price| {
            let item = rng.id(ObjectType::SubscriptionItem.id_prefix());
            let quantity = 1 + rng.below(5);
            (price, item, quantity)
        })
        .collect();
    let units: Vec<i64> = items
        .iter()
        .map(|(p, _, _)| payments::unit_amount(engine, p))
        .collect();
    let mut quantities: Vec<u64> = items.iter().map(|(_, _, q)| *q).collect();
    payments::fit_quantities(&units, &mut quantities);
    for (item, q) in items.iter_mut().zip(quantities) {
        item.2 = q;
    }
    items
}

/// How a new subscription's first invoice is settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FirstInvoice {
    /// Charged at once with the customer's card (a new one is attached to a customer with
    /// none); the payment fails with `actions.payment_failure_probability`.
    ChargeNow,
    /// Checkout: charged at once with a card typed in for it, which succeeds, is attached
    /// after the charge and becomes the subscription's `default_payment_method`. No
    /// pending item joins and no discount or tax applies: the session fixed the amount.
    Checkout,
    /// A schedule's subscription: `active` at once, its first invoice a draft that is
    /// finalized and paid an hour later, like a renewal (calibration A.26).
    DraftHour,
}

/// Creates the items of `draw` (unannounced), with periods starting now. Returns them and
/// their currency.
fn create_items(
    engine: &mut Engine,
    draw: &SubscriptionDraw,
    cause: &Cause,
) -> (Vec<SubscriptionItem>, String) {
    let now = engine.now().unix_seconds();
    let mut item_states = Vec::new();
    let mut currency = String::new();
    for (price_id, id, quantity) in &draw.items {
        let price = price_state(engine, price_id).expect("checked price");
        currency = price.currency.clone();
        let end = period_end(now, interval(&price).expect("recurring"));
        let item = new_item(&NewItem {
            id,
            subscription: &draw.id,
            price: &price,
            quantity: *quantity,
            created: now,
            period: (now, end),
        });
        engine.create_obj(
            ObjectType::SubscriptionItem,
            id.clone(),
            &item,
            cause.clone(),
            &[],
        );
        item_states.push(item);
    }
    (item_states, currency)
}

/// Starts the subscription of `draw` for `customer` in one instant, managed by `schedule`
/// when given (phase 9 ruling Q9). The subscription takes a tax rate as [`draw_tax_rate`]
/// draws it (phase 9 ruling Q5). Returns its first invoice.
///
/// As calibrated (A.4, D.2), the whole start is one request, so every event's object shows
/// the state at its end, and `customer.subscription.created` comes last:
/// - the payment: `payment_method.attached` (a customer with no card), `payment_intent.created`,
///   `charge.succeeded`, `payment_intent.succeeded` (or `charge.failed`,
///   `payment_intent.payment_failed`);
/// - `customer.updated` (the customer's `currency`, its first invoice only);
/// - the invoice, created already `paid`: `invoice.created`, `invoice.finalized`,
///   `invoice_payment.paid`, `invoice.paid`, `invoice.payment_succeeded`; after a failed
///   payment it is `open`: `invoice.created`, `invoice.finalized`, `invoice.payment_failed`;
/// - `customer.subscription.created`: `active`, or `incomplete` after a failed payment
///   (it expires 23 hours later unless paid).
pub(crate) fn start_now(
    engine: &mut Engine,
    ctx: &mut Ctx,
    customer: &str,
    draw: &SubscriptionDraw,
    schedule: Option<&str>,
    mode: FirstInvoice,
    cause: &Cause,
) -> String {
    let sub_id = &draw.id;
    let now = engine.now().unix_seconds();
    let tax_rate = draw_tax_rate(engine, ctx);
    let (item_states, currency) = create_items(engine, draw, cause);
    let (lines, period) = item_lines(engine, sub_id);
    let take_pending = mode != FirstInvoice::Checkout;
    let mut draft = build_draft(
        engine,
        ctx,
        &DraftSpec {
            customer,
            lines: &lines,
            reason: BillingReason::SubscriptionCreate,
            subscription: Some(sub_id),
            period,
            take_pending,
            tax_rate: tax_rate.as_ref().filter(|_| take_pending),
        },
    );
    let invoice = draft.id.clone();
    let amount = draft.invoice.amount_remaining;
    let mut sub = new_subscription(&NewSubscription {
        id: sub_id,
        customer,
        currency: &currency,
        items: &item_states,
        created: now,
        page_size: ctx.page_size,
        tax_rate: tax_rate.as_ref(),
        schedule,
    });
    sub.latest_invoice = Some(Some(Expandable::Id(invoice.clone())));
    if mode == FirstInvoice::DraftHour {
        billing::note_currency(engine, customer, &currency, cause);
        sub.status = Status::Active;
        engine.create_obj(
            ObjectType::Subscription,
            sub_id.clone(),
            &sub,
            cause.clone(),
            &["customer.subscription.created"],
        );
        let mut draft = draft;
        draft.invoice.automatically_finalizes_at =
            Some(Some(engine.now().plus_ms(DRAFT_MS).unix_seconds()));
        record_draft(engine, &draft, &["invoice.created"], cause);
        ctx.schedule(
            engine.now().plus_ms(DRAFT_MS),
            Continuation::FinalizeRenewal {
                sub: sub_id.clone(),
                invoice: invoice.clone(),
            },
            cause.clone(),
        );
        schedule_renewal(engine, ctx, sub_id, cause);
        return invoice;
    }
    let drawn = mode == FirstInvoice::Checkout
        || !ctx.billing.chance(ctx.config.payment_failure_probability);
    let succeed = drawn || amount == 0;
    apply_finalized(
        &mut draft.invoice,
        billing::next_number(engine, customer, &invoice),
        now,
    );
    let mut attempt = None;
    if amount > 0 {
        let (pm, attach) = match mode {
            FirstInvoice::Checkout => (
                payments::unattached_payment_method(engine, ctx, cause),
                Some(customer),
            ),
            _ => (
                payments::ensure_payment_method(engine, ctx, customer, cause),
                None,
            ),
        };
        let pi = payments::create_payment_intent(
            engine,
            ctx,
            Some(customer),
            amount,
            &currency,
            &AskedRouting::default(),
            cause,
        );
        payments::confirm(engine, ctx, &pi, &pm, succeed, attach, cause);
        if mode == FirstInvoice::Checkout {
            sub.default_payment_method = Some(Some(Expandable::Id(pm)));
        }
        attempt = Some(pi);
    }
    billing::note_currency(engine, customer, &currency, cause);
    if succeed {
        apply_paid(&mut draft.invoice, now);
    } else {
        apply_attempt_failed(&mut draft.invoice);
    }
    let events: &[&str] = match (succeed, amount > 0) {
        (true, true) => &["invoice.created", "invoice.finalized"],
        (true, false) => &[
            "invoice.created",
            "invoice.finalized",
            "invoice.paid",
            "invoice.payment_succeeded",
        ],
        (false, _) => &[
            "invoice.created",
            "invoice.finalized",
            "invoice.payment_failed",
        ],
    };
    record_draft(engine, &draft, events, cause);
    if let Some(pi) = attempt {
        let ip =
            payments::invoice_payment_for(engine, ctx, &invoice, amount, &currency, &pi, cause);
        if succeed {
            payments::mark_invoice_payment_paid(engine, &ip, amount, cause);
            announce_paid(engine, &invoice, cause);
        }
    }
    end_once(engine, &invoice, cause);
    billing::schedule_webhooks_delivered(engine, ctx, &invoice, cause);
    sub.status = if succeed {
        Status::Active
    } else {
        Status::Incomplete
    };
    // A `once` discount is used up by the first invoice: the new subscription no longer
    // carries it (calibration A.23).
    engine.create_obj(
        ObjectType::Subscription,
        sub_id.clone(),
        &sub,
        cause.clone(),
        &["customer.subscription.created"],
    );
    if succeed {
        schedule_renewal(engine, ctx, sub_id, cause);
    } else {
        let at = engine.now().plus_ms(INCOMPLETE_EXPIRY_MS);
        ctx.schedule(
            at,
            Continuation::ExpireIncomplete {
                sub: sub_id.clone(),
                invoice: invoice.clone(),
            },
            cause.clone(),
        );
    }
    invoice
}

/// `invoice.paid` and `invoice.payment_succeeded` for an invoice whose paid state was
/// recorded earlier in the same request (they come after `invoice_payment.paid`).
fn announce_paid(engine: &mut Engine, invoice: &str, cause: &Cause) {
    let state = engine
        .latest(ObjectType::Invoice, invoice)
        .expect("the invoice was just recorded")
        .state
        .clone();
    for event in ["invoice.paid", "invoice.payment_succeeded"] {
        engine.emit_event(
            event,
            state.clone(),
            ObjectType::Invoice,
            invoice,
            Some(Related {
                id: Some(invoice.to_string()),
                type_: "invoice".to_string(),
                url: format!("/v1/invoices/{invoice}"),
            }),
            cause,
        );
    }
}

/// `start_subscription`: a subscription started in one instant (see [`start_now`]).
pub(crate) fn start_subscription(
    rng: &mut SimRng,
    engine: &mut Engine,
    ctx: &mut Ctx,
    customer: Option<String>,
    prices: Option<Vec<String>>,
) -> Result<Cause, MockError> {
    if let Some(ids) = &prices {
        check_prices(engine, ids)?;
    }
    let cause = engine.begin_action("start_subscription");
    let customer = resolve_customer(rng, engine, customer, &cause)?;
    let prices = match prices {
        Some(p) => p,
        None => choose_prices(rng, engine, &cause),
    };
    let draw = draw_subscription(rng, engine, prices);
    start_now(
        engine,
        ctx,
        &customer,
        &draw,
        None,
        FirstInvoice::ChargeNow,
        &cause,
    );
    Ok(cause)
}

/// One invoice line per live item, for the items' current period.
pub(crate) fn item_lines(engine: &Engine, sub: &str) -> (Vec<LineSpec>, (i64, i64)) {
    let items = items(engine, sub);
    let lines: Vec<LineSpec> = items
        .iter()
        .map(|i| LineSpec {
            price: i.price.id.clone(),
            quantity: i.quantity.unwrap_or(1) as u64,
            subscription_item: Some(i.id.clone()),
            period: (i.current_period_start, i.current_period_end),
        })
        .collect();
    let period = lines.first().map_or((0, 0), |l| l.period);
    (lines, period)
}

/// The subscription's status changes, with its event: `customer.subscription.deleted` for
/// a terminal one. A canceled subscription loses its discount: its
/// `customer.subscription.deleted` still shows it, then `discounts` becomes empty and the
/// discount is deleted, with no event for either (calibration, decision 39).
/// `reason` is the `cancellation_details.reason` of a cancellation.
fn set_status_because(
    engine: &mut Engine,
    sub: &str,
    status: Status,
    reason: Option<crate::stripe::CancellationDetailsReason>,
    cause: &Cause,
) {
    let now = engine.now().unix_seconds();
    let terminal = matches!(status, Status::Canceled | Status::IncompleteExpired);
    let event = if terminal {
        "customer.subscription.deleted"
    } else {
        "customer.subscription.updated"
    };
    update_sub(
        engine,
        sub,
        |s| {
            if terminal {
                s.ended_at = Some(Some(now));
                if status == Status::Canceled {
                    s.canceled_at = Some(Some(now));
                    if let Some(Some(details)) = &mut s.cancellation_details {
                        details.reason = Some(reason);
                    }
                }
            }
            s.status = status;
        },
        ChangeKind::StateChanged,
        &[event],
        cause,
    );
    if status == Status::Canceled && !latest_sub(engine, sub).discounts.is_empty() {
        super::discounts::drop_subscription_discount(engine, sub, cause);
        update_sub(
            engine,
            sub,
            |s| s.discounts = Vec::new(),
            ChangeKind::Updated,
            &[],
            cause,
        );
    }
}

/// Sets a subscription's status (`customer.subscription.deleted` for terminal ones); a
/// cancellation is recorded as requested.
pub(crate) fn set_status(engine: &mut Engine, sub: &str, status: Status, cause: &Cause) {
    let reason = (status == Status::Canceled)
        .then_some(crate::stripe::CancellationDetailsReason::CancellationRequested);
    set_status_because(engine, sub, status, reason, cause);
}

fn customer_of(engine: &Engine, sub: &str) -> String {
    latest_sub(engine, sub).customer.id().to_string()
}

/// A renewal's draft, finalized and paid in one request an hour after it was created
/// (calibration A.5). Every invoice event's object shows the state at the end:
/// - paid: `invoice.updated`, `invoice.finalized`, `payment_intent.created`,
///   `charge.succeeded`, `payment_intent.succeeded`, `invoice_payment.paid`, `invoice.paid`,
///   `invoice.payment_succeeded`; a `past_due` subscription becomes `active` again;
/// - failed (A.6): `charge.failed`, `payment_intent.payment_failed`,
///   `payment_intent.created`, `invoice.updated`, `invoice.finalized`, `customer.updated`
///   (`delinquent`), `customer.subscription.updated` (`past_due`), `invoice.updated`
///   (`next_payment_attempt`), `invoice.payment_failed`; the one retry is queued. Stripe
///   lists the intent's creation after its failure, so the intent is created with no event
///   and announced afterwards, its object showing the state at the end of the request.
fn finalize_and_pay(engine: &mut Engine, ctx: &mut Ctx, sub: &str, invoice: &str, cause: &Cause) {
    let succeed = !ctx.billing.chance(ctx.config.payment_failure_probability);
    let Some(inv) = engine
        .latest_obj::<Invoice>(ObjectType::Invoice, invoice)
        .filter(|i| i.status == Some(Some(InvoiceStatus::Draft)))
    else {
        return;
    };
    let amount = inv.amount_remaining;
    if amount == 0 {
        finalize(engine, ctx, invoice, cause);
        recover(engine, sub, cause);
        return;
    }
    let customer = inv.customer.id().to_string();
    let now = engine.now().unix_seconds();
    let number = billing::next_number(engine, &customer, invoice);
    let finalize = |engine: &mut Engine| {
        engine
            .update_obj::<Invoice>(
                ObjectType::Invoice,
                invoice,
                |i| {
                    apply_finalized(i, number.clone(), now);
                    if succeed {
                        apply_paid(i, now);
                    } else {
                        apply_attempt_failed(i);
                    }
                },
                cause.clone(),
                ChangeKind::StateChanged,
                &["invoice.updated", "invoice.finalized"],
            )
            .expect("live draft");
    };
    if succeed {
        finalize(engine);
    }
    let pm = payments::ensure_payment_method(engine, ctx, &customer, cause);
    let pi = payments::create_payment_intent_announcing(
        engine,
        ctx,
        Some(&customer),
        amount,
        &inv.currency,
        &AskedRouting::default(),
        succeed,
        cause,
    );
    payments::confirm(engine, ctx, &pi, &pm, succeed, None, cause);
    if !succeed {
        payments::announce_payment_intent_created(engine, &pi, cause);
        finalize(engine);
    }
    let ip = payments::invoice_payment_for(engine, ctx, invoice, amount, &inv.currency, &pi, cause);
    end_once(engine, invoice, cause);
    billing::schedule_webhooks_delivered(engine, ctx, invoice, cause);
    if succeed {
        payments::mark_invoice_payment_paid(engine, &ip, amount, cause);
        announce_paid(engine, invoice, cause);
        recover(engine, sub, cause);
    } else {
        billing::set_delinquent(engine, &customer, true, cause);
        if sub_status(engine, sub) == Some(Status::Active) {
            set_status(engine, sub, Status::PastDue, cause);
        }
        let at = engine.now().plus_ms(DUNNING_RETRY_MS);
        engine
            .update_obj::<Invoice>(
                ObjectType::Invoice,
                invoice,
                |i| i.next_payment_attempt = Some(Some(at.unix_seconds())),
                cause.clone(),
                ChangeKind::Updated,
                &["invoice.updated", "invoice.payment_failed"],
            )
            .expect("live invoice");
        ctx.schedule(
            at,
            Continuation::DunningRetry {
                sub: sub.to_string(),
                invoice: invoice.to_string(),
            },
            cause.clone(),
        );
    }
}

/// After a paid renewal: a `past_due` subscription is `active` again.
fn recover(engine: &mut Engine, sub: &str, cause: &Cause) {
    if sub_status(engine, sub) == Some(Status::PastDue) {
        set_status(engine, sub, Status::Active, cause);
    }
}

/// The renewal invoice Stripe announces as `invoice.upcoming` before creating it: the
/// draft without an `id` (calibration A.5). A snapshot-only event, about the subscription.
fn announce_upcoming(engine: &mut Engine, sub: &str, draft: &billing::Draft, cause: &Cause) {
    let mut object = serde_json::to_value(&draft.invoice).expect("an invoice serializes");
    if let Some(map) = object.as_object_mut() {
        map.remove("id");
    }
    engine.emit_event(
        "invoice.upcoming",
        object,
        ObjectType::Subscription,
        sub,
        None,
        cause,
    );
}

/// Runs one subscription continuation.
pub(crate) fn run(c: Continuation, cause: Cause, engine: &mut Engine, ctx: &mut Ctx) {
    match c {
        Continuation::ExpireIncomplete { sub, invoice } => {
            if sub_status(engine, &sub) != Some(Status::Incomplete) {
                return;
            }
            void(engine, &invoice, &cause);
            set_status(engine, &sub, Status::IncompleteExpired, &cause);
            schedules::end_early(engine, &sub, false, &cause);
        }
        Continuation::Renew { sub } => {
            if !renewable(engine, &sub) || ctx.config.renew_subscription_cycle != RenewMode::Natural
            {
                return;
            }
            let cancel = latest_sub(engine, &sub).cancel_at_period_end;
            if cancel {
                set_status(engine, &sub, Status::Canceled, &cause);
                schedules::end_early(engine, &sub, false, &cause);
                return;
            }
            // A schedule moves to its next phase (or ends) before the renewal invoice is
            // built, so the invoice bills the new phase's items (phase 9 ruling Q9). This
            // runs for a `past_due` subscription too (see `schedules::on_renew`).
            if schedules::on_renew(engine, ctx, &sub, &cause) == RenewStep::Stop {
                return;
            }
            advance_periods(engine, &sub, &cause);
            let customer = customer_of(engine, &sub);
            let (lines, period) = item_lines(engine, &sub);
            let tax_rate = subscription_tax_rate(engine, &sub);
            let draft = build_draft(
                engine,
                ctx,
                &DraftSpec {
                    customer: &customer,
                    lines: &lines,
                    reason: BillingReason::SubscriptionCycle,
                    subscription: Some(&sub),
                    period,
                    take_pending: true,
                    tax_rate: tax_rate.as_ref(),
                },
            );
            // Calibration A.5: `invoice.upcoming`, `invoice.created` (a draft), then one
            // `customer.subscription.updated` with the new periods and `latest_invoice`.
            let mut draft = draft;
            draft.invoice.automatically_finalizes_at =
                Some(Some(engine.now().plus_ms(DRAFT_MS).unix_seconds()));
            announce_upcoming(engine, &sub, &draft, &cause);
            record_draft(engine, &draft, &["invoice.created"], &cause);
            let invoice = draft.id.clone();
            let rendered = rendered_items(engine, &sub, ctx.page_size);
            let latest = invoice.clone();
            update_sub(
                engine,
                &sub,
                |s| {
                    s.items = rendered;
                    s.latest_invoice = Some(Some(Expandable::Id(latest)));
                },
                ChangeKind::Updated,
                &["customer.subscription.updated"],
                &cause,
            );
            schedule_renewal(engine, ctx, &sub, &cause);
            ctx.schedule(
                engine.now().plus_ms(DRAFT_MS),
                Continuation::FinalizeRenewal { sub, invoice },
                cause,
            );
        }
        Continuation::FinalizeRenewal { sub, invoice } => {
            if !renewable(engine, &sub) {
                delete_draft(engine, &invoice, &cause);
                return;
            }
            finalize_and_pay(engine, ctx, &sub, &invoice, &cause);
        }
        Continuation::DunningRetry { sub, invoice } => {
            let open = engine
                .latest(ObjectType::Invoice, &invoice)
                .is_some_and(|u| u.state["status"] == "open");
            // A subscription that ended meanwhile leaves its open invoice as it is.
            if !open || !renewable(engine, &sub) {
                return;
            }
            let succeed = !ctx.billing.chance(ctx.config.payment_failure_probability);
            let customer = customer_of(engine, &sub);
            if succeed {
                // Calibration A.7: the customer stops being delinquent first.
                billing::set_delinquent(engine, &customer, false, &cause);
            }
            payments::pay_invoice(engine, ctx, &invoice, succeed, None, true, &cause);
            if succeed {
                recover(engine, &sub, &cause);
            } else {
                // The end of dunning (calibration A.7): the subscription is canceled for
                // `payment_failed`; the invoice stays `open` and the customer delinquent.
                set_status_because(
                    engine,
                    &sub,
                    Status::Canceled,
                    Some(crate::stripe::CancellationDetailsReason::PaymentFailed),
                    &cause,
                );
                schedules::end_early(engine, &sub, true, &cause);
            }
        }
        other => unreachable!("not a subscription continuation: {other:?}"),
    }
}

/// How long a renewal's invoice stays a draft before Stripe finalizes it (calibration A.5:
/// about one hour).
pub(crate) const DRAFT_MS: i64 = 3_600_000;

/// How long a failed renewal waits for its one retry.
const DUNNING_RETRY_MS: i64 = 3 * 86_400_000;

/// Queues `Renew` at the end of the subscription's current period, or now when
/// that end has passed (after a quiesce or with renewals off), so missed periods
/// renew back to back (natural renewals only).
pub(super) fn schedule_renewal(engine: &Engine, ctx: &mut Ctx, sub: &str, cause: &Cause) {
    if ctx.config.renew_subscription_cycle != RenewMode::Natural {
        return;
    }
    let Some(end) = items(engine, sub).first().map(|i| i.current_period_end) else {
        return;
    };
    ctx.schedule(
        SimTime(end * 1000).max(engine.now()),
        Continuation::Renew {
            sub: sub.to_string(),
        },
        cause.clone(),
    );
}

pub(super) fn renewable(engine: &Engine, sub: &str) -> bool {
    matches!(
        sub_status(engine, sub),
        Some(Status::Active | Status::PastDue)
    )
}

/// Moves every item to its next period (unannounced), counted from the anchor.
fn advance_periods(engine: &mut Engine, sub: &str, cause: &Cause) {
    let anchor = latest_sub(engine, sub).billing_cycle_anchor;
    for item in items(engine, sub) {
        let old_end = item.current_period_end;
        let interval = interval(&item.price).unwrap_or("month");
        let mut n = 1;
        let mut new_end = add_intervals(anchor, interval, n);
        while new_end <= old_end {
            n += 1;
            new_end = add_intervals(anchor, interval, n);
        }
        engine
            .update_obj::<SubscriptionItem>(
                ObjectType::SubscriptionItem,
                &item.id,
                |i| {
                    i.current_period_start = old_end;
                    i.current_period_end = new_end;
                },
                cause.clone(),
                ChangeKind::Updated,
                &[],
            )
            .expect("live item");
    }
}

/// `cancel_subscription`: cancel the named or a random `active`/`past_due`
/// subscription, now or at period end (drawn 50/50 when `None`).
pub(crate) fn cancel_subscription(
    rng: &mut SimRng,
    engine: &mut Engine,
    id: Option<String>,
    at_period_end: Option<bool>,
) -> Result<Option<Cause>, MockError> {
    let sub = match id {
        Some(id) => {
            if engine.latest(ObjectType::Subscription, &id).is_none() {
                return Err(MockError::NoSuchObject {
                    object_type: ObjectType::Subscription,
                    id,
                });
            }
            if !renewable(engine, &id) {
                return Err(MockError::InvalidAction(format!(
                    "subscription {id} is not active or past_due"
                )));
            }
            id
        }
        None => {
            let live: Vec<&String> = engine
                .store()
                .live_ids(ObjectType::Subscription)
                .iter()
                .filter(|id| renewable(engine, id))
                .collect();
            if live.is_empty() {
                return Ok(None);
            }
            (*pick(rng, &live)).clone()
        }
    };
    let at_period_end = at_period_end.unwrap_or_else(|| rng.below(2) == 0);
    // A scheduled subscription is canceled now whatever `at_period_end` says, and its
    // schedule with it (phase 9 ruling Q9).
    let at_period_end = at_period_end && schedules::active_schedule(engine, &sub).is_none();
    let cause = engine.begin_action("cancel_subscription");
    if at_period_end {
        let end = items(engine, &sub).first().map(|i| i.current_period_end);
        update_sub(
            engine,
            &sub,
            |s| {
                s.cancel_at_period_end = true;
                s.cancel_at = Some(end);
            },
            ChangeKind::Updated,
            &["customer.subscription.updated"],
            &cause,
        );
    } else {
        set_status(engine, &sub, Status::Canceled, &cause);
        schedules::end_early(engine, &sub, false, &cause);
    }
    Ok(Some(cause))
}

/// Deletes a customer, as calibrated (A.3), all under `cause`: `customer.deleted` first;
/// then, for each of its live subscriptions, its draft invoices become `uncollectible`
/// (`invoice.updated`, `invoice.marked_uncollectible`) and it is canceled
/// (`customer.subscription.deleted`; an incomplete one expires), its schedule ending with
/// no event. Nothing else is touched: its payment methods keep naming it, and its pending
/// invoice items, open invoices and manually created drafts stay as they are (no later
/// step finalizes or charges them). Its own discount goes with it, with no event.
pub(crate) fn delete_customer_cascade(
    engine: &mut Engine,
    id: &str,
    cause: &Cause,
) -> Result<(), MockError> {
    match engine.latest(ObjectType::Customer, id) {
        None => {
            return Err(MockError::NoSuchObject {
                object_type: ObjectType::Customer,
                id: id.to_string(),
            });
        }
        Some(u) if u.kind == ChangeKind::Deleted => {
            return Err(MockError::Deleted {
                object_type: ObjectType::Customer,
                id: id.to_string(),
            });
        }
        Some(_) => {}
    }
    super::discounts::drop_customer_discount(engine, id, cause);
    engine.delete(
        ObjectType::Customer,
        id,
        &deleted_stub(id),
        cause.clone(),
        &["customer.deleted"],
    )?;
    let subs: Vec<String> = engine
        .store()
        .children(ObjectType::Subscription, "customer", id)
        .into_iter()
        .map(|o| o.latest.object_id.clone())
        .collect();
    for sub in subs {
        let end = match sub_status(engine, &sub) {
            Some(Status::Active | Status::PastDue) => Status::Canceled,
            Some(Status::Incomplete) => Status::IncompleteExpired,
            _ => continue,
        };
        let drafts: Vec<String> = engine
            .store()
            .children(ObjectType::Invoice, "customer", id)
            .into_iter()
            .filter(|o| {
                !o.deleted
                    && o.latest.state["status"] == "draft"
                    && o.latest.state["parent"]["subscription_details"]["subscription"] == sub
            })
            .map(|o| o.latest.object_id.clone())
            .collect();
        for invoice in drafts {
            mark_uncollectible(engine, &invoice, true, cause);
        }
        set_status(engine, &sub, end, cause);
        // Its schedule ends with it, silently.
        schedules::end_silently(engine, &sub, cause);
    }
    Ok(())
}

/// `churn.subscription.update`: a metadata change on a random subscription that has not ended.
pub(crate) fn churn_update(rng: &mut SimRng, engine: &mut Engine) {
    let live: Vec<&StoredObject> = engine
        .store()
        .in_creation_order(ObjectType::Subscription)
        .into_iter()
        .filter(|o| {
            !matches!(
                o.latest.state["status"].as_str(),
                Some("canceled" | "incomplete_expired")
            )
        })
        .collect();
    if live.is_empty() {
        return;
    }
    let sub = pick(rng, &live).latest.object_id.clone();
    let value = random_metadata_value(rng);
    let cause = engine.begin_action("subscription_update");
    update_sub(
        engine,
        &sub,
        |s| {
            s.metadata.insert("note".to_string(), value);
        },
        ChangeKind::Updated,
        &["customer.subscription.updated"],
        &cause,
    );
}
