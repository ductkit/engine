//! Tests 14 to 16 and 35 to 46 of the design (section 11, "Failures"): restarts, the
//! backoff, the restart limits, the rules and escalation. The tests of stable starts are in
//! `stability.rs`.

#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Events, Log, Logs, TestError, count, fails_now, idle, restart_delays, slow_stop};
use ductkit_supervisor::{
    Action, Backoff, ChildFailure, ChildSpec, Lifetime, RestartLimit, Severity, ShutdownOrder,
    Stability, Supervisor, SupervisorConfig, SupervisorEvent,
};
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;

const MINUTE: Duration = Duration::from_secs(60);

fn limit(max_restarts: u32) -> SupervisorConfig {
    SupervisorConfig {
        restart_limit: RestartLimit {
            max_restarts,
            stable_after: 10 * MINUTE,
        },
        ..Default::default()
    }
}

/// True if `delay` is between half of `min(max, initial * 2^n)` and that value, with the
/// default backoff.
fn in_backoff(delay: Duration, n: u32) -> bool {
    let full = Duration::from_millis(100)
        .saturating_mul(1 << n.min(20))
        .min(Duration::from_secs(5));
    delay >= full / 2 && delay <= full
}

/// Test 14: a recoverable error restarts the child after the backoff, with `attempt` 1.
#[tokio::test(start_paused = true)]
async fn test_14_recoverable_error_restarts_after_the_backoff() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let starts = Arc::new(Mutex::new(Vec::new()));
    let child = {
        let starts = starts.clone();
        ChildSpec::new("a", Lifetime::UntilCancelled, move |ctx| {
            starts.lock().unwrap().push((ctx.attempt(), Instant::now()));
            async move {
                if ctx.attempt() == 0 {
                    sleep(Duration::from_secs(1)).await;
                    return Err(TestError(Severity::Recoverable));
                }
                ctx.cancelled().await;
                Ok(())
            }
        })
    };
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(10)).await;

    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "failed root/a Error Some(Restart)",
            "restarting root/a 1",
            "started root/a 1",
        ]
    );
    let delay = restart_delays(&events.all().await, "root/a")[0];
    assert!(in_backoff(delay, 0), "{delay:?}");
    let starts = starts.lock().unwrap().clone();
    assert_eq!(starts.len(), 2);
    let waited = starts[1].1 - starts[0].1 - Duration::from_secs(1);
    // The timer of Tokio has a resolution of 1 ms.
    assert!(
        waited >= delay && waited <= delay + Duration::from_millis(1),
        "waited {waited:?}, delay {delay:?}"
    );

    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 15: the backoff doubles for each restart since the last stable start, and stays
