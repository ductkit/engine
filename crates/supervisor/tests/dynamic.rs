//! Tests 57 to 75 of the design (section 11, "Dynamic supervisor"): the key set, the
//! children of the keys, rejected keys, the restart limit of each child, and the shutdown.

#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::fmt;
use std::future::{Future, poll_fn};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Events, Log, TestError, count, dynamic, idle_template, key_set};
use ductkit_supervisor::{
    Action, Backoff, ChildFailure, ChildSpec, ChildTemplate, DynamicSupervisor, Escalation, KeySet,
    Lifetime, Severity, Supervisor, SupervisorConfig, SupervisorEvent,
};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

const MS: Duration = Duration::from_millis(1);
const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

/// Runs a root with one child, in a task.
fn spawn_root(
    events: &Events,
    child: ChildSpec,
    cancel: &CancellationToken,
) -> JoinHandle<Result<(), Escalation>> {
    tokio::spawn(
        Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(cancel.clone()),
    )
}

/// A child "accounts" that runs a dynamic supervisor with the default config.
fn accounts<F>(events: &Events, keys: &KeySet<String>, template: F) -> ChildSpec
where
    F: Fn(u32) -> ChildTemplate<String> + Send + Sync + 'static,
{
    dynamic(
        "accounts",
        SupervisorConfig::default(),
        events.emitter(),
        keys,
        template,
    )
}

/// The names of the \`KeyRejected\` events.
fn rejected(events: &[SupervisorEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            SupervisorEvent::KeyRejected { supervisor, name } => {
                assert_eq!(supervisor.to_string(), "root/accounts");
                Some(name.clone())
            }
            _ => None,
        })
        .collect()
}

/// The position of the first line equal to \`line\`.
fn at(lines: &[String], line: &str) -> usize {
    lines
        .iter()
        .position(|l| l == line)
        .unwrap_or_else(|| panic!("no line {line:?} in {lines:#?}"))
}

