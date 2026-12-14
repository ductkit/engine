//! The rate-driven generator (spec 8.5): per scope and flow, arrivals form a Poisson process
//! at the flow's hourly rate, drawn from the stream `"{scope}/generate/{flow}"` alone, so
//! changing one rate leaves every other flow's draws as they were.
//!
//! Each connected account has lanes of its own, at the same rates, drawn from streams
//! prefixed by its ID, from the instant it connects until it disconnects. The platform has
//! two more lanes, after its flow lanes: accounts connect at `accounts.connect_rate` and
//! disconnect at `accounts.disconnect_rate`, drawn from `"{platform}/generate/connect_account"`
//! and `"{platform}/generate/disconnect_account"`. Since every stream is a scope's own,
//! accounts never change what the platform's lanes draw. Run numbers are global, though
//! (one counter for every scope's runs): connecting accounts changes the platform's request
//! IDs and its events' `cause.run`, while its draws and its objects' states are unchanged.
//!
//! What stays the same is the draws, not every object: object IDs come from per-type
//! streams that every flow shares, so a lane's objects get other IDs when another lane
//! creates objects of the same type; and a lane that picks among existing objects (a
//! refund picks a charge, a detach a card) picks among what every lane created.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::time::Duration;

use crate::config::{AccountsConfig, Rates};
use crate::flows::MAX_AMOUNT;
use crate::flows::{CustomerChange, Flow, FlowError, FlowRun};
use crate::id::AccountId;
use crate::registry::{Model, ObjectType};
use crate::rng::SimRng;
use crate::tasks::{Slot, SlotKind};
use crate::time::SimTime;
use crate::truth::Truth;
use crate::types::charge::{Charge, ChargeStatus};
use crate::types::invoice::{InvStatus, Invoice};
use crate::types::invoice_item::InvoiceItem;
use crate::types::payment_method::PaymentMethod;
use crate::types::price::{Interval, Price, Recurring};
use crate::types::refund::Refund;
use crate::types::subscription::{SubStatus, Subscription};
use crate::world::{World, stream};

