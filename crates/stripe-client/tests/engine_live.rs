//! The stage 3b live path end to end against the Stripe mock: the lease keeper, the v1
//! poller and the notification worker on a SQLite store, the HTTP client behind the
//! throttle, and core's in-memory target, all on the mock's virtual clock with the
//! mock's faults on. The target is compared with the mock's truth log.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ductkit_core::engine::RunState;
use ductkit_core::fakes::MemoryTarget;
use ductkit_core::{Command, EntityKey, EntityType, NotificationSource, Seq};
use ductkit_store_sqlite::{SqliteStore, StoreOptions};
use ductkit_stripe_mock::{Action, CustomerUpdate, NewCustomer};

mod common;

use common::{
    Answers, BEGINNING, Counted, Harness, Lockstep, MAX_TAIL, Outcome, SETTLE_AGE, STEP, STORM,
    STORM_EVERY, Scenario, Truth, Worked, assert_lag_within_settle_age, engine, http, kinds,
    platform, row_of, shut_down, tick_engine, until,
};

/// One instance through the scenario: generation for `run`, then the tail.
async fn single(scenario: Scenario) -> (Harness, Outcome) {
    let mut h = Harness::new(scenario).await;
    let mut node = h.node("a", false);
    h.start(&mut node).await;
    let run = h.scenario.run;
    h.generate(&mut node, run).await;
    let stats = h.settle(&mut node).await;
    let outcome = h.outcome(stats);
    (h, outcome)
}

fn assert_no_regression(outcome: &Outcome) {
    assert!(
        outcome.regressions.is_empty(),
        "{} rows regressed: {:#?}",
        outcome.regressions.len(),
        outcome.regressions
    );
}

#[tokio::test]
async fn the_target_matches_the_truth_after_quiesce() {
    let (h, outcome) = single(Scenario::faulty("matches the truth")).await;
    h.assert_faults_seen();
    outcome.comparison.assert_holds();
    assert!(outcome.comparison.expected_live > 0);
    assert_eq!(outcome.stats.parked, 0, "something was parked");
}

#[tokio::test]
async fn rows_never_regress_without_stale_reads() {
    let (h, outcome) = single(Scenario::faulty("never regress")).await;
    h.assert_faults_seen();
    assert!(h.rows.rows_seen() > 0);
    assert_no_regression(&outcome);
}

#[tokio::test]
async fn the_refetch_wait_covers_stale_reads() {
    let scenario = Scenario {
        stale_read: Some((0.3, "2s")),
        refetch_wait: Duration::from_secs(5),
        ..Scenario::faulty("refetch wait")
    };
    let (h, outcome) = single(scenario.clone()).await;
    assert_no_regression(&outcome);
    outcome.comparison.assert_holds();
    println!("refetch wait: {} stale reads", stale_reads(&h));

    // The same faults without the wait: retrieves do come back stale, so the run above
    // was exposed to them.
    let unwaited = Scenario {
        refetch_wait: Duration::ZERO,
        run: Duration::from_secs(3600),
        ..scenario
    };
    let (h, _) = single(unwaited).await;
    let stale = stale_reads(&h);
    println!("no refetch wait: {stale} stale reads");
    assert!(stale > 0, "no retrieve was stale; the fault is off");
}

/// How many of the run's retrieves returned a state older than the truth's at the time.
fn stale_reads(h: &Harness) -> usize {
    let truth = Truth::new(&h.ls.mock);
    truth.stale_reads(&h.answers.retrieved.lock().unwrap())
}

/// Stale reads up to 5 s with no refetch wait, compared 30 s after quiesce.
fn stale_writes(confirm_refetch_after: Option<Duration>) -> Scenario {
    Scenario {
        seed: 3,
        stale_read: Some((0.3, "5s")),
        storms: false,
        refetch_wait: Duration::ZERO,
        confirm_refetch_after,
        // Short enough to finish inside the tail.
        delete_recheck_after: Duration::from_secs(10),
        run: Duration::from_secs(3600),
        tail: Some(Duration::from_secs(30)),
        // A required observer that failed after the write would skip the confirm.
        observer: None,
        ..Scenario::faulty("stale writes")
    }
}

#[tokio::test]
async fn a_confirming_refetch_repairs_a_stale_write() {
    let (_, outcome) = single(stale_writes(Some(Duration::from_secs(10)))).await;
    outcome.comparison.assert_holds();

    // The same seed without the confirming refetch leaves a row behind: the test bites.
    let (_, unconfirmed) = single(stale_writes(None)).await;
    assert!(
        !unconfirmed.comparison.behind.is_empty(),
        "without the confirming refetch no row was left behind; pick another seed"
    );
}

