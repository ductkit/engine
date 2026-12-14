//! Tests 1 to 13 of the design (section 11, "Start and cancel").

#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::convert::Infallible;
use std::future::{Future, poll_fn};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use common::{Events, Log, TestError, dynamic, idle, key_set, slow_stop, stuck};
use ductkit_observer::testing::Recorder;
use ductkit_observer::{Emitter, Observer, async_trait};
use ductkit_supervisor::{
    Backoff, ChildSpec, ChildTemplate, Lifetime, RestartLimit, Severity, ShutdownOrder, Supervisor,
    SupervisorConfig, SupervisorEvent,
};
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;

fn config(order: ShutdownOrder) -> SupervisorConfig {
    SupervisorConfig {
        shutdown_order: Some(order),
        ..Default::default()
    }
}

/// Test 1: `run` starts each child in the order of `child`, with `attempt` 0.
#[tokio::test(start_paused = true)]
async fn test_01_children_start_in_order() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let supervisor = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(idle("a"))
        .child(idle("b"))
        .child(idle("c"));
    let run = tokio::spawn(supervisor.run(cancel.clone()));

    sleep(Duration::from_secs(1)).await;
    assert_eq!(
        events.lines().await,
        ["started root/a 0", "started root/b 0", "started root/c 0"]
    );

    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 2: `Reverse` stops the children from the last to the first, one at a time.
#[tokio::test(start_paused = true)]
async fn test_02_reverse_order() {
    let events = Events::new();
    let log = Log::new();
    let cancel = CancellationToken::new();
    let second = Duration::from_secs(1);
    let supervisor = Supervisor::root("root", config(ShutdownOrder::Reverse), events.emitter())
        .child(slow_stop("a", second, &log))
        .child(slow_stop("b", second, &log))
        .child(slow_stop("c", second, &log));
    let run = tokio::spawn(supervisor.run(cancel.clone()));
    sleep(second).await;

    cancel.cancel();
    let started = Instant::now();
    run.await.unwrap().unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(3));
    assert_eq!(
        log.lines(),
        [
            "cancel c @ 1000",
            "end c @ 2000",
            "cancel b @ 2000",
            "end b @ 3000",
            "cancel a @ 3000",
            "end a @ 4000",
        ]
    );
    let lines = events.lines().await;
    assert_eq!(
        lines[3..],
        ["stopped root/c", "stopped root/b", "stopped root/a"]
    );
}

/// Test 3: in `Reverse` order, a child that restarted counts as started at its restart.
#[tokio::test(start_paused = true)]
async fn test_03_reverse_order_uses_the_restart() {
    let events = Events::new();
    let log = Log::new();
    let cancel = CancellationToken::new();
    let fails_once = {
        let log = log.clone();
        ChildSpec::new("a", Lifetime::UntilCancelled, move |ctx| {
            let log = log.clone();
            async move {
                if ctx.attempt() == 0 {
                    sleep(Duration::from_secs(1)).await;
                    return Err(TestError(Severity::Recoverable));
                }
                ctx.cancelled().await;
                log.push("cancel a");
                sleep(Duration::from_secs(1)).await;
                log.push("end a");
                Ok(())
            }
        })
    };
    let supervisor = Supervisor::root("root", config(ShutdownOrder::Reverse), events.emitter())
        .child(fails_once)
        .child(slow_stop("b", Duration::from_secs(1), &log));
    let run = tokio::spawn(supervisor.run(cancel.clone()));

    sleep(Duration::from_secs(5)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        log.lines(),
        [
            "cancel a @ 5000",
            "end a @ 6000",
            "cancel b @ 6000",
            "end b @ 7000"
        ]
    );
}

/// Test 4: `Parallel` cancels all children at the same time.
#[tokio::test(start_paused = true)]
async fn test_04_parallel_order() {
    let events = Events::new();
    let log = Log::new();
    let cancel = CancellationToken::new();
    let supervisor = Supervisor::root("root", config(ShutdownOrder::Parallel), events.emitter())
        .child(slow_stop("a", Duration::from_secs(1), &log))
        .child(slow_stop("b", Duration::from_secs(2), &log))
        .child(slow_stop("c", Duration::from_secs(3), &log));
    let run = tokio::spawn(supervisor.run(cancel.clone()));
    sleep(Duration::from_secs(1)).await;

    cancel.cancel();
    let started = Instant::now();
    run.await.unwrap().unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(3));
    let cancels: Vec<_> = log
        .lines()
        .into_iter()
        .filter(|line| line.starts_with("cancel"))
        .collect();
    assert_eq!(
        cancels,
        ["cancel a @ 1000", "cancel b @ 1000", "cancel c @ 1000"]
    );
    let mut stopped: Vec<_> = events
        .lines()
        .await
        .into_iter()
        .filter(|line| line.starts_with("stopped"))
        .collect();
    stopped.sort();
    assert_eq!(
        stopped,
        ["stopped root/a", "stopped root/b", "stopped root/c"]
    );
}

