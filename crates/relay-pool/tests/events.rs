//! The pool waits until the observer has each of its events (section 6.3 of the observer
//! design).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::{
    Behaviour, FakeRelay, Gate, Recorder, closed, key, make_pool, opened, serve_as, within,
};
use ductkit_relay_pool::RelayEvent;

fn failed(event: &RelayEvent) -> bool {
    matches!(event, RelayEvent::ConnectFailed { .. })
}

#[tokio::test(start_paused = true)]
async fn get_returns_only_after_the_observer_returns_from_the_opened_event() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve_as(1));
    let recorder = Recorder::default();
    let (gate, events) = Gate::new(&recorder, opened);
    let (pool, _config) = make_pool(&relay, events, 0);

    let get = tokio::spawn({
        let pool = pool.clone();
        async move { pool.get().await.map(|session| session.agent().clone()) }
    });
    recorder.wait_for_matches(1, opened).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !get.is_finished(),
        "get returned before the observer returned"
    );

    gate.open();
    let agent = within(get).await.unwrap().expect("a session");
    assert_eq!(recorder.events(), [RelayEvent::SessionOpened { agent }]);
}

#[tokio::test(start_paused = true)]
async fn get_returns_its_error_only_after_the_observer_returns_from_the_failed_event() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), Behaviour::Refuse("28P01"));
    let recorder = Recorder::default();
    let (gate, events) = Gate::new(&recorder, failed);
    let (pool, _config) = make_pool(&relay, events, 0);

    let get = tokio::spawn({
        let pool = pool.clone();
        async move { pool.get().await.map(|_| ()) }
    });
    recorder.wait_for_matches(1, failed).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !get.is_finished(),
        "get returned before the observer returned"
    );

    gate.open();
    let error = within(get).await.unwrap().expect_err("an error");
    assert_eq!(
        recorder.events(),
        [RelayEvent::ConnectFailed {
            error: error.to_string()
        }]
    );
}

#[tokio::test(start_paused = true)]
async fn close_and_wait_completes_only_after_the_observer_returns_from_the_closed_event() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve_as(1));
    let recorder = Recorder::default();
    let (gate, events) = Gate::new(&recorder, closed);
    let (pool, _config) = make_pool(&relay, events, 0);
    drop(within(pool.get()).await.expect("a session"));
    within(async {
        while pool.status().idle != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    let close = tokio::spawn(pool.close_and_wait());
    recorder.wait_for_matches(1, closed).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !close.is_finished(),
        "close_and_wait completed before the observer returned"
    );

    gate.open();
    within(close).await.unwrap();
}

/// `RelayEvent` has the events of the health of the relay
/// (`docs/2026-12-14-supervisor-design.md`, section 7.1). `AgentsBack` holds the number of
/// the connected agents.
#[test]
fn relay_event_has_agents_lost_and_agents_back_with_the_agent_count() {
    let lost = ductkit_relay_pool::RelayEvent::AgentsLost;
    let back = ductkit_relay_pool::RelayEvent::AgentsBack { agents: 3 };
    assert_ne!(lost, back);
    assert_eq!(format!("{lost:?}"), "AgentsLost");
    assert_eq!(format!("{back:?}"), "AgentsBack { agents: 3 }");
    match back {
        ductkit_relay_pool::RelayEvent::AgentsBack { agents } => assert_eq!(agents, 3),
        other => panic!("expected AgentsBack, got {other:?}"),
    }
}
