use std::collections::BTreeMap;

use ductkit_stripe_world::{
    AccountId, CustomerChange, Ev, Flow, FlowDecl, FlowError, Interval, ObjectType, Rates,
    Recurring, SimTime, World, WorldConfig, claims, flow_decls,
};

const START: SimTime = SimTime(1_767_225_600_000);

fn world() -> World {
    World::new(WorldConfig {
        seed: 7,
        start: START,
        silent_changes: true,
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

/// One case per declared flow: its name, and a function that prepares a fresh world and
/// returns the flow to run. Later tasks add cases.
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

#[test]
fn every_flow_emits_what_it_declares() {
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
        let mut w = world();
        let flow = make(&mut w);
        let first_event = w.events().len();
        let scope = w.platform().clone();
        let run = w
            .run(&scope, flow)
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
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
                fits(step.events, &names),
                "{name} step {} emitted {names:?}, declared {:?}",
                i + 1,
                step.events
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

#[test]
fn claims_list_every_step() {
    let steps: usize = flow_decls().iter().map(|d| d.steps.len()).sum();
    let claims = claims();
    assert!(claims.len() >= steps);
    for decl in flow_decls() {
        assert!(
            claims.iter().any(|c| c.area == decl.name),
            "no claim for {}",
            decl.name
        );
    }
}