/// One flow the generator draws: its name (the last part of its stream's name), its rate,
/// and how a draw picks its parameters (`None`: the draw does nothing).
struct Generated {
    name: &'static str,
    rate: fn(&Rates) -> f64,
    pick: fn(&mut Pick<'_>) -> Option<Flow>,
}

/// Every flow the generator draws, in tie order. A new line goes last, so the tie order of
/// the others stays as it was.
static GENERATED: &[Generated] = &[
    Generated {
        name: "create_customer",
        rate: |r| r.create_customer,
        pick: create_customer,
    },
    Generated {
        name: "update_customer",
        rate: |r| r.update_customer,
        pick: update_customer,
    },
    Generated {
        name: "delete_customer",
        rate: |r| r.delete_customer,
        pick: |p| {
            let id = p.live(ObjectType::Customer)?;
            Some(Flow::DeleteCustomer { id })
        },
    },
    Generated {
        name: "create_product",
        rate: |r| r.create_product,
        pick: create_product,
    },
    Generated {
        name: "update_product",
        rate: |r| r.update_product,
        pick: update_product,
    },
    Generated {
        name: "archive_product",
        rate: |r| r.archive_product,
        pick: |p| {
            let id = p.live(ObjectType::Product)?;
            Some(Flow::ArchiveProduct { id })
        },
    },
    Generated {
        name: "delete_product",
        rate: |r| r.delete_product,
        pick: |p| {
            let id = p.live(ObjectType::Product)?;
            Some(Flow::DeleteProduct { id })
        },
    },
    Generated {
        name: "create_price",
        rate: |r| r.create_price,
        pick: create_price,
    },
    Generated {
        name: "update_price",
        rate: |r| r.update_price,
        pick: update_price,
    },
    Generated {
        name: "archive_price",
        rate: |r| r.archive_price,
        pick: |p| {
            let id = p.live(ObjectType::Price)?;
            Some(Flow::ArchivePrice { id })
        },
    },
    Generated {
        name: "one_off_payment",
        rate: |r| r.one_off_payment,
        pick: one_off_payment,
    },
    Generated {
        name: "refund",
        rate: |r| r.refund,
        pick: refund,
    },
    Generated {
        name: "detach_payment_method",
        rate: |r| r.detach_payment_method,
        pick: detach_payment_method,
    },
    Generated {
        name: "one_off_invoice",
        rate: |r| r.one_off_invoice,
        pick: one_off_invoice,
    },
    Generated {
        name: "update_invoice",
        rate: |r| r.update_invoice,
        pick: update_invoice,
    },
    Generated {
        name: "create_invoice_item",
        rate: |r| r.create_invoice_item,
        pick: create_invoice_item,
    },
    Generated {
        name: "delete_invoice_item",
        rate: |r| r.delete_invoice_item,
        pick: delete_invoice_item,
    },
    Generated {
        name: "start_subscription",
        rate: |r| r.start_subscription,
        pick: start_subscription,
    },
    Generated {
        name: "cancel_subscription",
        rate: |r| r.cancel_subscription,
        pick: cancel_subscription,
    },
    Generated {
        name: "update_subscription",
        rate: |r| r.update_subscription,
        pick: update_subscription,
    },
    Generated {
        name: "checkout",
        rate: |r| r.checkout,
        pick: checkout,
    },
];

/// The platform's account lanes, after its `GENERATED` lanes: their names.
const ACCOUNT_LANES: [&str; 2] = ["connect_account", "disconnect_account"];

/// The generator's state: the configured rates, the current multiplier (history's `scale`,
/// otherwise 1), and per scope and flow the rate in force and the pending draw.
pub(crate) struct Generator {
    rates: Rates,
    /// The connect and disconnect rates, per simulated hour.
    account_rates: [f64; 2],
    scale: f64,
    /// `lanes[scope][flow]`, scopes in `World::scopes` order, flows in `GENERATED` order;
    /// the platform's then the `ACCOUNT_LANES`.
    lanes: Vec<Vec<Lane>>,
    /// The pending draws; exactly the lanes whose `due` is set.
    pending: BinaryHeap<Reverse<Slot>>,
    /// Per scope, the pagination writes' count of generated values (see `Lane::serial`).
    pagination_serials: Vec<u64>,
}

struct Lane {
    /// Draws per simulated hour; 0 draws nothing.
    rate: f64,
    stream: String,
    due: Option<SimTime>,
    /// Counts the lane's generated values. Each source of values (a lane, a scope's
    /// pagination writes) has its own count, so one source never changes another's values.
    serial: u64,
}

impl Generator {
    /// A generator with every lane at rate 0; `World::retune` applies `rates`.
    /// `scopes` holds the platform alone; accounts join by `add_scope`.
    pub(crate) fn new(rates: Rates, accounts: &AccountsConfig, scopes: &[AccountId]) -> Generator {
        let mut lanes: Vec<Vec<Lane>> = scopes.iter().map(Generator::lanes).collect();
        let platform = scopes[0].as_str();
        lanes[0].extend(ACCOUNT_LANES.iter().map(|name| Lane {
            rate: 0.0,
            stream: format!("{platform}/generate/{name}"),
            due: None,
            serial: 0,
        }));
        Generator {
            rates,
            account_rates: [accounts.connect_rate, accounts.disconnect_rate],
            scale: 1.0,
            lanes,
            pending: BinaryHeap::new(),
            pagination_serials: vec![0; scopes.len()],
        }
    }

    fn lanes(scope: &AccountId) -> Vec<Lane> {
        GENERATED
            .iter()
            .map(|g| Lane {
                rate: 0.0,
                stream: format!("{}/generate/{}", scope.as_str(), g.name),
                due: None,
                serial: 0,
            })
            .collect()
    }

    /// Lanes for a newly connected scope, last in tie order, all at rate 0.
    pub(crate) fn add_scope(&mut self, scope: &AccountId) {
        self.lanes.push(Generator::lanes(scope));
        self.pagination_serials.push(0);
    }

    /// The configured rate of lane `flow` (an index into the scope's lanes).
    fn rate_of(&self, flow: usize) -> f64 {
        match GENERATED.get(flow) {
            Some(g) => (g.rate)(&self.rates),
            None => self.account_rates[flow - GENERATED.len()],
        }
    }

