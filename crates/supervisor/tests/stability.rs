//! Tests 17 to 34 of the design (section 11, "Failures"): stable starts, `progress`, the
//! count of the restart limit, and the stability of a nested supervisor.
//!
//! The parts of tests 19, 21 and 31 for a `DynamicSupervisor`, and test 24, are here too.

#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{
    Events, TestError, count, dynamic, fails_now, idle, idle_template, key_set, nested, progresses,
    restart_delays,
};
use ductkit_supervisor::{
    Action, ChildFailure, ChildSpec, ChildTemplate, KeySet, Lifetime, RestartLimit, Severity,
    Stability, Supervisor, SupervisorConfig, SupervisorEvent,
};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

fn limit(max_restarts: u32, stable_after: Duration) -> SupervisorConfig {
    SupervisorConfig {
        restart_limit: RestartLimit {
            max_restarts,
            stable_after,
        },
        ..Default::default()
    }
}

/// Test 17: with `Stability::AfterRun`, a run of `stable_after` with no failure sends
/// `ChildStable` one time, and the count becomes 0: five more restarts are allowed.
#[tokio::test(start_paused = true)]
async fn test_17_after_run_makes_a_start_stable() {
    let events = Events::new();
    // Starts 0 to 4 fail at once. Start 5 runs for 11 minutes, calls `progress`, and fails.
    // Each later start fails at once.
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
        if ctx.attempt() == 5 {
            sleep(11 * MINUTE).await;
            ctx.progress();
            sleep(SECOND).await;
        }
        Err::<(), _>(TestError(Severity::Recoverable))
    });
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(child)
        .run(CancellationToken::new())
        .await;

    assert!(result.is_err());
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stable root/a"), 1);
    let stable = lines.iter().position(|l| l == "stable root/a").unwrap();
    assert_eq!(lines[stable - 1], "started root/a 5");
    // Five restarts before the stable start, then five more and one that exceeds the limit.
    assert_eq!(
        count(&lines[..stable], "failed root/a Error Some(Restart)"),
        5
    );
    assert_eq!(
        count(&lines[stable..], "failed root/a Error Some(Restart)"),
        6
    );
    assert_eq!(
        count(&lines, "failed root/a TooManyRestarts Some(Escalate)"),
        1
    );
}

/// Test 18: with `Stability::OnProgress`, the run time has no effect. The first call of
/// `progress` makes the start stable, and later calls send no event. With
/// `Stability::AfterRun`, a call of `progress` before `stable_after` also makes the start
/// stable.
#[tokio::test(start_paused = true)]
async fn test_18_progress_makes_a_start_stable() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let child = |name: &str| {
        ChildSpec::new(name, Lifetime::UntilCancelled, |ctx| async move {
            sleep(20 * MINUTE).await;
            ctx.progress();
            ctx.progress();
            sleep(MINUTE).await;
            ctx.progress();
            ctx.cancelled().await;
            Ok::<(), Infallible>(())
        })
    };
    let early = ChildSpec::new("early", Lifetime::UntilCancelled, |ctx| async move {
        sleep(MINUTE).await;
        ctx.progress();
        ctx.cancelled().await;
        Ok::<(), Infallible>(())
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child("on-progress").stability(Stability::OnProgress))
            .child(early)
            .run(cancel.clone()),
    );

    sleep(MINUTE + SECOND).await;
    assert_eq!(
        events.lines().await[2..],
        ["stable root/early"],
        "progress before stable_after"
    );
    sleep(19 * MINUTE - 2 * SECOND).await;
    assert_eq!(
        events.lines().await.len(),
        3,
        "no stable start after 20 minutes"
    );
    sleep(2 * SECOND).await;
    assert_eq!(events.lines().await[3..], ["stable root/on-progress"]);
    sleep(10 * MINUTE).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stable root/on-progress"), 1);
    assert_eq!(count(&lines, "stable root/early"), 1);
}