/// between half of the value and the value. A run of `stable_after` sets it back.
#[tokio::test(start_paused = true)]
async fn test_15_backoff_doubles_until_a_stable_run() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let config = SupervisorConfig {
        restart_limit: RestartLimit {
            max_restarts: 100,
            stable_after: MINUTE,
        },
        ..Default::default()
    };
    // Starts 0 to 5 fail at once. Start 6 runs for longer than `stable_after`, then fails.
    // Each later start fails at once.
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
        if ctx.attempt() == 6 {
            sleep(MINUTE + Duration::from_secs(1)).await;
        }
        Err::<(), _>(TestError(Severity::Recoverable))
    });
    let run = tokio::spawn(
        Supervisor::root("root", config, events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(3 * MINUTE).await;
    cancel.cancel();
    run.await.unwrap().unwrap();

    let delays = restart_delays(&events.all().await, "root/a");
    assert!(delays.len() > 10, "{} restarts", delays.len());
    for (n, delay) in delays[..6].iter().enumerate() {
        assert!(in_backoff(*delay, n as u32), "restart {n}: {delay:?}");
    }
    // Start 6 fails after a run of `stable_after` with no failure, so restart 6 (after its
    // end) starts the backoff again.
    for (n, delay) in delays[6..].iter().enumerate() {
        assert!(in_backoff(*delay, n as u32), "restart {}: {delay:?}", n + 6);
    }
}

/// Runs two children that fail after `after` at each start, with the default limit and
/// `Stability::OnProgress` (so no start is stable). Returns the lines and the result.
async fn two_failing_children(after: Duration) -> (Vec<String>, ChildFailure) {
    let events = Events::new();
    let failing = |name: &str| {
        ChildSpec::new(name, Lifetime::UntilCancelled, move |_ctx| async move {
            sleep(after).await;
            Err::<(), _>(TestError(Severity::Recoverable))
        })
        .stability(Stability::OnProgress)
    };
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(failing("a"))
        .child(failing("b"))
        .run(CancellationToken::new())
        .await;
    let escalation = result.unwrap_err();
    (events.lines().await, escalation.failure)
}

/// Test 16: the limit of the supervisor counts the restarts of two children together. The
/// sixth restart exceeds the limit, also when the failures are 10 minutes apart.
#[tokio::test(start_paused = true)]
async fn test_16_shared_limit_counts_both_children() {
    for after in [Duration::ZERO, 10 * MINUTE] {
        let (lines, failure) = two_failing_children(after).await;
        let restarts = lines.iter().filter(|l| l.starts_with("restarting")).count();
        let asked = lines
            .iter()
            .filter(|l| l.ends_with("Error Some(Restart)"))
            .count();
        assert_eq!(restarts, 5, "{after:?}: {lines:#?}");
        assert_eq!(asked, 6, "{after:?}: {lines:#?}");
        assert_eq!(
            count(&lines, "failed root/a TooManyRestarts Some(Escalate)")
                + count(&lines, "failed root/b TooManyRestarts Some(Escalate)"),
            1
        );
        assert!(matches!(
            failure,
            ChildFailure::TooManyRestarts { restarts: 5, .. }
        ));
    }
}

/// Test 35: a child with its own limit counts only in its own limit.
#[tokio::test(start_paused = true)]
async fn test_35_own_limit_counts_alone() {
    let events = Events::new();
    // `own` fails 5 times, then runs. Its limit allows 10 restarts.
    let own = ChildSpec::new("own", Lifetime::UntilCancelled, |ctx| async move {
        if ctx.attempt() < 5 {
            return Err(TestError(Severity::Recoverable));
        }
        ctx.cancelled().await;
        Ok(())
    })
    .restart_limit(RestartLimit {
        max_restarts: 10,
        stable_after: 10 * MINUTE,
    });
    // `shared` starts to fail after 10 seconds, when `own` has restarted 5 times.
    let shared = ChildSpec::new("shared", Lifetime::UntilCancelled, |_ctx| async move {
        sleep(Duration::from_secs(10)).await;
        Err::<(), _>(TestError(Severity::Recoverable))
    });
    let result = Supervisor::root("root", limit(2), events.emitter())
        .child(own)
        .child(shared)
        .run(CancellationToken::new())
        .await;

    let escalation = result.unwrap_err();
    assert_eq!(escalation.path.to_string(), "root/shared");
    let lines = events.lines().await;
    assert_eq!(count(&lines, "failed root/own Error Some(Restart)"), 5);
    // The limit of the supervisor allows 2 restarts of `shared`: the restarts of `own` do
    // not use it.
    assert_eq!(count(&lines, "failed root/shared Error Some(Restart)"), 3);
    assert_eq!(
        count(&lines, "failed root/shared TooManyRestarts Some(Escalate)"),
        1
    );

    // A child that exceeds its own limit gets `TooManyRestarts` with that limit.
    let events = Events::new();
    let result = Supervisor::root("root", limit(5), events.emitter())
        .child(
            fails_now("own", Severity::Recoverable).restart_limit(RestartLimit {
                max_restarts: 1,
                stable_after: 10 * MINUTE,
            }),
        )
        .child(idle("other"))
        .run(CancellationToken::new())
        .await;
    let escalation = result.unwrap_err();
    assert!(matches!(
        escalation.failure,
        ChildFailure::TooManyRestarts { restarts: 1, .. }
    ));
}

/// The rule of test 36: `on_too_many` for `TooManyRestarts`, the default rule for the
/// other failures.
fn too_many_rule(on_too_many: Action) -> impl Fn(&ChildFailure) -> Action + Send + Sync {
    move |failure| match failure {
        ChildFailure::TooManyRestarts { .. } => on_too_many,
        other => other.default_action(),
    }
}

/// Test 36, default rule: a restart over the limit sends a second `ChildFailed` with
/// `TooManyRestarts`, and `run` returns `Err` with that failure.
#[tokio::test(start_paused = true)]
async fn test_36_over_the_limit_escalates_by_default() {
    let events = Events::new();
    let result = Supervisor::root("root", limit(2), events.emitter())
        .child(fails_now("a", Severity::Recoverable))
        .run(CancellationToken::new())
        .await;

    let escalation = result.unwrap_err();
    assert_eq!(escalation.path.to_string(), "root/a");
    match &escalation.failure {
        ChildFailure::TooManyRestarts { restarts, last } => {
            assert_eq!(*restarts, 2);
            assert!(matches!(**last, ChildFailure::Error { .. }));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "failed root/a Error Some(Restart)",
            "restarting root/a 1",
            "started root/a 1",
            "failed root/a Error Some(Restart)",
            "restarting root/a 2",
            "started root/a 2",
            "failed root/a Error Some(Restart)",
            "failed root/a TooManyRestarts Some(Escalate)",
            "escalated root root/a",
        ]
    );
}

/// Test 36, `RestartAfter`: the child starts again after the delay. The limit does not
/// count that restart, and the count of the child becomes 0.
#[tokio::test(start_paused = true)]
async fn test_36_over_the_limit_with_restart_after() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let cool_down = Action::RestartAfter(MINUTE);
    let run = tokio::spawn(
        Supervisor::root("root", limit(2), events.emitter())
            .child(fails_now("a", Severity::Recoverable).on_failure(too_many_rule(cool_down)))
            .run(cancel.clone()),
    );
    sleep(MINUTE + Duration::from_secs(30)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();

    let all = events.all().await;
    let lines: Vec<String> = all.iter().map(common::describe).collect();
    assert_eq!(
        lines,
        [
            "started root/a 0",
            "failed root/a Error Some(Restart)",
            "restarting root/a 1",
            "started root/a 1",
            "failed root/a Error Some(Restart)",
            "restarting root/a 2",
            "started root/a 2",
            "failed root/a Error Some(Restart)",
            "failed root/a TooManyRestarts Some(RestartAfter(60s))",
            "restarting root/a 3",
            "started root/a 3",
            // The count is 0 again: two more restarts with the backoff.
            "failed root/a Error Some(Restart)",
            "restarting root/a 4",
            "started root/a 4",
            "failed root/a Error Some(Restart)",
            "restarting root/a 5",
            "started root/a 5",
            "failed root/a Error Some(Restart)",
            "failed root/a TooManyRestarts Some(RestartAfter(60s))",
            "restarting root/a 6",
            "stopped root/a",
        ]
    );
    let delays = restart_delays(&all, "root/a");
    assert_eq!(delays[2], MINUTE);
    // A cool-down is a restart: it adds 1 to the backoff count, and does not set it back
    // (design section 6.2).
    assert!(in_backoff(delays[3], 3), "{:?}", delays[3]);
}

/// Test 36, `Restart` from the rule over the limit: the supervisor escalates and logs a
/// warning.
#[tokio::test(start_paused = true)]
async fn test_36_restart_over_the_limit_escalates_with_a_warning() {
    let (logs, _guard) = Logs::capture();
    let events = Events::new();
    let result = Supervisor::root("root", limit(1), events.emitter())
        .child(fails_now("a", Severity::Recoverable).on_failure(too_many_rule(Action::Restart)))
        .run(CancellationToken::new())
        .await;

    let escalation = result.unwrap_err();
    assert!(matches!(
        escalation.failure,
        ChildFailure::TooManyRestarts { .. }
    ));
    let lines = events.lines().await;
    assert_eq!(
        lines[lines.len() - 2..],
        [
            "failed root/a TooManyRestarts Some(Escalate)",
            "escalated root root/a"
        ]
    );
    let text = logs.text();
    assert!(
        text.contains("WARN") && text.contains("TooManyRestarts"),
        "{text}"
    );
}

/// Test 36, `RestartAfter(Duration::ZERO)` waits at least `backoff.initial`.
#[tokio::test(start_paused = true)]
async fn test_36_restart_after_zero_waits_the_initial_backoff() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let config = SupervisorConfig {
        backoff: Backoff {
            initial: Duration::from_secs(2),
            max: Duration::from_secs(5),
        },
        ..Default::default()
    };
    let starts = Arc::new(Mutex::new(Vec::new()));
    let child = {
        let starts = starts.clone();
        ChildSpec::new("a", Lifetime::UntilCancelled, move |_ctx| {
            starts.lock().unwrap().push(Instant::now());
            async { Err::<(), _>(TestError(Severity::Recoverable)) }
        })
        .on_failure(|_| Action::RestartAfter(Duration::ZERO))
    };
    let run = tokio::spawn(
        Supervisor::root("root", config, events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(5)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();

    let delays = restart_delays(&events.all().await, "root/a");
    assert_eq!(delays, [Duration::from_secs(2); 3]);
    let starts = starts.lock().unwrap().clone();
    assert_eq!(starts.len(), 3);
    assert_eq!(starts[1] - starts[0], Duration::from_secs(2));
}

/// Test 37: a fatal error escalates. The other children stop in the shutdown order, then
/// `run` returns `Err` with the path of the child. `Escalated` comes last.
#[tokio::test(start_paused = true)]
async fn test_37_fatal_error_escalates() {
    let events = Events::new();
    let log = Log::new();
    let fatal = ChildSpec::new("fatal", Lifetime::UntilCancelled, |_ctx| async {
        sleep(Duration::from_secs(1)).await;
        Err::<(), _>(TestError(Severity::Fatal))
    });
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(slow_stop("a", Duration::from_secs(1), &log))
        .child(slow_stop("b", Duration::from_secs(1), &log))
        .child(fatal)
        .run(CancellationToken::new())
        .await;

    let escalation = result.unwrap_err();
    assert_eq!(escalation.path.to_string(), "root/fatal");
    assert!(matches!(
        escalation.failure,
        ChildFailure::Error {
            severity: Severity::Fatal,
            ..
        }
    ));
    assert_eq!(
        log.lines(),
        [
            "cancel b @ 1000",
            "end b @ 2000",
            "cancel a @ 2000",
            "end a @ 3000"
        ]
    );
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "started root/b 0",
            "started root/fatal 0",
            "failed root/fatal Error Some(Escalate)",
            "stopped root/b",
            "stopped root/a",
            "escalated root root/fatal",
        ]
    );
}