    pub(crate) fn head(&self) -> Option<Slot> {
        self.pending.peek().map(|Reverse(slot)| *slot)
    }

    pub(crate) fn set_scale(&mut self, scale: f64) {
        self.scale = scale;
    }

    /// The configured rates in force (without the history scale).
    pub(crate) fn rates(&self) -> &Rates {
        &self.rates
    }
}

impl World {
    /// Replaces the generator's rates from the current time on. A flow whose rate did not
    /// change keeps its pending draw.
    pub fn set_rates(&mut self, rates: Rates) {
        self.generator.rates = rates;
        self.retune();
    }

    /// Runs one flow that touches `ty` in `scope`, as a pagination write fault asks
    /// (spec 10, 11.2): for a customer, an update of a random live one (a creation if there
    /// is none); for a product or a price, an update of a random live one; for a payment
    /// intent or a charge, a one-off payment; for a refund, a refund; for a payment method,
    /// a detach if one is attached, else a one-off payment; for an invoice, a metadata update
    /// of a random live one; for an invoice item, a new pending one; for a subscription or
    /// its item, a metadata update of a random subscription that has not ended; for a
    /// Checkout session, a new session (written when it opens only while silent changes are
    /// on). `None` while activity is off, when there is nothing to change, or when the flow
    /// is refused.
    pub fn pagination_write(&mut self, scope: &AccountId, ty: ObjectType) -> Option<FlowRun> {
        if !self.activity {
            return None;
        }
        let rank = self.scopes.iter().position(|s| s == scope)?;
        if !self.connected[rank] {
            return None;
        }
        let name = format!("{}/pagination_write", scope.as_str());
        let mut pick = Pick {
            rng: stream(&mut self.rngs, self.config.seed, &name),
            truth: &self.truth,
            scope,
            mark: "p",
            serial: &mut self.generator.pagination_serials[rank],
        };
        let flow = match ty {
            ObjectType::Customer => {
                update_customer(&mut pick).or_else(|| create_customer(&mut pick))
            }
            ObjectType::Product => update_product(&mut pick),
            ObjectType::Price => update_price(&mut pick),
            ObjectType::PaymentIntent | ObjectType::Charge => one_off_payment(&mut pick),
            ObjectType::Refund => refund(&mut pick),
            ObjectType::PaymentMethod => {
                detach_payment_method(&mut pick).or_else(|| one_off_payment(&mut pick))
            }
            ObjectType::Invoice => update_invoice(&mut pick),
            ObjectType::InvoiceItem => create_invoice_item(&mut pick),
            ObjectType::Subscription | ObjectType::SubscriptionItem => {
                update_subscription(&mut pick)
            }
            ObjectType::CheckoutSession => checkout(&mut pick),
            // An invoice's lines and payments have no list of their own a write of theirs
            // could change.
            ObjectType::InvoiceLineItem | ObjectType::InvoicePayment => None,
            _ => None,
        }?;
        self.run(scope, flow).ok()
    }

    /// Applies the rates times the scale to every lane. A lane whose rate changed drops its
    /// pending draw and, while activity is on, draws its next arrival from now.
    pub(crate) fn retune(&mut self) {
        for scope in 0..self.generator.lanes.len() {
            if !self.connected[scope] {
                continue;
            }
            for flow in 0..self.generator.lanes[scope].len() {
                let rate = self.generator.rate_of(flow) * self.generator.scale;
                let lane = &mut self.generator.lanes[scope][flow];
                if lane.rate == rate {
                    continue;
                }
                lane.rate = rate;
                if lane.due.take().is_some() {
                    self.generator
                        .pending
                        .retain(|Reverse(s)| (s.scope, s.n) != (scope, flow as u64));
                }
                if self.activity {
                    self.arm(scope, flow);
                }
            }
        }
    }

    /// Draws the next arrival of every lane without one.
    pub(crate) fn arm_generator(&mut self) {
        for scope in 0..self.generator.lanes.len() {
            if !self.connected[scope] {
                continue;
            }
            for flow in 0..self.generator.lanes[scope].len() {
                if self.generator.lanes[scope][flow].due.is_none() {
                    self.arm(scope, flow);
                }
            }
        }
    }