/// Test 19: a nested supervisor with one child that always fails and one stable child is
/// never stable. Its parent escalates at the sixth failure of the nested supervisor.
#[tokio::test(start_paused = true)]
async fn test_19_nested_supervisor_with_a_failing_child_is_not_stable() {
    let events = Events::new();
    let emitter = events.emitter();
    let group = nested("n", SupervisorConfig::default(), emitter.clone(), |_| {
        vec![progresses("good"), fails_now("bad", Severity::Recoverable)]
    });
    let result = Supervisor::root("root", SupervisorConfig::default(), emitter)
        .child(group)
        .run(CancellationToken::new())
        .await;

    let escalation = result.unwrap_err();
    assert_eq!(escalation.path.to_string(), "root/n");
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stable root/n"), 0, "{lines:#?}");
    assert!(count(&lines, "stable root/n/good") > 0);
    assert_eq!(count(&lines, "failed root/n Error Some(Restart)"), 6);
    assert_eq!(
        count(&lines, "failed root/n TooManyRestarts Some(Escalate)"),
        1
    );
}

/// Test 19: a done child does not keep a nested supervisor unstable.
#[tokio::test(start_paused = true)]
async fn test_19_done_child_does_not_keep_it_unstable() {
    let events = Events::new();
    let emitter = events.emitter();
    let cancel = CancellationToken::new();
    let done = || {
        ChildSpec::new("done", Lifetime::UntilDone, |_ctx| async {
            sleep(SECOND).await;
            Ok::<(), Infallible>(())
        })
    };
    let group = nested(
        "n",
        SupervisorConfig::default(),
        emitter.clone(),
        move |_| vec![progresses("good"), done()],
    );
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), emitter)
            .child(group)
            .run(cancel.clone()),
    );
    sleep(SECOND / 2).await;
    assert_eq!(count(&events.lines().await, "stable root/n"), 0);
    sleep(SECOND).await;
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stable root/n"), 1, "{lines:#?}");
    let done_at = lines.iter().position(|l| l == "done root/n/done").unwrap();
    let stable_at = lines.iter().position(|l| l == "stable root/n").unwrap();
    assert!(done_at < stable_at);
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 19: the parent gets `ChildStable` at once for a nested `Supervisor` with no
/// children.
#[tokio::test(start_paused = true)]
async fn test_19_empty_nested_supervisor_is_stable_at_once() {
    let events = Events::new();
    let emitter = events.emitter();
    let cancel = CancellationToken::new();
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), emitter.clone())
            .child(nested("n", SupervisorConfig::default(), emitter, |_| {
                Vec::new()
            }))
            .run(cancel.clone()),
    );
    tokio::task::yield_now().await;
    sleep(Duration::from_millis(1)).await;
    assert_eq!(events.lines().await, ["started root/n 0", "stable root/n"]);
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 20: a nested supervisor that escalates sends no `ChildStable`, also when its last
/// child ends during its shutdown. Its parent escalates at the sixth failure.
#[tokio::test(start_paused = true)]
async fn test_20_escalating_nested_supervisor_is_not_stable() {
    let events = Events::new();
    let emitter = events.emitter();
    // `bad` escalates a recoverable error after 1 second. `good` is stable, and ends during
    // the shutdown of the nested supervisor.
    let bad = || {
        ChildSpec::new("bad", Lifetime::UntilCancelled, |_ctx| async {
            sleep(SECOND).await;
            Err::<(), _>(TestError(Severity::Recoverable))
        })
        .on_failure(|_| Action::Escalate)
    };
    let group = nested(
        "n",
        SupervisorConfig::default(),
        emitter.clone(),
        move |_| vec![progresses("good"), bad()],
    );
    let result = Supervisor::root("root", SupervisorConfig::default(), emitter)
        .child(group)
        .run(CancellationToken::new())
        .await;

    assert_eq!(result.unwrap_err().path.to_string(), "root/n");
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stable root/n"), 0, "{lines:#?}");
    assert_eq!(count(&lines, "stable root/n/good"), 6);
    assert_eq!(count(&lines, "stopped root/n/good"), 6);
    assert_eq!(count(&lines, "failed root/n Error Some(Restart)"), 6);
    assert_eq!(
        count(&lines, "failed root/n TooManyRestarts Some(Escalate)"),
        1
    );
}

/// Test 21 (and the cool-down part of test 36): a child in a cool-down does not keep its
/// supervisor unstable. Before the cool-down, its fast restarts do.
#[tokio::test(start_paused = true)]
async fn test_21_cool_down_does_not_keep_the_supervisor_unstable() {
    let events = Events::new();
    let emitter = events.emitter();
    let cancel = CancellationToken::new();
    // `cool` fails after 1 second at each start. Over its limit (1 restart), it gets a
    // cool-down of 1 minute.
    let cool = || {
        ChildSpec::new("cool", Lifetime::UntilCancelled, |_ctx| async {
            sleep(SECOND).await;
            Err::<(), _>(TestError(Severity::Recoverable))
        })
        .on_failure(|failure| match failure {
            ChildFailure::TooManyRestarts { .. } => Action::RestartAfter(MINUTE),
            other => other.default_action(),
        })
    };
    let group = nested("n", limit(1, 10 * MINUTE), emitter.clone(), move |_| {
        vec![progresses("good"), cool()]
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), emitter)
            .child(group)
            .run(cancel.clone()),
    );

    // At 1.5 s, `cool` restarted one time with the backoff: the supervisor is not stable.
    sleep(SECOND + SECOND / 2).await;
    let lines = events.lines().await;
    assert!(lines.contains(&"restarting root/n/cool 1".to_string()));
    assert_eq!(count(&lines, "stable root/n"), 0, "{lines:#?}");
    // At about 2.1 s, `cool` exceeds its limit, and its rule gives a cool-down.
    sleep(SECOND + SECOND / 2).await;
    let lines = events.lines().await;
    let cool_down = lines
        .iter()
        .position(|l| l == "failed root/n/cool TooManyRestarts Some(RestartAfter(60s))")
        .expect("a cool-down");
    let stable = lines
        .iter()
        .position(|l| l == "stable root/n")
        .expect("a stable nested supervisor");
    assert!(cool_down < stable);
    // Its fast restarts in the cool-down do not change it.
    sleep(5 * MINUTE).await;
    let lines = events.lines().await;
    assert!(count(&lines, "failed root/n/cool Error Some(Restart)") > 3);
    assert_eq!(count(&lines, "stable root/n"), 1);
    assert_eq!(count(&lines, "failed root/n Error Some(Restart)"), 0);
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 22: a nested supervisor that was stable, and becomes unstable, does not change the
/// count in its parent.
#[tokio::test(start_paused = true)]
async fn test_22_unstable_again_does_not_change_the_count() {
    let events = Events::new();
    let emitter = events.emitter();
    // In the first start of `n`, `c` calls `progress` at its first start. Each start of `c`
    // fails after 1 second. The nested limit allows 1 restart.
    let group = nested("n", limit(1, 10 * MINUTE), emitter.clone(), |outer| {
        vec![ChildSpec::new(
            "c",
            Lifetime::UntilCancelled,
            move |ctx| async move {
                if outer == 0 && ctx.attempt() == 0 {
                    ctx.progress();
                }
                sleep(SECOND).await;
                Err::<(), _>(TestError(Severity::Recoverable))
            },
        )]
    });
    // The parent allows 1 restart.
    let result = Supervisor::root("root", limit(1, 10 * MINUTE), emitter)
        .child(group)
        .run(CancellationToken::new())
        .await;

    assert_eq!(result.unwrap_err().path.to_string(), "root/n");
    let lines: Vec<String> = events
        .lines()
        .await
        .into_iter()
        .filter(|l| !l.contains("root/n/"))
        .collect();
    assert_eq!(
        lines,
        [
            "started root/n 0",
            "stable root/n",
            "failed root/n Error Some(Restart)",
            "restarting root/n 1",
            "started root/n 1",
            "failed root/n Error Some(Restart)",
            "failed root/n TooManyRestarts Some(Escalate)",
            "escalated root root/n",
        ]
    );
}

/// Test 23: in a shared limit, a stable start of one child sets only the count of that child
/// to 0.
#[tokio::test(start_paused = true)]
async fn test_23_stable_start_sets_only_its_own_count() {
    let events = Events::new();
    // `a` fails 3 times after 1 second, then calls `progress` and runs.
    let a = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
        if ctx.attempt() < 3 {
            sleep(SECOND).await;
            return Err(TestError(Severity::Recoverable));
        }
        ctx.progress();
        ctx.cancelled().await;
        Ok(())
    });
    // `b` fails 2 times at once, then fails after 10 seconds at each start.
    let b = ChildSpec::new("b", Lifetime::UntilCancelled, |ctx| async move {
        if ctx.attempt() >= 2 {
            sleep(10 * SECOND).await;
        }
        Err::<(), _>(TestError(Severity::Recoverable))
    });
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(a)
        .child(b)
        .run(CancellationToken::new())
        .await;

    assert_eq!(result.unwrap_err().path.to_string(), "root/b");
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stable root/a"), 1);
    assert_eq!(count(&lines, "failed root/a Error Some(Restart)"), 3);
    // When `a` is stable, the count of `b` stays 2: `b` gets 3 more restarts, and its
    // sixth failure exceeds the limit.
    assert_eq!(count(&lines, "failed root/b Error Some(Restart)"), 6);
    assert_eq!(
        count(&lines, "failed root/b TooManyRestarts Some(Escalate)"),
        1
    );
}