/// Test 5: `Stages` stops stage 0 at the same time, then stage 1.
#[tokio::test(start_paused = true)]
async fn test_05_stages_order() {
    let events = Events::new();
    let log = Log::new();
    let cancel = CancellationToken::new();
    let supervisor = Supervisor::root("root", config(ShutdownOrder::Stages), events.emitter())
        .child(slow_stop("late", Duration::from_secs(1), &log).stop_stage(1))
        .child(slow_stop("b", Duration::from_secs(1), &log))
        .child(slow_stop("c", Duration::from_secs(2), &log).stop_stage(0));
    let run = tokio::spawn(supervisor.run(cancel.clone()));
    sleep(Duration::from_secs(1)).await;

    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        log.lines(),
        [
            "cancel b @ 1000",
            "cancel c @ 1000",
            "end b @ 2000",
            "end c @ 3000",
            "cancel late @ 3000",
            "end late @ 4000",
        ]
    );
}

/// Test 6: a child that does not end in its `shutdown_timeout` is aborted, in each order.
#[tokio::test(start_paused = true)]
async fn test_06_abort_after_the_timeout_in_each_order() {
    for order in [
        ShutdownOrder::Reverse,
        ShutdownOrder::Parallel,
        ShutdownOrder::Stages,
    ] {
        let events = Events::new();
        let log = Log::new();
        let dropped = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let supervisor = Supervisor::root("root", config(order), events.emitter())
            .child(slow_stop("a", Duration::from_secs(1), &log))
            .child(stuck("stuck", &dropped).shutdown_timeout(Duration::from_secs(2)));
        let run = tokio::spawn(supervisor.run(cancel.clone()));
        sleep(Duration::from_secs(1)).await;

        cancel.cancel();
        let started = Instant::now();
        run.await.unwrap().unwrap();
        assert!(
            dropped.load(Ordering::SeqCst),
            "{order:?}: the Drop did not run"
        );
        let expected = match order {
            ShutdownOrder::Reverse => Duration::from_secs(3),
            _ => Duration::from_secs(2),
        };
        assert_eq!(started.elapsed(), expected, "{order:?}");
        let lines = events.lines().await;
        let aborted: Vec<_> = lines
            .iter()
            .filter(|line| line.starts_with("aborted"))
            .collect();
        assert_eq!(aborted, ["aborted root/stuck 2s"], "{order:?}");
        assert!(
            !lines.contains(&"stopped root/stuck".to_string()),
            "{order:?}"
        );
        assert!(lines.contains(&"stopped root/a".to_string()), "{order:?}");
    }
}

/// A value whose `Drop` blocks until another thread sends a signal.
struct BlockingDrop {
    signal: std::sync::mpsc::Receiver<()>,
    done: Arc<AtomicBool>,
}

impl Drop for BlockingDrop {
    fn drop(&mut self) {
        let _ = self.signal.recv();
        self.done.store(true, Ordering::SeqCst);
    }
}

/// Test 7: after an abort, `run` does not return before the task has ended.
///
/// This test uses a multi-thread runtime and the real time. In the paused time, the runtime
/// has one thread, and the `Drop` that blocks also blocks `run`, so the test cannot fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_07_run_waits_for_the_end_of_an_aborted_task() {
    let events = Events::new();
    let done = Arc::new(AtomicBool::new(false));
    let (signal, wait) = std::sync::mpsc::channel::<()>();
    let wait = Arc::new(std::sync::Mutex::new(Some(wait)));
    let child = {
        let (done, wait) = (done.clone(), wait.clone());
        ChildSpec::new("blocks", Lifetime::UntilCancelled, move |_ctx| {
            let guard = BlockingDrop {
                signal: wait.lock().unwrap().take().unwrap(),
                done: done.clone(),
            };
            async move {
                let _guard = guard;
                std::future::pending::<()>().await;
                Ok::<(), Infallible>(())
            }
        })
        .shutdown_timeout(Duration::from_millis(200))
    };
    let cancel = CancellationToken::new();
    let supervisor =
        Supervisor::root("root", config(ShutdownOrder::Parallel), events.emitter()).child(child);
    let run = tokio::spawn(supervisor.run(cancel.clone()));
    sleep(Duration::from_millis(100)).await;

    // The signal comes from another thread, 300 ms after the abort.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        let _ = signal.send(());
    });
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert!(
        done.load(Ordering::SeqCst),
        "run returned before the Drop ended"
    );
    assert!(
        events
            .lines()
            .await
            .contains(&"aborted root/blocks 200ms".to_string())
    );
}

