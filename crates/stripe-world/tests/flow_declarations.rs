#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use ductkit_stripe_world::testing::{
    Announce, BillingReason, CollectionMethod, InvStatus, Invoice, InvoiceItem, InvoiceLineItem,
    PaymentMethod, pending_flows, run_unchecked, with_step,
};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, CheckoutMode, CustomerChange, Ev, Flow, FlowDecl, FlowError,
    Interval, InvoiceOutcome, ObjectType, Rates, Recurring, Request, SimTime, Tag, World,
    WorldConfig, claims, flow_decls,
};

const START: SimTime = SimTime(1_767_225_600_000);

fn world() -> World {
    world_with(true)
}

fn world_with(silent_changes: bool) -> World {
    World::new(WorldConfig {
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
    })
}

/// Runs `flow` in the platform's scope and returns the ID of the object of type `ty` it
/// created.
fn created(w: &mut World, flow: Flow, ty: ObjectType) -> String {
    let scope = w.platform().clone();
    let run = w.run(&scope, flow).expect("setup flow runs");
    run.created
        .into_iter()
        .find(|k| k.ty == ty)
        .expect("setup flow creates the object")
        .id
}

fn customer(w: &mut World) -> String {
    let flow = Flow::CreateCustomer {
        email: Some("jo@example.com".into()),
        name: None,
    };
    created(w, flow, ObjectType::Customer)
}

fn product(w: &mut World) -> String {
    let flow = Flow::CreateProduct {
        name: "Basic plan".into(),
    };
    created(w, flow, ObjectType::Product)
}

fn price(w: &mut World) -> String {
    let product = product(w);
    let flow = Flow::CreatePrice {
        product,
        unit_amount: 500,
        currency: "usd".into(),
        recurring: Some(Recurring {
            interval: Interval::Month,
            interval_count: 1,
        }),
    };
    created(w, flow, ObjectType::Price)
}

/// Runs a succeeded one-off payment of `amount` for a new customer; returns the charge's ID.
fn charge(w: &mut World, amount: i64) -> String {
    let flow = Flow::OneOffPayment {
        customer: Some(customer(w)),
        amount,
        currency: "usd".into(),
        fail: Some(false),
    };
    created(w, flow, ObjectType::Charge)
}

/// Creates a refund of part of a new charge; returns its ID.
fn refund(w: &mut World) -> String {
    let charge = charge(w, 1000);
    let flow = Flow::Refund {
        charge,
        amount: Some(250),
    };
    created(w, flow, ObjectType::Refund)
}

/// A one-time price of `unit_amount` in usd, of a new product.
fn one_time_price(w: &mut World, unit_amount: i64) -> String {
    let product = product(w);
    let flow = Flow::CreatePrice {
        product,
        unit_amount,
        currency: "usd".into(),
        recurring: None,
    };
    created(w, flow, ObjectType::Price)
}

/// A one-off invoice of one line of 700 usd for a new customer, with `outcome`.
fn invoice(w: &mut World, outcome: InvoiceOutcome) -> Flow {
    one_off(w, 700, outcome)
}

fn one_off(w: &mut World, unit_amount: i64, outcome: InvoiceOutcome) -> Flow {
    let price = one_time_price(w, unit_amount);
    Flow::OneOffInvoice {
        customer: customer(w),
        lines: vec![(price.clone(), 2), (price, 1)],
        outcome: Some(outcome),
    }
}

/// Runs `flow` and returns the ID of the invoice it created.
fn invoice_of(w: &mut World, flow: Flow) -> String {
    created(w, flow, ObjectType::Invoice)
}

/// A pending invoice item of a new customer.
fn pending_item(w: &mut World) -> String {
    let price = one_time_price(w, 300);
    let flow = Flow::CreateInvoiceItem {
        customer: customer(w),
        price,
        quantity: 2,
    };
    created(w, flow, ObjectType::InvoiceItem)
}

/// A draft invoice of a new customer with one item and its line, written directly: no flow
/// leaves a draft. Returns the item's ID.
fn item_on_a_draft(w: &mut World) -> String {
    let price = one_time_price(w, 300);
    let customer = customer(w);
    let now = w.now();
    with_step(w, |s| {
        let invoice = Invoice {
            id: "in_draft".into(),
            created: now,
            customer: customer.clone(),
            subscription: None,
            status: InvStatus::Draft,
            number: None,
            currency: "usd".into(),
            collection_method: CollectionMethod::ChargeAutomatically,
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
            billing_reason: BillingReason::Manual,
            metadata: BTreeMap::new(),
            customer_email: None,
            customer_name: None,
        };
        s.create(
            "in_draft".into(),
            invoice,
            Announce::Events(&["invoice.created"]),
        );
        let item = InvoiceItem {
            id: "ii_draft".into(),
            date: now,
            customer: customer.clone(),
            invoice: Some("in_draft".into()),
            amount: 300,
            currency: "usd".into(),
            description: None,
            quantity: 1,
            price: price.clone(),
            unit_amount: 300,
            period_start: now,
            period_end: now,
            metadata: BTreeMap::new(),
        };
        s.create(
            "ii_draft".into(),
            item,
            Announce::Events(&["invoiceitem.created"]),
        );
        let line = InvoiceLineItem {
            id: "il_draft".into(),
            invoice: "in_draft".into(),
            amount: 300,
            currency: "usd".into(),
            description: None,
            quantity: 1,
            unit_amount: 300,
            price,
            subscription_item: None,
            invoice_item: Some("ii_draft".into()),
            period_start: now,
            period_end: now,
        };
        s.create("il_draft".into(), line, Announce::ByParent);
    });
    "ii_draft".into()
}

