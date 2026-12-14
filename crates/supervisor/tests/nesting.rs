//! Tests 47 to 56 of the design (section 11, "Nesting"): nested supervisors, severity
//! across levels (section 6.3), the chain of an `Escalation` (section 5.7), and a parent
//! that aborts or drops a nested supervisor (sections 6.4 to 6.6).

#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::convert::Infallible;
use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::{
    Events, Log, Logs, TestError, count, describe, fails_now, idle, nested, slow_stop, stuck,
};
use ductkit_observer::Emitter;
use ductkit_supervisor::{
    Action, ChildFailure, ChildSpec, Classify, Escalation, FailureKind, FailureSummary, Lifetime,
    RestartLimit, Severity, ShutdownOrder, Supervisor, SupervisorConfig, SupervisorEvent,
};
use tokio::time::sleep;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::instrument::WithSubscriber;

const SECOND: Duration = Duration::from_secs(1);

fn order(order: ShutdownOrder) -> SupervisorConfig {
    SupervisorConfig {
        shutdown_order: Some(order),
        ..Default::default()
    }
}

fn limit(max_restarts: u32) -> SupervisorConfig {
    SupervisorConfig {
        restart_limit: RestartLimit {
            max_restarts,
            stable_after: Duration::from_secs(600),
        },
        ..Default::default()
    }
}

/// True if the recorder has an end event (`ChildDone`, `ChildStopped`, `ChildAborted` or
/// `ChildFailed`) for the child at `path`.
fn has_end_event(events: &[SupervisorEvent], path: &str) -> bool {
    events.iter().any(|event| match event {
        SupervisorEvent::ChildDone { path: at }
        | SupervisorEvent::ChildStopped { path: at }
        | SupervisorEvent::ChildAborted { path: at, .. }
        | SupervisorEvent::ChildFailed { path: at, .. } => at.to_string() == path,
        _ => false,
    })
}

/// The `ChildFailed` events of the child at `path`, as (summary, action).
fn failures_of(events: &[SupervisorEvent], path: &str) -> Vec<(FailureSummary, Option<Action>)> {
    events
        .iter()
        .filter_map(|event| match event {
            SupervisorEvent::ChildFailed {
                path: at,
                failure,
                action,
            } if at.to_string() == path => Some((failure.clone(), *action)),
            _ => None,
        })
        .collect()
}