/// Test 38: a panic in the future escalates by default, with the message.
#[tokio::test(start_paused = true)]
async fn test_38_panic_in_the_future_escalates() {
    let events = Events::new();
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |_ctx| async {
        sleep(Duration::from_secs(1)).await;
        if true {
            panic!("index out of bounds");
        }
        Ok::<(), Infallible>(())
    });
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(child)
        .child(idle("b"))
        .run(CancellationToken::new())
        .await;

    let escalation = result.unwrap_err();
    assert_eq!(escalation.path.to_string(), "root/a");
    match &escalation.failure {
        ChildFailure::Panicked { message } => assert_eq!(message, "index out of bounds"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        escalation.to_string(),
        "root/a: panicked: index out of bounds"
    );
    assert!(
        events
            .lines()
            .await
            .contains(&"failed root/a Panicked Some(Escalate)".to_string())
    );
}

/// Test 39: a panic in the function of the spec, before it returns its future, is a panic of
/// the child, not of `run`.
#[tokio::test(start_paused = true)]
async fn test_39_panic_in_the_function_is_a_panic_of_the_child() {
    let events = Events::new();
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |_ctx| {
        if true {
            panic!("no future");
        }
        async { Ok::<(), Infallible>(()) }
    });
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(child)
        .run(CancellationToken::new())
        .await;

    let escalation = result.unwrap_err();
    match &escalation.failure {
        ChildFailure::Panicked { message } => assert_eq!(message, "no future"),
        other => panic!("{other:?}"),
    }
}