/// Test 57: the supervisor starts one child for each key, with the \`Display\` of the key as
/// its name. The function of the template gets the key.
#[tokio::test(start_paused = true)]
async fn test_57_one_child_for_each_key() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["b", "a", "c"]);
    let log = Log::new();
    let template = {
        let log = log.clone();
        move |_| {
            let log = log.clone();
            ChildTemplate::new(Lifetime::UntilCancelled, move |key: String, ctx| {
                let log = log.clone();
                async move {
                    log.push(format!("{key} {}", ctx.path()));
                    ctx.cancelled().await;
                    Ok::<(), Infallible>(())
                }
            })
        }
    };
    let run = spawn_root(&events, accounts(&events, &set, template), &cancel);
    sleep(MS).await;
    assert_eq!(
        events.lines().await,
        [
            "started root/accounts 0",
            "started root/accounts/a 0",
            "started root/accounts/b 0",
            "started root/accounts/c 0",
        ]
    );
    let mut lines = log.lines();
    lines.sort();
    assert_eq!(
        lines,
        [
            "a root/accounts/a @ 0",
            "b root/accounts/b @ 0",
            "c root/accounts/c @ 0"
        ]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 58: a new key starts a child. A removed key stops its child with \`ChildStopped\`, and
/// the child does not restart.
#[tokio::test(start_paused = true)]
async fn test_58_new_key_starts_and_removed_key_stops() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["a", "b"]);
    let run = spawn_root(
        &events,
        accounts(&events, &set, |_| idle_template()),
        &cancel,
    );
    sleep(MS).await;
    set.insert("d".to_string());
    sleep(MS).await;
    assert_eq!(events.lines().await[3..], ["started root/accounts/d 0"]);
    set.discard(&"a".to_string());
    sleep(MINUTE).await;
    let lines = events.lines().await;
    assert_eq!(lines[4..], ["stopped root/accounts/a"]);
    cancel.cancel();
    run.await.unwrap().unwrap();
    assert_eq!(count(&events.lines().await, "started root/accounts/a 0"), 1);
}

/// Test 59: a removed key whose child waits for a restart: the supervisor drops the restart,
/// and sends \`ChildStopped\`.
#[tokio::test(start_paused = true)]
async fn test_59_removed_key_drops_its_restart() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["f"]);
    let config = SupervisorConfig {
        backoff: Backoff {
            initial: 10 * SECOND,
            max: 10 * SECOND,
        },
        ..Default::default()
    };
    let template = |_| {
        ChildTemplate::new(Lifetime::UntilCancelled, |_key: String, _ctx| async {
            Err::<(), _>(TestError(Severity::Recoverable))
        })
    };
    let child = dynamic("accounts", config, events.emitter(), &set, template);
    let run = spawn_root(&events, child, &cancel);
    sleep(SECOND).await;
    set.discard(&"f".to_string());
    sleep(MINUTE).await;
    assert_eq!(
        events.lines().await,
        [
            "started root/accounts 0",
            "started root/accounts/f 0",
            "failed root/accounts/f Error Some(Restart)",
            "restarting root/accounts/f 1",
            "stopped root/accounts/f",
            // With no child, the supervisor is stable.
            "stable root/accounts",
        ]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// A template whose child logs \`start <key>\`, waits for its cancel, logs \`cancel <key>\`,
/// takes 2 seconds to stop, and logs \`end <key>\`.
fn slow_template(log: &Log) -> ChildTemplate<String> {
    let log = log.clone();
    ChildTemplate::new(Lifetime::UntilCancelled, move |key: String, ctx| {
        let log = log.clone();
        async move {
            log.push(format!("start {key}"));
            ctx.cancelled().await;
            log.push(format!("cancel {key}"));
            sleep(2 * SECOND).await;
            log.push(format!("end {key}"));
            Ok::<(), Infallible>(())
        }
    })
}

/// Test 60: a key that is removed and added again while its old child stops. The new child
/// starts only after the old child has ended.
#[tokio::test(start_paused = true)]
async fn test_60_new_child_starts_after_the_old_child_ended() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["a"]);
    let log = Log::new();
    let template = {
        let log = log.clone();
        move |_| slow_template(&log)
    };
    let run = spawn_root(&events, accounts(&events, &set, template), &cancel);
    sleep(SECOND).await;
    set.discard(&"a".to_string());
    sleep(SECOND / 2).await;
    set.insert("a".to_string());
    sleep(5 * SECOND).await;
    assert_eq!(
        log.lines(),
        [
            "start a @ 0",
            "cancel a @ 1000",
            "end a @ 3000",
            "start a @ 3000"
        ]
    );
    let lines = events.lines().await;
    assert_eq!(
        lines[1..],
        [
            "started root/accounts/a 0",
            // A child that stops does not keep the supervisor unstable.
            "stable root/accounts",
            "stopped root/accounts/a",
            "started root/accounts/a 0",
        ]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 61: a key whose child is done, and that stays in the set, does not start again. When
/// the key leaves the set and comes back, a new child starts.
#[tokio::test(start_paused = true)]
async fn test_61_done_child_starts_again_only_when_its_key_comes_back() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["d"]);
    let template = |_| {
        ChildTemplate::new(Lifetime::UntilDone, |_key: String, _ctx| async {
            sleep(SECOND).await;
            Ok::<(), Infallible>(())
        })
    };
    let run = spawn_root(&events, accounts(&events, &set, template), &cancel);
    sleep(2 * SECOND).await;
    set.insert("y".to_string());
    sleep(5 * SECOND).await;
    let lines = events.lines().await;
    assert_eq!(count(&lines, "done root/accounts/d"), 1);
    assert_eq!(count(&lines, "started root/accounts/d 0"), 1);
    assert_eq!(count(&lines, "done root/accounts/y"), 1);

    set.discard(&"d".to_string());
    set.insert("d".to_string());
    sleep(5 * SECOND).await;
    let lines = events.lines().await;
    assert_eq!(count(&lines, "started root/accounts/d 0"), 2, "{lines:#?}");
    assert_eq!(count(&lines, "done root/accounts/d"), 2);
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// A key whose \`Display\` is only its name, so that two keys can have the same name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Named(u32, &'static str);

impl fmt::Display for Named {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.1)
    }
}

/// Test 62: a key with an empty name, a name with \`/\`, or the name of another key gives
/// \`KeyRejected\` one time, and no child and no panic. A running child keeps its name. When
/// the other key leaves the set, the rejected key starts.
#[tokio::test(start_paused = true)]
async fn test_62_rejected_keys() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = KeySet::new();
    for key in [Named(1, "x"), Named(2, "x"), Named(3, ""), Named(4, "a/b")] {
        set.insert(key);
    }
    let log = Log::new();
    let template = {
        let log = log.clone();
        move |_| {
            let log = log.clone();
            ChildTemplate::new(Lifetime::UntilCancelled, move |key: Named, ctx| {
                log.push(format!("start {} {}", key.0, key.1));
                async move {
                    ctx.cancelled().await;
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
    let run = spawn_root(&events, child, &cancel);
    sleep(MS).await;
    let all = events.all().await;
    assert_eq!(rejected(&all), ["x", "", "a/b"]);
    assert_eq!(count(&events.lines().await, "started root/accounts/x 0"), 1);

    // A later change sends no second \`KeyRejected\`.
    set.insert(Named(5, "y"));
    sleep(MS).await;
    assert_eq!(count(&events.lines().await, "started root/accounts/y 0"), 1);
    // A running child keeps its name, also against a key that is first in \`Ord\` order.
    set.insert(Named(0, "y"));
    sleep(MS).await;
    assert_eq!(rejected(&events.all().await), ["x", "", "a/b", "y"]);

    // When the other key leaves the set, the rejected key starts.
    set.discard(&Named(1, "x"));
    sleep(MS).await;
    set.discard(&Named(5, "y"));
    sleep(MS).await;
    let lines = events.lines().await;
    assert_eq!(rejected(&events.all().await), ["x", "", "a/b", "y"]);
    let stopped = at(&lines, "stopped root/accounts/x");
    assert_eq!(lines[stopped + 1], "started root/accounts/x 0");
    let stopped = at(&lines, "stopped root/accounts/y");
    assert_eq!(lines[stopped + 1], "started root/accounts/y 0");
    let starts: Vec<String> = log
        .lines()
        .iter()
        .map(|line| line.split(" @ ").next().unwrap().to_string())
        .collect();
    assert_eq!(starts, ["start 1 x", "start 5 y", "start 2 x", "start 0 y"]);
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// A template whose child fails at once at its first start, and then waits for its cancel.
fn fails_once() -> ChildTemplate<String> {
    ChildTemplate::new(Lifetime::UntilCancelled, |_key: String, ctx| async move {
        if ctx.attempt() == 0 {
            return Err(TestError(Severity::Recoverable));
        }
        ctx.cancelled().await;
        Ok(())
    })
}

/// Test 63: each child has its own restart limit by default. Six children that each fail one
/// time, with no stable start, do not exceed a limit.
#[tokio::test(start_paused = true)]
async fn test_63_each_child_has_its_own_limit() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["k1", "k2", "k3", "k4", "k5", "k6"]);
    let run = spawn_root(&events, accounts(&events, &set, |_| fails_once()), &cancel);
    sleep(10 * SECOND).await;
    let lines = events.lines().await;
    for n in 1..=6 {
        assert_eq!(
            count(
                &lines,
                &format!("failed root/accounts/k{n} Error Some(Restart)")
            ),
            1
        );
        assert_eq!(count(&lines, &format!("started root/accounts/k{n} 1")), 1);
    }
    assert!(!lines.iter().any(|l| l.contains("TooManyRestarts")));
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 64: when one child exceeds its own limit, the dynamic supervisor escalates by
/// default. It stops its other children first, and the \`Escalation\` has the path of that
/// child. The behaviour is the same with 1 child and with 10 children.
#[tokio::test(start_paused = true)]
async fn test_64_one_child_over_its_limit_escalates() {
    for n in [1, 10] {
        let events = Events::new();
        let keys: Vec<String> = (0..n).map(|i| format!("k{i}")).collect();
        let set = KeySet::new();
        set.replace(keys.iter().cloned().collect());
        let template = |_| {
            ChildTemplate::new(Lifetime::UntilCancelled, |key: String, ctx| async move {
                if key == "k0" {
                    return Err(TestError(Severity::Recoverable));
                }
                ctx.cancelled().await;
                Ok(())
            })
        };
        let child = accounts(&events, &set, template).on_failure(|_| Action::Escalate);
        let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
            .child(child)
            .run(CancellationToken::new())
            .await;

        let escalation = result.unwrap_err();
        assert_eq!(escalation.path.to_string(), "root/accounts/k0");
        assert!(matches!(
            escalation.failure,
            ChildFailure::TooManyRestarts { restarts: 5, .. }
        ));
        let lines = events.lines().await;
        assert_eq!(
            count(&lines, "failed root/accounts/k0 Error Some(Restart)"),
            6,
            "{n}"
        );
        let escalated = at(&lines, "escalated root/accounts root/accounts/k0");
        for key in &keys[1..] {
            assert!(at(&lines, &format!("stopped root/accounts/{key}")) < escalated);
        }
    }
}

/// Test 65: a removed key whose child does not stop gets \`ChildAborted\`. A removed key whose
/// child returns \`Err\` after its cancel gets \`ChildFailed\` with \`action: None\`.
#[tokio::test(start_paused = true)]
async fn test_65_removed_key_aborted_or_failed() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["err", "stuck"]);
    let template = |_| {
        ChildTemplate::new(Lifetime::UntilCancelled, |key: String, ctx| async move {
            if key == "stuck" {
                std::future::pending::<()>().await;
            }
            ctx.cancelled().await;
            Err::<(), _>(TestError(Severity::Recoverable))
        })
        .shutdown_timeout(SECOND)
    };
    let run = spawn_root(&events, accounts(&events, &set, template), &cancel);
    sleep(SECOND).await;
    set.discard(&"err".to_string());
    set.discard(&"stuck".to_string());
    sleep(MINUTE).await;
    let lines = events.lines().await;
    assert_eq!(
        lines[3..],
        [
            "stable root/accounts",
            "failed root/accounts/err Error None",
            "aborted root/accounts/stuck 1s",
        ]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 66: a change of the set during the shutdown starts no child.
#[tokio::test(start_paused = true)]
async fn test_66_change_during_the_shutdown_starts_no_child() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["a"]);
    let log = Log::new();
    let template = {
        let log = log.clone();
        move |_| slow_template(&log)
    };
    let run = spawn_root(&events, accounts(&events, &set, template), &cancel);
    sleep(SECOND).await;
    cancel.cancel();
    sleep(SECOND).await;
    set.insert("new".to_string());
    run.await.unwrap().unwrap();
    let lines = events.lines().await;
    assert_eq!(
        count(&lines, "started root/accounts/new 0"),
        0,
        "{lines:#?}"
    );
    assert_eq!(
        log.lines(),
        ["start a @ 0", "cancel a @ 1000", "end a @ 3000"]
    );
}

/// Test 67: \`DynamicSupervisor::nested\` panics when \`exit_when_done\` is true.
#[tokio::test(start_paused = true)]
async fn test_67_nested_panics_with_exit_when_done() {
    let events = Events::new();
    let emitter = events.emitter();
    let child = ChildSpec::new("accounts", Lifetime::UntilCancelled, move |ctx| {
        let emitter = emitter.clone();
        async move {
            let config = SupervisorConfig {
                exit_when_done: true,
                ..Default::default()
            };
            DynamicSupervisor::nested(&ctx, config, emitter, &key_set(&[]), idle_template())
                .run(ctx.token())
                .await
        }
    });
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(child)
        .run(CancellationToken::new())
        .await;
    match result.unwrap_err().failure {
        ChildFailure::Panicked { message } => {
            assert!(message.contains("exit_when_done"), "{message}")
        }
        other => panic!("not a panic: {other}"),
    }
}

/// Test 68: when the dynamic supervisor restarts in its parent, the new one starts a child
/// for each key of the set again.
#[tokio::test(start_paused = true)]
async fn test_68_restart_starts_each_key_again() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["a", "b"]);
    let failed = Arc::new(AtomicBool::new(false));
    let template = move |_| {
        let failed = failed.clone();
        ChildTemplate::new(Lifetime::UntilCancelled, move |key: String, ctx| {
            let first = key == "a" && !failed.swap(true, Ordering::SeqCst);
            async move {
                if first {
                    return Err(TestError(Severity::Recoverable));
                }
                ctx.cancelled().await;
                Ok(())
            }
        })
        .on_failure(|_key, _failure| Action::Escalate)
    };
    let run = spawn_root(&events, accounts(&events, &set, template), &cancel);
    sleep(5 * SECOND).await;
    let lines = events.lines().await;
    let restart = at(&lines, "started root/accounts 1");
    assert_eq!(
        lines[restart..],
        [
            "started root/accounts 1",
            "started root/accounts/a 0",
            "started root/accounts/b 0",
        ]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 69: the test drops each clone of the \`KeySet\`. The children continue until the
/// cancel, and the loop does not spin.
#[tokio::test(start_paused = true)]
async fn test_69_dropped_key_set_keeps_the_children() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let slot = Arc::new(Mutex::new(Some(key_set(&["a", "b"]))));
    let polls = Arc::new(AtomicUsize::new(0));
    let emitter = events.emitter();
    let child = {
        let polls = polls.clone();
        ChildSpec::new("accounts", Lifetime::UntilCancelled, move |ctx| {
            let (slot, polls, emitter) = (slot.clone(), polls.clone(), emitter.clone());
            async move {
                let keys = slot.lock().unwrap().take().expect("one start");
                let supervisor = DynamicSupervisor::nested(
                    &ctx,
                    SupervisorConfig::default(),
                    emitter,
                    &keys,
                    idle_template(),
                );
                drop(keys);
                let mut run = std::pin::pin!(supervisor.run(ctx.token()));
                poll_fn(|cx| {
                    polls.fetch_add(1, Ordering::SeqCst);
                    run.as_mut().poll(cx)
                })
                .await
            }
        })
    };
    let run = spawn_root(&events, child, &cancel);
    sleep(Duration::from_secs(3600)).await;
    assert!(polls.load(Ordering::SeqCst) <= 5, "{polls:?} polls");
    assert_eq!(
        events.lines().await,
        [
            "started root/accounts 0",
            "started root/accounts/a 0",
            "started root/accounts/b 0",
            "stable root/accounts/a",
            "stable root/accounts/b",
            "stable root/accounts",
        ]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
    let lines = events.lines().await;
    assert_eq!(count(&lines, "stopped root/accounts/a"), 1);
    assert_eq!(count(&lines, "stopped root/accounts/b"), 1);
}

/// Test 70: \`insert\` returns false for a key that the set has, and \`discard\` returns false
/// for a key that it does not have. \`replace\` starts and stops the children of the
/// difference.
#[tokio::test(start_paused = true)]
async fn test_70_insert_discard_and_replace() {
    let set: KeySet<String> = KeySet::default();
    assert!(set.insert("a".to_string()));
    assert!(!set.insert("a".to_string()));
    assert!(set.discard(&"a".to_string()));
    assert!(!set.discard(&"a".to_string()));
    assert_eq!(set.keys(), BTreeSet::new());
    // A clone is a second handle to the same set.
    let clone = set.clone();
    clone.insert("a".to_string());
    clone.insert("b".to_string());
    assert_eq!(
        set.keys(),
        BTreeSet::from(["a".to_string(), "b".to_string()])
    );

    let events = Events::new();
    let cancel = CancellationToken::new();
    let run = spawn_root(
        &events,
        accounts(&events, &set, |_| idle_template()),
        &cancel,
    );
    sleep(MS).await;
    set.replace(BTreeSet::from(["b".to_string(), "c".to_string()]));
    sleep(MS).await;
    assert_eq!(
        set.keys(),
        BTreeSet::from(["b".to_string(), "c".to_string()])
    );
    assert_eq!(
        events.lines().await[3..],
        ["started root/accounts/c 0", "stopped root/accounts/a"]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
    let lines = events.lines().await;
    assert_eq!(count(&lines, "started root/accounts/b 0"), 1);
    assert_eq!(count(&lines, "stopped root/accounts/b"), 1);
}

/// Test 71: a key that code inserts while no dynamic supervisor subscribes is in the set when
/// the next dynamic supervisor starts: before the first one, and while the parent waits to
/// restart it.
#[tokio::test(start_paused = true)]
async fn test_71_insert_with_no_subscriber_is_kept() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set: KeySet<String> = KeySet::new();
    set.insert("a".to_string());
    let failed = Arc::new(AtomicBool::new(false));
    let template = move |_| {
        let failed = failed.clone();
        ChildTemplate::new(Lifetime::UntilCancelled, move |_key: String, ctx| {
            let first = !failed.swap(true, Ordering::SeqCst);
            async move {
                if first {
                    return Err(TestError(Severity::Recoverable));
                }
                ctx.cancelled().await;
                Ok(())
            }
        })
        .on_failure(|_key, _failure| Action::Escalate)
    };
    let config = SupervisorConfig {
        backoff: Backoff {
            initial: 10 * SECOND,
            max: 10 * SECOND,
        },
        ..Default::default()
    };
    let run = tokio::spawn(
        Supervisor::root("root", config, events.emitter())
            .child(accounts(&events, &set, template))
            .run(cancel.clone()),
    );
    sleep(SECOND).await;
    let lines = events.lines().await;
    assert_eq!(count(&lines, "started root/accounts/a 0"), 1);
    assert_eq!(count(&lines, "restarting root/accounts 1"), 1);
    // The parent waits at least 5 seconds to restart \`accounts\`.
    set.insert("b".to_string());
    sleep(20 * SECOND).await;
    let lines = events.lines().await;
    let restart = at(&lines, "started root/accounts 1");
    assert_eq!(
        lines[restart..],
        [
            "started root/accounts 1",
            "started root/accounts/a 0",
            "started root/accounts/b 0",
        ]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 72: a \`discard\` and an \`insert\` of the same key with no read between them stop the
/// old child and start a new one.
#[tokio::test(start_paused = true)]
async fn test_72_discard_and_insert_with_no_read_between() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["a"]);
    let run = spawn_root(
        &events,
        accounts(&events, &set, |_| idle_template()),
        &cancel,
    );
    sleep(MS).await;
    set.discard(&"a".to_string());
    set.insert("a".to_string());
    sleep(MS).await;
    assert_eq!(
        events.lines().await,
        [
            "started root/accounts 0",
            "started root/accounts/a 0",
            "stopped root/accounts/a",
            "started root/accounts/a 0",
        ]
    );
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 73: a child that discards its own key, then waits for its cancel, gets
/// \`ChildStopped\`, and does not restart.
#[tokio::test(start_paused = true)]
async fn test_73_child_discards_its_own_key() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = key_set(&["other", "self"]);
    let template = {
        let set = set.clone();
        move |_| {
            let set = set.clone();
            ChildTemplate::new(Lifetime::UntilCancelled, move |key: String, ctx| {
                let set = set.clone();
                async move {
                    if key == "self" {
                        sleep(SECOND).await;
                        set.discard(&key);
                    }
                    ctx.cancelled().await;
                    Ok::<(), Infallible>(())
                }
            })
        }
    };
    let run = spawn_root(&events, accounts(&events, &set, template), &cancel);
    sleep(MINUTE).await;
    assert_eq!(events.lines().await[3..], ["stopped root/accounts/self"]);
    assert_eq!(set.keys(), BTreeSet::from(["other".to_string()]));
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// Test 74: no rule can stop a child while its key stays in the set. With each action, the
/// key has a child that runs or waits for a restart, or the supervisor has escalated.
#[tokio::test(start_paused = true)]
async fn test_74_no_rule_stops_a_child() {
    for action in [
        Action::Restart,
        Action::RestartAfter(SECOND),
        Action::Escalate,
    ] {
        let events = Events::new();
        let cancel = CancellationToken::new();
        let set = key_set(&["a"]);
        let template = move |_| {
            ChildTemplate::new(Lifetime::UntilCancelled, |_key: String, _ctx| async {
                sleep(SECOND).await;
                Err::<(), _>(TestError(Severity::Recoverable))
            })
            .on_failure(move |_key, _failure| action)
        };
        let child = accounts(&events, &set, template).on_failure(|_| Action::Escalate);
        let run = spawn_root(&events, child, &cancel);
        sleep(MINUTE).await;
        let lines = events.lines().await;
        cancel.cancel();
        let result = run.await.unwrap();

        let escalated = lines
            .iter()
            .position(|l| l.starts_with("escalated root/accounts "));
        let end = escalated.unwrap_or(lines.len());
        assert_eq!(
            count(&lines[..end], "stopped root/accounts/a"),
            0,
            "{action:?}: {lines:#?}"
        );
        match action {
            Action::RestartAfter(_) => {
                assert!(escalated.is_none(), "{lines:#?}");
                assert!(result.is_ok());
                let starts = lines
                    .iter()
                    .filter(|l| l.starts_with("started root/accounts/a "))
                    .count();
                assert!(starts >= 20, "{starts} starts");
            }
            _ => {
                assert!(escalated.is_some(), "{action:?}: {lines:#?}");
                assert!(result.is_err());
            }
        }
    }
}

/// Test 75: the rule of the template gets the key of the child.
#[tokio::test(start_paused = true)]
async fn test_75_rule_gets_the_key() {
    let events = Events::new();
    let set = key_set(&["a", "b"]);
    let log = Log::new();
    let template = {
        let log = log.clone();
        move |_| {
            let log = log.clone();
            ChildTemplate::new(Lifetime::UntilCancelled, |key: String, ctx| async move {
                if ctx.attempt() > 0 {
                    ctx.cancelled().await;
                    return Ok(());
                }
                if key == "b" {
                    sleep(SECOND).await;
                }
                Err(TestError(Severity::Recoverable))
            })
            .on_failure(move |key, failure| {
                log.push(format!("rule {key}"));
                if key == "b" {
                    Action::Escalate
                } else {
                    failure.default_action()
                }
            })
        }
    };
    let child = accounts(&events, &set, template).on_failure(|_| Action::Escalate);
    let result = Supervisor::root("root", SupervisorConfig::default(), events.emitter())
        .child(child)
        .run(CancellationToken::new())
        .await;
    let escalation = result.unwrap_err();
    assert_eq!(escalation.path.to_string(), "root/accounts/b");
    assert!(matches!(escalation.failure, ChildFailure::Error { .. }));
    assert_eq!(log.lines(), ["rule a @ 0", "rule b @ 1000"]);
}

/// Test 62 (review finding): a rejected key that waits for the stopping child of its name
/// keeps the name. A key that comes later, also one first in \`Ord\` order, is rejected. Each
/// key gets one \`KeyRejected\` while it stays in the set.
#[tokio::test(start_paused = true)]
async fn test_62_rejected_key_that_waits_keeps_its_name() {
    let events = Events::new();
    let cancel = CancellationToken::new();
    let set = KeySet::new();
    set.insert(Named(1, "x"));
    set.insert(Named(2, "x"));
    let log = Log::new();
    // Each child takes 2 seconds to stop.
    let template = {
        let log = log.clone();
        move |_| {
            let log = log.clone();
            ChildTemplate::new(Lifetime::UntilCancelled, move |key: Named, ctx| {
                log.push(format!("start {} {}", key.0, key.1));
                async move {
                    ctx.cancelled().await;
                    sleep(2 * SECOND).await;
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
    let run = spawn_root(&events, child, &cancel);
    sleep(MS).await;
    assert_eq!(rejected(&events.all().await), ["x"]);

    // The child of K1 stops in 2 seconds. K2 waits for it.
    set.discard(&Named(1, "x"));
    sleep(SECOND).await;
    set.insert(Named(0, "x"));
    sleep(5 * SECOND).await;
    // One event for K2, and one for K0.
    assert_eq!(rejected(&events.all().await), ["x", "x"]);
    let starts: Vec<String> = log
        .lines()
        .iter()
        .map(|line| line.split(" @ ").next().unwrap().to_string())
        .collect();
    assert_eq!(starts, ["start 1 x", "start 2 x"]);
    cancel.cancel();
    run.await.unwrap().unwrap();
}
