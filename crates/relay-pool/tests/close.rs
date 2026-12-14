//! `RelayPool::close_and_wait` (section 6.3 of the observer design).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::{FakeRelay, Recorder, closed, emitter, key, make_pool, opened, serve_as, within};
use ductkit_relay_pool::{PoolError, RelayEvent};

/// Checks that the events have a `SessionClosed` for each `SessionOpened`, with the same
/// agent, and that they have `count` sessions.
fn assert_each_session_closed(events: &[RelayEvent], count: usize) {
    let mut open = Vec::new();
    for event in events {
        match event {
            RelayEvent::SessionOpened { agent } => open.push(agent.clone()),
            RelayEvent::SessionClosed { agent, .. } => {
                let index = open
                    .iter()
                    .position(|a| a == agent)
                    .unwrap_or_else(|| panic!("a closed event with no opened event: {events:?}"));
                open.remove(index);
            }
            other => panic!("an unexpected event: {other:?}"),
        }
    }
    assert!(open.is_empty(), "a session did not close: {events:?}");
    assert_eq!(
        events.iter().filter(|e| opened(e)).count(),
        count,
        "{events:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn close_and_wait_closes_the_idle_sessions_and_waits_for_their_events() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve_as(1));
    let recorder = Recorder::default();
    let (pool, _config) = make_pool(&relay, emitter(&recorder), 0);
    let first = within(pool.get()).await.expect("a session");
    let second = within(pool.get()).await.expect("a session");
    drop((first, second));
    within(async {
        while pool.status().idle != 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    within(pool.close_and_wait()).await;
    assert_each_session_closed(&recorder.events(), 2);
}

#[tokio::test(start_paused = true)]
async fn close_and_wait_closes_the_warm_sessions_and_waits_for_their_events() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve_as(1));
    let recorder = Recorder::default();
    let (pool, _config) = make_pool(&relay, emitter(&recorder), 2);
    recorder.wait_for_matches(2, opened).await;

    within(pool.close_and_wait()).await;
    assert_each_session_closed(&recorder.events(), 2);
}

#[tokio::test(start_paused = true)]
async fn close_and_wait_waits_until_the_consumer_drops_a_session_in_use() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve_as(1));
    let recorder = Recorder::default();
    let (pool, _config) = make_pool(&relay, emitter(&recorder), 0);
    let session = within(pool.get()).await.expect("a session");

    let close = tokio::spawn(pool.close_and_wait());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !close.is_finished(),
        "close_and_wait completed while a session was in use"
    );
    // The session in use still works.
    within(session.simple_query("SELECT 1")).await.unwrap();
    assert!(recorder.events().iter().all(|event| !closed(event)));

    drop(session);
    within(close).await.unwrap();
    assert_each_session_closed(&recorder.events(), 1);
}

#[tokio::test(start_paused = true)]
async fn close_and_wait_waits_until_the_consumer_drops_a_session_whose_connection_ended() {
    let relay = FakeRelay::new(key(1));
    let (agent, _) = relay.add_agent(key(1), serve_as(1));
    let recorder = Recorder::default();
    let (pool, _config) = make_pool(&relay, emitter(&recorder), 0);
    let session = within(pool.get()).await.expect("a session");
    // The agent stops, so the connection of the session ends while the consumer holds it.
    relay.remove_agent(&agent);
    recorder.wait_for_matches(1, closed).await;

    let close = tokio::spawn(pool.close_and_wait());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !close.is_finished(),
        "close_and_wait completed while a consumer held a session"
    );

    drop(session);
    within(close).await.unwrap();
    assert_each_session_closed(&recorder.events(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_close_and_wait_future_still_closes_the_pool() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve_as(1));
    let recorder = Recorder::default();
    let (pool, _config) = make_pool(&relay, emitter(&recorder), 0);
    let first = within(pool.get()).await.expect("a session");
    let second = within(pool.get()).await.expect("a session");
    drop((first, second));
    within(async {
        while pool.status().idle != 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    // The future is dropped before its first poll.
    drop(pool.close_and_wait());
    let r = within(pool.get()).await;
    assert!(matches!(r, Err(PoolError::Closed)), "{:?}", r.err());
    recorder.wait_for_matches(2, closed).await;
    assert_each_session_closed(&recorder.events(), 2);
}
