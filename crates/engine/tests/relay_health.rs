//! The health child of the relay (`docs/2026-12-14-supervisor-design.md`, sections 7.1 and
//! 12.1).

#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeRelay, Recorder, engine_with_observer, engine_with_relay, key};
use ductkit_engine::{
    AgentId, CancellationToken, ChannelKey, Duplex, Escalation, Event, Observer, Relay, RelayError,
    RelayEvent, StopReason, SupervisorEvent, async_trait, watch,
};
use tokio::task::JoinHandle;

/// Starts an engine with `relay`, and returns the recorder, the cancel and the task.
fn start(
    relay: Arc<dyn Relay>,
) -> (
    Recorder,
    CancellationToken,
    JoinHandle<Result<(), Escalation>>,
) {
    let recorder = Recorder::default();
    let engine = engine_with_relay(recorder.clone(), relay);
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.start(cancel).await }
    });
    (recorder, cancel, task)
}

/// The relay events that the recorder holds, oldest first.
fn relay_events(recorder: &Recorder) -> Vec<RelayEvent> {
    recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Relay(event) => Some(event),
            _ => None,
        })
        .collect()
}

/// Lets the engine handle each change. The time is paused, so this costs nothing.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// Cancels the engine, and checks that it stops with `Ok(())` and `Stopped { Cancelled }`.
async fn stop(
    recorder: &Recorder,
    cancel: CancellationToken,
    task: JoinHandle<Result<(), Escalation>>,
) {
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("start did not return after the cancel")
        .unwrap()
        .expect("start failed");
    assert_eq!(
        recorder.events().last(),
        Some(&Event::Stopped {
            reason: StopReason::Cancelled
        })
    );
}

/// Design section 12.1 (the row of `relay-health`): `AgentsLost` at the start with no agent.
#[tokio::test(start_paused = true)]
async fn agents_lost_comes_at_the_start_when_no_agent_is_connected() {
    let relay = FakeRelay::new(key(1));
    let (recorder, cancel, task) = start(relay.clone());
    settle().await;

    assert_eq!(relay_events(&recorder), [RelayEvent::AgentsLost]);
    stop(&recorder, cancel, task).await;
}

/// With an agent at the start, the health child sends nothing.
#[tokio::test(start_paused = true)]
async fn no_relay_event_comes_while_an_agent_is_connected() {
    let relay = FakeRelay::with_agents(key(1), 1);
    let (recorder, cancel, task) = start(relay.clone());
    settle().await;
    relay.set_agents(2);
    settle().await;

    assert_eq!(relay_events(&recorder), []);
    stop(&recorder, cancel, task).await;
}

/// Design section 12.1 (the row of `relay-health`): one `AgentsLost` when the list becomes
/// empty.
#[tokio::test(start_paused = true)]
async fn one_agents_lost_comes_when_the_list_becomes_empty() {
    let relay = FakeRelay::with_agents(key(1), 2);
    let (recorder, cancel, task) = start(relay.clone());
    settle().await;

    relay.set_agents(0);
    settle().await;
    relay.set_agents(0);
    settle().await;

    assert_eq!(relay_events(&recorder), [RelayEvent::AgentsLost]);
    stop(&recorder, cancel, task).await;
}

/// Design section 12.1 (the row of `relay-health`): one `AgentsBack` when an agent comes
/// back.
#[tokio::test(start_paused = true)]
async fn one_agents_back_comes_when_an_agent_comes_back() {
    let relay = FakeRelay::new(key(1));
    let (recorder, cancel, task) = start(relay.clone());
    settle().await;

    relay.set_agents(2);
    settle().await;
    relay.set_agents(3);
    settle().await;
    relay.set_agents(0);
    settle().await;

    assert_eq!(
        relay_events(&recorder),
        [
            RelayEvent::AgentsLost,
            RelayEvent::AgentsBack { agents: 2 },
            RelayEvent::AgentsLost,
        ]
    );
    stop(&recorder, cancel, task).await;
}