    /// Drops every pending draw.
    pub(crate) fn disarm_generator(&mut self) {
        self.generator.pending.clear();
        for lane in self.generator.lanes.iter_mut().flatten() {
            lane.due = None;
        }
    }

    /// Drops the scope's pending draws and sets its lanes to rate 0, for good: a
    /// disconnected scope draws nothing more.
    pub(crate) fn disarm_scope(&mut self, scope: usize) {
        self.generator.pending.retain(|Reverse(s)| s.scope != scope);
        for lane in &mut self.generator.lanes[scope] {
            lane.due = None;
            lane.rate = 0.0;
        }
    }

    /// Draws the lane's next arrival after now: an exponential gap with mean `1 h / rate`.
    /// A lane at rate 0 has no pending draw.
    fn arm(&mut self, scope: usize, flow: usize) {
        let lane = &self.generator.lanes[scope][flow];
        let rate = lane.rate;
        if !(rate.is_finite() && rate > 0.0) {
            return;
        }
        let rng = stream(&mut self.rngs, self.config.seed, &lane.stream);
        let hours = -(1.0 - rng.uniform()).ln() / rate;
        let ms = (hours * 3_600_000.0).round().clamp(1.0, 1e15) as u64;
        let at = self.now.plus(Duration::from_millis(ms));
        self.generator.lanes[scope][flow].due = Some(at);
        self.generator.pending.push(Reverse(Slot {
            at,
            scope,
            kind: SlotKind::Draw,
            n: flow as u64,
        }));
    }

    /// Runs the earliest pending draw at the current time, then draws the lane's next.
    pub(crate) fn run_draw(&mut self) {
        let Reverse(slot) = self.generator.pending.pop().expect("a draw is due");
        let (scope_rank, flow) = (slot.scope, slot.n as usize);
        self.generator.lanes[scope_rank][flow].due = None;
        if flow >= GENERATED.len() {
            self.run_account_draw(flow - GENERATED.len());
            self.arm(scope_rank, flow);
            return;
        }
        let scope = self.scopes[scope_rank].clone();
        let g = &GENERATED[flow];
        let lane = &mut self.generator.lanes[scope_rank][flow];
        let mut pick = Pick {
            rng: stream(&mut self.rngs, self.config.seed, &lane.stream),
            truth: &self.truth,
            scope: &scope,
            // A creation's values cannot equal an update's.
            mark: if g.name.starts_with("create_") {
                ""
            } else {
                "u"
            },
            serial: &mut lane.serial,
        };
        if let Some(chosen) = (g.pick)(&mut pick) {
            match self.run(&scope, chosen) {
                Ok(_) | Err(FlowError::Refused(_)) => {}
                Err(e) => panic!("the generator's {} draw failed: {e}", g.name),
            }
        }
        self.arm(scope_rank, flow);
    }
}

impl World {
    /// The platform's account lane `i` of `ACCOUNT_LANES` draws: a connect, or a disconnect
    /// of a connected account picked from the lane's stream (none while there is none).
    fn run_account_draw(&mut self, i: usize) {
        match ACCOUNT_LANES[i] {
            "connect_account" => {
                self.connect_account();
            }
            _ => {
                let connected: Vec<AccountId> = self
                    .scopes()
                    .into_iter()
                    .skip(1)
                    .filter(|(_, c)| *c)
                    .map(|(a, _)| a)
                    .collect();
                if connected.is_empty() {
                    return;
                }
                let stream_name = self.generator.lanes[0][GENERATED.len() + i].stream.clone();
                let id = stream(&mut self.rngs, self.config.seed, &stream_name)
                    .pick(&connected)
                    .clone();
                self.disconnect_account(&id)
                    .expect("a connected account can disconnect");
            }
        }
    }
}

/// What a draw picks its parameters from: its stream and the live objects of its scope.
struct Pick<'a> {
    rng: &'a mut SimRng,
    truth: &'a Truth,
    scope: &'a AccountId,
    /// Prefixes the serial in generated values, so that values from different counts
    /// differ: `""` for creations, `"u"` for updates, `"p"` for pagination writes.
    mark: &'static str,
    serial: &'a mut u64,
}

