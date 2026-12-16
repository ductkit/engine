//! Tests of `stack` (`docs/2026-12-14-supervisor-design.md`, sections 7, 8.1, 8.3 and 12.1).
//! They give `stack` fake work children that use the pool and the client, and fail on
//! purpose. The relay is the fake relay of the tests of the pool, with fake agents that
//! answer as a small Postgres server.

#![allow(
    clippy::disallowed_methods,
    reason = "the tests and the fakes start their own tasks"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ductkit_observer::Observer;
use ductkit_relay_pool::{PoolError, RelayEvent, SessionConfig};
use ductkit_stripe_client::ratelimit::AcquireError;
use ductkit_stripe_client::{
    ClientConfig, ClientError, ClientEvent, Resource, Scope, StripeApi, StripeRequest,
    StripeResponse, StripeTransportError, Work,
};
use ductkit_supervisor::{
    Action, ChildContext, ChildFailure, ChildSpec, Classify, Escalation, Lifetime, Severity,
    SupervisorEvent,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{Resources, WorkFn};
use crate::{Config, ConfigProvider, Engine, Event, StopReason};

#[path = "../../relay-pool/tests/common/mod.rs"]
mod fakes;

use fakes::{Behaviour, FakeRelay, key};

type Recorder = ductkit_observer::testing::Recorder<Event>;

/// The example configuration of the Stripe client.
fn stripe_config() -> ClientConfig {
    toml::from_str(include_str!("../../stripe-client/config.example.toml")).unwrap()
}

fn pg_config(database: &str) -> SessionConfig {
    SessionConfig::new(database).unwrap()
}

fn config() -> Config {
    Config::new(stripe_config(), pg_config("app"))
}

/// A `ConfigProvider` whose value the test changes.
struct TestConfig(watch::Sender<Config>);

#[async_trait::async_trait]
impl ConfigProvider for TestConfig {
    async fn subscribe(&self) -> watch::Receiver<Config> {
        self.0.subscribe()
    }
}

/// A `StripeApi` that finds each customer. A request for `cus_wait` never gets an answer.
struct FoundStripe;

#[async_trait::async_trait]
impl StripeApi for FoundStripe {
    async fn send(&self, request: StripeRequest) -> Result<StripeResponse, StripeTransportError> {
        if request.path.contains("cus_wait") {
            std::future::pending::<()>().await;
        }
        Ok(StripeResponse {
            status: http::StatusCode::OK,
            headers: http::HeaderMap::new(),
            body: bytes::Bytes::from_static(br#"{"id":"cus_1","object":"customer"}"#),
        })
    }
}

/// The error of a fake work child.
#[derive(Debug, thiserror::Error)]
enum TestError {
    /// An error of a resource: the rule escalates it, so the root restarts `stack`.
    #[error("a resource failed")]
    Resource,
    /// A fatal error.
    #[error("a fatal error")]
    Fatal,
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Stripe(#[from] ClientError),
}

impl Classify for TestError {
    fn severity(&self) -> Severity {
        match self {
            TestError::Fatal => Severity::Fatal,
            TestError::Resource | TestError::Pool(_) | TestError::Stripe(_) => {
                Severity::Recoverable
            }
        }
    }
}

/// The rule of section 8.4: an error of a resource escalates, so `stack` makes new resources.
fn escalate_resource_errors(failure: &ChildFailure) -> Action {
    match failure {
        ChildFailure::Error { error, .. }
            if error
                .downcast_ref::<TestError>()
                .is_some_and(|e| !matches!(e, TestError::Fatal)) =>
        {
            Action::Escalate
        }
        other => other.default_action(),
    }
}

/// The resources that each start of the fake child got, oldest first.
type Seen = Arc<Mutex<Vec<Resources>>>;

/// What the fake child does after it used the pool and the client.
#[derive(Clone, Copy)]
enum Then {
    /// Waits for the cancel, with the session.
    Hold,
    /// Waits for the cancel, with the session and a request in progress, so with a permit
    /// of the limiter.
    HoldRequest,
    /// Gives the session back, then waits for the cancel.
    Release,
    /// Fails with `TestError::Resource` in the first start, then holds.
    FailFirst,
    /// Fails with `TestError::Fatal`.
    Fatal,
}

/// A work child that gets a session and a customer, records the resources, then does `then`.
fn worker(then: Then, seen: Seen) -> WorkFn {
    Arc::new(move |resources: &Resources| {
        let (resources, seen) = (resources.clone(), seen.clone());
        vec![
            ChildSpec::new("worker", Lifetime::UntilCancelled, move |ctx| {
                work(ctx, resources.clone(), seen.clone(), then)
            })
            .on_failure(escalate_resource_errors),
        ]
    })
}

async fn work(
    ctx: ChildContext,
    resources: Resources,
    seen: Seen,
    then: Then,
) -> Result<(), TestError> {
    let session = resources.pool.get().await?;
    resources
        .client
        .scope(Scope::new(Work::EntityFetch))
        .retrieve(Resource::Customer, "cus_1")
        .await?;
    let first = {
        let mut seen = seen.lock().unwrap();
        seen.push(resources.clone());
        seen.len() == 1
    };
    match then {
        Then::Hold => {}
        Then::HoldRequest => {
            let scoped = resources.client.scope(Scope::new(Work::EntityFetch));
            let request = scoped.retrieve(Resource::Customer, "cus_wait");
            tokio::select! {
                _ = ctx.cancelled() => {}
                r = request => panic!("the request for cus_wait got an answer: {r:?}"),
            }
            drop(session);
            return Ok(());
        }
        Then::Release => drop(session),
        Then::FailFirst if first => return Err(TestError::Resource),
        Then::FailFirst => {}
        Then::Fatal => return Err(TestError::Fatal),
    }
    ctx.cancelled().await;
    Ok(())
}

/// A relay with one agent that serves.
fn relay() -> Arc<FakeRelay> {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(
        key(1),
        Behaviour::Serve {
            process_id: 1,
            secret_key: 1,
        },
    );
    relay
}

/// An engine that runs `work` in its `stack`. Returns the recorder, the sender of the
/// config, the cancel, and the task of the run.
fn start(
    relay: Arc<FakeRelay>,
    config: Config,
    work: WorkFn,
) -> (
    Recorder,
    watch::Sender<Config>,
    CancellationToken,
    tokio::task::JoinHandle<Result<(), Escalation>>,
) {
    let recorder = Recorder::default();
    let sender = watch::Sender::new(config);
    let engine = Engine::new(
        Arc::new(TestConfig(sender.clone())),
        Arc::new(recorder.clone()) as Arc<dyn Observer<Event>>,
        relay,
        Arc::new(FoundStripe),
    );
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.run(cancel, work).await }
    });
    (recorder, sender, cancel, task)
}

