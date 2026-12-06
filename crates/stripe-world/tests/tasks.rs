use std::time::Duration;

use ductkit_stripe_world::testing::{Customer, queue, state};
use ductkit_stripe_world::{
    AccountId, ChangeKind, ClockError, Flow, ObjectType, Origin, Rates, SimTime, TaskClass, World,
    WorldConfig,
};

const START: SimTime = SimTime(1_767_225_600_000);
const HOUR: Duration = Duration::from_secs(3600);

fn world(rates: Rates) -> World {
    World::new(WorldConfig {
        seed: 7,
        start: START,
        silent_changes: true,
        platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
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