#[tokio::test]
async fn a_killed_holder_is_repeated_by_the_next() {
    let scenario = Scenario {
        storms: false,
        run: Duration::from_secs(1800),
        ..Scenario::faulty("killed holder")
    };
    let mut h = Harness::new(scenario).await;
    let mut a = h.node("a", true);
    h.start(&mut a).await;
    h.generate(&mut a, h.scenario.run).await;
    // Everything so far settled, and generation off, so that nothing changes between
    // A's fetches and B's.
    h.settle(&mut a).await;

    // Fresh work: customers with a subscription (items) and an invoice (lines).
    for i in 0..3 {
        let customer =
            h.ls.mock
                .create_customer(NewCustomer {
                    email: Some(format!("killed{i}@example.com")),
                    ..NewCustomer::default()
                })
                .expect("customer");
        h.ls.mock
            .run_action(Action::StartSubscription {
                customer: Some(customer.clone()),
                prices: None,
            })
            .expect("subscription");
        h.ls.mock
            .run_action(Action::OneOffInvoice {
                customer: Some(customer),
                outcome: None,
            })
            .expect("invoice");
    }

    // A applies a unit and dies at its ack.
    a.hang.as_ref().unwrap().armed.store(true, Ordering::SeqCst);
    let mut killed = false;
    for _ in 0..12 {
        if matches!(h.step(&mut a).await, Worked::Killed) {
            killed = true;
            break;
        }
    }
    assert!(killed, "no unit reached its ack");
    let caught = a.hang.as_ref().unwrap().caught.lock().unwrap().clone();
    let seqs: BTreeSet<Seq> = caught.iter().map(|(_, s)| *s).collect();
    let by_a = a.written_ids(&seqs);
    assert!(!by_a.is_empty(), "the killed unit wrote nothing");
    // Dropped without releasing its lease.
    drop(a);

    // B waits out A's lease and takes over on the same store.
    let mut b = h.node("b", false);
    h.wait_for_lease(&mut b).await;
    // B repeats A's unit before polling anything new.
    for _ in 0..20 {
        h.work(&mut b).await;
        if h.observe().await.pending == 0 {
            break;
        }
        h.ls.advance(STEP).await;
        b.keeper.tick(&h.settings.lease).await;
    }
    assert_eq!(b.written_ids(&seqs), by_a, "B's events for A's unit");

    h.ls.mock.resume_generation();
    h.generate(&mut b, Duration::from_secs(1800)).await;
    let stats = h.settle(&mut b).await;
    let outcome = h.outcome(stats);
    outcome.comparison.assert_holds();
    assert_eq!(outcome.stats.parked, 0);
}

