#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::time::Duration;

use ductkit_stripe_world::testing::{Charge, Customer, Product, queue, queue_from_one_step, state};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, ChangeKind, ClockError, Flow, ObjectType, Origin, Rates, SimTime,
    TaskClass, World, WorldConfig,
};

const START: SimTime = SimTime(1_767_225_600_000);
const HOUR: Duration = Duration::from_secs(3600);

fn world(rates: Rates) -> World {
    World::new(WorldConfig {
        seed: 7,
        start: START,
        silent_changes: true,
        accounts: AccountsConfig {
            platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
            ..AccountsConfig::default()
        },
        nested_list_page_size: 10,
        rates,
        history: None,
    })
}

fn create_customer(name: &str) -> Flow {
    Flow::CreateCustomer {
        email: None,
        name: Some(name.into()),
    }
}

/// The `(at, type)` of every creation so far.
fn creations(w: &World) -> Vec<(SimTime, ObjectType)> {
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| e.kind == ChangeKind::Created)
        .map(|e| (e.at, e.key.ty))
        .collect()
}

#[test]
fn scheduled_task_freezes_and_fill_in_runs_while_activity_is_off() {
    let mut w = world(Rates::default());
    queue(
        &mut w,
        HOUR,
        TaskClass::Scheduled,
        create_customer("Scheduled"),
    );
    queue(
        &mut w,
        HOUR,
        TaskClass::FillIn,
        Flow::CreateProduct {
            name: "Fill-in".into(),
        },
    );
    w.set_activity(false);
    assert!(!w.activity());
    assert_eq!(w.next_due(), Some(START.plus(HOUR)));
    w.advance_to(START.plus(2 * HOUR)).unwrap();
    assert_eq!(w.now(), START.plus(2 * HOUR));
    assert_eq!(creations(&w), [(START.plus(HOUR), ObjectType::Product)]);
    // The task continued the cause of the step that queued it.
    let entry = &w.entries(0..1)[0];
    assert_eq!(entry.cause.flow, "test");
    assert_eq!(entry.cause.run, 0);
    assert_eq!(entry.cause.step, 1);
    assert_eq!(entry.cause.origin, Origin::Time);
    assert_eq!(w.last_change_at(), START.plus(HOUR));
    // The scheduled task stays frozen however far the clock moves.
    assert_eq!(w.next_due(), None);
    w.advance_to(START.plus(48 * HOUR)).unwrap();
    assert_eq!(w.truth_len(), 1);
}

#[test]
fn overdue_scheduled_tasks_run_on_resume_in_due_order() {
    let mut w = world(Rates::default());
    queue(&mut w, 2 * HOUR, TaskClass::Scheduled, create_customer("B"));
    queue(&mut w, HOUR, TaskClass::Scheduled, create_customer("A"));
    w.set_activity(false);
    let resume_at = START.plus(5 * HOUR);
    w.advance_to(resume_at).unwrap();
    assert_eq!(w.truth_len(), 0);
    w.set_activity(true);
    assert!(w.activity());
    let entries = w.entries(0..w.truth_len());
    assert_eq!(entries.len(), 2);
    // Both run at the current time, in due order.
    assert!(entries.iter().all(|e| e.at == resume_at));
    let names: Vec<&str> = entries
        .iter()
        .map(|e| state::<Customer>(e).unwrap().name.as_deref().unwrap())
        .collect();
    assert_eq!(names, ["A", "B"]);
    assert_eq!(w.next_due(), None);
    assert_eq!(w.now(), resume_at);
}

#[test]
fn tasks_run_in_queue_order_and_before_generator_draws_at_the_same_instant() {
    let rates = Rates {
        create_product: 1.0,
        ..Rates::default()
    };
    let mut w = world(rates);
    let draw_at = w.next_due().expect("the generator has a pending draw");
    let after = Duration::from_millis((draw_at.0 - START.0) as u64);
    queue(
        &mut w,
        after,
        TaskClass::Scheduled,
        create_customer("first"),
    );
    queue(&mut w, after, TaskClass::FillIn, create_customer("second"));
    w.advance_to(draw_at).unwrap();
    let entries = w.entries(0..w.truth_len());
    assert_eq!(entries.len(), 3);
    assert!(entries.iter().all(|e| e.at == draw_at));
    assert_eq!(
        entries.iter().map(|e| e.key.ty).collect::<Vec<_>>(),
        [
            ObjectType::Customer,
            ObjectType::Customer,
            ObjectType::Product
        ]
    );
    let names: Vec<&str> = entries[..2]
        .iter()
        .map(|e| state::<Customer>(e).unwrap().name.as_deref().unwrap())
        .collect();
    assert_eq!(names, ["first", "second"]);
    assert_eq!(entries[2].cause.flow, "create_product");
    assert_eq!(entries[2].cause.origin, Origin::Request);
}

#[test]
fn advance_to_the_past_is_an_error() {
    let mut w = world(Rates::default());
    w.advance_to(START.plus(HOUR)).unwrap();
    let target = START;
    assert_eq!(
        w.advance_to(target),
        Err(ClockError::InThePast {
            now: START.plus(HOUR),
            target
        })
    );
    assert_eq!(w.now(), START.plus(HOUR));
    let message = w.advance_to(target).unwrap_err().to_string();
    assert!(message.contains("past"), "{message}");
}