/// Test 25: a start does not become stable after its cancel.
#[tokio::test(start_paused = true)]
async fn test_25_no_stable_start_after_the_cancel() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
        ctx.cancelled().await;
        sleep(2 * MINUTE).await;
        Ok::<(), Infallible>(())
    })
    .shutdown_timeout(5 * MINUTE);
    let run = tokio::spawn(
        Supervisor::root("root", limit(5, MINUTE), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(30 * SECOND).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(events.lines().await, ["started root/a 0", "stopped root/a"]);
}

/// Test 26: a child that calls `progress` and then fails, again and again, does not exceed
/// its limit, and its backoff grows to `backoff.max`.
#[tokio::test(start_paused = true)]
async fn test_26_progress_then_failure_never_exceeds_the_limit() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
        ctx.progress();
        sleep(SECOND).await;
        Err::<(), _>(TestError(Severity::Recoverable))
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(5 * MINUTE).await;
    cancel.cancel();
    run.await.unwrap().unwrap();

    let all = events.all().await;
    let lines: Vec<String> = all.iter().map(common::describe).collect();
    assert_eq!(
        count(&lines, "failed root/a TooManyRestarts Some(Escalate)"),
        0
    );
    let delays = restart_delays(&all, "root/a");
    assert!(delays.len() > 20, "{} restarts", delays.len());
    for delay in &delays[7..] {
        assert!(
            *delay >= Duration::from_millis(2500) && *delay <= Duration::from_secs(5),
            "{delay:?}"
        );
    }
}

/// Test 27: a child that calls `progress` and then fails at once is stable. The supervisor
/// sends `ChildStable` before `ChildFailed`, exactly one time for each start.
#[tokio::test(start_paused = true)]
async fn test_27_progress_then_failure_at_once_is_stable() {
    for _ in 0..20 {
        let events = Events::new();
        let cancel = CancellationToken::new();
        let child = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
            ctx.progress();
            Err::<(), _>(TestError(Severity::Recoverable))
        });
        let run = tokio::spawn(
            Supervisor::root("root", SupervisorConfig::default(), events.emitter())
                .child(child)
                .run(cancel.clone()),
        );
        sleep(MINUTE).await;
        cancel.cancel();
        run.await.unwrap().unwrap();

        let lines = events.lines().await;
        let starts = lines.iter().filter(|l| l.starts_with("started")).count();
        assert!(starts > 10);
        assert_eq!(count(&lines, "stable root/a"), starts);
        for (n, line) in lines.iter().enumerate() {
            if line.starts_with("failed") {
                assert_eq!(lines[n - 1], "stable root/a", "{lines:#?}");
            }
        }
    }
}

/// Test 28: when the `stable_after` deadline and the end of the same start are both ready,
/// the start is not stable, and the count grows.
#[tokio::test(start_paused = true)]
async fn test_28_end_wins_over_the_stable_deadline() {
    let events = Events::new();
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |_ctx| async {
        sleep(MINUTE).await;
        Err::<(), _>(TestError(Severity::Recoverable))
    });
    let run = Supervisor::root("root", limit(1, MINUTE), events.emitter())
        .child(child)
        .run(CancellationToken::new());
    // If the start became stable, the count would stay 0, and `run` would not return.
    let result = tokio::time::timeout(Duration::from_secs(3600), run)
        .await
        .expect("the limit escalates");

    assert!(result.is_err());
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "failed root/a Error Some(Restart)",
            "restarting root/a 1",
            "started root/a 1",
            "failed root/a Error Some(Restart)",
            "failed root/a TooManyRestarts Some(Escalate)",
            "escalated root root/a",
        ]
    );
}