/// Waits until `seen` has `count` entries.
async fn wait_seen(seen: &Seen, count: usize) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while seen.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the worker did not start in time");
}

/// Waits until the recorder has an event that matches `predicate`.
async fn wait_event(recorder: &Recorder, predicate: impl Fn(&Event) -> bool) {
    tokio::time::timeout(
        Duration::from_secs(30),
        recorder.wait_for_matches(1, predicate),
    )
    .await
    .expect("the event did not come in time");
}

/// Takes the resources out of `seen`. The drain of `start` waits until each handle of the
/// queue is dropped, and a pool and a client hold one. So a test drops them before the end.
fn take(seen: &Seen) -> Vec<Resources> {
    std::mem::take(&mut *seen.lock().unwrap())
}

/// Waits for the end of the run.
async fn finish(task: tokio::task::JoinHandle<Result<(), Escalation>>) -> Result<(), Escalation> {
    tokio::time::timeout(Duration::from_secs(60), task)
        .await
        .expect("the engine did not stop in time")
        .unwrap()
}

/// The index of the first event that matches `predicate`. Panics if none matches.
fn index(events: &[Event], what: &str, predicate: impl Fn(&Event) -> bool) -> usize {
    events
        .iter()
        .position(predicate)
        .unwrap_or_else(|| panic!("no event {what} in {events:#?}"))
}

