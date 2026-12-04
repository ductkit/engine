//! The stage 4 passes end to end against the Stripe mock: the backfiller on the
//! Background lane next to the live path of `engine_live.rs` (lease keeper, v1 poller,
//! notification worker, SQLite store, the HTTP client behind the throttle, core's
//! in-memory target), all on the mock's virtual clock with the mock's faults on. The
//! goal: after a quiesce and a sweep the target equals the mock's latest state.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ductkit_core::engine::{Did, RunState};
use ductkit_core::fakes::MemoryTarget;
use ductkit_core::state::passes::Phase;
use ductkit_core::{
    ColumnMap, ColumnType, ColumnValue, Command, EntityType, Generation, NotificationSource,
    StatusSnapshot, Timestamp,
};
use ductkit_store_sqlite::{SqliteStore, StoreOptions};
use serde_json::Value;

mod common;

use common::{
    Answers, BEGINNING, Counted, Harness, Lockstep, SETTLE_AGE, STEP, Scenario, Truth,
    assert_lag_within_settle_age, engine, http, kinds, row_of, shut_down, tick_engine,
};

/// History long enough for more than two list pages of invoices.
const LONG_HISTORY: &str = "4h";

#[tokio::test]
async fn objects_from_before_the_first_start_are_backfilled() {
    let mut h = Harness::new(Scenario::faulty("backfilled")).await;
    // The mock generates before the node starts: these objects reach the target
    // only through a backfill.
    h.ls.advance(Duration::from_secs(1800)).await;
    let mut node = h.backfilling_node("a");
    h.start(&mut node).await;
    let state = h.run_passes(&mut node).await;
    for kind in kinds() {
        let done = &state.done[&kind];
        assert_eq!(done.generation, Generation(1), "{kind:?}");
        assert!(!done.reason.is_sweep(), "{kind:?}: {:?}", done.reason);
    }
    let stats = h.settle(&mut node).await;
    let outcome = h.outcome_from(stats, BEGINNING);
    outcome.comparison.assert_holds();

    let truth = Truth::new(&h.ls.mock);
    assert_eq!(outcome.comparison.expected_live, truth.live_keys().len());
    let since = h.since.expect("polled");
    assert!(
        truth.expected_parents(since).len() < truth.expected_parents(BEGINNING).len(),
        "every object was announced after the first poll: nothing needed a backfill"
    );
}

#[tokio::test]
async fn after_a_sweep_the_target_equals_the_latest_truth() {
    // The default refetch wait does not cover every stale read: the sweep repairs
    // what they left behind too.
    let scenario = Scenario {
        stale_read: Some((0.3, "2s")),
        ..Scenario::faulty("sweep")
    };
    let mut h = Harness::new(scenario).await;
    let mut node = h.backfilling_node("a");
    h.start(&mut node).await;
    let run = h.scenario.run;
    h.generate(&mut node, run).await;
    let stats = h.settle(&mut node).await;
    h.assert_faults_seen();

    let before = h.outcome_from(stats, BEGINNING).comparison;
    assert!(
        before.silently_behind + before.removed_children + before.orphaned_children > 0,
        "nothing was silently behind and no child row was kept: the run needed no sweep"
    );

    let stats = h.sweep(&mut node).await;
    h.outcome_from(stats, BEGINNING)
        .comparison
        .assert_converged();
}

#[tokio::test]
async fn a_mapping_change_rewrites_every_row() {
    let scenario = Scenario {
        run: Duration::from_secs(1800),
        ..Scenario::faulty("mapping change")
    };
    let mut h = Harness::new(scenario).await;
    let mut node = h.backfilling_node("a");
    h.start(&mut node).await;
    let run = h.scenario.run;
    h.generate(&mut node, run).await;
    h.settle(&mut node).await;
    let stats = h.sweep(&mut node).await;
    h.outcome_from(stats, BEGINNING)
        .comparison
        .assert_converged();

    // The customer mapping gains a column.
    let customer = h
        .settings
        .mappings
        .get_mut(&EntityType::Customer)
        .expect("customers are mapped");
    customer.columns.push(ColumnMap {
        path: "email".into(),
        column: "email".into(),
        ty: ColumnType::Text,
    });
    assert!(
        h.settings.validate().is_empty(),
        "{:?}",
        h.settings.validate()
    );
    // The schema step: the table gets the column (the in-memory target re-creates it,
    // empty), as the core's own mapping-change test does.
    h.target
        .inner
        .create_table(&h.settings.mappings[&EntityType::Customer]);
    h.apply_mappings(&node).await;
    assert_eq!(h.generations[&EntityType::Customer], Generation(2));
    let state = h.run_passes(&mut node).await;
    assert_eq!(state.done[&EntityType::Customer].generation, Generation(2));

    let truth = Truth::new(&h.ls.mock);
    let mut customers = 0;
    for key in truth.live_keys() {
        let row = row_of(&h.target.inner, &key).unwrap_or_else(|| panic!("{key:?}: no row"));
        if key.kind != EntityType::Customer {
            assert_eq!(row.generation, Generation(1), "{key:?}");
            continue;
        }
        customers += 1;
        assert_eq!(row.generation, Generation(2), "{key:?}");
        let email = match &row.snapshot["email"] {
            Value::String(s) => ColumnValue::Text(s.clone()),
            Value::Null => ColumnValue::Null,
            other => panic!("{key:?}: email {other:?}"),
        };
        let column = row.columns.iter().find(|(c, _)| c == "email");
        assert_eq!(column, Some(&("email".to_string(), email)), "{key:?}");
    }
    assert!(customers > 0);
}