/// Test 29: a child under `OnProgress` that is caught up at once calls `progress`, and its
/// supervisor becomes stable.
#[tokio::test(start_paused = true)]
async fn test_29_caught_up_child_makes_its_supervisor_stable() {
    let events = Events::new();
    let emitter = events.emitter();
    let cancel = CancellationToken::new();
    let group = nested("n", SupervisorConfig::default(), emitter.clone(), |_| {
        vec![progresses("poll").stability(Stability::OnProgress)]
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), emitter)
            .child(group)
            .run(cancel.clone()),
    );
    sleep(SECOND).await;
    assert_eq!(
        events.lines().await,
        [
            "started root/n 0",
            "started root/n/poll 0",
            "stable root/n/poll",
            "stable root/n",
        ]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 30: a child that calls `progress` after its cancel sends no `ChildStable`.
#[tokio::test(start_paused = true)]
async fn test_30_progress_after_the_cancel_has_no_effect() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let child = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
        ctx.cancelled().await;
        ctx.progress();
        sleep(SECOND).await;
        Ok::<(), Infallible>(())
    })
    .stability(Stability::OnProgress);
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .child(idle("b"))
            .run(cancel.clone()),
    );
    sleep(SECOND).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stable root/a"), 0, "{lines:#?}");
}

/// Test 31 (the parts for a `Supervisor`): a supervisor with one stable child and one
/// failing child is not stable. It becomes stable when the failing child is done, or when it
/// enters a cool-down. Then its parent sets its count to 0.
#[tokio::test(start_paused = true)]
async fn test_31_failing_child_done_or_in_a_cool_down() {
    for cool_down in [false, true] {
        let events = Events::new();
        let emitter = events.emitter();
        let cancel = CancellationToken::new();
        // `bad` fails after 1 second, with a recoverable error. Its second start ends after 1
        // second: without a cool-down, it is done; with a cool-down, it fails with a fatal
        // error, and its rule gives `RestartAfter` for a fatal error.
        let bad = move || {
            ChildSpec::new("bad", Lifetime::UntilDone, move |ctx| async move {
                sleep(SECOND).await;
                match (ctx.attempt(), cool_down) {
                    (0, _) => Err(TestError(Severity::Recoverable)),
                    (_, false) => Ok(()),
                    (_, true) => Err(TestError(Severity::Fatal)),
                }
            })
            .on_failure(|failure| match failure {
                ChildFailure::Error {
                    severity: Severity::Fatal,
                    ..
                } => Action::RestartAfter(MINUTE),
                other => other.default_action(),
            })
        };
        // A child that escalates a recoverable error after `after`, so that the parent
        // restarts `n`. It calls `progress` first, so it does not keep `n` unstable.
        let escalates = |name: &str, after: Duration| {
            ChildSpec::new(name, Lifetime::UntilCancelled, move |ctx| async move {
                ctx.progress();
                sleep(after).await;
                Err::<(), _>(TestError(Severity::Recoverable))
            })
            .on_failure(|_| Action::Escalate)
        };
        // The first start of `n` escalates at once, so the count of `n` in the parent is 1.
        // The second start runs the test, and escalates after 10 seconds. The parent allows
        // 1 restart: it restarts `n` again only if the stable start set the count to 0.
        let group = nested(
            "n",
            SupervisorConfig::default(),
            emitter.clone(),
            move |outer| match outer {
                0 => vec![escalates("boot", Duration::ZERO)],
                1 => vec![progresses("good"), bad(), escalates("late", 10 * SECOND)],
                _ => vec![progresses("good")],
            },
        );
        let run = tokio::spawn(
            Supervisor::root("root", limit(1, 10 * MINUTE), emitter)
                .child(group)
                .run(cancel.clone()),
        );
        sleep(SECOND + SECOND / 2).await;
        assert_eq!(count(&events.lines().await, "stable root/n"), 0);
        sleep(2 * SECOND).await;
        let lines = events.lines().await;
        assert_eq!(count(&lines, "stable root/n"), 1, "{cool_down}: {lines:#?}");
        let cause = if cool_down {
            "failed root/n/bad Error Some(RestartAfter(60s))"
        } else {
            "done root/n/bad"
        };
        let cause_at = lines.iter().position(|l| l == cause).expect(cause);
        let stable_at = lines.iter().position(|l| l == "stable root/n").unwrap();
        assert!(cause_at < stable_at);

        // The count of `n` is 0 again: its next escalation restarts it.
        sleep(10 * SECOND).await;
        let lines = events.lines().await;
        assert_eq!(
            count(&lines, "restarting root/n 2"),
            1,
            "{cool_down}: {lines:#?}"
        );
        assert_eq!(
            count(&lines, "failed root/n TooManyRestarts Some(Escalate)"),
            0
        );
        cancel.cancel();
        run.await.unwrap().unwrap();
    }
}