fn stopped(path: &str) -> impl Fn(&Event) -> bool + '_ {
    move |event| matches!(event, Event::Supervisor(SupervisorEvent::ChildStopped { path: p }) if p.to_string() == path)
}

fn started(path: &str, attempt: u32) -> impl Fn(&Event) -> bool + '_ {
    move |event| matches!(event, Event::Supervisor(SupervisorEvent::ChildStarted { path: p, attempt: a }) if p.to_string() == path && *a == attempt)
}

fn session_closed(event: &Event) -> bool {
    matches!(event, Event::Relay(RelayEvent::SessionClosed { .. }))
}

fn is_stopped(event: &Event) -> bool {
    matches!(event, Event::Stopped { .. })
}

/// Checks that the pool and the client of `resources` are closed.
async fn assert_closed(resources: &Resources) {
    assert!(
        matches!(resources.pool.get().await, Err(PoolError::Closed)),
        "the pool is not closed"
    );
    let r = resources
        .client
        .scope(Scope::new(Work::EntityFetch))
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(
        matches!(r, Err(ClientError::Limiter(AcquireError::Closed))),
        "the client is not closed: {r:?}"
    );
}

/// Runs the routine shutdown with a worker that does `then`, and checks the order of the
/// events: the end of the worker, each `SessionClosed`, the end of `stack`, `Stopped` last.
async fn routine_shutdown(then: Then) {
    let seen = Seen::default();
    let (recorder, _config, cancel, task) = start(relay(), config(), worker(then, seen.clone()));
    wait_seen(&seen, 1).await;

    cancel.cancel();
    wait_event(&recorder, stopped("engine/stack")).await;
    let resources = take(&seen);
    assert_closed(&resources[0]).await;
    drop(resources);
    finish(task).await.expect("start failed");

    let events = recorder.events();
    let worker = index(
        &events,
        "the stop of the worker",
        stopped("engine/stack/worker"),
    );
    let stack = index(&events, "the stop of stack", stopped("engine/stack"));
    let end = index(&events, "Stopped", is_stopped);
    index(&events, "SessionClosed", session_closed);
    for (at, event) in events.iter().enumerate() {
        if session_closed(event) {
            assert!(worker < at && at < stack, "{events:#?}");
        }
    }
    assert!(stack < end, "{events:#?}");
    assert_eq!(end, events.len() - 1);
}

/// Design section 8.4, "the routine shutdown": the work stops, then the resources close,
/// then `stack` stops, and `Stopped` comes last.
#[tokio::test]
async fn a_cancel_stops_the_work_then_closes_the_pool_and_the_client() {
    routine_shutdown(Then::Hold).await;
}

/// Design section 8.3: the same order with a worker that holds a session and a request in
/// progress, so a permit of the limiter, at the cancel.
#[tokio::test]
async fn a_cancel_stops_a_worker_with_a_permit_and_a_session_before_the_close() {
    routine_shutdown(Then::HoldRequest).await;
}

/// Design section 7: an error of a resource restarts `stack`, with a new pool and a new
/// client. `stack` closes the old ones first.
#[tokio::test]
async fn an_error_of_a_resource_restarts_stack_with_a_new_pool_and_a_new_client() {
    let seen = Seen::default();
    let (recorder, _config, cancel, task) =
        start(relay(), config(), worker(Then::FailFirst, seen.clone()));
    wait_seen(&seen, 2).await;

    let mut resources = take(&seen);
    let new = resources.pop().unwrap();
    let old = resources.pop().unwrap();
    assert_closed(&old).await;
    let session = new.pool.get().await.expect("the new pool works");
    drop(session);
    new.client
        .scope(Scope::new(Work::EntityFetch))
        .retrieve(Resource::Customer, "cus_1")
        .await
        .expect("the new client works");

    let events = recorder.events();
    let closed = index(&events, "SessionClosed", session_closed);
    let restart = index(
        &events,
        "the second start of stack",
        started("engine/stack", 1),
    );
    assert!(closed < restart, "{events:#?}");

    drop(old);
    cancel.cancel();
    wait_event(&recorder, stopped("engine/stack")).await;
    assert_closed(&new).await;
    drop(new);
    finish(task).await.expect("start failed");
}