/// Test 40: a child with `Lifetime::UntilCancelled` that returns `Ok` before its cancel
/// restarts with `ChildFailure::ExitedEarly`.
#[tokio::test(start_paused = true)]
async fn test_40_early_ok_restarts() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
        if ctx.attempt() > 0 {
            ctx.cancelled().await;
        }
        Ok::<(), Infallible>(())
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(1)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();

    let all = events.all().await;
    assert!(matches!(
        &all[1],
        SupervisorEvent::ChildFailed { failure, action: Some(Action::Restart), .. }
            if failure.kind == ductkit_supervisor::FailureKind::ExitedEarly
    ));
    assert_eq!(
        all.iter().map(common::describe).collect::<Vec<_>>(),
        [
            "started root/a 0",
            "failed root/a ExitedEarly Some(Restart)",
            "restarting root/a 1",
            "started root/a 1",
            "stopped root/a",
        ]
    );
}

/// Test 41: a child with `Lifetime::UntilDone` that returns `Ok` is done, does not start
/// again, and the other children continue.
#[tokio::test(start_paused = true)]
async fn test_41_done_child_does_not_start_again() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let done = ChildSpec::new("done", Lifetime::UntilDone, |_ctx| async {
        sleep(Duration::from_secs(1)).await;
        Ok::<(), Infallible>(())
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(done)
            .child(idle("other"))
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(3600)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    // `other` also becomes stable after 10 minutes, which this test does not check.
    let lines: Vec<String> = events
        .lines()
        .await
        .into_iter()
        .filter(|line| !line.starts_with("stable"))
        .collect();
    assert_eq!(
        lines,
        [
            "started root/done 0",
            "started root/other 0",
            "done root/done",
            "stopped root/other"
        ]
    );
}

/// An error type that a rule recognizes with `downcast_ref`.
#[derive(Debug)]
struct Special;

impl std::fmt::Display for Special {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("special")
    }
}