/// Test 32: in a shared limit, the restarts of a child in a cool-down do not make another
/// child exceed the limit.
#[tokio::test(start_paused = true)]
async fn test_32_cool_down_restarts_are_not_in_the_shared_count() {
    let events = Events::new();
    // `cool` fails at once at each start, and gets a cool-down of 10 s over the limit.
    let cool = fails_now("cool", Severity::Recoverable).on_failure(|failure| match failure {
        ChildFailure::TooManyRestarts { .. } => Action::RestartAfter(10 * SECOND),
        other => other.default_action(),
    });
    // `other` fails after 1 minute at each start.
    let other = ChildSpec::new("other", Lifetime::UntilCancelled, |_ctx| async {
        sleep(MINUTE).await;
        Err::<(), _>(TestError(Severity::Recoverable))
    });
    let result = Supervisor::root("root", limit(2, 10 * MINUTE), events.emitter())
        .child(cool)
        .child(other)
        .run(CancellationToken::new())
        .await;

    let escalation = result.unwrap_err();
    assert_eq!(escalation.path.to_string(), "root/other");
    let lines = events.lines().await;
    // `cool` is in a cool-down after its third failure, and restarts fast in it. `other`
    // still gets its 2 restarts.
    assert!(count(&lines, "failed root/cool Error Some(Restart)") > 6);
    assert_eq!(count(&lines, "failed root/other Error Some(Restart)"), 3);
}

/// Test 33: a tree of three levels with a child at the bottom that always fails at once. The
/// root returns `Err` after (5 + 1)^3 failures at the bottom.
#[tokio::test(start_paused = true)]
async fn test_33_three_levels_escalate_after_216_failures() {
    let events = Events::new();
    let emitter = events.emitter();
    let failures = Arc::new(AtomicUsize::new(0));
    let leaf = {
        let failures = failures.clone();
        move || {
            let failures = failures.clone();
            ChildSpec::new("leaf", Lifetime::UntilCancelled, move |_ctx| {
                failures.fetch_add(1, Ordering::SeqCst);
                async { Err::<(), _>(TestError(Severity::Recoverable)) }
            })
        }
    };
    let level_2 = {
        let emitter = emitter.clone();
        let leaf = Arc::new(leaf);
        move || {
            let leaf = leaf.clone();
            nested(
                "l2",
                SupervisorConfig::default(),
                emitter.clone(),
                move |_| vec![leaf()],
            )
        }
    };
    let level_1 = nested(
        "l1",
        SupervisorConfig::default(),
        emitter.clone(),
        move |_| vec![level_2()],
    );
    let result = Supervisor::root("root", SupervisorConfig::default(), emitter)
        .child(level_1)
        .run(CancellationToken::new())
        .await;

    let escalation = result.unwrap_err();
    assert_eq!(failures.load(Ordering::SeqCst), 216);
    // The root's child `l1` exceeded the limit of the root (design section 5.7). The text
    // holds the path of the child at the bottom.
    assert_eq!(escalation.path.to_string(), "root/l1");
    assert!(matches!(
        escalation.failure,
        ChildFailure::TooManyRestarts { .. }
    ));
    let text = escalation.to_string();
    assert!(text.contains("root/l1/l2/leaf: "), "{text}");
}