/// Design section 12.1 (the row of `relay-health`): a new subscription after the sender is
/// dropped. The child asks the relay again after 1 second.
#[tokio::test(start_paused = true)]
async fn the_child_subscribes_again_one_second_after_the_sender_is_dropped() {
    let relay = FakeRelay::new(key(1));
    let (recorder, cancel, task) = start(relay.clone());
    settle().await;
    assert_eq!(relay.agents_calls(), 1);

    relay.replace_sender(1);
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(
        relay.agents_calls(),
        1,
        "the child asked again before 1 second"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(relay.agents_calls(), 2);
    settle().await;

    assert_eq!(
        relay_events(&recorder),
        [RelayEvent::AgentsLost, RelayEvent::AgentsBack { agents: 1 }]
    );

    // The new subscription sees changes.
    relay.set_agents(0);
    settle().await;
    assert_eq!(
        relay_events(&recorder),
        [
            RelayEvent::AgentsLost,
            RelayEvent::AgentsBack { agents: 1 },
            RelayEvent::AgentsLost,
        ]
    );
    stop(&recorder, cancel, task).await;
}

/// The cancel stops the child also while it waits 1 second after a dropped sender.
#[tokio::test(start_paused = true)]
async fn a_cancel_during_the_wait_after_a_dropped_sender_stops_the_engine() {
    let relay = FakeRelay::new(key(1));
    let (recorder, cancel, task) = start(relay.clone());
    settle().await;
    relay.replace_sender(1);
    tokio::time::sleep(Duration::from_millis(500)).await;

    let before = tokio::time::Instant::now();
    stop(&recorder, cancel, task).await;
    assert_eq!(
        before.elapsed(),
        Duration::ZERO,
        "the cancel did not stop the wait of 1 second"
    );
    assert_eq!(relay.agents_calls(), 1);
}

/// A relay whose `agents` never returns.
struct SlowRelay;

#[async_trait]
impl Relay for SlowRelay {
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>> {
        std::future::pending().await
    }

    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError> {
        Err(RelayError::NotConnected(agent.clone()))
    }

    fn channel_key(&self) -> ChannelKey {
        key(1)
    }
}

/// Design section 7.1: a slow relay does not delay the shutdown.
#[tokio::test(start_paused = true)]
async fn a_relay_that_never_gives_its_agents_does_not_delay_the_shutdown() {
    let (recorder, cancel, task) = start(Arc::new(SlowRelay));
    settle().await;
    let before = tokio::time::Instant::now();

    stop(&recorder, cancel, task).await;
    assert!(before.elapsed() < Duration::from_secs(1));
    assert_eq!(relay_events(&recorder), []);
    // The child stopped at its cancel; it was not aborted.
    assert!(recorder.events().iter().any(|event| matches!(
        event,
        Event::Supervisor(SupervisorEvent::ChildStopped { path }) if path.to_string() == "engine/relay-health"
    )));
}

/// The health child is the first child of the root, before `stack` (design section 8.1), and
/// the engine sends its supervisor events.
#[tokio::test(start_paused = true)]
async fn the_health_child_is_a_child_of_the_root() {
    let relay = FakeRelay::with_agents(key(1), 1);
    let (recorder, cancel, task) = start(relay);
    settle().await;

    let started: Vec<String> = recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Supervisor(SupervisorEvent::ChildStarted { path, .. }) => Some(path.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(started, ["engine/relay-health", "engine/stack"]);
    stop(&recorder, cancel, task).await;
}

/// An observer that waits `delay` before it records each relay event.
struct SlowRelayEvents {
    recorder: Recorder,
    delay: Duration,
}

#[async_trait]
impl Observer<Event> for SlowRelayEvents {
    async fn observe(&self, event: Event) {
        if matches!(event, Event::Relay(_)) {
            tokio::time::sleep(self.delay).await;
        }
        self.recorder.observe(event).await;
    }
}

/// Design section 7.1: the child sends with `send`, so a slow observer does not hold it. It
/// stops at its cancel, and is not aborted after its shutdown timeout.
#[tokio::test(start_paused = true)]
async fn a_slow_observer_does_not_hold_the_child() {
    let recorder = Recorder::default();
    let observer = Arc::new(SlowRelayEvents {
        recorder: recorder.clone(),
        delay: Duration::from_secs(60),
    });
    let engine = engine_with_observer(observer, FakeRelay::new(key(1)));
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.start(cancel).await }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;

    cancel.cancel();
    task.await.unwrap().expect("start failed");
    let events = recorder.events();
    assert!(events.contains(&Event::Relay(RelayEvent::AgentsLost)));
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::Supervisor(SupervisorEvent::ChildStopped { path })
                if path.to_string() == "engine/relay-health"
        )),
        "the child did not stop at its cancel: {events:?}"
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::Supervisor(SupervisorEvent::ChildAborted { .. })
    )));
}