/// Test 47: a fatal error at the bottom of three levels climbs to the root. Each level
/// stops its other child before it escalates. The root's `Escalation` names the child at the
/// bottom, and each level sends its own `Escalated`.
#[tokio::test(start_paused = true)]
async fn test_47_fatal_error_climbs_to_the_root() {
    let events = Events::new();
    let emitter = events.emitter();
    let log = Log::new();
    let inner = {
        let (emitter, log) = (emitter.clone(), log.clone());
        move || {
            let log = log.clone();
            nested(
                "inner",
                SupervisorConfig::default(),
                emitter.clone(),
                move |_| {
                    let leaf = ChildSpec::new("leaf", Lifetime::UntilCancelled, |_ctx| async {
                        sleep(SECOND).await;
                        Err::<(), _>(TestError(Severity::Fatal))
                    });
                    vec![slow_stop("is", SECOND, &log), leaf]
                },
            )
        }
    };
    let mid = {
        let log = log.clone();
        nested(
            "mid",
            SupervisorConfig::default(),
            emitter.clone(),
            move |_| vec![slow_stop("ms", SECOND, &log), inner()],
        )
    };
    let result = Supervisor::root("root", SupervisorConfig::default(), emitter)
        .child(slow_stop("rs", SECOND, &log))
        .child(mid)
        .run(CancellationToken::new())
        .await;

    let escalation = result.unwrap_err();
    assert_eq!(escalation.path.to_string(), "root/mid/inner/leaf");
    assert!(matches!(
        escalation.failure,
        ChildFailure::Error {
            severity: Severity::Fatal,
            ..
        }
    ));
    // The text holds the path one time.
    assert_eq!(
        escalation.to_string(),
        "root/mid/inner/leaf: test error (Fatal)"
    );

    // Each level stops its other child, then escalates.
    assert_eq!(
        log.lines(),
        [
            "cancel is @ 1000",
            "end is @ 2000",
            "cancel ms @ 2000",
            "end ms @ 3000",
            "cancel rs @ 3000",
            "end rs @ 4000",
        ]
    );
    let all = events.all().await;
    let lines: Vec<String> = all.iter().map(describe).collect();
    let tail: Vec<&str> = lines
        .iter()
        .skip_while(|line| !line.starts_with("failed"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        tail,
        [
            "failed root/mid/inner/leaf Error Some(Escalate)",
            "stopped root/mid/inner/is",
            "escalated root/mid/inner root/mid/inner/leaf",
            "failed root/mid/inner Error Some(Escalate)",
            "stopped root/mid/ms",
            "escalated root/mid root/mid/inner/leaf",
            "failed root/mid Error Some(Escalate)",
            "stopped root/rs",
            "escalated root root/mid/inner/leaf",
        ]
    );
    // Each `Escalated` has the same failure, the failure at the bottom.
    let bottom = FailureSummary {
        kind: FailureKind::Error,
        severity: Some(Severity::Fatal),
        message: "test error (Fatal)".to_string(),
    };
    for event in &all {
        if let SupervisorEvent::Escalated { failure, .. } = event {
            assert_eq!(failure, &bottom);
        }
    }
}

/// The severity and the action of the first `ChildFailed` of the nested supervisor
/// `root/n`, whose only child is `bottom`. The root uses the default rule.
async fn row(
    bottom: impl Fn() -> ChildSpec + Send + Sync + 'static,
    kind: FailureKind,
) -> (Option<Severity>, Option<Action>) {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let n = nested(
        "n",
        SupervisorConfig::default(),
        events.emitter(),
        move |_| vec![bottom()],
    );
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(n)
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(30)).await;
    cancel.cancel();
    let _ = run.await.unwrap();
    let all = events.all().await;
    // The first `Escalated` of `root/n` has the failure at the bottom of this row.
    let escalated = all
        .iter()
        .find_map(|event| match event {
            SupervisorEvent::Escalated {
                supervisor,
                failure,
                ..
            } if supervisor.to_string() == "root/n" => Some(failure.kind),
            _ => None,
        })
        .expect("root/n escalated");
    assert_eq!(escalated, kind);
    let failures = failures_of(&all, "root/n");
    let (summary, action) = failures
        .first()
        .expect("the nested supervisor failed")
        .clone();
    assert_eq!(summary.kind, FailureKind::Error);
    (summary.severity, action)
}

/// Test 48: the table of section 6.3, one row for each failure at the bottom, with the
/// default rule of the parent.
#[tokio::test(start_paused = true)]
async fn test_48_row_fatal_error() {
    let result = row(|| fails_now("leaf", Severity::Fatal), FailureKind::Error).await;
    assert_eq!(result, (Some(Severity::Fatal), Some(Action::Escalate)));
}

/// Test 48: a recoverable error that a rule escalated.
#[tokio::test(start_paused = true)]
async fn test_48_row_recoverable_error() {
    let result = row(
        || fails_now("leaf", Severity::Recoverable).on_failure(|_| Action::Escalate),
        FailureKind::Error,
    )
    .await;
    assert_eq!(result, (Some(Severity::Recoverable), Some(Action::Restart)));
}

/// Test 48: a panic.
#[tokio::test(start_paused = true)]
async fn test_48_row_panicked() {
    let result = row(
        || {
            ChildSpec::new("leaf", Lifetime::UntilCancelled, |_ctx| async {
                panic!("the leaf panicked");
                #[allow(unreachable_code)]
                Ok::<(), Infallible>(())
            })
        },
        FailureKind::Panicked,
    )
    .await;
    assert_eq!(result, (Some(Severity::Fatal), Some(Action::Escalate)));
}

/// Test 48: an early `Ok` that a rule escalated.
#[tokio::test(start_paused = true)]
async fn test_48_row_exited_early() {
    let result = row(
        || {
            ChildSpec::new("leaf", Lifetime::UntilCancelled, |_ctx| async {
                Ok::<(), Infallible>(())
            })
            .on_failure(|_| Action::Escalate)
        },
        FailureKind::ExitedEarly,
    )
    .await;
    assert_eq!(result, (Some(Severity::Recoverable), Some(Action::Restart)));
}