impl<'a> Pick<'a> {
    /// A random live object of type `ty`, if there is one.
    fn live(&mut self, ty: ObjectType) -> Option<String> {
        let ids = self.truth.live_ids(self.scope, ty);
        (!ids.is_empty()).then(|| self.rng.pick(ids).clone())
    }

    /// The live objects of type `T`, in the order of `Truth::live_ids`.
    fn states<T: Model>(&self) -> Vec<&'a T> {
        let truth: &'a Truth = self.truth;
        truth.live_states::<T>(self.scope)
    }

    /// A tag no earlier value from any source has: the source's mark and its next count.
    fn serial(&mut self) -> String {
        *self.serial += 1;
        format!("{}{}", self.mark, self.serial)
    }

    /// A person's name, unique to this world.
    fn person(&mut self) -> (String, String) {
        const FIRST: &[&str] = &[
            "Ada", "Ben", "Chloe", "Dev", "Elena", "Femi", "Grace", "Hugo", "Ines", "Jun",
        ];
        const LAST: &[&str] = &[
            "Okafor", "Silva", "Novak", "Tanaka", "Moreau", "Kowalski", "Haddad", "Larsen",
        ];
        let first = *self.rng.pick(FIRST);
        let last = *self.rng.pick(LAST);
        let n = self.serial();
        (
            format!("{first} {last} {n}"),
            format!(
                "{}.{}{n}@example.com",
                first.to_lowercase(),
                last.to_lowercase()
            ),
        )
    }

    /// A product name, unique to this world.
    fn product_name(&mut self) -> String {
        const ADJ: &[&str] = &["Basic", "Pro", "Team", "Enterprise", "Starter", "Plus"];
        const NOUN: &[&str] = &["plan", "seat", "add-on", "bundle", "license"];
        let adj = *self.rng.pick(ADJ);
        let noun = *self.rng.pick(NOUN);
        format!("{adj} {noun} {}", self.serial())
    }
}

fn create_customer(p: &mut Pick<'_>) -> Option<Flow> {
    let (name, email) = p.person();
    Some(Flow::CreateCustomer {
        email: Some(email),
        name: Some(name),
    })
}

/// A new name, which no customer has yet, so the update always changes something.
fn update_customer(p: &mut Pick<'_>) -> Option<Flow> {
    let id = p.live(ObjectType::Customer)?;
    let (name, _) = p.person();
    Some(Flow::UpdateCustomer {
        id,
        change: CustomerChange {
            name: Some(Some(name)),
            ..CustomerChange::default()
        },
    })
}

fn create_product(p: &mut Pick<'_>) -> Option<Flow> {
    Some(Flow::CreateProduct {
        name: p.product_name(),
    })
}

fn update_product(p: &mut Pick<'_>) -> Option<Flow> {
    let id = p.live(ObjectType::Product)?;
    Some(Flow::UpdateProduct {
        id,
        name: p.product_name(),
    })
}

fn create_price(p: &mut Pick<'_>) -> Option<Flow> {
    const AMOUNTS: &[i64] = &[500, 999, 1999, 4900, 9900];
    const CURRENCIES: &[&str] = &["usd", "eur", "gbp"];
    let product = p.live(ObjectType::Product)?;
    let unit_amount = *p.rng.pick(AMOUNTS);
    let currency = (*p.rng.pick(CURRENCIES)).to_owned();
    let recurring = match p.rng.range(0..=2) {
        0 => None,
        1 => Some(Interval::Month),
        _ => Some(Interval::Year),
    }
    .map(|interval| Recurring {
        interval,
        interval_count: 1,
    });
    Some(Flow::CreatePrice {
        product,
        unit_amount,
        currency,
        recurring,
    })
}

/// A payment of an active price times a quantity of 1 to 5, lowered until it fits the
/// largest charge, by a random live customer or, with probability 0.2, none. The outcome is
/// drawn by the flow. `None` while no price is active.
fn one_off_payment(p: &mut Pick<'_>) -> Option<Flow> {
    let prices: Vec<(i64, String)> = p
        .states::<Price>()
        .into_iter()
        .filter(|price| price.active)
        .map(|price| (price.unit_amount, price.currency.clone()))
        .collect();
    if prices.is_empty() {
        return None;
    }
    let customer = if p.rng.chance(0.2) {
        None
    } else {
        p.live(ObjectType::Customer)
    };
    let (unit, currency) = p.rng.pick(&prices).clone();
    let mut quantity = p.rng.range(1..=5) as i64;
    while quantity > 1 && unit.saturating_mul(quantity) > MAX_AMOUNT {
        quantity -= 1;
    }
    Some(Flow::OneOffPayment {
        customer,
        amount: unit.saturating_mul(quantity).min(MAX_AMOUNT),
        currency,
        fail: None,
    })
}