/// Design section 8.4: a fatal error stops the engine. `stack` closes its resources before
/// `Stopped`.
#[tokio::test]
async fn a_fatal_error_stops_the_engine_after_the_close_of_the_resources() {
    let seen = Seen::default();
    let (recorder, _config, _cancel, task) =
        start(relay(), config(), worker(Then::Fatal, seen.clone()));
    wait_event(&recorder, |event| {
        matches!(event, Event::Supervisor(SupervisorEvent::ChildFailed { path, .. }) if path.to_string() == "engine/stack")
    })
    .await;
    let resources = take(&seen);
    assert_closed(&resources[0]).await;
    drop(resources);

    let escalation = finish(task).await.expect_err("start returned Ok");
    assert_eq!(escalation.path.to_string(), "engine/stack/worker");
    assert!(
        escalation.to_string().contains("a fatal error"),
        "{escalation}"
    );

    let events = recorder.events();
    let closed = index(&events, "SessionClosed", session_closed);
    let end = index(&events, "Stopped", is_stopped);
    assert!(closed < end, "{events:#?}");
    assert_eq!(
        events[end],
        Event::Stopped {
            reason: StopReason::Failed {
                error: escalation.to_string()
            }
        }
    );
    assert!(
        !events.iter().any(started("engine/stack", 1)),
        "stack restarted after a fatal error"
    );
}

/// Design section 8.4: a Stripe configuration that is not valid at the start of `stack` is
/// an error that the root restarts. If it stays, the limit of the root stops the engine.
#[tokio::test(start_paused = true)]
async fn a_stripe_config_that_stays_not_valid_stops_the_engine_after_the_restarts() {
    let mut bad = config();
    bad.stripe.retry.backfill.max_attempts = 0;
    let seen = Seen::default();
    let (recorder, _config, _cancel, task) = start(relay(), bad, worker(Then::Hold, seen.clone()));

    let escalation = finish(task).await.expect_err("start returned Ok");
    assert_eq!(escalation.path.to_string(), "engine/stack");
    assert!(
        matches!(escalation.failure, ChildFailure::TooManyRestarts { .. }),
        "{escalation:?}"
    );
    assert!(
        escalation
            .to_string()
            .contains("the Stripe configuration is not valid"),
        "{escalation}"
    );
    assert!(seen.lock().unwrap().is_empty(), "the work started");
    let events = recorder.events();
    assert!(events.iter().any(started("engine/stack", 5)), "{events:#?}");
    assert!(matches!(
        events.last(),
        Some(Event::Stopped {
            reason: StopReason::Failed { .. }
        })
    ));
}

/// Decision 1 of the approved plan: the pool follows `Config::postgres`, and the client
/// follows `Config::stripe`.
#[tokio::test]
async fn the_pool_and_the_client_follow_the_config() {
    let seen = Seen::default();
    let (recorder, config_sender, cancel, task) =
        start(relay(), config(), worker(Then::Release, seen.clone()));
    wait_seen(&seen, 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!recorder.events().iter().any(session_closed));

    config_sender.send_modify(|config| config.postgres = pg_config("other"));
    tokio::time::timeout(
        Duration::from_secs(10),
        recorder.wait_for_matches(1, session_closed),
    )
    .await
    .expect("the pool did not close its idle session");

    config_sender.send_modify(|config| config.stripe.retry.entity_fetch.max_attempts = 4);
    tokio::time::timeout(
        Duration::from_secs(10),
        recorder.wait_for_matches(1, |event| {
            *event == Event::StripeClient(ClientEvent::ConfigApplied)
        }),
    )
    .await
    .expect("the client did not apply the new config");

    drop(take(&seen));
    cancel.cancel();
    finish(task).await.expect("start failed");
}