/// Test 7, second part: a nested supervisor also waits for the end of its aborted task. The
/// root's tracker does not hide a fault here: in `Reverse` order, the root cancels `first`
/// only after `group` has ended, and `first` checks that the `Drop` has ended then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_07_nested_supervisor_waits_for_the_end_of_an_aborted_task() {
    let events = Events::new();
    let done = Arc::new(AtomicBool::new(false));
    let (signal, wait) = std::sync::mpsc::channel::<()>();
    let wait = Arc::new(std::sync::Mutex::new(Some(wait)));
    let blocks = {
        let (done, wait) = (done.clone(), wait.clone());
        ChildSpec::new("blocks", Lifetime::UntilCancelled, move |_ctx| {
            let guard = BlockingDrop {
                signal: wait.lock().unwrap().take().unwrap(),
                done: done.clone(),
            };
            async move {
                let _guard = guard;
                std::future::pending::<()>().await;
                Ok::<(), Infallible>(())
            }
        })
        .shutdown_timeout(Duration::from_millis(200))
    };
    let blocks = Arc::new(std::sync::Mutex::new(Some(blocks)));
    let group = {
        let emitter = events.emitter();
        ChildSpec::new("group", Lifetime::UntilCancelled, move |ctx| {
            let emitter = emitter.clone();
            let blocks = blocks.lock().unwrap().take().unwrap();
            async move {
                Supervisor::nested(&ctx, SupervisorConfig::default(), emitter)
                    .child(blocks)
                    .run(ctx.token())
                    .await
            }
        })
    };
    let seen_at_cancel = Arc::new(std::sync::Mutex::new(None));
    let first = {
        let (done, seen) = (done.clone(), seen_at_cancel.clone());
        ChildSpec::new("first", Lifetime::UntilCancelled, move |ctx| {
            let (done, seen) = (done.clone(), seen.clone());
            async move {
                ctx.cancelled().await;
                *seen.lock().unwrap() = Some(done.load(Ordering::SeqCst));
                Ok::<(), Infallible>(())
            }
        })
    };
    let cancel = CancellationToken::new();
    let supervisor = Supervisor::root("root", config(ShutdownOrder::Reverse), events.emitter())
        .child(first)
        .child(group);
    let run = tokio::spawn(supervisor.run(cancel.clone()));
    sleep(Duration::from_millis(100)).await;

    // The signal comes from another thread, 300 ms after the abort.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        let _ = signal.send(());
    });
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        *seen_at_cancel.lock().unwrap(),
        Some(true),
        "the root cancelled the next child before the Drop of the aborted task ended"
    );
    let lines = events.lines().await;
    assert!(
        lines.contains(&"aborted root/group/blocks 200ms".to_string()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"stopped root/group".to_string()),
        "{lines:?}"
    );
}

/// Test 8: `run` with no children returns only after the cancel, and its loop does not spin.
#[tokio::test(start_paused = true)]
async fn test_08_no_children_waits_for_the_cancel() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let polls = Arc::new(AtomicUsize::new(0));
    let mut run = Box::pin(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter()).run(cancel.clone()),
    );
    let counted = {
        let polls = polls.clone();
        poll_fn(move |cx| {
            polls.fetch_add(1, Ordering::SeqCst);
            run.as_mut().poll(cx)
        })
    };
    let run = tokio::spawn(counted);

    sleep(Duration::from_secs(3600)).await;
    assert!(!run.is_finished());
    assert!(polls.load(Ordering::SeqCst) <= 3, "{polls:?} polls");

    cancel.cancel();
    run.await.unwrap().unwrap();
    assert!(polls.load(Ordering::SeqCst) <= 5, "{polls:?} polls");
}