#[tokio::test]
async fn a_killed_holder_mid_pass_is_resumed_by_the_next() {
    let scenario = Scenario {
        history: LONG_HISTORY,
        storms: false,
        ..Scenario::faulty("killed mid-pass")
    };
    let mut h = Harness::new(scenario).await;
    // Nothing changes while the pass is under way, so the saved cursor stays valid.
    h.ls.mock.quiesce().await.expect("quiesce");
    let mut a = h.backfilling_node("a");
    h.start(&mut a).await;

    // A runs until it has saved its second list page of invoices.
    let mut invoice_pages = 0;
    let started = h.ls.now();
    'a: loop {
        h.tick(&mut a).await;
        h.poll(&mut a).await;
        for _ in 0..common::MAX_PASS_UNITS_PER_STEP {
            let Some(report) = h.pass_unit(&mut a).await else {
                break;
            };
            match report.did {
                Did::Listed if report.kind == Some(EntityType::Invoice) => {
                    invoice_pages += 1;
                    if invoice_pages == 2 {
                        break 'a;
                    }
                }
                Did::Idle => break,
                _ => {}
            }
        }
        h.work(&mut a).await;
        assert!(
            (h.ls.now() - started).to_std().unwrap() < common::MAX_TAIL,
            "A never listed two pages of invoices"
        );
    }
    let saved = h.pass_state().await.passes[&EntityType::Invoice].clone();
    assert_eq!(saved.unit, 2, "the pass's start and two pages");
    let Phase::Listing {
        cursor: Some(cursor),
    } = saved.phase.clone()
    else {
        panic!("the invoice pass is past its listing: {:?}", saved.phase);
    };
    let mark = h.answers.lists.lock().unwrap().len();
    // Dropped without releasing its lease.
    drop(a);

    // B waits out A's lease and completes A's pass.
    let mut b = h.backfilling_node("b");
    h.wait_for_lease(&mut b).await;
    let state = h.run_passes(&mut b).await;
    assert_eq!(
        state.done[&EntityType::Invoice].started_at,
        saved.started_at,
        "B completed A's pass rather than starting another"
    );
    let invoice_lists: Vec<Option<String>> = h.answers.lists.lock().unwrap()[mark..]
        .iter()
        .filter(|req| req.kind == EntityType::Invoice && req.parent_id.is_none())
        .map(|req| req.cursor.clone())
        .collect();
    assert_eq!(
        invoice_lists.first(),
        Some(&Some(cursor)),
        "B's first invoice list request"
    );
    assert!(
        invoice_lists.iter().all(Option::is_some),
        "B listed the first page of invoices: {invoice_lists:?}"
    );

    let stats = h.settle(&mut b).await;
    h.outcome_from(stats, BEGINNING).comparison.assert_holds();
}

/// The listed types' `last_pass` start of every type, once each has one.
fn last_passes(s: &StatusSnapshot) -> Option<BTreeMap<EntityType, Timestamp>> {
    kinds()
        .into_iter()
        .map(|kind| {
            let last = s.types.get(&kind)?.last_pass.as_ref()?;
            Some((kind, last.started_at))
        })
        .collect()
}