/// Test 48: too many restarts.
#[tokio::test(start_paused = true)]
async fn test_48_row_too_many_restarts() {
    let result = row(
        || fails_now("leaf", Severity::Recoverable),
        FailureKind::TooManyRestarts,
    )
    .await;
    assert_eq!(result, (Some(Severity::Recoverable), Some(Action::Restart)));
}

/// Test 49: `TooManyRestarts` in a nested supervisor restarts the nested supervisor in its
/// parent. The new nested supervisor starts new children, with `attempt` 0.
#[tokio::test(start_paused = true)]
async fn test_49_too_many_restarts_restarts_the_nested_supervisor() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let n = nested("n", SupervisorConfig::default(), events.emitter(), |_| {
        vec![fails_now("a", Severity::Recoverable), idle("b")]
    });
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(n)
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(5)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();

    let all = events.all().await;
    let lines: Vec<String> = all.iter().map(describe).collect();
    let restart = lines
        .iter()
        .position(|line| line == "started root/n 1")
        .unwrap_or_else(|| panic!("no restart of root/n: {lines:?}"));
    assert_eq!(
        lines[restart - 3..restart + 3],
        [
            "escalated root/n root/n/a",
            "failed root/n Error Some(Restart)",
            "restarting root/n 1",
            "started root/n 1",
            "started root/n/a 0",
            "started root/n/b 0",
        ]
    );
    // The first nested supervisor gave up after six failures of `a`.
    let before: Vec<&String> = lines[..restart].iter().collect();
    assert_eq!(
        before
            .iter()
            .filter(|line| line.starts_with("failed root/n/a Error"))
            .count(),
        6
    );
    let (summary, _) = &failures_of(&all, "root/n")[0];
    assert_eq!(summary.severity, Some(Severity::Recoverable));
    assert!(
        summary
            .message
            .starts_with("root/n/a: too many restarts (5 with no stable run), last: "),
        "{}",
        summary.message
    );
}

/// Test 50: a cancel of the root stops the nested supervisor as one child, in the order of
/// the root (`Reverse`). The nested supervisor stops its own children in its own order
/// (`Parallel`).
#[tokio::test(start_paused = true)]
async fn test_50_cancel_stops_the_nested_supervisor_in_the_order_of_the_root() {
    let events = Events::new();
    let log = Log::new();
    let cancel = CancellationToken::new();
    let n = {
        let log = log.clone();
        nested(
            "n",
            order(ShutdownOrder::Parallel),
            events.emitter(),
            move |_| {
                vec![
                    slow_stop("x", SECOND, &log),
                    slow_stop("y", 2 * SECOND, &log),
                ]
            },
        )
    };
    let run = tokio::spawn(
        Supervisor::root("root", order(ShutdownOrder::Reverse), events.emitter())
            .child(slow_stop("a", SECOND, &log))
            .child(n)
            .child(slow_stop("b", SECOND, &log))
            .run(cancel.clone()),
    );
    sleep(SECOND).await;
    cancel.cancel();
    run.await.unwrap().unwrap();

    assert_eq!(
        log.lines(),
        [
            "cancel b @ 1000",
            "end b @ 2000",
            "cancel x @ 2000",
            "cancel y @ 2000",
            "end x @ 3000",
            "end y @ 4000",
            "cancel a @ 4000",
            "end a @ 5000",
        ]
    );
    let lines = events.lines().await;
    let stops: Vec<&str> = lines
        .iter()
        .filter(|line| line.starts_with("stopped"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        stops,
        [
            "stopped root/b",
            "stopped root/n/x",
            "stopped root/n/y",
            "stopped root/n",
            "stopped root/a",
        ]
    );
}

/// A value whose `Drop` blocks its thread for `time`, then sets `done`.
struct BlockingDrop {
    time: Duration,
    done: Arc<AtomicBool>,
}

impl Drop for BlockingDrop {
    fn drop(&mut self) {
        std::thread::sleep(self.time);
        self.done.store(true, Ordering::SeqCst);
    }
}

/// The tree of tests 51 and 56: the root has `outer`, a nested supervisor that the root
/// aborts after 100 ms. The child `x` of `outer` never sees its cancel, and its `Drop`
/// blocks for `drop_time`.
fn aborted_tree(events: &Events, drop_time: Duration, done: &Arc<AtomicBool>) -> Supervisor {
    let done = done.clone();
    let x = move || {
        let done = done.clone();
        ChildSpec::new("x", Lifetime::UntilCancelled, move |_ctx| {
            let guard = BlockingDrop {
                time: drop_time,
                done: done.clone(),
            };
            async move {
                let _guard = guard;
                std::future::pending::<()>().await;
                Ok::<(), Infallible>(())
            }
        })
        .shutdown_timeout(Duration::from_secs(60))
    };
    let outer = nested(
        "outer",
        SupervisorConfig::default(),
        events.emitter(),
        move |_| vec![x()],
    )
    .shutdown_timeout(Duration::from_millis(100));
    Supervisor::root("root", SupervisorConfig::default(), events.emitter()).child(outer)
}

/// Test 51: the parent aborts a nested supervisor whose children do not stop in time. The
/// root's `run` returns only after each grandchild has ended (section 6.5).
///
/// This test uses a multi-thread runtime and the real time. In the paused time, the runtime
/// has one thread, and the `Drop` that blocks also blocks `run`, so the test cannot fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_51_root_waits_for_the_grandchildren_of_an_aborted_nested_supervisor() {
    let events = Events::new();
    let done = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let run =
        tokio::spawn(aborted_tree(&events, Duration::from_millis(500), &done).run(cancel.clone()));
    sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();

    assert!(
        done.load(Ordering::SeqCst),
        "the root returned before the grandchild ended"
    );
    let lines = events.lines().await;
    assert!(
        lines.contains(&"aborted root/outer 100ms".to_string()),
        "{lines:?}"
    );
}