impl std::error::Error for Special {}

impl ductkit_supervisor::Classify for Special {
    fn severity(&self) -> Severity {
        Severity::Fatal
    }
}

/// Test 42: a rule can turn a fatal error into `RestartAfter`, and a recoverable error into
/// `Escalate`. It can read the type of the error. The default rule never gives
/// `RestartAfter`.
#[tokio::test(start_paused = true)]
async fn test_42_rules() {
    // A fatal error of the type `Special` gets a cool-down.
    let events = Events::new();
    let cancel = CancellationToken::new();
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
        if ctx.attempt() == 0 {
            return Err(Special);
        }
        ctx.cancelled().await;
        Ok(())
    })
    .on_failure(|failure| match failure {
        ChildFailure::Error { error, .. } if error.downcast_ref::<Special>().is_some() => {
            Action::RestartAfter(MINUTE)
        }
        other => other.default_action(),
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(2 * MINUTE).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "failed root/a Error Some(RestartAfter(60s))",
            "restarting root/a 1",
            "started root/a 1",
            "stopped root/a",
        ]
    );

    // A recoverable error escalates.
    let events = Events::new();
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(fails_now("a", Severity::Recoverable).on_failure(|_| Action::Escalate))
        .run(CancellationToken::new())
        .await;
    assert_eq!(result.unwrap_err().path.to_string(), "root/a");
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "failed root/a Error Some(Escalate)",
            "escalated root root/a"
        ]
    );

    // The default rule never gives `RestartAfter`.
    let error = |severity| ChildFailure::Error {
        severity,
        error: Arc::new(TestError(severity)),
    };
    let failures = [
        error(Severity::Recoverable),
        error(Severity::Fatal),
        ChildFailure::Panicked {
            message: "x".to_string(),
        },
        ChildFailure::ExitedEarly,
        ChildFailure::TooManyRestarts {
            restarts: 5,
            last: Box::new(ChildFailure::ExitedEarly),
        },
    ];
    let actions: Vec<Action> = failures.iter().map(ChildFailure::default_action).collect();
    assert_eq!(
        actions,
        [
            Action::Restart,
            Action::Escalate,
            Action::Escalate,
            Action::Restart,
            Action::Escalate
        ]
    );
}