/// A card attached to a new customer, written directly so that the case works in both
/// positions of the silent switch.
fn attached_card(w: &mut World) -> String {
    let customer = customer(w);
    let now = w.now();
    with_step(w, |s| {
        let card = PaymentMethod {
            id: "pm_attached".into(),
            created: now,
            customer: Some(customer),
            brand: "visa".into(),
            last4: "4242".into(),
            exp_month: 12,
            exp_year: 2034,
        };
        s.create(
            card.id.clone(),
            card,
            Announce::Events(&["payment_method.attached"]),
        );
    });
    "pm_attached".into()
}

/// One case per declared flow and outcome: its name, and a function that prepares a fresh
/// world and returns the flow to run. Later tasks add cases.
type Case = (&'static str, fn(&mut World) -> Flow);

const CASES: &[Case] = &[
    ("create_customer", |_| Flow::CreateCustomer {
        email: None,
        name: Some("Jo".into()),
    }),
    ("update_customer", |w| Flow::UpdateCustomer {
        id: customer(w),
        change: CustomerChange {
            name: Some(Some("Jo Example".into())),
            metadata: Some(BTreeMap::from([("tier".into(), "gold".into())])),
            ..CustomerChange::default()
        },
    }),
    ("delete_customer", |w| Flow::DeleteCustomer {
        id: customer(w),
    }),
    // The cascade: an active subscription with a renewal draft, and an incomplete one.
    ("delete_customer", |w| {
        let (cus, _, _) = renewed(w, 500);
        let price = recurring(w, 700);
        run(
            w,
            Flow::StartSubscription {
                customer: cus.clone(),
                items: vec![(price, 1)],
                fail: Some(true),
            },
        );
        Flow::DeleteCustomer { id: cus }
    }),
    ("create_product", |_| Flow::CreateProduct {
        name: "Pro plan".into(),
    }),
    ("update_product", |w| Flow::UpdateProduct {
        id: product(w),
        name: "Enterprise".into(),
    }),
    ("archive_product", |w| Flow::ArchiveProduct {
        id: product(w),
    }),
    ("delete_product", |w| Flow::DeleteProduct { id: product(w) }),
    ("create_price", |w| Flow::CreatePrice {
        product: product(w),
        unit_amount: 1999,
        currency: "eur".into(),
        recurring: None,
    }),
    ("update_price", |w| Flow::UpdatePrice {
        id: price(w),
        nickname: "Launch price".into(),
    }),
    ("archive_price", |w| Flow::ArchivePrice { id: price(w) }),
    // No customer named: with the switch off, the payment draws the customer made here.
    ("one_off_payment", |w| {
        customer(w);
        Flow::OneOffPayment {
            customer: None,
            amount: 1999,
            currency: "usd".into(),
            fail: Some(false),
        }
    }),
    ("one_off_payment", |w| Flow::OneOffPayment {
        customer: Some(customer(w)),
        amount: 1999,
        currency: "eur".into(),
        fail: Some(true),
    }),
    ("refund", |w| Flow::Refund {
        charge: charge(w, 1000),
        amount: None,
    }),
    ("detach_payment_method", |w| Flow::DetachPaymentMethod {
        id: attached_card(w),
    }),
    ("charge_fill_in", |w| Flow::ChargeFillIn {
        charge: charge(w, 500),
    }),
    ("refund_fill_in", |w| Flow::RefundFillIn {
        refund: refund(w),
    }),
    // The customer's first item sets its currency (`customer.updated`); a later one does not.
    ("create_invoice_item", |w| {
        let price = one_time_price(w, 250);
        Flow::CreateInvoiceItem {
            customer: customer(w),
            price,
            quantity: 3,
        }
    }),
    ("create_invoice_item", |w| {
        let first = pending_item(w);
        let customer = created_customer_of(w, &first);
        let price = one_time_price(w, 250);
        Flow::CreateInvoiceItem {
            customer,
            price,
            quantity: 1,
        }
    }),
    ("delete_invoice_item", |w| Flow::DeleteInvoiceItem {
        id: pending_item(w),
    }),
    ("delete_invoice_item", |w| Flow::DeleteInvoiceItem {
        id: item_on_a_draft(w),
    }),
    ("one_off_invoice", |w| invoice(w, InvoiceOutcome::Paid)),
    ("one_off_invoice", |w| {
        invoice(w, InvoiceOutcome::FailedThenVoid)
    }),
    ("one_off_invoice", |w| {
        invoice(w, InvoiceOutcome::Uncollectible)
    }),
    ("one_off_invoice", |w| {
        invoice(w, InvoiceOutcome::DeletedDraft)
    }),
    // A zero-amount invoice: no intent, invoice payment or charge.
    ("one_off_invoice", |w| one_off(w, 0, InvoiceOutcome::Paid)),
    ("update_invoice", |w| {
        let flow = invoice(w, InvoiceOutcome::Paid);
        Flow::UpdateInvoice {
            id: invoice_of(w, flow),
            note: "Thanks".into(),
        }
    }),
    // A customer's first subscription: a card is attached and the currency set.
    ("start_subscription", |w| {
        let price = recurring(w, 500);
        Flow::StartSubscription {
            customer: customer(w),
            items: vec![(price.clone(), 1), (recurring(w, 250), 3)],
            fail: Some(false),
        }
    }),
    ("start_subscription", |w| {
        let price = recurring(w, 500);
        Flow::StartSubscription {
            customer: customer(w),
            items: vec![(price, 2)],
            fail: Some(true),
        }
    }),
    // A free price: no payment objects (A.12).
    ("start_subscription", |w| {
        let price = recurring(w, 0);
        Flow::StartSubscription {
            customer: customer(w),
            items: vec![(price, 1)],
            fail: None,
        }
    }),
    ("cancel_subscription", |w| Flow::CancelSubscription {
        id: subscription(w, 500, Some(false)).1,
        at_period_end: false,
    }),
    ("cancel_subscription", |w| Flow::CancelSubscription {
        id: subscription(w, 500, Some(false)).1,
        at_period_end: true,
    }),
    // Canceled while its renewal is a draft: the draft stops advancing.
    ("cancel_subscription", |w| Flow::CancelSubscription {
        id: renewed(w, 500).1,
        at_period_end: false,
    }),
    ("update_subscription", |w| Flow::UpdateSubscription {
        id: subscription(w, 500, Some(false)).1,
        note: "vip".into(),
    }),
    ("renew_subscription", |w| {
        let (_, sub) = subscription(w, 500, Some(false));
        period_ended(w);
        Flow::Renew { subscription: sub }
    }),
    ("collect_invoice", |w| {
        let (_, _, draft) = renewed(w, 500);
        rates(w, 0.0, vec![DAY]);
        Flow::Collect { invoice: draft }
    }),
    ("collect_invoice", |w| {
        let (_, _, draft) = renewed(w, 500);
        rates(w, 1.0, vec![DAY]);
        Flow::Collect { invoice: draft }
    }),
    ("collect_invoice", |w| {
        let (_, _, draft) = renewed(w, 0);
        Flow::Collect { invoice: draft }
    }),
    ("retry_payment", |w| {
        let invoice = past_due(w, vec![DAY]);
        rates(w, 0.0, vec![DAY]);
        Flow::RetryPayment {
            invoice,
            attempt: 0,
        }
    }),
    // A failure with a retry left, then one with none: the end of dunning.
    ("retry_payment", |w| Flow::RetryPayment {
        invoice: past_due(w, vec![DAY, DAY]),
        attempt: 0,
    }),
    ("retry_payment", |w| Flow::RetryPayment {
        invoice: past_due(w, vec![DAY]),
        attempt: 0,
    }),
    ("expire_incomplete", |w| Flow::ExpireIncomplete {
        subscription: subscription(w, 500, Some(true)).1,
    }),
    ("end_at_period_end", |w| {
        let (_, sub) = subscription(w, 500, Some(false));
        run(
            w,
            Flow::CancelSubscription {
                id: sub.clone(),
                at_period_end: true,
            },
        );
        period_ended(w);
        Flow::EndAtPeriodEnd { subscription: sub }
    }),
    // Opened silently: payment mode to complete, subscription mode to expire.
    ("checkout", |w| checkout(w, CheckoutMode::Payment, true)),
    ("checkout", |w| {
        checkout(w, CheckoutMode::Subscription, false)
    }),
    // Paid in two steps (payment mode), or one (subscription mode).
    ("complete_checkout", |w| {
        checkout_task(w, CheckoutMode::Payment, true)
    }),
    ("complete_checkout", |w| {
        checkout_task(w, CheckoutMode::Subscription, true)
    }),
    // The customer was deleted while the session was open: nothing is bought.
    ("complete_checkout", |w| {
        let task = checkout_task(w, CheckoutMode::Payment, true);
        let Flow::CompleteCheckout { session } = &task else {
            unreachable!()
        };
        run(
            w,
            Flow::DeleteCustomer {
                id: session.customer.clone(),
            },
        );
        task
    }),
    ("expire_checkout", |w| {
        checkout_task(w, CheckoutMode::Payment, false)
    }),
    // A finalized invoice whose delivery time is not set yet.
    ("webhooks_delivered", |w| {
        let flow = invoice(w, InvoiceOutcome::Uncollectible);
        Flow::WebhooksDelivered {
            invoice: invoice_of(w, flow),
        }
    }),
    // Run in the platform's scope, as every account flow is; the event is the account's.
    ("connect_account", |_| Flow::ConnectAccount),
    ("disconnect_account", |w| Flow::DisconnectAccount {
        id: w.connect_account(),
    }),
];

const DAY: Duration = Duration::from_secs(24 * 3600);

/// Runs `flow`, which must succeed.
fn run(w: &mut World, flow: Flow) -> ductkit_stripe_world::FlowRun {
    let scope = w.platform().clone();
    w.run(&scope, flow).expect("setup flow runs")
}

/// A monthly usd price of `unit_amount`, of a new product.
fn recurring(w: &mut World, unit_amount: i64) -> String {
    let product = product(w);
    let flow = Flow::CreatePrice {
        product,
        unit_amount,
        currency: "usd".into(),
        recurring: Some(Recurring {
            interval: Interval::Month,
            interval_count: 1,
        }),
    };
    created(w, flow, ObjectType::Price)
}

/// A new customer's subscription of one monthly price of `unit_amount`; (customer,
/// subscription).
fn subscription(w: &mut World, unit_amount: i64, fail: Option<bool>) -> (String, String) {
    let price = recurring(w, unit_amount);
    let customer = customer(w);
    let flow = Flow::StartSubscription {
        customer: customer.clone(),
        items: vec![(price, 1)],
        fail,
    };
    (customer, created(w, flow, ObjectType::Subscription))
}

/// A new customer's Checkout flow in `mode`, with a usd price of 1,500 to sell (recurring in
/// subscription mode), that `completes`.
fn checkout(w: &mut World, mode: CheckoutMode, completes: bool) -> Flow {
    let customer = customer(w);
    if mode == CheckoutMode::Subscription {
        recurring(w, 1500);
    } else {
        one_time_price(w, 1500);
    }
    Flow::Checkout {
        customer,
        mode: Some(mode),
        completes: Some(completes),
    }
}

/// The task a Checkout session in `mode` that `completes` queued when it opened.
fn checkout_task(w: &mut World, mode: CheckoutMode, completes: bool) -> Flow {
    let flow = checkout(w, mode, completes);
    run(w, flow);
    let (_, _, task) = pending_flows(w)
        .into_iter()
        .find(|(_, _, f)| {
            matches!(
                f,
                Flow::CompleteCheckout { .. } | Flow::ExpireCheckout { .. }
            )
        })
        .expect("the session queued its task");
    task
}

/// Freezes scheduled tasks and moves the clock past the first period's end, so that a case
/// runs the period's continuation itself.
fn period_ended(w: &mut World) {
    w.set_activity(false);
    w.advance_to(START.plus(31 * DAY)).unwrap();
}

/// Sets the drawn payment outcome and the retry schedule.
fn rates(w: &mut World, failure: f64, retry_schedule: Vec<Duration>) {
    w.set_rates(Rates {
        payment_failure_probability: failure,
        retry_schedule,
        ..Rates::default()
    });
}

/// A subscription renewed once, its renewal a draft; (customer, subscription, draft).
fn renewed(w: &mut World, unit_amount: i64) -> (String, String, String) {
    let (customer, sub) = subscription(w, unit_amount, Some(false));
    period_ended(w);
    let draft = run_unchecked(
        w,
        Flow::Renew {
            subscription: sub.clone(),
        },
    )
    .unwrap()
    .created
    .into_iter()
    .find(|k| k.ty == ObjectType::Invoice)
    .unwrap()
    .id;
    (customer, sub, draft)
}

/// A renewal whose collection failed, with `retry_schedule`; the open invoice.
fn past_due(w: &mut World, retry_schedule: Vec<Duration>) -> String {
    let (_, _, draft) = renewed(w, 500);
    rates(w, 1.0, retry_schedule);
    run_unchecked(
        w,
        Flow::Collect {
            invoice: draft.clone(),
        },
    )
    .unwrap();
    draft
}

/// The customer of the invoice item `id`.
fn created_customer_of(w: &World, id: &str) -> String {
    let key = ductkit_stripe_world::ObjectKey {
        scope: w.platform().clone(),
        ty: ObjectType::InvoiceItem,
        id: id.to_owned(),
    };
    ductkit_stripe_world::testing::state::<InvoiceItem>(w.latest(&key).unwrap())
        .unwrap()
        .customer
        .clone()
}

/// Whether `names` fit `declared`: `One` exactly once, `Opt` zero or once, `Each` zero or
/// more, in declaration order. `Opt` and `Each` take only what the later slots can spare,
/// so `[Opt(x), One(x)]` fits a single `x`.
fn fits(declared: &[Ev], names: &[&str]) -> bool {
    let Some((ev, later)) = declared.split_first() else {
        return names.is_empty();
    };
    match *ev {
        Ev::One(n) => names.first() == Some(&n) && fits(later, &names[1..]),
        Ev::Opt(n) => fits(later, names) || (names.first() == Some(&n) && fits(later, &names[1..])),
        Ev::Each(n) => {
            let mut taken = 0;
            loop {
                if fits(later, &names[taken..]) {
                    return true;
                }
                if names.get(taken) != Some(&n) {
                    return false;
                }
                taken += 1;
            }
        }
    }
}

#[test]
fn fits_lets_a_one_take_a_name_an_earlier_opt_also_declares() {
    let x = "customer.updated";
    assert!(fits(&[Ev::Opt(x), Ev::One(x)], &[x]));
    assert!(fits(&[Ev::Opt(x), Ev::One(x)], &[x, x]));
    assert!(!fits(&[Ev::Opt(x), Ev::One(x)], &[x, x, x]));
    assert!(!fits(&[Ev::Opt(x), Ev::One(x)], &[]));
    assert!(fits(&[Ev::Each(x), Ev::One(x)], &[x, x, x]));
}

/// Whether `names` fit one of the outcomes of `step`.
fn fits_an_outcome(step: &ductkit_stripe_world::StepDecl, names: &[&str]) -> bool {
    step.outcomes().iter().any(|o| fits(o.events, names))
}

#[test]
fn every_flow_emits_what_it_declares() {
    every_flow_emits_what_it_declares_with(true);
}

/// With the switch off, silent writes do what their `when_off` says, and still fit.
#[test]
fn every_flow_emits_what_it_declares_with_silent_changes_off() {
    every_flow_emits_what_it_declares_with(false);
}

fn every_flow_emits_what_it_declares_with(silent_changes: bool) {
    let decls: Vec<&FlowDecl> = flow_decls();
    for decl in &decls {
        assert!(
            CASES.iter().any(|(name, _)| *name == decl.name),
            "flow {} has no case in CASES",
            decl.name
        );
    }
    // Per flow, step (from 1) and outcome, whether some case fitted it.
    let mut fitted: BTreeSet<(&str, usize, usize)> = BTreeSet::new();
    for (name, make) in CASES {
        let decl = decls
            .iter()
            .find(|d| d.name == *name)
            .unwrap_or_else(|| panic!("case {name} names no declared flow"));
        let mut w = world_with(silent_changes);
        let flow = make(&mut w);
        let first_event = w.events().len();
        // Continuations run here as runs of their own, so their steps are their own.
        let run = run_unchecked(&mut w, flow).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(run.flow, *name);
        assert!(!run.steps.is_empty(), "{name}: the case took no step");
        assert!(
            run.steps
                .iter()
                .all(|&s| s >= 1 && s as usize <= decl.steps.len()),
            "{name}: undeclared steps {:?}",
            run.steps
        );

        // The run's events, grouped by the step of the write that emitted them.
        let mut by_step: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
        for e in &w.events()[first_event..] {
            // The step's last write: an event with no write of its own (`invoice.upcoming`)
            // has its step's.
            let seq = e.seq;
            let entry = &w.entries(seq - 1..seq)[0];
            assert_eq!(entry.cause.flow, *name);
            assert_eq!(entry.cause.run, run.run);
            let taken = entry.cause.step as usize;
            assert!(
                (1..=run.steps.len()).contains(&taken),
                "{name}: event {} from step {taken}, but the run took {} steps",
                e.ty,
                run.steps.len()
            );
            let declared = &decl.steps[run.steps[taken - 1] as usize - 1];
            assert_eq!(entry.cause.origin, declared.origin);
            by_step.entry(entry.cause.step).or_default().push(e.ty);
        }
        // Each step the run took fits one of the outcomes of the step it declares.
        for (i, &declared) in run.steps.iter().enumerate() {
            let step = &decl.steps[declared as usize - 1];
            let names = by_step.get(&(i as u32 + 1)).cloned().unwrap_or_default();
            let outcome = step.outcomes().iter().position(|o| fits(o.events, &names));
            let Some(outcome) = outcome else {
                panic!(
                    "{name} step {} ({}) emitted {names:?}, declared {:?}",
                    i + 1,
                    step.name,
                    step.outcomes()
                );
            };
            fitted.insert((decl.name, declared as usize, outcome));
        }
    }
    // Every outcome of every declared step has a case.
    for decl in &decls {
        for (i, step) in decl.steps.iter().enumerate() {
            for (o, outcome) in step.outcomes().iter().enumerate() {
                assert!(
                    fitted.contains(&(decl.name, i + 1, o)),
                    "{} step {} outcome {:?} has no case",
                    decl.name,
                    i + 1,
                    outcome.name
                );
            }
        }
    }
}

/// Each account flow is one request step whose one event is the account's application
/// event (A.35), emitted in the connected account's scope while the account object is
/// written, announced by it, in the platform's.
#[test]
fn account_flows_declare_their_application_event() {
    for (name, event) in [
        ("connect_account", "account.application.authorized"),
        ("disconnect_account", "account.application.deauthorized"),
    ] {
        let decl = flow_decls().into_iter().find(|d| d.name == name).unwrap();
        assert_eq!(decl.steps.len(), 1, "{name}");
        let step = &decl.steps[0];
        assert_eq!(step.origin, ductkit_stripe_world::Origin::Request);
        assert_eq!(step.events, [Ev::One(event)]);
        assert_eq!(step.tag, Tag::Calibrated("A.35"));
        assert!(step.otherwise.is_empty());
    }
    let mut w = world();
    let acct = w.connect_account();
    w.disconnect_account(&acct).unwrap();
    for (i, e) in w.events().iter().enumerate() {
        assert_eq!(e.scope, acct);
        let entry = &w.entries(e.seq - 1..e.seq)[0];
        assert_eq!(entry.key.scope, *w.platform());
        assert_eq!(entry.key.id, acct.as_str());
        assert_eq!(
            entry.cause.flow,
            ["connect_account", "disconnect_account"][i]
        );
    }
}

#[test]
fn runs_get_increasing_numbers_and_steps_count_from_one() {
    let mut w = world();
    let scope = w.platform().clone();
    let a = w
        .run(&scope, Flow::CreateProduct { name: "One".into() })
        .unwrap();
    let b = w
        .run(&scope, Flow::CreateProduct { name: "Two".into() })
        .unwrap();
    assert!(b.run > a.run);
    let entries = w.entries(0..w.truth_len());
    assert_eq!(entries[0].cause.run, a.run);
    assert_eq!(entries[1].cause.run, b.run);
    assert!(entries.iter().all(|e| e.cause.step == 1));
}

#[test]
fn a_scope_that_is_no_account_of_the_world_is_refused() {
    let mut w = world();
    let other = AccountId::parse("acct_0000000000000000").unwrap();
    let r = w.run(
        &other,
        Flow::CreateProduct {
            name: "Nope".into(),
        },
    );
    assert_eq!(r.unwrap_err(), FlowError::UnknownScope(other));
    assert_eq!(w.truth_len(), 0);
    assert!(w.events().is_empty());
}

/// A payment is two requests: the create, whose `payment_intent.created` shows the intent
/// before it is confirmed (A.13), and the confirm, which declares both outcomes, each with
/// its own order and evidence.
#[test]
fn a_payment_declares_its_create_and_both_outcomes_of_its_confirm() {
    let decl = flow_decls()
        .into_iter()
        .find(|d| d.name == "one_off_payment")
        .unwrap();
    assert_eq!(decl.steps.len(), 2);
    let create = decl.steps[0].outcomes();
    assert_eq!(create.len(), 1);
    assert_eq!(
        create[0].events,
        [
            Ev::Opt("payment_method.attached"),
            Ev::One("payment_intent.created")
        ]
    );
    assert_eq!(create[0].tag, Tag::Calibrated("A.13"));
    let confirm = decl.steps[1].outcomes();
    let events: Vec<&[Ev]> = confirm.iter().map(|o| o.events).collect();
    assert_eq!(
        events,
        [
            &[
                Ev::One("charge.succeeded"),
                Ev::One("payment_intent.succeeded"),
            ][..],
            &[
                Ev::One("charge.failed"),
                Ev::One("payment_intent.payment_failed"),
            ][..],
        ]
    );
    assert_eq!(confirm[0].tag, Tag::Calibrated("A.13"));
    assert!(matches!(confirm[1].tag, Tag::Assumed(_)));
    // A mix of the two fits neither.
    let mixed = ["charge.succeeded", "payment_intent.payment_failed"];
    assert!(!fits_an_outcome(&decl.steps[1], &mixed));
    // The confirm continues the create's request: one call, modelled as two steps.
    assert_eq!(decl.steps[0].request, Request::Own);
    assert_eq!(decl.steps[1].request, Request::SameAsPrevious);
    // What `payment_intent.created` shows is calibrated; the two steps are a modelling device.
    let claims = claims();
    assert!(claims.iter().any(|c| c.area == "one_off_payment"
        && c.what.starts_with("payment_intent.created shows")
        && c.tag == Tag::Calibrated("A.13, L.1")));
    assert!(claims.iter().any(|c| {
        c.area == "one_off_payment"
            && c.what
                .starts_with("the payment is two steps of one request")
            && matches!(c.tag, Tag::Assumed(_))
    }));
}

/// Only the one-off payment's confirm and the customer cascade continue a request; every
/// other step is its own request (or, time caused, none), so their request IDs are as before.
#[test]
fn only_the_payment_confirm_and_the_cascade_continue_a_request() {
    let continuing: Vec<(&str, &str)> = flow_decls()
        .iter()
        .flat_map(|d| d.steps.iter().map(move |s| (d.name, s)))
        .filter(|(_, s)| s.request == Request::SameAsPrevious)
        .map(|(d, s)| (d, s.name))
        .collect();
    assert_eq!(
        continuing,
        [
            ("delete_customer", "cancel a subscription"),
            ("one_off_payment", "confirm (succeeded)"),
        ]
    );
}

/// Each outcome of each step has its claim: its flow, its name and its tag.
#[test]
fn claims_list_every_step() {
    let claims = claims();
    for decl in flow_decls() {
        for step in decl.steps {
            for o in step.outcomes() {
                assert!(
                    claims
                        .iter()
                        .any(|c| c.area == decl.name && c.what == o.name && c.tag == o.tag),
                    "no claim for {} {:?}",
                    decl.name,
                    o.name
                );
            }
        }
    }
}

/// The one-off invoice's steps (A.9): each is a request of its own, and every outcome of
/// the flow is a sequence of them.
#[test]
fn a_one_off_invoice_declares_its_steps_and_outcomes() {
    let decl = flow_decls()
        .into_iter()
        .find(|d| d.name == "one_off_invoice")
        .unwrap();
    let steps: Vec<(&str, Vec<&[Ev]>)> = decl
        .steps
        .iter()
        .map(|s| (s.name, s.outcomes().iter().map(|o| o.events).collect()))
        .collect();
    use Ev::{Each, One, Opt};
    let want: Vec<(&str, Vec<&[Ev]>)> = vec![
        (
            "create",
            vec![&[Opt("customer.updated"), One("invoice.created")]],
        ),
        (
            "add item",
            vec![&[One("invoiceitem.created"), One("invoice.updated")]],
        ),
        (
            "finalize",
            vec![
                &[
                    One("payment_intent.created"),
                    One("invoice.updated"),
                    One("invoice.finalized"),
                ],
                // A zero-amount invoice is paid when finalized (A.12).
                &[
                    One("invoice.updated"),
                    One("invoice.finalized"),
                    One("invoice.paid"),
                    One("invoice.payment_succeeded"),
                ],
            ],
        ),
        (
            "pay (paid)",
            vec![
                &[
                    Opt("payment_method.attached"),
                    One("charge.succeeded"),
                    One("payment_intent.succeeded"),
                    One("invoice_payment.paid"),
                    One("invoice.updated"),
                    One("invoice.paid"),
                    One("invoice.payment_succeeded"),
                ],
                &[
                    Opt("payment_method.attached"),
                    One("charge.failed"),
                    One("payment_intent.payment_failed"),
                    One("invoice.updated"),
                    One("invoice.payment_failed"),
                ],
            ],
        ),
        (
            "void",
            vec![&[
                One("invoice.updated"),
                One("invoice.voided"),
                One("payment_intent.canceled"),
            ]],
        ),
        (
            "mark uncollectible",
            vec![&[One("invoice.updated"), One("invoice.marked_uncollectible")]],
        ),
        (
            "delete the draft",
            vec![&[Each("invoiceitem.deleted"), One("invoice.deleted")]],
        ),
    ];
    assert_eq!(steps, want);
    assert!(decl.steps.iter().all(|s| s.request == Request::Own));
    assert_eq!(decl.steps[0].tag, Tag::Calibrated("A.9"));
    assert_eq!(decl.steps[6].tag, Tag::Calibrated("A.10"));
    assert_eq!(decl.steps[4].tag, Tag::Calibrated("A.11"));
    // The silent write of the fill-in, and joining, carry their evidence as claims.
    let claims = claims();
    for (area, starts) in [
        ("webhooks_delivered", "webhooks_delivered_at is set"),
        ("renew_subscription", "a joined item's invoice is set"),
        ("one_off_invoice", "a one-off invoice takes up none"),
        ("one_off_invoice", "voiding leaves the invoice payment open"),
        ("one_off_invoice", "a zero-amount invoice"),
    ] {
        assert!(
            claims
                .iter()
                .any(|c| c.area == area && c.what.starts_with(starts)),
            "no claim {area}: {starts}..."
        );
    }
}

/// A step's name and its outcomes' names, events and tags.
type DeclaredStep = (&'static str, Vec<(&'static str, &'static [Ev], Tag)>);

/// The declared steps and outcomes of `flow`: per step, its name and per outcome its name,
/// events and tag.
fn declared(flow: &str) -> Vec<DeclaredStep> {
    flow_decls()
        .into_iter()
        .find(|d| d.name == flow)
        .unwrap_or_else(|| panic!("no flow {flow}"))
        .steps
        .iter()
        .map(|s| {
            (
                s.name,
                s.outcomes()
                    .iter()
                    .map(|o| (o.name, o.events, o.tag))
                    .collect(),
            )
        })
        .collect()
}

/// The events of each outcome of `flow`, step by step.
fn declared_events(flow: &str) -> Vec<Vec<&'static [Ev]>> {
    declared(flow)
        .into_iter()
        .map(|(_, outcomes)| outcomes.into_iter().map(|(_, e, _)| e).collect())
        .collect()
}

/// The subscription flows' declarations (spec 8.4, A.3-A.8): one step each, the order Stripe
/// lists the events in, sorted from the write order by the step.
#[test]
fn subscription_flows_declare_their_steps_and_outcomes() {
    use Ev::{Each, One, Opt};
    assert_eq!(
        declared_events("start_subscription"),
        [vec![
            &[
                Opt("payment_method.attached"),
                One("payment_intent.created"),
                One("charge.succeeded"),
                One("payment_intent.succeeded"),
                Opt("customer.updated"),
                One("invoice.created"),
                One("invoice.finalized"),
                One("invoice_payment.paid"),
                One("invoice.paid"),
                One("invoice.payment_succeeded"),
                One("customer.subscription.created"),
            ][..],
            &[
                Opt("payment_method.attached"),
                One("payment_intent.created"),
                One("charge.failed"),
                One("payment_intent.payment_failed"),
                Opt("customer.updated"),
                One("invoice.created"),
                One("invoice.finalized"),
                One("invoice.payment_failed"),
                One("customer.subscription.created"),
            ][..],
            &[
                Opt("customer.updated"),
                One("invoice.created"),
                One("invoice.finalized"),
                One("invoice.paid"),
                One("invoice.payment_succeeded"),
                One("customer.subscription.created"),
            ][..],
        ]]
    );
    let start = declared("start_subscription");
    assert_eq!(start[0].1[0].2, Tag::Calibrated("A.4"));
    assert!(matches!(start[0].1[1].2, Tag::Assumed(_)));
    assert!(matches!(start[0].1[2].2, Tag::Assumed(_)));
    assert_eq!(
        declared_events("renew_subscription"),
        [vec![
            &[
                One("invoice.upcoming"),
                One("invoice.created"),
                One("customer.subscription.updated"),
            ][..]
        ]]
    );
    assert_eq!(
        declared("renew_subscription")[0].1[0].2,
        Tag::Calibrated("A.5")
    );
    assert_eq!(
        declared_events("collect_invoice"),
        [vec![
            &[
                One("invoice.updated"),
                One("invoice.finalized"),
                One("payment_intent.created"),
                Opt("payment_method.attached"),
                One("charge.succeeded"),
                One("payment_intent.succeeded"),
                One("invoice_payment.paid"),
                One("invoice.paid"),
                One("invoice.payment_succeeded"),
            ][..],
            &[
                Opt("payment_method.attached"),
                One("charge.failed"),
                One("payment_intent.payment_failed"),
                One("payment_intent.created"),
                One("invoice.updated"),
                One("invoice.finalized"),
                Opt("customer.updated"),
                Opt("customer.subscription.updated"),
                One("invoice.updated"),
                One("invoice.payment_failed"),
            ][..],
            &[
                One("invoice.updated"),
                One("invoice.finalized"),
                One("invoice.paid"),
                One("invoice.payment_succeeded"),
            ][..],
        ]]
    );
    let collect = declared("collect_invoice");
    assert_eq!(collect[0].1[0].2, Tag::Calibrated("A.5"));
    assert_eq!(collect[0].1[1].2, Tag::Calibrated("A.6"));
    assert!(matches!(collect[0].1[2].2, Tag::Assumed(_)));
    let failed: &[Ev] = &[
        Opt("payment_method.attached"),
        One("charge.failed"),
        One("payment_intent.payment_failed"),
        One("invoice.updated"),
        Opt("invoice.updated"),
        One("invoice.payment_failed"),
    ];
    assert_eq!(
        declared_events("retry_payment"),
        [vec![
            &[
                Opt("payment_method.attached"),
                Opt("customer.updated"),
                One("charge.succeeded"),
                One("payment_intent.succeeded"),
                One("invoice_payment.paid"),
                One("invoice.updated"),
                One("invoice.paid"),
                One("invoice.payment_succeeded"),
                Opt("customer.subscription.updated"),
            ][..],
            failed,
            &[
                Opt("payment_method.attached"),
                One("charge.failed"),
                One("payment_intent.payment_failed"),
                One("invoice.updated"),
                Opt("invoice.updated"),
                One("invoice.payment_failed"),
                Each("invoice.updated"),
                One("customer.subscription.deleted"),
            ][..],
        ]]
    );
    // A.7's logged recovery order, event for event; the optional card attach before it has
    // its own claim. A.7's log of the end of dunning records each declined retry too.
    assert_eq!(declared("retry_payment")[0].1[0].2, Tag::Calibrated("A.7"));
    assert_eq!(declared("retry_payment")[0].1[1].2, Tag::Calibrated("A.7"));
    assert_eq!(
        declared_events("expire_incomplete"),
        [vec![
            &[
                One("customer.subscription.updated"),
                One("invoice.updated"),
                One("invoice.voided"),
                One("payment_intent.canceled"),
            ][..]
        ]]
    );
    assert_eq!(
        declared_events("cancel_subscription"),
        [vec![
            &[
                Each("invoice.updated"),
                One("customer.subscription.deleted")
            ][..],
            &[One("customer.subscription.updated")][..],
        ]]
    );
    assert_eq!(
        declared_events("end_at_period_end"),
        [vec![
            &[
                Each("invoice.updated"),
                One("customer.subscription.deleted")
            ][..]
        ]]
    );
    assert_eq!(
        declared_events("update_subscription"),
        [vec![&[Opt("customer.subscription.updated")][..]]]
    );
    assert_eq!(
        declared_events("delete_customer"),
        [
            vec![&[One("customer.deleted")][..]],
            vec![
                &[
                    Each("invoice.updated"),
                    Each("invoice.marked_uncollectible"),
                    One("customer.subscription.deleted"),
                ][..],
                &[
                    Each("invoice.updated"),
                    Each("invoice.marked_uncollectible"),
                    One("customer.subscription.updated"),
                ][..],
            ],
        ]
    );
    let delete = declared("delete_customer");
    assert_eq!(delete[0].1[0].2, Tag::Calibrated("A.3"));
    assert_eq!(delete[1].1[0].2, Tag::Calibrated("A.3"));
    // The subscription steps are time caused but for the start, the cancel and the update.
    let decls = flow_decls();
    for (flow, origin) in [
        ("start_subscription", ductkit_stripe_world::Origin::Request),
        ("cancel_subscription", ductkit_stripe_world::Origin::Request),
        ("update_subscription", ductkit_stripe_world::Origin::Request),
        ("renew_subscription", ductkit_stripe_world::Origin::Time),
        ("collect_invoice", ductkit_stripe_world::Origin::Time),
        ("retry_payment", ductkit_stripe_world::Origin::Time),
        ("expire_incomplete", ductkit_stripe_world::Origin::Time),
        ("end_at_period_end", ductkit_stripe_world::Origin::Time),
    ] {
        let d = decls.iter().find(|d| d.name == flow).unwrap();
        assert!(d.steps.iter().all(|s| s.origin == origin), "{flow}");
    }
}
