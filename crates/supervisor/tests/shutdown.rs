//! Regression tests for children that end on their own during the shutdown (design section
//! 6.4: "While the supervisor waits for one child, it also gets the ends of other children.
//! They do not start a restart.").

#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::convert::Infallible;
use std::time::Duration;

use common::{Events, Log, TestError, slow_stop};
use ductkit_supervisor::{
    ChildSpec, Lifetime, Severity, ShutdownOrder, Supervisor, SupervisorConfig,
};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

fn config(order: ShutdownOrder) -> SupervisorConfig {
    SupervisorConfig {
        shutdown_order: Some(order),
        ..Default::default()
    }
}

/// A child that ignores its cancel and returns an error with `severity` after `after`.
fn fails_after(name: &str, after: Duration, severity: Severity) -> ChildSpec {
    ChildSpec::new(name, Lifetime::UntilCancelled, move |_ctx| async move {
        sleep(after).await;
        Err::<(), _>(TestError(severity))
    })
}

/// A child with `Lifetime::UntilDone` that ignores its cancel and is done after `after`.
fn done_after(name: &str, after: Duration) -> ChildSpec {
    ChildSpec::new(name, Lifetime::UntilDone, move |_ctx| async move {
        sleep(after).await;
        Ok::<(), Infallible>(())
    })
}

/// In `Reverse` order, a child that is not cancelled yet fails while an earlier child stops.
#[tokio::test(start_paused = true)]
async fn reverse_child_fails_before_its_cancel() {
    let events = Events::new();
    let log = Log::new();
    let cancel = CancellationToken::new();
    let supervisor = Supervisor::root("root", config(ShutdownOrder::Reverse), events.emitter())
        .child(fails_after(
            "a",
            Duration::from_millis(1500),
            Severity::Recoverable,
        ))
        .child(slow_stop("b", Duration::from_secs(2), &log));
    let run = tokio::spawn(supervisor.run(cancel.clone()));
    sleep(Duration::from_secs(1)).await;

    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "started root/b 0",
            "failed root/a Error None",
            "stopped root/b",
        ]
    );
}

/// In `Stages` order, a child of stage 1 fails while stage 0 stops.
#[tokio::test(start_paused = true)]
async fn stages_child_of_a_later_stage_fails() {
    let events = Events::new();
    let log = Log::new();
    let cancel = CancellationToken::new();
    let supervisor = Supervisor::root("root", config(ShutdownOrder::Stages), events.emitter())
        .child(fails_after("a", Duration::from_millis(1500), Severity::Recoverable).stop_stage(1))
        .child(slow_stop("b", Duration::from_secs(2), &log));
    let run = tokio::spawn(supervisor.run(cancel.clone()));
    sleep(Duration::from_secs(1)).await;

    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "started root/b 0",
            "failed root/a Error None",
            "stopped root/b",
        ]
    );
}

/// During the shutdown of an escalation, a child with `Lifetime::UntilDone` becomes done.
#[tokio::test(start_paused = true)]
async fn escalation_child_becomes_done_during_the_shutdown() {
    let events = Events::new();
    let log = Log::new();
    let supervisor = Supervisor::root("root", config(ShutdownOrder::Reverse), events.emitter())
        .child(done_after("d", Duration::from_millis(1500)))
        .child(fails_after("c", Duration::from_secs(1), Severity::Fatal))
        .child(slow_stop("e", Duration::from_secs(2), &log));

    let escalation = supervisor.run(CancellationToken::new()).await.unwrap_err();
    assert_eq!(escalation.path.to_string(), "root/c");
    assert_eq!(
        events.lines().await,
        [
            "started root/d 0",
            "started root/c 0",
            "started root/e 0",
            "failed root/c Error Some(Escalate)",
            "done root/d",
            "stopped root/e",
            "escalated root root/c",
        ]
    );
}
