//! Helpers for the tests of the supervisor.

#![allow(dead_code, reason = "each test target uses a part of the helpers")]

use std::convert::Infallible;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ductkit_observer::Emitter;
use ductkit_observer::testing::Recorder;
use ductkit_supervisor::{
    ChildSpec, ChildTemplate, Classify, DynamicSupervisor, Key, KeySet, Lifetime, Severity,
    Supervisor, SupervisorConfig, SupervisorEvent,
};
use tokio::time::Instant;

/// A recorder and the emitter of its queue.
pub struct Events {
    pub recorder: Recorder<SupervisorEvent>,
    pub emitter: Emitter<SupervisorEvent>,
}

impl Events {
    pub fn new() -> Events {
        let recorder = Recorder::new();
        let (emitter, _drain) = Emitter::new(Arc::new(recorder.clone()));
        Events { recorder, emitter }
    }

    /// A handle for a supervisor.
    pub fn emitter(&self) -> Emitter<SupervisorEvent> {
        self.emitter.clone()
    }

    /// The events, after a flush.
    pub async fn all(&self) -> Vec<SupervisorEvent> {
        self.emitter.flush().await;
        self.recorder.events()
    }

    /// The events as short lines, after a flush. See `describe`.
    pub async fn lines(&self) -> Vec<String> {
        self.all().await.iter().map(describe).collect()
    }
}

/// One short line for an event, for example `started root/a 0`.
pub fn describe(event: &SupervisorEvent) -> String {
    match event {
        SupervisorEvent::ChildStarted { path, attempt } => format!("started {path} {attempt}"),
        SupervisorEvent::ChildDone { path } => format!("done {path}"),
        SupervisorEvent::ChildStopped { path } => format!("stopped {path}"),
        SupervisorEvent::ChildAborted { path, after } => format!("aborted {path} {after:?}"),
        SupervisorEvent::ChildFailed {
            path,
            failure,
            action,
        } => format!("failed {path} {:?} {action:?}", failure.kind),
        SupervisorEvent::ChildRestarting { path, attempt, .. } => {
            format!("restarting {path} {attempt}")
        }
        SupervisorEvent::ChildStable { path } => format!("stable {path}"),
        SupervisorEvent::KeyRejected { supervisor, name } => {
            format!("rejected {supervisor} {name}")
        }
        SupervisorEvent::Escalated {
            supervisor, path, ..
        } => {
            format!("escalated {supervisor} {path}")
        }
        other => format!("{other:?}"),
    }
}

/// A log of lines with the Tokio time since its start, in milliseconds.
#[derive(Clone)]
pub struct Log {
    start: Instant,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Log {
    pub fn new() -> Log {
        Log {
            start: Instant::now(),
            lines: Arc::default(),
        }
    }

    /// Adds `text @ <ms>`.
    pub fn push(&self, text: impl fmt::Display) {
        let ms = self.start.elapsed().as_millis();
        self.lines.lock().unwrap().push(format!("{text} @ {ms}"));
    }

    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
}

/// An error of a test child, with the severity that it gives.
#[derive(Debug)]
pub struct TestError(pub Severity);

impl fmt::Display for TestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "test error ({:?})", self.0)
    }
}

impl std::error::Error for TestError {}

impl Classify for TestError {
    fn severity(&self) -> Severity {
        self.0
    }
}

/// A child that waits for its cancel and returns `Ok`.
pub fn idle(name: &str) -> ChildSpec {
    ChildSpec::new(name, Lifetime::UntilCancelled, |ctx| async move {
        ctx.cancelled().await;
        Ok::<(), Infallible>(())
    })
}

/// A child that waits for its cancel, logs `cancel <name>`, takes `stop` to stop, and
/// logs `end <name>`.
pub fn slow_stop(name: &str, stop: Duration, log: &Log) -> ChildSpec {
    let (log, label) = (log.clone(), name.to_string());
    ChildSpec::new(name, Lifetime::UntilCancelled, move |ctx| {
        let (log, label) = (log.clone(), label.clone());
        async move {
            ctx.cancelled().await;
            log.push(format!("cancel {label}"));
            tokio::time::sleep(stop).await;
            log.push(format!("end {label}"));
            Ok::<(), Infallible>(())
        }
    })
}