/// Design section 8.4: `stack` that fails 6 times with no stable run stops the engine.
#[tokio::test(start_paused = true)]
async fn stack_that_fails_too_often_stops_the_engine() {
    let failing: WorkFn = Arc::new(|_: &Resources| {
        vec![
            ChildSpec::new("worker", Lifetime::UntilCancelled, |_| async {
                Err::<(), _>(TestError::Resource)
            })
            .on_failure(escalate_resource_errors),
        ]
    });
    let (recorder, _config, _cancel, task) = start(relay(), config(), failing);

    let escalation = finish(task).await.expect_err("start returned Ok");
    assert_eq!(escalation.path.to_string(), "engine/stack");
    assert!(
        matches!(escalation.failure, ChildFailure::TooManyRestarts { .. }),
        "{escalation:?}"
    );
    let events = recorder.events();
    assert!(events.iter().any(started("engine/stack", 5)), "{events:#?}");
    assert!(
        !events.iter().any(started("engine/stack", 6)),
        "{events:#?}"
    );
    assert!(is_stopped(events.last().unwrap()));
}

/// A Stripe config change that is not valid, while the engine runs: the client fails, so
/// `stack` stops the work, closes the pool and the client, and fails. The root restarts it
/// with the current config. Here the host corrected the config, so the new start works.
#[tokio::test]
async fn a_stripe_config_change_that_is_not_valid_restarts_stack() {
    let seen = Seen::default();
    let (recorder, config_sender, cancel, task) =
        start(relay(), config(), worker(Then::Hold, seen.clone()));
    wait_seen(&seen, 1).await;

    config_sender.send_modify(|config| config.stripe.retry.backfill.max_attempts = 0);
    wait_event(&recorder, |event| {
        matches!(
            event,
            Event::StripeClient(ClientEvent::ConfigInvalid { .. })
        )
    })
    .await;
    // The host corrects the config. If a restart of `stack` comes before this change, that
    // restart fails too, and a later one works. The checks below hold in both cases.
    config_sender.send_modify(|config| config.stripe = stripe_config());
    wait_seen(&seen, 2).await;

    let resources = take(&seen);
    assert_closed(&resources[0]).await;
    drop(resources);
    cancel.cancel();
    finish(task).await.expect("start failed");

    let events = recorder.events();
    let invalid = index(&events, "ConfigInvalid", |event| {
        matches!(
            event,
            Event::StripeClient(ClientEvent::ConfigInvalid { .. })
        )
    });
    let worker = index(
        &events,
        "the stop of the worker",
        stopped("engine/stack/worker"),
    );
    let failed = index(&events, "the failure of stack", |event| {
        matches!(event, Event::Supervisor(SupervisorEvent::ChildFailed { path, failure, .. })
            if path.to_string() == "engine/stack"
                && failure.message.contains("the Stripe configuration is not valid"))
    });
    let restart = index(&events, "the restart of stack", started("engine/stack", 1));
    let closed = index(&events, "SessionClosed", session_closed);
    assert!(invalid < worker, "{events:#?}");
    assert!(worker < closed && closed < failed, "{events:#?}");
    assert!(failed < restart, "{events:#?}");
}