/// `Engine::run` against the mock with faults on: the first passes backfill every type
/// while the mock generates, then quiesce; a `SweepNow` sweeps every type again, after
/// which the target equals the truth.
#[tokio::test]
async fn the_engine_backfills_and_sweeps_end_to_end() {
    let scenario = Scenario {
        run: Duration::from_secs(1800),
        ..Scenario::faulty("engine backfill and sweep")
    };
    let ls = Lockstep::start(&scenario.toml()).await;
    let mut settings = scenario.settings();
    // The engine waits on the throttle itself here, on the clock the test advances.
    settings.limits = Default::default();
    settings.limits.events_rps = 50.0;
    let store = Arc::new(
        SqliteStore::open_in_memory(ls.clock(), StoreOptions::default()).expect("store opens"),
    );
    let target = MemoryTarget::new(ls.clock.clone());
    for mapping in settings.mappings.values() {
        target.create_table(mapping);
    }
    let answers = Arc::new(Answers::default());
    let stripe = Arc::new(Counted {
        inner: http(&ls.mock),
        answers: answers.clone(),
        clock: ls.clock(),
    });
    let (engine, control) = engine(&ls, settings.clone(), store.clone(), &target, stripe);
    let status = engine.status();
    let run = tokio::spawn(engine.run(std::future::pending()));
    let real = Instant::now() + Duration::from_secs(180);
    let tick = Duration::from_millis(250);

    // Running, and every type backfilled, while the mock generates.
    let end = ls.now() + chrono::TimeDelta::from_std(scenario.run).unwrap();
    loop {
        tick_engine(&ls, tick).await;
        let s = status.snapshot();
        if ls.now() >= end && s.state == RunState::Running && last_passes(&s).is_some() {
            break;
        }
        assert!(
            Instant::now() < real,
            "first passes: not within the real-time bound"
        );
    }

    ls.mock.quiesce().await.expect("quiesce");
    let lag = assert_lag_within_settle_age(&ls.mock, SETTLE_AGE);
    let s = &settings.schedule;
    let least = SETTLE_AGE + lag + s.delete_recheck_after + s.refetch_wait + STEP;
    let quiet = ls.now();
    loop {
        tick_engine(&ls, tick).await;
        let pending = store.stats().await.expect("stats").pending;
        let elapsed = (ls.now() - quiet).to_std().unwrap();
        if elapsed >= least && pending == 0 {
            break;
        }
        assert!(
            elapsed < common::MAX_TAIL,
            "still {pending} pending after quiesce"
        );
        assert!(
            Instant::now() < real,
            "tail: not within the real-time bound"
        );
    }

    // The sweep, once the clock has moved past every pass's start.
    let before = last_passes(&status.snapshot()).expect("every type passed");
    let sweep = control.send(Command::SweepNow);
    tokio::pin!(sweep);
    let answer = loop {
        tokio::select! {
            biased;
            answer = &mut sweep => break answer,
            () = tick_engine(&ls, tick) => {}
        }
        assert!(
            Instant::now() < real,
            "SweepNow: no answer within the real-time bound"
        );
    };
    assert_eq!(answer, Ok(()));
    let swept = |s: &StatusSnapshot| {
        last_passes(s).is_some_and(|now| now.iter().all(|(kind, at)| *at > before[kind]))
            && kinds().iter().all(|kind| s.types[kind].pass.is_none())
    };
    loop {
        tick_engine(&ls, tick).await;
        let pending = store.stats().await.expect("stats").pending;
        if swept(&status.snapshot()) && pending == 0 {
            break;
        }
        assert!(
            Instant::now() < real,
            "the sweep: not within the real-time bound"
        );
    }

    let snapshot = status.snapshot();
    assert_eq!(snapshot.state, RunState::Running);
    assert!(snapshot.errors.is_empty(), "{:?}", snapshot.errors);
    for kind in kinds() {
        let last = snapshot.types[&kind].last_pass.as_ref().expect("passed");
        assert!(last.reason.is_sweep(), "{kind:?}: {:?}", last.reason);
    }
    assert!(
        answers.unavailable.load(Ordering::SeqCst) > 0,
        "no 5xx or reset"
    );
    let comparison = Truth::new(&ls.mock).compare(&target, BEGINNING);
    println!(
        "engine backfill and sweep: {} requests, {} unavailable; {} expected live ({} \
         equal), {} expected deleted",
        answers.requests.load(Ordering::SeqCst),
        answers.unavailable.load(Ordering::SeqCst),
        comparison.expected_live,
        comparison.equal,
        comparison.expected_deleted,
    );
    comparison.assert_converged();

    shut_down(&ls, &control, run, tick).await;
}