/// A value that sets a flag when it is dropped.
pub struct DropFlag(pub Arc<std::sync::atomic::AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A child that never ends, also after its cancel. Its future holds a `DropFlag`.
pub fn stuck(name: &str, flag: &Arc<std::sync::atomic::AtomicBool>) -> ChildSpec {
    let flag = flag.clone();
    ChildSpec::new(name, Lifetime::UntilCancelled, move |_ctx| {
        let guard = DropFlag(flag.clone());
        async move {
            let _guard = guard;
            std::future::pending::<()>().await;
            Ok::<(), Infallible>(())
        }
    })
}

/// A child that returns an error with `severity` at once, at each start.
pub fn fails_now(name: &str, severity: Severity) -> ChildSpec {
    ChildSpec::new(name, Lifetime::UntilCancelled, move |_ctx| async move {
        Err::<(), _>(TestError(severity))
    })
}

/// A child that calls `progress` at once and waits for its cancel.
pub fn progresses(name: &str) -> ChildSpec {
    ChildSpec::new(name, Lifetime::UntilCancelled, |ctx| async move {
        ctx.progress();
        ctx.cancelled().await;
        Ok::<(), Infallible>(())
    })
}

/// A child that runs a nested `Supervisor` with the children of `children`. The function
/// gets the `attempt` of the start of this child.
pub fn nested<F>(
    name: &str,
    config: SupervisorConfig,
    events: Emitter<SupervisorEvent>,
    children: F,
) -> ChildSpec
where
    F: Fn(u32) -> Vec<ChildSpec> + Send + Sync + 'static,
{
    let children = Arc::new(children);
    ChildSpec::new(name, Lifetime::UntilCancelled, move |ctx| {
        let (config, events, children) = (config.clone(), events.clone(), children.clone());
        async move {
            let mut supervisor = Supervisor::nested(&ctx, config, events);
            for child in children(ctx.attempt()) {
                supervisor = supervisor.child(child);
            }
            supervisor.run(ctx.token()).await
        }
    })
}

/// A child that runs a `DynamicSupervisor` over `keys`. The function gives the template, and
/// gets the `attempt` of the start of this child.
pub fn dynamic<K, F>(
    name: &str,
    config: SupervisorConfig,
    events: Emitter<SupervisorEvent>,
    keys: &KeySet<K>,
    template: F,
) -> ChildSpec
where
    K: Key,
    F: Fn(u32) -> ChildTemplate<K> + Send + Sync + 'static,
{
    let (keys, template) = (keys.clone(), Arc::new(template));
    ChildSpec::new(name, Lifetime::UntilCancelled, move |ctx| {
        let (config, events) = (config.clone(), events.clone());
        let (keys, template) = (keys.clone(), template.clone());
        async move {
            DynamicSupervisor::nested(&ctx, config, events, &keys, template(ctx.attempt()))
                .run(ctx.token())
                .await
        }
    })
}

/// A template whose child waits for its cancel and returns `Ok`.
pub fn idle_template<K: Key>() -> ChildTemplate<K> {
    ChildTemplate::new(Lifetime::UntilCancelled, |_key, ctx| async move {
        ctx.cancelled().await;
        Ok::<(), Infallible>(())
    })
}

/// A key set of strings with these keys.
pub fn key_set(keys: &[&str]) -> KeySet<String> {
    let set = KeySet::new();
    for key in keys {
        set.insert(key.to_string());
    }
    set
}

/// The `delay` of each `ChildRestarting` of the child at `path`.
pub fn restart_delays(events: &[SupervisorEvent], path: &str) -> Vec<Duration> {
    events
        .iter()
        .filter_map(|event| match event {
            SupervisorEvent::ChildRestarting {
                path: at, delay, ..
            } if at.to_string() == path => Some(*delay),
            _ => None,
        })
        .collect()
}

/// The number of lines that are equal to `line`.
pub fn count(lines: &[String], line: &str) -> usize {
    lines.iter().filter(|l| *l == line).count()
}

/// The text that `tracing` writes while the guard lives, on this thread.
#[derive(Clone, Default)]
pub struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    /// Captures the logs of this thread until the guard is dropped.
    pub fn capture() -> (Logs, tracing::subscriber::DefaultGuard) {
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    /// A subscriber that writes to these logs. Give it to a future with
    /// `tracing::instrument::WithSubscriber` when the future runs on other threads.
    pub fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
        let writer = self.clone();
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl std::io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