/// A worker with requests in progress gets `ClientError::ConfigInvalid` and escalates it.
/// The failure of `stack` is the error of the configuration, not the escalation of the work.
/// (This runtime has one thread, so the test does not cause the race that the second check
/// of `stack` handles on a multi-thread runtime. It checks the error that `stack` reports.)
#[tokio::test]
async fn a_worker_that_escalates_the_failure_does_not_hide_the_config_error() {
    let seen = Seen::default();
    let busy: WorkFn = Arc::new({
        let seen = seen.clone();
        move |resources: &Resources| {
            let (resources, seen) = (resources.clone(), seen.clone());
            vec![
                ChildSpec::new("worker", Lifetime::UntilCancelled, move |ctx| {
                    let (resources, seen) = (resources.clone(), seen.clone());
                    async move {
                        seen.lock().unwrap().push(resources.clone());
                        let scoped = resources.client.scope(Scope::new(Work::EntityFetch));
                        loop {
                            tokio::select! {
                                _ = ctx.cancelled() => return Ok::<(), TestError>(()),
                                r = scoped.retrieve(Resource::Customer, "cus_1") => {
                                    r?;
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    }
                })
                .on_failure(escalate_resource_errors),
            ]
        }
    });
    let (recorder, config_sender, cancel, task) = start(relay(), config(), busy);
    wait_seen(&seen, 1).await;

    config_sender.send_modify(|config| config.stripe.retry.backfill.max_attempts = 0);
    wait_event(&recorder, |event| {
        matches!(event, Event::Supervisor(SupervisorEvent::ChildFailed { path, .. })
            if path.to_string() == "engine/stack")
    })
    .await;
    config_sender.send_modify(|config| config.stripe = stripe_config());
    drop(take(&seen));
    cancel.cancel();
    finish(task).await.expect("start failed");

    let events = recorder.events();
    let failure = events
        .iter()
        .find_map(|event| match event {
            Event::Supervisor(SupervisorEvent::ChildFailed { path, failure, .. })
                if path.to_string() == "engine/stack" =>
            {
                Some(failure.message.clone())
            }
            _ => None,
        })
        .unwrap();
    assert!(
        failure.contains("the Stripe configuration is not valid"),
        "{failure}"
    );
}

/// A Stripe config change that is not valid and stays: each restart of `stack` fails, and
/// the limit of the root stops the engine.
#[tokio::test(start_paused = true)]
async fn a_stripe_config_change_that_stays_not_valid_stops_the_engine() {
    let seen = Seen::default();
    let (recorder, config_sender, _cancel, task) =
        start(relay(), config(), worker(Then::Hold, seen.clone()));
    wait_seen(&seen, 1).await;

    config_sender.send_modify(|config| config.stripe.retry.backfill.max_attempts = 0);
    wait_event(&recorder, |event| {
        matches!(
            event,
            Event::StripeClient(ClientEvent::ConfigInvalid { .. })
        )
    })
    .await;
    // The drain of `start` waits for the handles of the old resources.
    drop(take(&seen));
    let escalation = finish(task).await.expect_err("start returned Ok");
    assert_eq!(escalation.path.to_string(), "engine/stack");
    assert!(
        matches!(escalation.failure, ChildFailure::TooManyRestarts { .. }),
        "{escalation:?}"
    );
    assert!(
        escalation
            .to_string()
            .contains("the Stripe configuration is not valid"),
        "{escalation}"
    );
    let events = recorder.events();
    assert!(matches!(
        events.last(),
        Some(Event::Stopped {
            reason: StopReason::Failed { .. }
        })
    ));
}

/// Design section 9.3: when the root aborts `stack` after its time limit, the tasks of the
/// pool and the client stop when their last handle drops. So the drain ends, and `start`
/// returns.
#[tokio::test(start_paused = true)]
async fn start_returns_after_the_root_aborts_stack() {
    let seen = Seen::default();
    let stubborn: WorkFn = Arc::new({
        let seen = seen.clone();
        move |resources: &Resources| {
            let (resources, seen) = (resources.clone(), seen.clone());
            vec![
                // It ignores its cancel, and its time limit is longer than the one of `stack`.
                ChildSpec::new("worker", Lifetime::UntilCancelled, move |_| {
                    let (resources, seen) = (resources.clone(), seen.clone());
                    async move {
                        let _session = resources.pool.get().await?;
                        seen.lock().unwrap().push(resources);
                        std::future::pending::<Result<(), TestError>>().await
                    }
                })
                .shutdown_timeout(Duration::from_secs(600)),
            ]
        }
    });
    let (recorder, _config, cancel, task) = start(relay(), config(), stubborn);
    wait_seen(&seen, 1).await;
    drop(take(&seen));

    cancel.cancel();
    finish(task).await.expect("start failed");
    let events = recorder.events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Supervisor(SupervisorEvent::ChildAborted { path, .. })
                if path.to_string() == "engine/stack"
        )),
        "{events:#?}"
    );
    assert!(events.iter().any(is_stopped), "{events:#?}");
}