/// A refund of a random succeeded charge with something left to refund; its amount is
/// drawn by the flow.
fn refund(p: &mut Pick<'_>) -> Option<Flow> {
    let mut refunded: BTreeMap<&str, i64> = BTreeMap::new();
    for r in p.states::<Refund>() {
        *refunded.entry(r.charge.as_str()).or_default() += r.amount;
    }
    let refundable: Vec<String> = p
        .states::<Charge>()
        .into_iter()
        .filter(|c| c.status == ChargeStatus::Succeeded)
        .filter(|c| c.amount > refunded.get(c.id.as_str()).copied().unwrap_or(0))
        .map(|c| c.id.clone())
        .collect();
    if refundable.is_empty() {
        return None;
    }
    Some(Flow::Refund {
        charge: p.rng.pick(&refundable).clone(),
        amount: None,
    })
}

/// A detach of a random attached payment method.
fn detach_payment_method(p: &mut Pick<'_>) -> Option<Flow> {
    let attached: Vec<String> = p
        .states::<PaymentMethod>()
        .into_iter()
        .filter(|pm| pm.customer.is_some())
        .map(|pm| pm.id.clone())
        .collect();
    if attached.is_empty() {
        return None;
    }
    Some(Flow::DetachPaymentMethod {
        id: p.rng.pick(&attached).clone(),
    })
}

/// The active one-time prices, which an invoice line or item may bill: (ID, unit amount,
/// currency).
fn billable_prices(p: &Pick<'_>) -> Vec<(String, i64, String)> {
    p.states::<Price>()
        .into_iter()
        .filter(|price| price.active && price.recurring.is_none() && price.unit_amount >= 0)
        .map(|price| (price.id.clone(), price.unit_amount, price.currency.clone()))
        .collect()
}

/// A quantity of 1 to 5, lowered until `unit` times it is at most `room`; `None` if not even
/// one fits.
fn quantity_within(p: &mut Pick<'_>, unit: i64, room: i64) -> Option<u32> {
    let mut quantity = p.rng.range(1..=5) as u32;
    while unit.saturating_mul(i64::from(quantity)) > room {
        if quantity == 1 {
            return None;
        }
        quantity -= 1;
    }
    Some(quantity)
}