/// Test 9: the defaults. Without `shutdown_order`, a `Supervisor` stops in `Reverse`
/// order; a child gets 10 seconds to stop; the backoff stops at 5 seconds.
#[tokio::test(start_paused = true)]
async fn test_09_defaults() {
    let defaults = SupervisorConfig::default();
    assert_eq!(
        defaults.restart_limit,
        RestartLimit {
            max_restarts: 5,
            stable_after: Duration::from_secs(600)
        }
    );
    assert_eq!(
        defaults.backoff,
        Backoff {
            initial: Duration::from_millis(100),
            max: Duration::from_secs(5)
        }
    );
    assert_eq!(defaults.shutdown_order, None);
    assert!(!defaults.exit_when_done);

    // The order: Reverse. The time limit: 10 seconds.
    let events = Events::new();
    let log = Log::new();
    let dropped = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let supervisor = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(slow_stop("a", Duration::from_secs(1), &log))
        .child(slow_stop("b", Duration::from_secs(1), &log))
        .child(stuck("stuck", &dropped));
    let run = tokio::spawn(supervisor.run(cancel.clone()));
    sleep(Duration::from_secs(1)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        log.lines(),
        [
            "cancel b @ 11000",
            "end b @ 12000",
            "cancel a @ 12000",
            "end a @ 13000"
        ]
    );
    assert!(
        events
            .lines()
            .await
            .contains(&"aborted root/stuck 10s".to_string())
    );

    // The backoff: at most 5 seconds, with a larger restart limit.
    let events = Events::new();
    let cancel = CancellationToken::new();
    let config = SupervisorConfig {
        restart_limit: RestartLimit {
            max_restarts: 100,
            stable_after: Duration::from_secs(600),
        },
        ..Default::default()
    };
    let fails = ChildSpec::new("fails", Lifetime::UntilCancelled, |_ctx| async {
        Err::<(), _>(TestError(Severity::Recoverable))
    });
    let run = tokio::spawn(
        Supervisor::root("root", config, events.emitter())
            .child(fails)
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(120)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    let delays: Vec<Duration> = events
        .all()
        .await
        .into_iter()
        .filter_map(|event| match event {
            SupervisorEvent::ChildRestarting { delay, .. } => Some(delay),
            _ => None,
        })
        .collect();
    assert!(delays.len() > 10, "{} restarts", delays.len());
    for (n, delay) in delays.iter().enumerate() {
        let full = Duration::from_millis(100)
            .saturating_mul(1 << n.min(20))
            .min(Duration::from_secs(5));
        assert!(
            *delay >= full / 2 && *delay <= full,
            "restart {n}: {delay:?} not in [{:?}, {full:?}]",
            full / 2
        );
    }
}

/// Test 9: without `shutdown_order`, a `DynamicSupervisor` stops in `Parallel` order. With
/// children that take 1, 2 and 3 seconds to stop, `run` returns after 3 seconds, not 6. A
/// template child gets 10 seconds to stop by default.
#[tokio::test(start_paused = true)]
async fn test_09_dynamic_supervisor_stops_in_parallel_order() {
    let events = Events::new();
    let log = Log::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["1", "2", "3"]);
    let template = {
        let log = log.clone();
        move |_| {
            let log = log.clone();
            ChildTemplate::new(Lifetime::UntilCancelled, move |key: String, ctx| {
                let log = log.clone();
                async move {
                    ctx.cancelled().await;
                    log.push(format!("cancel {key}"));
                    let seconds: u64 = key.parse().unwrap();
                    sleep(Duration::from_secs(seconds)).await;
                    log.push(format!("end {key}"));
                    Ok::<(), Infallible>(())
                }
            })
        }
    };
    let child = dynamic(
        "accounts",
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
    sleep(Duration::from_secs(1)).await;
    let start = Instant::now();
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(3));
    assert_eq!(
        log.lines(),
        [
            "cancel 1 @ 1000",
            "cancel 2 @ 1000",
            "cancel 3 @ 1000",
            "end 1 @ 2000",
            "end 2 @ 3000",
            "end 3 @ 4000"
        ]
    );

    // The time limit of a template child: 10 seconds.
    let events = Events::new();
    let cancel = CancellationToken::new();
    let dropped = Arc::new(AtomicBool::new(false));
    let set = key_set(&["stuck"]);
    let template = {
        let dropped = dropped.clone();
        move |_| {
            let dropped = dropped.clone();
            ChildTemplate::new(Lifetime::UntilCancelled, move |_key: String, _ctx| {
                let guard = common::DropFlag(dropped.clone());
                async move {
                    let _guard = guard;
                    std::future::pending::<()>().await;
                    Ok::<(), Infallible>(())
                }
            })
        }
    };
    // The time limit of the nested supervisor is longer than the limits of its children.
    let child = dynamic(
        "accounts",
        SupervisorConfig::default(),
        events.emitter(),
        &set,
        template,
    )
    .shutdown_timeout(Duration::from_secs(20));
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(1)).await;
    let start = Instant::now();
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(10));
    assert!(dropped.load(Ordering::SeqCst));
    assert!(
        events
            .lines()
            .await
            .contains(&"aborted root/accounts/stuck 10s".to_string())
    );
}