#[tokio::test]
async fn the_engine_runs_end_to_end() {
    let ls = Arc::new(
        Lockstep::start(
            r#"
seed = 5
[events]
visibility_lag = { distribution = "lognormal", median_ms = 500, p99_ms = 3000 }
"#,
        )
        .await,
    );
    let settings = common::settings(&kinds(), SETTLE_AGE);
    let store = Arc::new(
        SqliteStore::open_in_memory(ls.clock(), StoreOptions::default()).expect("store opens"),
    );
    let target = MemoryTarget::new(ls.clock.clone());
    for mapping in settings.mappings.values() {
        target.create_table(mapping);
    }
    let (engine, control) = engine(&ls, settings, store.clone(), &target, http(&ls.mock));
    let status = engine.status();
    let run = tokio::spawn(engine.run(std::future::pending()));
    let pumping = Arc::new(AtomicBool::new(true));
    let max_pending = Arc::new(AtomicU64::new(0));
    let pump = tokio::spawn({
        let (ls, pumping, store, max_pending) = (
            ls.clone(),
            pumping.clone(),
            store.clone(),
            max_pending.clone(),
        );
        async move {
            while pumping.load(Ordering::SeqCst) {
                ls.advance(Duration::from_millis(250)).await;
                let pending = store.stats().await.expect("stats").pending;
                max_pending.fetch_max(pending, Ordering::SeqCst);
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(60);
    let id = ls
        .mock
        .create_customer(NewCustomer {
            email: Some("first@example.com".into()),
            ..NewCustomer::default()
        })
        .expect("customer");
    let key = EntityKey {
        account: platform(),
        kind: EntityType::Customer,
        id: id.clone(),
    };
    let email = |target: &MemoryTarget| {
        row_of(target, &key).map(|r| r.snapshot["email"].as_str().unwrap_or_default().to_owned())
    };
    until("the row", deadline, || email(&target).is_some()).await;
    assert_eq!(status.snapshot().state, RunState::Running);

    ls.mock
        .update_customer(
            &id,
            CustomerUpdate::SetEmail(Some("second@example.com".into())),
        )
        .expect("update");
    until("the update", deadline, || {
        email(&target).as_deref() == Some("second@example.com")
    })
    .await;

    ls.mock.delete_customer(&id).expect("delete");
    until("the delete", deadline, || {
        row_of(&target, &key).is_some_and(|r| r.deleted_at.is_some())
    })
    .await;
    assert_eq!(status.snapshot().state, RunState::Running);

    let left = deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(left, control.send(Command::Shutdown))
        .await
        .expect("the shutdown is answered in time")
        .expect("the shutdown is accepted");
    let left = deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(left, run)
        .await
        .expect("run ends in time")
        .expect("run does not panic");
    pumping.store(false, Ordering::SeqCst);
    pump.await.expect("the pump does not panic");
    println!(
        "engine run: largest stats().pending {}",
        max_pending.load(Ordering::SeqCst)
    );
}

/// `Engine::run` against the mock with faults on (5xx, resets and 429 storms, the
/// faulty runs' config): half an hour of simulated generation, quiesce, then on until
/// nothing is pending. The engine never halts, and the target matches the truth. The
/// restart threshold is the default.
#[tokio::test]
async fn the_engine_rides_out_faults_end_to_end() {
    let scenario = Scenario {
        run: Duration::from_secs(1800),
        ..Scenario::faulty("engine run with faults")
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
    let real = Instant::now() + Duration::from_secs(120);

    let cursor = || status.snapshot().polling.v1.and_then(|p| p.cursor);
    until("the first poll", real, || cursor().is_some()).await;

    let tick = Duration::from_millis(250);
    let mut ticks = 0u64;
    let end = ls.now() + chrono::TimeDelta::from_std(scenario.run).unwrap();
    while ls.now() < end {
        tick_engine(&ls, tick).await;
        ticks += 1;
        if ticks.is_multiple_of(STORM_EVERY * 4) {
            ls.mock.force_rate_limit(STORM);
        }
        assert!(
            Instant::now() < real,
            "generation: not within the real-time bound"
        );
    }

    ls.mock.quiesce().await.expect("quiesce");
    let lag = assert_lag_within_settle_age(&ls.mock, SETTLE_AGE);
    let s = &settings.schedule;
    let least = SETTLE_AGE + lag + s.delete_recheck_after + s.refetch_wait + STEP;
    let quiet = ls.now();
    let mut max_pending = 0;
    loop {
        tick_engine(&ls, tick).await;
        let pending = store.stats().await.expect("stats").pending;
        max_pending = max_pending.max(pending);
        let elapsed = (ls.now() - quiet).to_std().unwrap();
        if elapsed >= least && pending == 0 {
            break;
        }
        assert!(elapsed < MAX_TAIL, "still {pending} pending after quiesce");
        assert!(
            Instant::now() < real,
            "tail: not within the real-time bound"
        );
    }

    let snapshot = status.snapshot();
    assert_eq!(snapshot.state, RunState::Running);
    assert!(snapshot.errors.is_empty(), "{:?}", snapshot.errors);
    assert!(
        answers.unavailable.load(Ordering::SeqCst) > 0,
        "no 5xx or reset"
    );
    assert!(answers.rate_limited.load(Ordering::SeqCst) > 0, "no 429");
    // The engine backfills at start: every announced object is expected.
    let comparison = Truth::new(&ls.mock).compare(&target, BEGINNING);
    println!(
        "engine run with faults: {} requests, {} rate limited, {} unavailable; {} \
         expected live ({} equal, {} silently behind), {} expected deleted; largest \
         pending after quiesce {max_pending}; {:?} real",
        answers.requests.load(Ordering::SeqCst),
        answers.rate_limited.load(Ordering::SeqCst),
        answers.unavailable.load(Ordering::SeqCst),
        comparison.expected_live,
        comparison.equal,
        comparison.silently_behind,
        comparison.expected_deleted,
        Instant::now() + Duration::from_secs(120) - real,
    );
    comparison.assert_holds();
    assert!(comparison.expected_live > 0);

    shut_down(&ls, &control, run, tick).await;
}