/// A one-off invoice of a random live customer: 1 to 3 lines of active one-time prices in
/// the currency of a random one, each of a quantity of 1 to 5, lowered (or the line dropped)
/// until the total is at most 99,999,999. The outcome is drawn by the flow. `None` with no
/// customer or no such price.
fn one_off_invoice(p: &mut Pick<'_>) -> Option<Flow> {
    let prices = billable_prices(p);
    if prices.is_empty() {
        return None;
    }
    let customer = p.live(ObjectType::Customer)?;
    let currency = p.rng.pick(&prices).2.clone();
    let same: Vec<(String, i64)> = prices
        .into_iter()
        .filter(|(_, _, c)| *c == currency)
        .map(|(id, unit, _)| (id, unit))
        .collect();
    let count = p.rng.range(1..=3);
    let mut lines = Vec::new();
    let mut total: i64 = 0;
    for _ in 0..count {
        let (price, unit) = p.rng.pick(&same).clone();
        if let Some(quantity) = quantity_within(p, unit, MAX_AMOUNT - total) {
            total += unit * i64::from(quantity);
            lines.push((price, quantity));
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(Flow::OneOffInvoice {
        customer,
        lines,
        outcome: None,
    })
}

/// A new note on a random live invoice.
fn update_invoice(p: &mut Pick<'_>) -> Option<Flow> {
    let id = p.live(ObjectType::Invoice)?;
    Some(Flow::UpdateInvoice {
        id,
        note: format!("Note {}", p.serial()),
    })
}

/// A pending invoice item of a random live customer: a random active one-time price and a
/// quantity of 1 to 5, lowered until the amount is at most 99,999,999.
fn create_invoice_item(p: &mut Pick<'_>) -> Option<Flow> {
    let prices = billable_prices(p);
    if prices.is_empty() {
        return None;
    }
    let customer = p.live(ObjectType::Customer)?;
    let (price, unit, _) = p.rng.pick(&prices).clone();
    let quantity = quantity_within(p, unit, MAX_AMOUNT)?;
    Some(Flow::CreateInvoiceItem {
        customer,
        price,
        quantity,
    })
}

/// A delete of a random invoice item that is pending or on a draft.
fn delete_invoice_item(p: &mut Pick<'_>) -> Option<Flow> {
    let drafts: Vec<&str> = p
        .states::<Invoice>()
        .into_iter()
        .filter(|i| i.status == InvStatus::Draft)
        .map(|i| i.id.as_str())
        .collect();
    let deletable: Vec<String> = p
        .states::<InvoiceItem>()
        .into_iter()
        .filter(|i| i.invoice.as_deref().is_none_or(|inv| drafts.contains(&inv)))
        .map(|i| i.id.clone())
        .collect();
    if deletable.is_empty() {
        return None;
    }
    Some(Flow::DeleteInvoiceItem {
        id: p.rng.pick(&deletable).clone(),
    })
}

/// A subscription of a random live customer: a random active recurring price (of the
/// currency of the customer's active or past due subscriptions, if it has any: T.10), and with
/// probability 0.5 a second of the same currency and interval, each of a quantity of 1 to 5,
/// lowered (or the second dropped) until the total is at most 99,999,999. The payment's
/// outcome is drawn by the flow. `None` with no customer or no such price.
/// The stream draws the same values as before the currency rule; only the candidates differ.
fn start_subscription(p: &mut Pick<'_>) -> Option<Flow> {
    let prices: Vec<(String, i64, String, Recurring)> = p
        .states::<Price>()
        .into_iter()
        .filter(|price| price.active && price.unit_amount >= 0)
        .filter_map(|price| {
            let every = price.recurring?;
            Some((
                price.id.clone(),
                price.unit_amount,
                price.currency.clone(),
                every,
            ))
        })
        .collect();
    if prices.is_empty() {
        return None;
    }
    let customer = p.live(ObjectType::Customer)?;
    // A customer's subscriptions share one currency (T.10): with an active or past due one,
    // only its currency's prices are candidates.
    let held: Option<String> = p
        .states::<Subscription>()
        .into_iter()
        .find(|s| {
            s.customer == customer && matches!(s.status, SubStatus::Active | SubStatus::PastDue)
        })
        .map(|s| s.currency.clone());
    let prices: Vec<_> = match held {
        Some(held) => prices
            .into_iter()
            .filter(|(_, _, c, _)| *c == held)
            .collect(),
        None => prices,
    };
    if prices.is_empty() {
        return None;
    }
    let (first, unit, currency, every) = p.rng.pick(&prices).clone();
    let quantity = quantity_within(p, unit, MAX_AMOUNT)?;
    let mut items = vec![(first.clone(), quantity)];
    let others: Vec<(String, i64)> = prices
        .into_iter()
        .filter(|(id, _, c, e)| *id != first && *c == currency && *e == every)
        .map(|(id, unit, _, _)| (id, unit))
        .collect();
    if !others.is_empty() && p.rng.chance(0.5) {
        let (second, unit2) = p.rng.pick(&others).clone();
        let room = MAX_AMOUNT - unit * i64::from(quantity);
        if let Some(q) = quantity_within(p, unit2, room) {
            items.push((second, q));
        }
    }
    Some(Flow::StartSubscription {
        customer,
        items,
        fail: None,
    })
}

/// A cancel of a random active or past due subscription, at its period end with probability
/// 0.5.
fn cancel_subscription(p: &mut Pick<'_>) -> Option<Flow> {
    let cancelable: Vec<String> = p
        .states::<Subscription>()
        .into_iter()
        .filter(|s| matches!(s.status, SubStatus::Active | SubStatus::PastDue))
        .map(|s| s.id.clone())
        .collect();
    if cancelable.is_empty() {
        return None;
    }
    let id = p.rng.pick(&cancelable).clone();
    Some(Flow::CancelSubscription {
        id,
        at_period_end: p.rng.chance(0.5),
    })
}

/// A new note on a random subscription that has not ended.
fn update_subscription(p: &mut Pick<'_>) -> Option<Flow> {
    let running: Vec<String> = p
        .states::<Subscription>()
        .into_iter()
        .filter(|s| !s.status.ended())
        .map(|s| s.id.clone())
        .collect();
    if running.is_empty() {
        return None;
    }
    Some(Flow::UpdateSubscription {
        id: p.rng.pick(&running).clone(),
        note: format!("Note {}", p.serial()),
    })
}

/// A Checkout session for a random live customer; the flow draws its mode, line and
/// outcome from its own streams. `None` with no customer.
fn checkout(p: &mut Pick<'_>) -> Option<Flow> {
    let customer = p.live(ObjectType::Customer)?;
    Some(Flow::Checkout {
        customer,
        mode: None,
        completes: None,
    })
}

fn update_price(p: &mut Pick<'_>) -> Option<Flow> {
    let id = p.live(ObjectType::Price)?;
    Some(Flow::UpdatePrice {
        id,
        nickname: format!("Price {}", p.serial()),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use std::collections::BTreeSet;

    use super::*;
    use crate::flows::flow_decls;

    #[test]
    fn every_generated_flow_is_a_declared_flow() {
        let declared: Vec<&str> = flow_decls().iter().map(|d| d.name).collect();
        let names: BTreeSet<&str> = GENERATED.iter().map(|g| g.name).collect();
        assert_eq!(names.len(), GENERATED.len(), "a flow is listed twice");
        for name in names {
            assert!(declared.contains(&name), "{name} is not a declared flow");
        }
    }

    /// A subscription is drawn in the currency of the customer's active subscription (T.10),
    /// so the flow does not refuse it.
    #[test]
    fn start_subscription_picks_the_customer_s_currency() {
        use crate::config::{AccountsConfig, WorldConfig};
        use crate::id::AccountId;
        use crate::rng::RngStreams;
        use crate::time::SimTime;
        use crate::types::price::{Interval, Recurring};
        use crate::world::World;

        let mut w = World::new(WorldConfig {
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
        });
        let scope = w.platform().clone();
        let created = |w: &mut World, flow: Flow, ty: ObjectType| {
            let r = w.run(&scope, flow).unwrap();
            r.created.iter().find(|k| k.ty == ty).unwrap().id.clone()
        };
        let product = created(
            &mut w,
            Flow::CreateProduct {
                name: "Plan".into(),
            },
            ObjectType::Product,
        );
        let mut prices = Vec::new();
        for currency in ["eur", "usd", "gbp"] {
            let id = created(
                &mut w,
                Flow::CreatePrice {
                    product: product.clone(),
                    unit_amount: 500,
                    currency: currency.into(),
                    recurring: Some(Recurring {
                        interval: Interval::Month,
                        interval_count: 1,
                    }),
                },
                ObjectType::Price,
            );
            prices.push((id, currency));
        }
        let customer = created(
            &mut w,
            Flow::CreateCustomer {
                email: None,
                name: None,
            },
            ObjectType::Customer,
        );
        created(
            &mut w,
            Flow::StartSubscription {
                customer: customer.clone(),
                items: vec![(prices[0].0.clone(), 1)],
                fail: Some(false),
            },
            ObjectType::Subscription,
        );
        let mut picked = 0;
        for seed in 0..40 {
            let mut rng = RngStreams::new(seed).stream("pick");
            let mut serial = 0;
            let mut p = Pick {
                rng: &mut rng,
                truth: &w.truth,
                scope: &scope,
                mark: "",
                serial: &mut serial,
            };
            let Some(Flow::StartSubscription { items, .. }) = start_subscription(&mut p) else {
                panic!("no subscription drawn");
            };
            for (price, _) in &items {
                let currency = prices.iter().find(|(id, _)| id == price).unwrap().1;
                assert_eq!(currency, "eur", "seed {seed}");
            }
            picked += 1;
        }
        assert_eq!(picked, 40);
    }
}
