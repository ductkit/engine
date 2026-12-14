//! Tests of the cancel of a pooled session (section 9.1 and section 10 of the relay design)
//! with a fake relay and fake agents.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use common::{AgentLog, Behaviour, FakeRelay, Recorder, emitter, key};
use ductkit_relay_pool::{PoolConfig, PoolStatus, PooledSession, RelayEvent, RelayExt, RelayPool};
use ductkit_relay_proto::AgentId;
use tokio::sync::watch;

/// The key data that a fake agent with `serve(process_id)` reports.
fn serve(process_id: i32) -> Behaviour {
    Behaviour::Serve {
        process_id,
        secret_key: process_id * 1000 + 7,
    }
}

/// The key data that `serve(process_id)` reports, as a cancel request holds it.
fn key_data(process_id: i32) -> (i32, i32) {
    (process_id, process_id * 1000 + 7)
}

fn pg_config() -> tokio_postgres::Config {
    let mut config = tokio_postgres::Config::new();
    config.dbname("app");
    config
}

/// Fails the test if `future` does not finish in 30 seconds.
async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("the test did not finish in time")
}

/// A pool on `relay` and the recorder of its events.
struct Fixture {
    pool: RelayPool,
    recorder: Recorder,
    /// Keeps the Postgres config alive, so that the pool does not see a closed channel.
    _config: watch::Sender<tokio_postgres::Config>,
}

fn fixture(relay: &Arc<FakeRelay>, max_size: usize) -> Fixture {
    let config = watch::Sender::new(pg_config());
    let recorder = Recorder::default();
    let mut pool_config = PoolConfig::new(config.subscribe(), emitter(&recorder));
    pool_config.max_size = max_size;
    let pool = relay.clone().make_pool(pool_config);
    Fixture {
        pool,
        recorder,
        _config: config,
    }
}

async fn get(pool: &RelayPool) -> PooledSession {
    within(pool.get()).await.expect("the pool gives a session")
}

/// Waits until the status of the pool matches `predicate`.
async fn wait_status(pool: &RelayPool, predicate: impl Fn(&PoolStatus) -> bool) {
    within(async {
        while !predicate(&pool.status()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

fn closed(event: &RelayEvent) -> bool {
    matches!(event, RelayEvent::SessionClosed { .. })
}

/// Sends a cancel for `session` and waits until the agent of the session records it.
///
/// The agent must record `expected`, and the other agent must record no new cancel.
async fn cancel_and_wait(
    relay: &FakeRelay,
    session: &PooledSession,
    log: &AgentLog,
    other: &AgentLog,
    expected: (i32, i32),
) {
    let before = log.cancels.borrow().len();
    let other_before = other.cancels.borrow().len();

    within(relay.cancel(session.agent(), session.cancel_token()))
        .await
        .expect("the cancel is sent");

    let mut cancels = log.cancels.subscribe();
    within(cancels.wait_for(|cancels| cancels.len() > before))
        .await
        .expect("the agent of the session gets the cancel");
    assert_eq!(log.cancels.borrow().last(), Some(&expected));
    assert_eq!(
        other.cancels.borrow().len(),
        other_before,
        "the other agent got a cancel"
    );
}

#[tokio::test]
async fn a_cancel_of_each_pooled_session_reaches_its_own_agent() {
    let relay = FakeRelay::new(key(1));
    let (a, log_a) = relay.add_agent(key(1), serve(11));
    let (b, log_b) = relay.add_agent(key(1), serve(22));
    // A large pool, so that each `get` opens a new session while the others are in use.
    let f = fixture(&relay, 64);

    // Keep the sessions, so that the pool opens a new one for each `get`. The agent is
    // picked at random, so stop when both agents serve one session.
    let mut held: Vec<PooledSession> = Vec::new();
    let served = |held: &[PooledSession], agent: &AgentId| held.iter().any(|s| s.agent() == agent);
    for _ in 0..64 {
        if served(&held, &a) && served(&held, &b) {
            break;
        }
        held.push(get(&f.pool).await);
    }
    assert!(
        served(&held, &a) && served(&held, &b),
        "both agents should serve a session"
    );

    for session in &held {
        let (log, other, process_id) = if *session.agent() == a {
            (&log_a, &log_b, 11)
        } else {
            (&log_b, &log_a, 22)
        };
        cancel_and_wait(&relay, session, log, other, key_data(process_id)).await;
    }
}

#[tokio::test]
async fn a_cancel_after_a_reconnect_reaches_the_new_agent_with_its_key_data() {
    let relay = FakeRelay::new(key(1));
    let (a, log_a) = relay.add_agent(key(1), serve(11));
    let f = fixture(&relay, 8);

    // The pool keeps an idle session on agent A.
    drop(get(&f.pool).await);
    wait_status(&f.pool, |status| status.idle == 1).await;

    relay.remove_agent(&a);
    let (b, log_b) = relay.add_agent(key(1), serve(22));
    // The idle session of A closes, as for an agent that stopped.
    within(f.recorder.wait_for_matches(1, closed)).await;

    let session = get(&f.pool).await;
    assert_eq!(*session.agent(), b);
    cancel_and_wait(&relay, &session, &log_b, &log_a, key_data(22)).await;
    assert!(
        log_a.cancels.borrow().is_empty(),
        "the removed agent got a cancel"
    );
}

#[tokio::test]
async fn a_reused_session_still_cancels_with_its_key_data() {
    let relay = FakeRelay::new(key(1));
    let (a, log_a) = relay.add_agent(key(1), serve(33));
    let (_b, log_b) = relay.add_agent(key(1), serve(44));
    // One session at most, so the second `get` gets the session that went back.
    let f = fixture(&relay, 1);

    let session = get(&f.pool).await;
    drop(session);
    wait_status(&f.pool, |status| status.idle == 1).await;

    let session = get(&f.pool).await;
    let (log, other, process_id) = if *session.agent() == a {
        (&log_a, &log_b, 33)
    } else {
        (&log_b, &log_a, 44)
    };
    // The session is the one that went back: its agent has one startup, and the other has none.
    assert_eq!(log.startups(), 1, "the session was not reused");
    assert_eq!(other.startups(), 0, "the other agent got a startup");
    cancel_and_wait(&relay, &session, log, other, key_data(process_id)).await;
}
