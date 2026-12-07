use std::collections::BTreeMap;

use ductkit_stripe_world::testing::{Announce, PaymentMethod, run_unchecked, with_step};
use ductkit_stripe_world::{
    AccountId, CustomerChange, Ev, Flow, FlowDecl, FlowError, Interval, ObjectType, Rates,
    Recurring, Request, SimTime, Tag, World, WorldConfig, claims, flow_decls,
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
        platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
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
];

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

        // The run's events, grouped by the step of the write that emitted them.
        let mut by_step: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
        for e in &w.events()[first_event..] {
            let seq = e
                .write_seq
                .unwrap_or_else(|| panic!("{name}: event {} has no write", e.ty));
            let entry = &w.entries(seq - 1..seq)[0];
            assert_eq!(entry.cause.flow, *name);
            assert_eq!(entry.cause.run, run.run);
            assert_eq!(
                entry.cause.origin,
                decl.steps[entry.cause.step as usize - 1].origin
            );
            by_step.entry(entry.cause.step).or_default().push(e.ty);
        }
        assert!(
            by_step
                .keys()
                .all(|&s| s >= 1 && s as usize <= decl.steps.len()),
            "{name}: events from undeclared steps {:?}",
            by_step.keys()
        );
        assert!(!by_step.is_empty(), "{name}: the case emitted nothing");
        for (i, step) in decl.steps.iter().enumerate() {
            let names = by_step.get(&(i as u32 + 1)).cloned().unwrap_or_default();
            assert!(
                fits_an_outcome(step, &names),
                "{name} step {} emitted {names:?}, declared {:?}",
                i + 1,
                step.outcomes()
            );
        }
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

/// Only the one-off payment's confirm continues a request; every other step is its own
/// request (or, time caused, none), so their request IDs are as before.
#[test]
fn only_the_payment_confirm_continues_a_request() {
    let continuing: Vec<(&str, &str)> = flow_decls()
        .iter()
        .flat_map(|d| d.steps.iter().map(move |s| (d.name, s)))
        .filter(|(_, s)| s.request == Request::SameAsPrevious)
        .map(|(d, s)| (d, s.name))
        .collect();
    assert_eq!(continuing, [("one_off_payment", "confirm (succeeded)")]);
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