#[test]
fn advance_too_far_is_an_error() {
    let mut w = world(Rates {
        create_customer: 30.0,
        ..Rates::default()
    });
    let limit = w.time_limit();
    assert!(limit > START.plus(Duration::from_secs(999 * 365 * 86_400)));
    let target = SimTime(i64::MAX);
    assert_eq!(
        w.advance_to(target),
        Err(ClockError::TooFar { now: START, target })
    );
    assert_eq!(w.now(), START);
    let message = w.advance_to(target).unwrap_err().to_string();
    assert!(message.contains("1,000 years"), "{message}");
}

#[test]
fn advance_to_now_is_a_noop() {
    let rates = Rates {
        create_customer: 30.0,
        ..Rates::default()
    };
    let mut w = world(rates);
    let due = w.next_due();
    w.advance_to(START).unwrap();
    assert_eq!(w.now(), START);
    assert_eq!(w.truth_len(), 0);
    assert_eq!(w.next_due(), due);
}

fn create_product(name: &str) -> Flow {
    Flow::CreateProduct { name: name.into() }
}

fn product_names(w: &World) -> Vec<(String, u32)> {
    w.entries(0..w.truth_len())
        .iter()
        .filter_map(|e| Some((state::<Product>(e)?.name.clone(), e.cause.step)))
        .collect()
}

/// Two tasks queued by one step continue its run as steps of their own, numbered in the
/// order they run.
#[test]
fn continuations_of_one_step_get_their_own_step_numbers() {
    let mut w = world(Rates::default());
    let s = Duration::from_secs(1);
    queue_from_one_step(
        &mut w,
        vec![
            (2 * s, TaskClass::FillIn, create_product("later")),
            (s, TaskClass::Scheduled, create_product("sooner")),
        ],
    );
    w.advance_to(START.plus(3 * s)).unwrap();
    assert_eq!(
        product_names(&w),
        [("sooner".to_owned(), 1), ("later".to_owned(), 2)]
    );
    // The same again, deterministically.
    let mut again = world(Rates::default());
    queue_from_one_step(
        &mut again,
        vec![
            (2 * s, TaskClass::FillIn, create_product("later")),
            (s, TaskClass::Scheduled, create_product("sooner")),
        ],
    );
    again.advance_to(START.plus(3 * s)).unwrap();
    assert_eq!(product_names(&again), product_names(&w));
}

/// A task whose object was deleted meanwhile, or no longer needs it, is dropped.
#[test]
fn a_task_whose_object_is_gone_or_done_is_dropped() {
    let mut w = world(Rates::default());
    let scope = w.platform().clone();
    let run = w.run(&scope, create_customer("Gone")).unwrap();
    let id = run.created[0].id.clone();
    queue(
        &mut w,
        HOUR,
        TaskClass::Scheduled,
        Flow::DeleteCustomer { id: id.clone() },
    );
    w.run(&scope, Flow::DeleteCustomer { id }).unwrap();
    let before = w.truth_len();
    w.advance_to(START.plus(2 * HOUR)).unwrap();
    assert_eq!(w.truth_len(), before);

    // A charge's balance transaction filled in early: the payment's own fill-in finds
    // nothing left to do.
    let paid = w
        .run(
            &scope,
            Flow::OneOffPayment {
                customer: None,
                amount: 100,
                currency: "usd".into(),
                fail: Some(false),
            },
        )
        .unwrap();
    let ch = paid
        .created
        .iter()
        .find(|k| k.ty == ObjectType::Charge)
        .unwrap()
        .id
        .clone();
    queue(
        &mut w,
        Duration::from_secs(1),
        TaskClass::FillIn,
        Flow::ChargeFillIn { charge: ch.clone() },
    );
    let from = w.events().len();
    w.advance_to(w.now().plus(Duration::from_secs(10))).unwrap();
    let updated: Vec<&str> = w.events()[from..].iter().map(|e| e.ty).collect();
    assert_eq!(updated, ["charge.updated"]);
    let charges: Vec<&Charge> = w
        .entries(0..w.truth_len())
        .iter()
        .filter_map(state::<Charge>)
        .collect();
    assert_eq!(charges.len(), 2, "created, then filled in once");
}

/// Any other failure of a queued task is a bug: it panics, naming the flow and the error.
#[test]
#[should_panic(
    expected = "the queued refund task (continuing test run 0) failed: no Charge ch_nope"
)]
fn a_task_that_fails_otherwise_panics() {
    let mut w = world(Rates::default());
    queue(
        &mut w,
        HOUR,
        TaskClass::Scheduled,
        Flow::Refund {
            charge: "ch_nope".into(),
            amount: None,
        },
    );
    w.advance_to(START.plus(2 * HOUR)).unwrap();
}

/// A fill-in queues nothing: a real flow that queues, run as a fill-in, panics.
#[test]
#[should_panic(expected = "fill-in tasks must queue nothing")]
fn a_fill_in_that_queues_panics() {
    let mut w = world(Rates::default());
    // A succeeded payment queues its charge's fill-in.
    queue(
        &mut w,
        HOUR,
        TaskClass::FillIn,
        Flow::OneOffPayment {
            customer: None,
            amount: 100,
            currency: "usd".into(),
            fail: Some(false),
        },
    );
    w.advance_to(START.plus(2 * HOUR)).unwrap();
}

/// A clock error prints any target, even one chrono cannot render.
#[test]
fn clock_errors_print_any_target() {
    let e = ClockError::InThePast {
        now: SimTime(0),
        target: SimTime(i64::MIN),
    };
    assert!(e.to_string().contains(&i64::MIN.to_string()), "{e}");
    let e = ClockError::TooFar {
        now: SimTime(0),
        target: SimTime(i64::MAX),
    };
    assert!(e.to_string().contains(&i64::MAX.to_string()), "{e}");
}