/// Test 34: `progress` on the context of a child that runs a nested supervisor, and the
/// `Stability` of its spec, have no effect.
#[tokio::test(start_paused = true)]
async fn test_34_progress_on_a_nested_context_has_no_effect() {
    let events = Events::new();
    let emitter = events.emitter();
    let cancel = CancellationToken::new();
    // The child of the nested supervisor calls `progress` after 30 minutes.
    let group = {
        let emitter = emitter.clone();
        ChildSpec::new("n", Lifetime::UntilCancelled, move |ctx| {
            let emitter = emitter.clone();
            async move {
                let inner = ChildSpec::new("inner", Lifetime::UntilCancelled, |ctx| async move {
                    sleep(30 * MINUTE).await;
                    ctx.progress();
                    ctx.cancelled().await;
                    Ok::<(), Infallible>(())
                })
                .stability(Stability::OnProgress);
                let supervisor =
                    Supervisor::nested(&ctx, SupervisorConfig::default(), emitter).child(inner);
                ctx.progress();
                supervisor.run(ctx.token()).await
            }
        })
        .stability(Stability::AfterRun)
    };
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), emitter)
            .child(group)
            .run(cancel.clone()),
    );
    // Neither the call of `progress` nor 20 minutes of run time make `n` stable.
    sleep(20 * MINUTE).await;
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stable root/n"), 0, "{lines:#?}");
    sleep(11 * MINUTE).await;
    let lines = events.lines().await;
    assert_eq!(
        lines[2..],
        ["stable root/n/inner", "stable root/n"],
        "{lines:#?}"
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// A node that runs a nested supervisor with one child that always fails. `before` runs
/// before `Supervisor::nested`, with the context of the node.
fn failing_node<F, Fut>(
    emitter: ductkit_observer::Emitter<ductkit_supervisor::SupervisorEvent>,
    before: F,
) -> ChildSpec
where
    F: Fn(Arc<ductkit_supervisor::ChildContext>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let before = Arc::new(before);
    ChildSpec::new("n", Lifetime::UntilCancelled, move |ctx| {
        let (emitter, before) = (emitter.clone(), before.clone());
        async move {
            let ctx = Arc::new(ctx);
            before(ctx.clone()).await;
            Supervisor::nested(&ctx, SupervisorConfig::default(), emitter)
                .child(fails_now("bad", Severity::Recoverable))
                .run(ctx.token())
                .await
        }
    })
}

/// Runs the root with `node`, and checks that the root escalates at the sixth failure of
/// `n`.
async fn escalates_at_the_sixth_failure(
    events: &Events,
    node: ChildSpec,
    config: SupervisorConfig,
) {
    let run = Supervisor::root("root", config, events.emitter())
        .child(node)
        .run(CancellationToken::new());
    let result = tokio::time::timeout(Duration::from_secs(24 * 3600), run)
        .await
        .expect("the limit escalates");
    assert_eq!(result.unwrap_err().path.to_string(), "root/n");
    let lines = events.lines().await;
    assert_eq!(
        count(&lines, "failed root/n Error Some(Restart)"),
        6,
        "{lines:#?}"
    );
}

/// Review finding (test 34): a call of `progress` before `Supervisor::nested` does not make
/// the start stable. Only the nested supervisor gives the stability of the start.
#[tokio::test(start_paused = true)]
async fn progress_before_the_nested_supervisor_has_no_effect() {
    // `progress` and `Supervisor::nested` in the same poll.
    let events = Events::new();
    let node = failing_node(events.emitter(), |ctx| async move {
        ctx.progress();
    });
    escalates_at_the_sixth_failure(&events, node, SupervisorConfig::default()).await;

    // The parent reads the progress signal before `Supervisor::nested`.
    let events = Events::new();
    let node = failing_node(events.emitter(), |ctx| async move {
        ctx.progress();
        sleep(SECOND).await;
    });
    escalates_at_the_sixth_failure(&events, node, SupervisorConfig::default()).await;
}

/// Review finding (test 34): with `Stability::AfterRun`, a node whose setup takes longer
/// than `stable_after` before `Supervisor::nested` does not get its stability from the run
/// time.
#[tokio::test(start_paused = true)]
async fn slow_setup_before_the_nested_supervisor_has_no_effect() {
    let events = Events::new();
    let node = failing_node(events.emitter(), |_ctx| async move {
        sleep(2 * MINUTE).await;
    });
    escalates_at_the_sixth_failure(&events, node, limit(5, MINUTE)).await;
}

/// Review finding (test 34): a child that makes a nested supervisor and drops it without
/// `run` keeps its own stability. Its call of `progress` makes its start stable.
#[tokio::test(start_paused = true)]
async fn nested_supervisor_dropped_without_run_does_not_take_the_stability() {
    let events = Events::new();
    let emitter = events.emitter();
    let cancel = CancellationToken::new();
    let node = ChildSpec::new("n", Lifetime::UntilCancelled, move |ctx| {
        let emitter = emitter.clone();
        async move {
            drop(Supervisor::nested(
                &ctx,
                SupervisorConfig::default(),
                emitter,
            ));
            ctx.progress();
            ctx.cancelled().await;
            Ok::<(), Infallible>(())
        }
    })
    .stability(Stability::OnProgress);
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(node)
            .run(cancel.clone()),
    );
    sleep(SECOND).await;
    assert_eq!(events.lines().await, ["started root/n 0", "stable root/n"]);
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Review finding: a start that reports progress and then ends on its own during the
/// shutdown, before its cancel, gets `ChildStable` before its end event.
#[tokio::test(start_paused = true)]
async fn progress_then_end_during_the_shutdown() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    // In `Reverse` order, `a` is cancelled after `slow`. It calls `progress` and fails
    // while `slow` stops.
    let a_progress = ChildSpec::new("a", Lifetime::UntilCancelled, |ctx| async move {
        sleep(SECOND + SECOND / 2).await;
        ctx.progress();
        Err::<(), _>(TestError(Severity::Recoverable))
    })
    .stability(Stability::OnProgress);
    let log = common::Log::new();
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(a_progress)
            .child(common::slow_stop("slow", 2 * SECOND, &log))
            .run(cancel.clone()),
    );
    sleep(SECOND).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "started root/slow 0",
            "stable root/a",
            "failed root/a Error None",
            "stopped root/slow",
        ]
    );
}

/// Runs a root with a dynamic supervisor \`d\` over \`keys\`, for 1 ms, and gives the events.
async fn empty_or_rejected(keys: &KeySet<String>) -> Vec<String> {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let child = dynamic(
        "d",
        SupervisorConfig::default(),
        events.emitter(),
        keys,
        |_| idle_template(),
    );
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(Duration::from_millis(1)).await;
    let lines = events.lines().await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    lines
}

/// Test 19: the parent gets \`ChildStable\` at once for an empty \`DynamicSupervisor\`, and for
/// a \`DynamicSupervisor\` with only rejected keys.
#[tokio::test(start_paused = true)]
async fn test_19_empty_or_rejected_dynamic_supervisor_is_stable_at_once() {
    assert_eq!(
        empty_or_rejected(&key_set(&[])).await,
        ["started root/d 0", "stable root/d"]
    );
    assert_eq!(
        empty_or_rejected(&key_set(&["a/b"])).await,
        ["started root/d 0", "rejected root/d a/b", "stable root/d"]
    );
}

/// A template whose child calls \`progress\` after \`after\`, and waits for its cancel.
fn progress_after(after: Duration) -> ChildTemplate<String> {
    ChildTemplate::new(
        Lifetime::UntilCancelled,
        move |_key: String, ctx| async move {
            sleep(after).await;
            ctx.progress();
            ctx.cancelled().await;
            Ok::<(), Infallible>(())
        },
    )
}