/// Test 43: a failure during the shutdown does not change the result, sends `ChildFailed`
/// with `action: None`, and does not restart the child.
#[tokio::test(start_paused = true)]
async fn test_43_failure_during_the_shutdown() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
        ctx.cancelled().await;
        Err::<(), _>(TestError(Severity::Fatal))
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .child(idle("b"))
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(1)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    sleep(Duration::from_secs(10)).await;
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "started root/b 0",
            "stopped root/b",
            "failed root/a Error None",
        ]
    );
}

/// Test 44: a cancel during the backoff of a restart does not start the child. The
/// supervisor sends `ChildStopped` for it.
#[tokio::test(start_paused = true)]
async fn test_44_cancel_during_the_backoff() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let config = SupervisorConfig {
        backoff: Backoff {
            initial: Duration::from_secs(10),
            max: Duration::from_secs(10),
        },
        ..Default::default()
    };
    let run = tokio::spawn(
        Supervisor::root("root", config, events.emitter())
            .child(fails_now("a", Severity::Recoverable))
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(1)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    sleep(Duration::from_secs(60)).await;
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "failed root/a Error Some(Restart)",
            "restarting root/a 1",
            "stopped root/a",
        ]
    );
}

/// Test 45: when a cancel and a failure are both ready in the same poll, the result is
/// `Ok(())`. A cancel during the shutdown of an escalation keeps the `Err`.
#[tokio::test(start_paused = true)]
async fn test_45_cancel_wins_and_does_not_hide_an_escalation() {
    // The child cancels the supervisor and fails in the same poll.
    let events = Events::new();
    let cancel = CancellationToken::new();
    let child = {
        let cancel = cancel.clone();
        ChildSpec::new("a", Lifetime::UntilCancelled, move |_ctx| {
            let cancel = cancel.clone();
            async move {
                cancel.cancel();
                Err::<(), _>(TestError(Severity::Fatal))
            }
        })
    };
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(child)
        .run(cancel.clone())
        .await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        events.lines().await,
        ["started root/a 0", "failed root/a Error None"]
    );

    // The cancel comes while the supervisor stops its children after an escalation.
    let events = Events::new();
    let log = Log::new();
    let cancel = CancellationToken::new();
    let fatal = ChildSpec::new("fatal", Lifetime::UntilCancelled, |_ctx| async {
        sleep(Duration::from_secs(1)).await;
        Err::<(), _>(TestError(Severity::Fatal))
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(slow_stop("slow", Duration::from_secs(5), &log))
            .child(fatal)
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(2)).await;
    cancel.cancel();
    let escalation = run.await.unwrap().unwrap_err();
    assert_eq!(escalation.path.to_string(), "root/fatal");
    assert_eq!(
        events.lines().await,
        [
            "started root/slow 0",
            "started root/fatal 0",
            "failed root/fatal Error Some(Escalate)",
            "stopped root/slow",
            "escalated root root/fatal",
        ]
    );
}

/// Test 46: `ChildSpec::new` panics on an empty name.
#[test]
#[should_panic(expected = "must not be empty")]
fn test_46_spec_with_an_empty_name() {
    let _ = idle("");
}

/// Test 46: `ChildSpec::new` panics on a name with `/`.
#[test]
#[should_panic(expected = "must not contain '/'")]
fn test_46_spec_with_a_slash() {
    let _ = idle("a/b");
}

/// Test 46: `Supervisor::root` panics on an empty name.
#[tokio::test]
#[should_panic(expected = "must not be empty")]
async fn test_46_root_with_an_empty_name() {
    let _ = Supervisor::root("", SupervisorConfig::default(), Events::new().emitter());
}