/// Test 52: a dropped `run` future aborts each child, and logs an error. First for the
/// root.
#[tokio::test(start_paused = true)]
async fn test_52_dropped_root_run_aborts_each_child() {
    let (logs, _guard) = Logs::capture();
    let events = Events::new();
    let (a, b) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let run = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(stuck("a", &a))
        .child(stuck("b", &b))
        .run(CancellationToken::new());
    assert!(timeout(SECOND, run).await.is_err());
    sleep(SECOND).await;

    assert!(a.load(Ordering::SeqCst) && b.load(Ordering::SeqCst));
    let text = logs.text();
    assert!(text.contains("ERROR"), "{text}");
    assert!(text.contains("was dropped before it completed"), "{text}");
    assert!(text.contains("children=2"), "{text}");
    // Nothing watches the children after the drop, so they get no end event.
    let lines = events.lines().await;
    assert_eq!(lines, ["started root/a 0", "started root/b 0"]);
}

/// Test 52, second part: a child drops the `run` future of its nested supervisor. The
/// grandchild is aborted, the error names the nested supervisor, and the root still stops.
#[tokio::test(start_paused = true)]
async fn test_52_dropped_nested_run_aborts_each_child() {
    let (logs, _guard) = Logs::capture();
    let events = Events::new();
    let flag = Arc::new(AtomicBool::new(false));
    let n = {
        let (emitter, flag) = (events.emitter(), flag.clone());
        ChildSpec::new("n", Lifetime::UntilCancelled, move |ctx| {
            let (emitter, flag) = (emitter.clone(), flag.clone());
            async move {
                let run = Supervisor::nested(&ctx, SupervisorConfig::default(), emitter)
                    .child(stuck("x", &flag))
                    .run(ctx.token());
                let _ = timeout(SECOND, run).await;
                ctx.cancelled().await;
                Ok::<(), Infallible>(())
            }
        })
    };
    let cancel = CancellationToken::new();
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(n)
            .run(cancel.clone()),
    );
    sleep(2 * SECOND).await;
    assert!(flag.load(Ordering::SeqCst));
    let text = logs.text();
    assert!(text.contains("was dropped before it completed"), "{text}");
    assert!(text.contains("path=root/n "), "{text}");

    cancel.cancel();
    run.await.unwrap().unwrap();
    let all = events.all().await;
    let lines: Vec<String> = all.iter().map(describe).collect();
    assert!(
        lines.contains(&"started root/n/x 0".to_string()),
        "{lines:?}"
    );
    assert!(!has_end_event(&all, "root/n/x"), "{lines:?}");
    assert!(lines.contains(&"stopped root/n".to_string()), "{lines:?}");
}