/// An observer that blocks in `observe` until a gate opens.
struct Blocking {
    gate: tokio::sync::watch::Receiver<bool>,
    recorder: Recorder<SupervisorEvent>,
}

#[async_trait]
impl Observer<SupervisorEvent> for Blocking {
    async fn observe(&self, event: SupervisorEvent) {
        let _ = self.gate.clone().wait_for(|open| *open).await;
        self.recorder.observe(event).await;
    }
}

/// Test 10: an observer that blocks does not delay the cancels, the time limits and the aborts.
#[tokio::test(start_paused = true)]
async fn test_10_blocking_observer_does_not_delay_the_loop() {
    let (open, gate) = tokio::sync::watch::channel(false);
    let recorder = Recorder::new();
    let (emitter, _drain) = Emitter::new(Arc::new(Blocking {
        gate,
        recorder: recorder.clone(),
    }));
    let log = Log::new();
    let dropped = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let supervisor = Supervisor::root("root", config(ShutdownOrder::Reverse), emitter.clone())
        .child(slow_stop("a", Duration::from_secs(1), &log))
        .child(stuck("stuck", &dropped).shutdown_timeout(Duration::from_secs(2)));
    let run = tokio::spawn(supervisor.run(cancel.clone()));
    sleep(Duration::from_secs(1)).await;

    cancel.cancel();
    let started = Instant::now();
    run.await.unwrap().unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(3));
    assert!(dropped.load(Ordering::SeqCst));
    assert_eq!(log.lines(), ["cancel a @ 3000", "end a @ 4000"]);

    open.send(true).unwrap();
    emitter.flush().await;
    let lines: Vec<_> = recorder.events().iter().map(common::describe).collect();
    assert!(lines.contains(&"aborted root/stuck 2s".to_string()));
    assert!(lines.contains(&"stopped root/a".to_string()));
}

/// Test 11: a cancel of `ChildContext::token` reaches only the holders of that token.
#[tokio::test(start_paused = true)]
async fn test_11_child_token_cancel_stays_local() {
    let events = Events::new();
    let log = Log::new();
    let child = {
        let log = log.clone();
        ChildSpec::new("a", Lifetime::UntilCancelled, move |ctx| {
            let log = log.clone();
            async move {
                let token = ctx.token();
                let other = ctx.token();
                token.cancel();
                log.push(format!("token {}", token.is_cancelled()));
                log.push(format!("other {}", other.is_cancelled()));
                tokio::select! {
                    _ = ctx.cancelled() => log.push("own cancel early"),
                    _ = sleep(Duration::from_secs(5)) => log.push("still running"),
                }
                ctx.cancelled().await;
                log.push("own cancel");
                Ok::<(), Infallible>(())
            }
        })
    };
    let cancel = CancellationToken::new();
    let supervisor = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(child)
        .child(slow_stop("b", Duration::ZERO, &log));
    let run = tokio::spawn(supervisor.run(cancel.clone()));
    sleep(Duration::from_secs(10)).await;

    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        log.lines(),
        [
            "token true @ 0",
            "other false @ 0",
            "still running @ 5000",
            "cancel b @ 10000",
            "end b @ 10000",
            "own cancel @ 10000",
        ]
    );
}

/// A child that holds `value` in its future and waits for its cancel.
fn holds(name: &str, value: &Arc<()>) -> ChildSpec {
    let value = value.clone();
    ChildSpec::new(name, Lifetime::UntilCancelled, move |ctx| {
        let value = value.clone();
        async move {
            let _value = value;
            ctx.cancelled().await;
            Ok::<(), Infallible>(())
        }
    })
}