/// Test 46: `Supervisor::root` panics on a name with `/`.
#[tokio::test]
#[should_panic(expected = "must not contain '/'")]
async fn test_46_root_with_a_slash() {
    let _ = Supervisor::root("a/b", SupervisorConfig::default(), Events::new().emitter());
}

/// Test 46: `child` panics on a name that a child of the supervisor already has.
#[tokio::test]
#[should_panic(expected = "already has a child with the name")]
async fn test_46_duplicate_child_name() {
    let _ = Supervisor::root("root", SupervisorConfig::default(), Events::new().emitter())
        .child(idle("a"))
        .child(idle("a"));
}

/// The default order of test 37 is `Reverse`; this checks that the order of the config is
/// used for an escalation too.
#[tokio::test(start_paused = true)]
async fn test_37_escalation_uses_the_order_of_the_config() {
    let events = Events::new();
    let log = Log::new();
    let config = SupervisorConfig {
        shutdown_order: Some(ShutdownOrder::Parallel),
        ..Default::default()
    };
    let result = Supervisor::root("root", config, events.emitter())
        .child(slow_stop("a", Duration::from_secs(1), &log))
        .child(slow_stop("b", Duration::from_secs(2), &log))
        .child(fails_now("fatal", Severity::Fatal))
        .run(CancellationToken::new())
        .await;
    assert!(result.is_err());
    assert_eq!(
        log.lines(),
        [
            "cancel a @ 0",
            "cancel b @ 0",
            "end a @ 1000",
            "end b @ 2000"
        ]
    );
}

/// Review finding: a done child leaves the shared count. `a` restarts 4 times, then it is
/// done. `b` can then restart 5 times before `TooManyRestarts`.
#[tokio::test(start_paused = true)]
async fn done_child_leaves_the_shared_count() {
    let events = Events::new();
    let a = ChildSpec::new("a", Lifetime::UntilDone, |ctx| async move {
        if ctx.attempt() < 4 {
            return Err(TestError(Severity::Recoverable));
        }
        Ok(())
    });
    // `b` fails after 1 minute at each start, when `a` is done.
    let b = ChildSpec::new("b", Lifetime::UntilCancelled, |_ctx| async {
        sleep(MINUTE).await;
        Err::<(), _>(TestError(Severity::Recoverable))
    })
    .stability(Stability::OnProgress);
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(a)
        .child(b)
        .run(CancellationToken::new())
        .await;

    assert_eq!(result.unwrap_err().path.to_string(), "root/b");
    let lines = events.lines().await;
    assert_eq!(count(&lines, "done root/a"), 1);
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.starts_with("restarting root/b"))
            .count(),
        5,
        "{lines:#?}"
    );
}

/// Review finding: a very large `stable_after`, `RestartAfter` delay or `shutdown_timeout`
/// does not overflow.
#[tokio::test(start_paused = true)]
async fn durations_that_do_not_fit_do_not_panic() {
    // `stable_after`: the start never becomes stable by its run time.
    let events = Events::new();
    let cancel = CancellationToken::new();
    let config = SupervisorConfig {
        restart_limit: RestartLimit {
            max_restarts: 5,
            stable_after: Duration::MAX,
        },
        ..Default::default()
    };
    let run = tokio::spawn(
        Supervisor::root("root", config, events.emitter())
            .child(idle("a"))
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(3600)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(events.lines().await, ["started root/a 0", "stopped root/a"]);

    // `RestartAfter`: the child waits, and a cancel drops the restart.
    let events = Events::new();
    let cancel = CancellationToken::new();
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(
                fails_now("a", Severity::Recoverable)
                    .on_failure(|_| Action::RestartAfter(Duration::MAX)),
            )
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(3600)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "failed root/a Error Some(RestartAfter(18446744073709551615.999999999s))",
            "restarting root/a 1",
            "stopped root/a",
        ]
    );

    // `shutdown_timeout`: the child stops on its own after its cancel.
    let events = Events::new();
    let log = Log::new();
    let cancel = CancellationToken::new();
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(slow_stop("a", Duration::from_secs(1), &log).shutdown_timeout(Duration::MAX))
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(1)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(events.lines().await, ["started root/a 0", "stopped root/a"]);
}