/// Test 53: `Escalation::source` gives the error of the child at the bottom.
#[tokio::test(start_paused = true)]
async fn test_53_source_is_the_error_at_the_bottom() {
    let events = Events::new();
    let n = nested("n", SupervisorConfig::default(), events.emitter(), |_| {
        vec![fails_now("leaf", Severity::Fatal)]
    });
    let escalation = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(n)
        .run(CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(escalation.path.to_string(), "root/n/leaf");
    let source = escalation.source().expect("the escalation has a source");
    let error = source.downcast_ref::<TestError>().expect("a TestError");
    assert_eq!(error.0, Severity::Fatal);
}

/// Test 53, second part: a `TooManyRestarts` of a nested supervisor gives an `Escalation`
/// with the path of the nested supervisor. Its `last` holds the inner `Escalation`.
#[tokio::test(start_paused = true)]
async fn test_53_too_many_restarts_of_a_nested_supervisor() {
    let events = Events::new();
    let n = nested("n", limit(0), events.emitter(), |_| {
        vec![fails_now("leaf", Severity::Recoverable)]
    });
    let escalation = Supervisor::root("root", limit(1), events.emitter())
        .child(n)
        .run(CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(escalation.path.to_string(), "root/n");
    // `source()` gives the error inside `last`: the inner `Escalation`. Its chain holds the
    // error at the bottom.
    let source = escalation.source().expect("the escalation has a source");
    assert!(source.downcast_ref::<Escalation>().is_some());
    assert!(chain_has_test_error(&escalation));
    let ChildFailure::TooManyRestarts { restarts, last } = &escalation.failure else {
        panic!("not TooManyRestarts: {escalation}");
    };
    assert_eq!(*restarts, 1);
    let ChildFailure::Error { error, .. } = last.as_ref() else {
        panic!("not an error: {last}");
    };
    let inner = error
        .downcast_ref::<Escalation>()
        .expect("the inner Escalation");
    assert_eq!(inner.path.to_string(), "root/n/leaf");
    assert!(matches!(
        inner.failure,
        ChildFailure::TooManyRestarts { restarts: 0, .. }
    ));
    assert_eq!(
        escalation.to_string(),
        "root/n: too many restarts (1 with no stable run), last: \
         root/n/leaf: too many restarts (0 with no stable run), last: test error (Recoverable)"
    );
}

/// The error of a child that wraps the `Escalation` of its nested supervisor, as
/// `StackError` in section 8.4 of the design.
#[derive(Debug, thiserror::Error)]
enum StackError {
    #[error("the work escalated")]
    Work(#[source] Escalation),
}

impl Classify for StackError {
    fn severity(&self) -> Severity {
        match self {
            StackError::Work(escalation) => escalation.severity(),
        }
    }
}

/// An error that holds the `Escalation` two `source()` levels down.
#[derive(Debug, thiserror::Error)]
#[error("the stack failed")]
struct Outer(#[source] StackError);

impl Classify for Outer {
    fn severity(&self) -> Severity {
        self.0.severity()
    }
}

/// A wrapper with `#[error(transparent)]`: its chain does not hold the `Escalation`.
#[derive(Debug, thiserror::Error)]
enum Transparent {
    #[error(transparent)]
    Work(Escalation),
}

impl Classify for Transparent {
    fn severity(&self) -> Severity {
        match self {
            Transparent::Work(escalation) => escalation.severity(),
        }
    }
}

/// A wrapper that says `Fatal` for each failure.
#[derive(Debug, thiserror::Error)]
#[error("the work escalated")]
struct AlwaysFatal(#[source] Escalation);

impl Classify for AlwaysFatal {
    fn severity(&self) -> Severity {
        Severity::Fatal
    }
}

/// A child `w` that runs a nested supervisor with `children`, and wraps its `Escalation`
/// with `wrap`.
fn wrapper<E, W, C>(emitter: Emitter<SupervisorEvent>, wrap: W, children: C) -> ChildSpec
where
    E: Classify + Error + Send + Sync + 'static,
    W: Fn(Escalation) -> E + Copy + Send + Sync + 'static,
    C: Fn() -> Vec<ChildSpec> + Send + Sync + 'static,
{
    let children = Arc::new(children);
    ChildSpec::new("w", Lifetime::UntilCancelled, move |ctx| {
        let (emitter, children) = (emitter.clone(), children.clone());
        async move {
            let mut supervisor = Supervisor::nested(&ctx, SupervisorConfig::default(), emitter);
            for child in children() {
                supervisor = supervisor.child(child);
            }
            supervisor.run(ctx.token()).await.map_err(wrap)
        }
    })
}

/// The root's result and events for a root with one child, the wrapper `w`, whose nested
/// supervisor has a child `leaf` with a fatal error.
async fn wrapped<E, W>(wrap: W) -> (Escalation, Vec<SupervisorEvent>)
where
    E: Classify + Error + Send + Sync + 'static,
    W: Fn(Escalation) -> E + Copy + Send + Sync + 'static,
{
    let events = Events::new();
    let w = wrapper(events.emitter(), wrap, || {
        vec![fails_now("leaf", Severity::Fatal)]
    });
    let escalation = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(w)
        .run(CancellationToken::new())
        .await
        .unwrap_err();
    (escalation, events.all().await)
}

/// Test 54: a child that wraps the `Escalation` of its nested supervisor with `#[source]`
/// escalates with the `Escalation` of the child at the bottom, not with a new one. The
/// `ChildFailed` of the wrapping child has the `Display` of the `Escalation` as its
/// message.
#[tokio::test(start_paused = true)]
async fn test_54_wrapped_escalation_is_found_in_the_chain() {
    let (escalation, events) = wrapped(StackError::Work).await;
    assert_eq!(escalation.path.to_string(), "root/w/leaf");
    assert_eq!(escalation.to_string(), "root/w/leaf: test error (Fatal)");
    let (summary, action) = &failures_of(&events, "root/w")[0];
    assert_eq!(summary.message, "root/w/leaf: test error (Fatal)");
    assert_eq!(summary.severity, Some(Severity::Fatal));
    assert_eq!(*action, Some(Action::Escalate));
}

/// Test 54: the `Escalation` two `source()` levels down.
#[tokio::test(start_paused = true)]
async fn test_54_escalation_two_levels_down_is_found() {
    let (escalation, events) = wrapped(|e| Outer(StackError::Work(e))).await;
    assert_eq!(escalation.path.to_string(), "root/w/leaf");
    assert_eq!(escalation.to_string(), "root/w/leaf: test error (Fatal)");
    let (summary, _) = &failures_of(&events, "root/w")[0];
    assert_eq!(summary.message, "root/w/leaf: test error (Fatal)");
}

/// Test 54: with `#[error(transparent)]`, the supervisor does not find the `Escalation`.
/// The root's `Escalation` has the path of the wrapping child.
#[tokio::test(start_paused = true)]
async fn test_54_transparent_wrapper_is_not_found() {
    let (escalation, _) = wrapped(Transparent::Work).await;
    assert_eq!(escalation.path.to_string(), "root/w");
    let ChildFailure::Error { error, .. } = &escalation.failure else {
        panic!("not an error: {escalation}");
    };
    assert!(error.downcast_ref::<Transparent>().is_some());
    assert_eq!(
        escalation.to_string(),
        "root/w: root/w/leaf: test error (Fatal)"
    );
}

/// Test 54: a wrapper that gives `Fatal` for a recoverable failure at the bottom makes its
/// direct parent `p` escalate. The root then restarts `p`, because it uses the severity at
/// the bottom.
#[tokio::test(start_paused = true)]
async fn test_54_wrapper_severity_applies_only_to_its_direct_parent() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let p = {
        let emitter = events.emitter();
        nested(
            "p",
            SupervisorConfig::default(),
            events.emitter(),
            move |_| {
                vec![wrapper(emitter.clone(), AlwaysFatal, || {
                    vec![fails_now("leaf", Severity::Recoverable).on_failure(|_| Action::Escalate)]
                })]
            },
        )
    };
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(p)
            .run(cancel.clone()),
    );
    sleep(SECOND).await;
    cancel.cancel();
    run.await.unwrap().unwrap();

    let all = events.all().await;
    let (summary, action) = &failures_of(&all, "root/p/w")[0];
    assert_eq!(summary.severity, Some(Severity::Fatal));
    assert_eq!(*action, Some(Action::Escalate));
    assert_eq!(summary.message, "root/p/w/leaf: test error (Recoverable)");
    let (summary, action) = &failures_of(&all, "root/p")[0];
    assert_eq!(summary.severity, Some(Severity::Recoverable));
    assert_eq!(*action, Some(Action::Restart));
    let lines: Vec<String> = all.iter().map(describe).collect();
    assert!(
        lines.contains(&"escalated root/p root/p/w/leaf".to_string()),
        "{lines:?}"
    );
    assert!(lines.contains(&"started root/p 1".to_string()), "{lines:?}");
}

/// Test 54 (review finding M1): a `TooManyRestarts` of a wrapping child keeps the path and
/// the cause of the failure at the bottom, in the text of the root's `Escalation`, in the
/// message of its `ChildFailed`, and in the `source()` chain.
#[tokio::test(start_paused = true)]
async fn test_54_too_many_restarts_of_a_wrapping_child_keeps_the_bottom_failure() {
    let events = Events::new();
    let w = wrapper(events.emitter(), StackError::Work, || {
        vec![fails_now("leaf", Severity::Recoverable).on_failure(|_| Action::Escalate)]
    });
    let escalation = Supervisor::root("root", limit(1), events.emitter())
        .child(w)
        .run(CancellationToken::new())
        .await
        .unwrap_err();

    assert_eq!(escalation.path.to_string(), "root/w");
    assert!(matches!(
        escalation.failure,
        ChildFailure::TooManyRestarts { .. }
    ));
    let text = escalation.to_string();
    assert!(
        text.contains("last: root/w/leaf: test error (Recoverable)"),
        "{text}"
    );
    let failures = failures_of(&events.all().await, "root/w");
    let (summary, _) = failures
        .iter()
        .find(|(summary, _)| summary.kind == FailureKind::TooManyRestarts)
        .expect("a TooManyRestarts of root/w");
    assert!(
        summary.message.contains("root/w/leaf: test error"),
        "{}",
        summary.message
    );
    assert!(chain_has_test_error(&escalation), "{text}");
}

/// True if the `source()` chain of the escalation holds a `TestError`.
fn chain_has_test_error(escalation: &Escalation) -> bool {
    let mut source = escalation.source();
    while let Some(error) = source {
        if error.downcast_ref::<TestError>().is_some() {
            return true;
        }
        source = error.source();
    }
    false
}

/// An error type that a rule always escalates.
#[derive(Debug, thiserror::Error)]
#[error("special")]
struct Special;

impl Classify for Special {
    fn severity(&self) -> Severity {
        Severity::Recoverable
    }
}

/// The rule of test 55: `Escalate` for `Special`, the default rule for each other failure.
fn special_rule(failure: &ChildFailure) -> Action {
    match failure {
        ChildFailure::Error { error, .. } if error.downcast_ref::<Special>().is_some() => {
            Action::Escalate
        }
        other => other.default_action(),
    }
}

/// The (kind, action) of each `ChildFailed` of `root/c`, for a root with `limit(1)` and
/// one child `c` with the rule of test 55. The root runs for 5 seconds.
async fn actions_55(child: ChildSpec) -> Vec<(FailureKind, Option<Action>)> {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let run = tokio::spawn(
        Supervisor::root("root", limit(1), events.emitter())
            .child(child.on_failure(special_rule))
            .run(cancel.clone()),
    );
    sleep(5 * SECOND).await;
    cancel.cancel();
    let _ = run.await.unwrap();
    failures_of(&events.all().await, "root/c")
        .into_iter()
        .map(|(summary, action)| (summary.kind, action))
        .collect()
}

/// Test 55: a rule that gives `Escalate` for one error type and `default_action()` for the
/// other failures gives the actions of the table of section 5.4 for the other failures.
#[tokio::test(start_paused = true)]
async fn test_55_rule_with_default_action_for_the_other_failures() {
    use Action::{Escalate, Restart};
    use FailureKind::{Error, ExitedEarly, Panicked, TooManyRestarts};

    let special = ChildSpec::new("c", Lifetime::UntilCancelled, |_ctx| async {
        Err::<(), _>(Special)
    });
    assert_eq!(actions_55(special).await, [(Error, Some(Escalate))]);

    // A recoverable error restarts. The second failure exceeds `limit(1)`, and
    // `TooManyRestarts` escalates.
    assert_eq!(
        actions_55(fails_now("c", Severity::Recoverable)).await,
        [
            (Error, Some(Restart)),
            (Error, Some(Restart)),
            (TooManyRestarts, Some(Escalate)),
        ]
    );
    assert_eq!(
        actions_55(fails_now("c", Severity::Fatal)).await,
        [(Error, Some(Escalate))]
    );
    let panics = ChildSpec::new("c", Lifetime::UntilCancelled, |_ctx| async {
        panic!("the child panicked");
        #[allow(unreachable_code)]
        Ok::<(), Infallible>(())
    });
    assert_eq!(actions_55(panics).await, [(Panicked, Some(Escalate))]);
    let exits = ChildSpec::new("c", Lifetime::UntilCancelled, |_ctx| async {
        Ok::<(), Infallible>(())
    });
    assert_eq!(
        actions_55(exits).await,
        [
            (ExitedEarly, Some(Restart)),
            (ExitedEarly, Some(Restart)),
            (TooManyRestarts, Some(Escalate)),
        ]
    );
}

/// Test 55, second part: the rule gives the action of section 6.3 for the `Escalation` of
/// a nested supervisor: a recoverable failure at the bottom restarts it.
#[tokio::test(start_paused = true)]
async fn test_55_rule_with_a_nested_supervisor() {
    let events = Events::new();
    let c = nested("c", SupervisorConfig::default(), events.emitter(), |_| {
        vec![fails_now("leaf", Severity::Recoverable).on_failure(|_| Action::Escalate)]
    });
    let actions = actions_55(c).await;
    assert_eq!(actions[0], (FailureKind::Error, Some(Action::Restart)));
}

/// Test 56: the root aborts a nested supervisor. Its child `x` gets no end event. The root
/// still waits for `x` (test 51), and logs an error every 10 seconds while it waits.
///
/// This test uses a multi-thread runtime and the real time, for the reason of test 51. It
/// takes 11 seconds: the `Drop` of `x` blocks for longer than the 10 seconds of the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_56_aborted_nested_supervisor_gives_no_end_event_to_its_children() {
    let logs = Logs::default();
    let events = Events::new();
    let done = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let run = tokio::spawn(
        aborted_tree(&events, Duration::from_secs(13), &done)
            .run(cancel.clone())
            .with_subscriber(logs.subscriber()),
    );
    sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();

    assert!(done.load(Ordering::SeqCst), "the root did not wait for x");
    let text = logs.text();
    assert!(
        text.contains("the root supervisor still waits for tasks of the tree"),
        "{text}"
    );
    let all = events.all().await;
    let lines: Vec<String> = all.iter().map(describe).collect();
    assert_eq!(count(&lines, "aborted root/outer 100ms"), 1, "{lines:?}");
    assert!(
        lines.contains(&"started root/outer/x 0".to_string()),
        "{lines:?}"
    );
    assert!(!has_end_event(&all, "root/outer/x"), "{lines:?}");
}

/// Review finding: on a multi-thread runtime, the parent sends `ChildStarted` for a child
/// before the nested supervisor of the child sends `ChildStarted` for its own children.
/// The task of a child can run on another thread at once, so the test repeats the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parent_sends_child_started_before_the_nested_supervisor() {
    for _ in 0..500 {
        let events = Events::new();
        let cancel = CancellationToken::new();
        let group = nested("n", SupervisorConfig::default(), events.emitter(), |_| {
            vec![idle("inner")]
        });
        let run = tokio::spawn(
            Supervisor::root("root", SupervisorConfig::default(), events.emitter())
                .child(group)
                .run(cancel.clone()),
        );
        events
            .recorder
            .wait_for_matches(2, |event| {
                matches!(event, SupervisorEvent::ChildStarted { .. })
            })
            .await;
        let lines = events.lines().await;
        assert_eq!(lines[..2], ["started root/n 0", "started root/n/inner 0"]);
        cancel.cancel();
        run.await.unwrap().unwrap();
    }
}