/// A value that holds `value` and takes 200 ms of real time to drop.
struct SlowDrop(#[allow(dead_code, reason = "held for its strong count")] Arc<()>);

impl Drop for SlowDrop {
    fn drop(&mut self) {
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The tree of test 12: the root has `outer` (a nested supervisor with the leaves `x` and
/// `y`) and `a`. `outer` stops last.
fn tree_12(events: &Events, value: &Arc<()>, leaves_stop: bool) -> Supervisor {
    let leaf = {
        let value = value.clone();
        move |name: &str| {
            let value = value.clone();
            ChildSpec::new(name, Lifetime::UntilCancelled, move |ctx| {
                let guard = SlowDrop(value.clone());
                async move {
                    let _guard = guard;
                    if leaves_stop {
                        ctx.cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                    Ok::<(), Infallible>(())
                }
            })
            .shutdown_timeout(Duration::from_secs(60))
        }
    };
    let emitter = events.emitter();
    let outer = ChildSpec::new("outer", Lifetime::UntilCancelled, move |ctx| {
        let (emitter, leaf) = (emitter.clone(), leaf.clone());
        async move {
            Supervisor::nested(&ctx, SupervisorConfig::default(), emitter)
                .child(leaf("x"))
                .child(leaf("y"))
                .run(ctx.token())
                .await
        }
    })
    .shutdown_timeout(Duration::from_millis(100));
    Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(outer)
        .child(holds("a", value))
}

/// Test 12, first part: when the root's `run` returns after a normal stop, no task of the
/// tree runs.
#[tokio::test(start_paused = true)]
async fn test_12_no_task_of_the_tree_runs_after_the_root() {
    let events = Events::new();
    let value = Arc::new(());
    let cancel = CancellationToken::new();
    let run = tokio::spawn(tree_12(&events, &value, true).run(cancel.clone()));
    sleep(Duration::from_secs(1)).await;
    // The children, the grandchildren and the functions of the specs hold clones.
    assert!(Arc::strong_count(&value) > 3);

    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(Arc::strong_count(&value), 1);
    let lines = events.lines().await;
    assert!(
        lines.contains(&"stopped root/outer/x".to_string()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"stopped root/outer".to_string()),
        "{lines:?}"
    );
}

/// Test 12, second part: the root aborts `outer`, so nothing in `outer` waits for the
/// grandchildren. The root's `run` still returns only after each grandchild has ended.
///
/// This part uses a multi-thread runtime and the real time. In the paused time, the runtime
/// has one thread, and it always runs the aborted grandchildren before the root, so the test
/// cannot see a root that does not wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_12_no_task_of_the_tree_runs_after_the_root_after_an_abort() {
    let events = Events::new();
    let value = Arc::new(());
    let cancel = CancellationToken::new();
    let canceller = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        })
    };
    tree_12(&events, &value, false).run(cancel).await.unwrap();
    assert_eq!(Arc::strong_count(&value), 1);
    canceller.await.unwrap();
    let lines = events.lines().await;
    assert!(
        lines.contains(&"aborted root/outer 100ms".to_string()),
        "{lines:?}"
    );
}

/// A child with `Lifetime::UntilDone` that returns `Ok` after `after`.
fn done_after(name: &str, after: Duration) -> ChildSpec {
    ChildSpec::new(name, Lifetime::UntilDone, move |_ctx| async move {
        sleep(after).await;
        Ok::<(), Infallible>(())
    })
}

/// Test 13: with `exit_when_done`, `run` returns when each child is done. Without it, `run`
/// waits for the cancel.
#[tokio::test(start_paused = true)]
async fn test_13_exit_when_done() {
    let events = Events::new();
    let config = SupervisorConfig {
        exit_when_done: true,
        ..Default::default()
    };
    let started = Instant::now();
    Supervisor::root("root", config, events.emitter())
        .child(done_after("a", Duration::from_secs(1)))
        .child(done_after("b", Duration::from_secs(2)))
        .run(CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "started root/b 0",
            "done root/a",
            "done root/b"
        ]
    );

    let events = Events::new();
    let cancel = CancellationToken::new();
    let run = tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(done_after("a", Duration::from_secs(1)))
            .child(done_after("b", Duration::from_secs(2)))
            .run(cancel.clone()),
    );
    sleep(Duration::from_secs(3600)).await;
    assert!(!run.is_finished());
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(
        events.lines().await,
        [
            "started root/a 0",
            "started root/b 0",
            "done root/a",
            "done root/b"
        ]
    );
}