/// Test 21: a new key keeps a dynamic supervisor unstable only until the first \`progress\` of
/// its child.
#[tokio::test(start_paused = true)]
async fn test_21_new_key_is_stable_after_the_first_progress() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["a"]);
    let child = dynamic(
        "d",
        SupervisorConfig::default(),
        events.emitter(),
        &set,
        |_| progress_after(2 * SECOND),
    );
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    // \`a\` calls \`progress\` at 2 s, \`b\` at 3 s.
    sleep(SECOND).await;
    set.insert("b".to_string());
    sleep(SECOND + SECOND / 2).await;
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stable root/d/a"), 1);
    assert_eq!(count(&lines, "stable root/d"), 0, "{lines:#?}");
    sleep(SECOND).await;
    let lines = events.lines().await;
    assert_eq!(
        lines[lines.len() - 2..],
        ["stable root/d/b", "stable root/d"]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 24: \`ChildTemplate::stability\` applies to each child of a dynamic supervisor.
#[tokio::test(start_paused = true)]
async fn test_24_template_stability_applies_to_each_child() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["a", "b"]);
    let child = dynamic("d", limit(5, 10 * MINUTE), events.emitter(), &set, |_| {
        progress_after(20 * MINUTE).stability(Stability::OnProgress)
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(15 * MINUTE).await;
    let lines = events.lines().await;
    assert!(
        !lines.iter().any(|l| l.starts_with("stable root/d/")),
        "{lines:#?}"
    );
    sleep(6 * MINUTE).await;
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stable root/d/a"), 1);
    assert_eq!(count(&lines, "stable root/d/b"), 1);
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 24: a key that leaves the set and comes back starts with a count of 0. The limit of
/// the template (2 restarts) is full when the key leaves.
#[tokio::test(start_paused = true)]
async fn test_24_key_that_comes_back_starts_with_a_count_of_0() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["a"]);
    // Starts 0 and 1 of each child fail at once. Start 2 waits for its cancel.
    let template = |_| {
        ChildTemplate::new(Lifetime::UntilCancelled, |_key: String, ctx| async move {
            if ctx.attempt() < 2 {
                return Err(TestError(Severity::Recoverable));
            }
            ctx.cancelled().await;
            Ok(())
        })
        .restart_limit(RestartLimit {
            max_restarts: 2,
            stable_after: 10 * MINUTE,
        })
    };
    let child = dynamic(
        "d",
        SupervisorConfig::default(),
        events.emitter(),
        &set,
        template,
    );
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(5 * SECOND).await;
    assert_eq!(
        count(&events.lines().await, "failed root/d/a Error Some(Restart)"),
        2
    );
    set.discard(&"a".to_string());
    set.insert("a".to_string());
    sleep(5 * SECOND).await;
    let lines = events.lines().await;
    assert_eq!(count(&lines, "failed root/d/a Error Some(Restart)"), 4);
    assert_eq!(count(&lines, "started root/d/a 2"), 2);
    assert!(
        !lines.iter().any(|l| l.contains("TooManyRestarts")),
        "{lines:#?}"
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 31 (the discard part): a dynamic supervisor with one stable child and one failing
/// child is not stable. When code discards the key of the failing child, the dynamic
/// supervisor becomes stable, and its parent sets its count to 0.
#[tokio::test(start_paused = true)]
async fn test_31_discard_of_the_failing_key() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set: KeySet<String> = KeySet::new();
    // \`boot\` escalates at once, so the count of \`d\` in the parent is 1. \`bad\` fails after 1
    // second at each start. \`late\` escalates after 10 seconds. The parent allows 1 restart:
    // it restarts \`d\` again only if the stable start set the count to 0.
    let template = {
        let set = set.clone();
        move |outer: u32| {
            let keys: &[&str] = match outer {
                0 => &["boot"],
                1 => &["bad", "good", "late"],
                _ => &["good"],
            };
            set.replace(keys.iter().map(|key| key.to_string()).collect());
            ChildTemplate::new(Lifetime::UntilCancelled, |key: String, ctx| async move {
                match key.as_str() {
                    "bad" => {
                        tokio::select! {
                            _ = sleep(SECOND) => {}
                            _ = ctx.cancelled() => return Ok(()),
                        }
                    }
                    "late" => {
                        ctx.progress();
                        sleep(10 * SECOND).await;
                    }
                    "good" => {
                        ctx.progress();
                        ctx.cancelled().await;
                        return Ok(());
                    }
                    _ => ctx.progress(),
                }
                Err(TestError(Severity::Recoverable))
            })
            .on_failure(|key, failure| match key.as_str() {
                "boot" | "late" => Action::Escalate,
                _ => failure.default_action(),
            })
        }
    };
    let child = dynamic(
        "d",
        SupervisorConfig::default(),
        events.emitter(),
        &set,
        template,
    );
    let run = tokio::spawn(
        Supervisor::root("root", limit(1, 10 * MINUTE), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(SECOND + SECOND / 2).await;
    let lines = events.lines().await;
    assert_eq!(count(&lines, "started root/d 1"), 1);
    assert!(count(&lines, "failed root/d/bad Error Some(Restart)") >= 1);
    assert_eq!(count(&lines, "stable root/d"), 0, "{lines:#?}");
    set.discard(&"bad".to_string());
    sleep(SECOND / 2).await;
    let lines = events.lines().await;
    // The child of a removed key does not keep the supervisor unstable from its cancel. So
    // `stable root/d` can come before `stopped root/d/bad`: this is a known choice. The test
    // does not check the order of the two events.
    assert_eq!(count(&lines, "stopped root/d/bad"), 1, "{lines:#?}");
    assert_eq!(count(&lines, "stable root/d"), 1);

    // The count of \`d\` is 0 again: the escalation of \`late\` restarts it.
    sleep(10 * SECOND).await;
    let lines = events.lines().await;
    assert_eq!(count(&lines, "restarting root/d 2"), 1, "{lines:#?}");
    assert_eq!(
        count(&lines, "failed root/d TooManyRestarts Some(Escalate)"),
        0
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 31 (the parts for a `DynamicSupervisor`): a dynamic supervisor with one stable child
/// and one failing child is not stable. It becomes stable when the failing child is done
/// (`Lifetime::UntilDone`), or when the rule of the template gives `RestartAfter`. Then its
/// parent sets its count to 0.
#[tokio::test(start_paused = true)]
async fn test_31_dynamic_failing_child_done_or_in_a_cool_down() {
    for cool_down in [false, true] {
        let events = Events::new();
        let cancel = CancellationToken::new();
        let set: KeySet<String> = KeySet::new();
        // `boot` escalates at once, so the count of `d` in the parent is 1. `bad` fails after
        // 1 second with a recoverable error. Its second start ends after 1 second: without a
        // cool-down, it is done; with a cool-down, it fails with a fatal error, and the rule
        // gives `RestartAfter` for a fatal error. `late` escalates after 10 seconds. The
        // parent allows 1 restart: it restarts `d` again only if the stable start set the
        // count to 0.
        let template = {
            let set = set.clone();
            move |outer: u32| {
                let keys: &[&str] = match outer {
                    0 => &["boot"],
                    1 => &["bad", "good", "late"],
                    _ => &["good"],
                };
                set.replace(keys.iter().map(|key| key.to_string()).collect());
                ChildTemplate::new(Lifetime::UntilDone, move |key: String, ctx| async move {
                    match key.as_str() {
                        "bad" => {
                            sleep(SECOND).await;
                            match (ctx.attempt(), cool_down) {
                                (0, _) => Err(TestError(Severity::Recoverable)),
                                (_, false) => Ok(()),
                                (_, true) => Err(TestError(Severity::Fatal)),
                            }
                        }
                        "late" => {
                            ctx.progress();
                            sleep(10 * SECOND).await;
                            Err(TestError(Severity::Recoverable))
                        }
                        "good" => {
                            ctx.progress();
                            ctx.cancelled().await;
                            Ok(())
                        }
                        _ => {
                            ctx.progress();
                            Err(TestError(Severity::Recoverable))
                        }
                    }
                })
                .on_failure(|key, failure| match (key.as_str(), failure) {
                    ("boot" | "late", _) => Action::Escalate,
                    (
                        _,
                        ChildFailure::Error {
                            severity: Severity::Fatal,
                            ..
                        },
                    ) => Action::RestartAfter(MINUTE),
                    (_, other) => other.default_action(),
                })
            }
        };
        let child = dynamic(
            "d",
            SupervisorConfig::default(),
            events.emitter(),
            &set,
            template,
        );
        let run = tokio::spawn(
            Supervisor::root("root", limit(1, 10 * MINUTE), events.emitter())
                .child(child)
                .run(cancel.clone()),
        );
        sleep(SECOND + SECOND / 2).await;
        let lines = events.lines().await;
        assert_eq!(count(&lines, "started root/d 1"), 1, "{lines:#?}");
        assert_eq!(count(&lines, "stable root/d"), 0, "{lines:#?}");
        sleep(2 * SECOND).await;
        let lines = events.lines().await;
        assert_eq!(count(&lines, "stable root/d"), 1, "{cool_down}: {lines:#?}");
        let cause = if cool_down {
            "failed root/d/bad Error Some(RestartAfter(60s))"
        } else {
            "done root/d/bad"
        };
        let cause_at = lines.iter().position(|l| l == cause).expect(cause);
        let stable_at = lines.iter().position(|l| l == "stable root/d").unwrap();
        assert!(cause_at < stable_at);

        // The count of `d` is 0 again: the escalation of `late` restarts it.
        sleep(10 * SECOND).await;
        let lines = events.lines().await;
        assert_eq!(
            count(&lines, "restarting root/d 2"),
            1,
            "{cool_down}: {lines:#?}"
        );
        assert_eq!(
            count(&lines, "failed root/d TooManyRestarts Some(Escalate)"),
            0
        );
        cancel.cancel();
        run.await.unwrap().unwrap();
    }
}

/// Review finding: a dynamic supervisor with 10 000 keys, whose children each call
/// `progress` one time, becomes stable in a short wall-clock time, and stops in a short
/// wall-clock time. Each pass of the loop must not scan all the children.
#[tokio::test(start_paused = true)]
async fn many_keys_become_stable_in_reasonable_time() {
    const KEYS: usize = 10_000;
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set: KeySet<String> = KeySet::new();
    set.replace((0..KEYS).map(|i| format!("acct_{i}")).collect());
    let child = dynamic(
        "d",
        SupervisorConfig::default(),
        events.emitter(),
        &set,
        |_| progress_after(Duration::ZERO).stability(Stability::OnProgress),
    )
    .stability(Stability::OnProgress);
    let wall = std::time::Instant::now();
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    let stable = events.recorder.wait_for_matches(1, |event| {
        matches!(event, SupervisorEvent::ChildStable { path } if path.to_string() == "root/d")
    });
    tokio::time::timeout(MINUTE, stable)
        .await
        .expect("the dynamic supervisor becomes stable");
    let elapsed = wall.elapsed();
    let lines = events.lines().await;
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.starts_with("stable root/d/"))
            .count(),
        KEYS
    );
    assert_eq!(count(&lines, "stable root/d"), 1);
    assert!(
        elapsed < Duration::from_secs(5),
        "the supervisor took {elapsed:?} to become stable"
    );
    // The shutdown of the 10 000 children is fast too.
    let wall = std::time::Instant::now();
    cancel.cancel();
    run.await.unwrap().unwrap();
    let elapsed = wall.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "the supervisor took {elapsed:?} to stop"
    );
}
