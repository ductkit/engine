//! Tests of the session pool (section 9.1 of the relay design) with a fake relay and fake
//! agents.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use common::{Behaviour, FakeRelay, Recorder, emitter, key, slow_emitter};
use ductkit_observer::Emitter;
use ductkit_relay_pool::{
    ConnectError, PoolConfig, PoolError, PoolStatus, PooledSession, Relay, RelayEvent, RelayExt,
    RelayPool,
};
use tokio::sync::watch;
use tokio_postgres::SimpleQueryMessage;
use tokio_postgres::error::SqlState;

fn serve(process_id: i32) -> Behaviour {
    Behaviour::Serve {
        process_id,
        secret_key: process_id * 1000 + 7,
    }
}

fn pg_config(database: &str) -> tokio_postgres::Config {
    let mut config = tokio_postgres::Config::new();
    config.dbname(database);
    config
}

/// Fails the test if `future` does not finish in 30 seconds.
async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("the test did not finish in time")
}

/// A pool on `relay`, the recorder of its events, and the sender of its Postgres config.
struct Fixture {
    pool: RelayPool,
    recorder: Recorder,
    config: watch::Sender<tokio_postgres::Config>,
}

/// The settings of a pool that a test changes. The default values are the values of
/// `PoolConfig::new`.
struct Sizes {
    max_size: usize,
    warm: usize,
    agent_wait: Duration,
    connect_attempts: usize,
}

impl Default for Sizes {
    fn default() -> Self {
        Sizes {
            max_size: 8,
            warm: 0,
            agent_wait: Duration::from_secs(10),
            connect_attempts: 3,
        }
    }
}

fn fixture(relay: &Arc<FakeRelay>, sizes: Sizes) -> Fixture {
    let recorder = Recorder::default();
    fixture_with(relay, sizes, emitter(&recorder), recorder)
}

/// A pool that sends its events to `events`. `recorder` is the recorder behind `events`.
fn fixture_with(
    relay: &Arc<FakeRelay>,
    sizes: Sizes,
    events: Emitter<RelayEvent>,
    recorder: Recorder,
) -> Fixture {
    let config = watch::Sender::new(pg_config("app"));
    let mut pool_config = PoolConfig::new(config.subscribe(), events);
    pool_config.max_size = sizes.max_size;
    pool_config.warm = sizes.warm;
    pool_config.agent_wait = sizes.agent_wait;
    pool_config.connect_attempts = sizes.connect_attempts;
    let pool = relay.clone().make_pool(pool_config);
    Fixture {
        pool,
        recorder,
        config,
    }
}

fn pool_config(max_size: usize, warm: usize) -> Sizes {
    Sizes {
        max_size,
        warm,
        ..Sizes::default()
    }
}

async fn get(pool: &RelayPool) -> PooledSession {
    within(pool.get()).await.expect("the pool gives a session")
}

async fn select_one(client: &tokio_postgres::Client) -> String {
    let rows = within(client.simple_query("SELECT 1")).await.unwrap();
    rows.iter()
        .find_map(|message| match message {
            SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
            _ => None,
        })
        .expect("a row")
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

fn opened(event: &RelayEvent) -> bool {
    matches!(event, RelayEvent::SessionOpened { .. })
}

fn closed(event: &RelayEvent) -> bool {
    matches!(event, RelayEvent::SessionClosed { .. })
}

fn failed(event: &RelayEvent) -> bool {
    matches!(event, RelayEvent::ConnectFailed { .. })
}

#[tokio::test]
async fn get_gives_a_session_that_works() {
    let relay = FakeRelay::new(key(1));
    let (agent, _) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, Sizes::default());

    let mut session = get(&f.pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(*session.agent(), agent);
    // A transaction needs `&mut Client`.
    let _: &mut tokio_postgres::Client = &mut session;
    assert_eq!(f.recorder.events(), [RelayEvent::SessionOpened { agent }]);
}

#[tokio::test]
async fn a_returned_session_is_used_again() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(1, 0));

    for _ in 0..3 {
        let session = get(&f.pool).await;
        assert_eq!(select_one(&session).await, "1");
    }
    assert_eq!(log.startups(), 1);
    assert_eq!(f.recorder.events().len(), 1);
}

#[tokio::test]
async fn the_pool_resets_a_returned_session() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, Sizes::default());

    let session = get(&f.pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(f.pool.status().idle, 0);
    drop(session);
    wait_status(&f.pool, |status| status.idle == 1).await;
    let queries = log.queries();
    assert_eq!(queries.len(), 2, "{queries:?}");
    assert_eq!(queries[0], "SELECT 1");
    // The reset has each part of `DISCARD ALL` that does not remove prepared statements.
    for part in [
        "CLOSE ALL",
        "SET SESSION AUTHORIZATION DEFAULT",
        "RESET ALL",
        "UNLISTEN *",
        "pg_advisory_unlock_all()",
        "DISCARD TEMP",
        "DISCARD SEQUENCES",
    ] {
        assert!(
            queries[1].contains(part),
            "{part} is not in {:?}",
            queries[1]
        );
    }
    // `tokio-postgres` keeps prepared statements for its type cache. So the reset removes
    // only the statements that the consumer made with the SQL command `PREPARE`.
    assert!(!queries[1].contains("DISCARD ALL"));
    assert!(!queries[1].contains("DEALLOCATE ALL"));
    assert!(queries[1].contains("WHERE from_sql"));
}

#[tokio::test]
async fn a_session_that_cannot_reset_is_closed() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), Behaviour::RefuseReset);
    let f = fixture(&relay, Sizes::default());

    drop(get(&f.pool).await);
    f.recorder.wait_for_matches(1, closed).await;
    assert_eq!(f.pool.status().size, 0);

    let session = get(&f.pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(log.startups(), 2);
}

#[tokio::test]
async fn an_idle_session_of_a_stopped_agent_is_not_given() {
    let relay = FakeRelay::new(key(1));
    let (a, _) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, Sizes::default());

    drop(get(&f.pool).await);
    wait_status(&f.pool, |status| status.idle == 1).await;

    relay.remove_agent(&a);
    let (b, _) = relay.add_agent(key(1), serve(2));
    f.recorder.wait_for_matches(1, closed).await;

    let session = get(&f.pool).await;
    assert_eq!(*session.agent(), b);
    assert_eq!(select_one(&session).await, "1");
}

#[tokio::test]
async fn a_session_in_use_fails_when_its_agent_stops_and_the_next_get_works() {
    let relay = FakeRelay::new(key(1));
    let (a, _) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, Sizes::default());

    let session = get(&f.pool).await;
    relay.remove_agent(&a);
    let (b, _) = relay.add_agent(key(1), serve(2));
    assert!(within(session.simple_query("SELECT 1")).await.is_err());
    drop(session);

    let session = get(&f.pool).await;
    assert_eq!(*session.agent(), b);
    assert_eq!(select_one(&session).await, "1");
    wait_status(&f.pool, |status| status.size == 1).await;
}

#[tokio::test]
async fn a_new_config_closes_the_idle_sessions_and_is_used_for_new_sessions() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, Sizes::default());

    drop(get(&f.pool).await);
    wait_status(&f.pool, |status| status.idle == 1).await;
    assert_eq!(log.startups.lock().unwrap()[0]["database"], "app");

    f.config.send_replace(pg_config("other"));
    f.recorder.wait_for_matches(1, closed).await;
    assert_eq!(f.pool.status().size, 0);

    let session = get(&f.pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(log.startups(), 2);
    assert_eq!(log.startups.lock().unwrap()[1]["database"], "other");
}

#[tokio::test]
async fn a_session_in_use_survives_a_new_config_but_is_not_used_again() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(1, 0));

    let session = get(&f.pool).await;
    f.config.send_replace(pg_config("other"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(select_one(&session).await, "1");
    assert!(f.recorder.events().iter().all(|event| !closed(event)));

    drop(session);
    let session = get(&f.pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(log.startups(), 2);
    assert_eq!(log.startups.lock().unwrap()[1]["database"], "other");
    f.recorder.wait_for_matches(1, closed).await;
}

#[tokio::test]
async fn warm_sessions_open_without_a_get() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(4, 2));

    f.recorder.wait_for_matches(2, opened).await;
    wait_status(&f.pool, |status| status.size == 2 && status.idle == 2).await;

    // A consumer gets a warm session. The pool opens no third session.
    let session = get(&f.pool).await;
    assert_eq!(select_one(&session).await, "1");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(log.startups(), 2);
}

#[tokio::test]
async fn warm_sessions_open_again_after_their_agent_stops() {
    let relay = FakeRelay::new(key(1));
    let (a, _) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(4, 2));
    f.recorder.wait_for_matches(2, opened).await;

    relay.remove_agent(&a);
    let (b, _) = relay.add_agent(key(1), serve(2));
    f.recorder
        .wait_for_matches(2, |event| {
            *event == RelayEvent::SessionOpened { agent: b.clone() }
        })
        .await;
    wait_status(&f.pool, |status| status.size == 2 && status.idle == 2).await;
}

#[tokio::test]
async fn warm_sessions_open_again_with_a_new_config() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(4, 1));
    f.recorder.wait_for_matches(1, opened).await;

    f.config.send_replace(pg_config("other"));
    f.recorder.wait_for_matches(2, opened).await;
    f.recorder.wait_for_matches(1, closed).await;
    assert_eq!(log.startups.lock().unwrap()[1]["database"], "other");
}

#[tokio::test]
async fn warm_sessions_open_when_the_first_agent_comes_late() {
    let relay = FakeRelay::new(key(1));
    let config = Sizes {
        warm: 1,
        agent_wait: Duration::from_millis(20),
        ..Sizes::default()
    };
    let f = fixture(&relay, config);
    // The task of the pool waits for an agent. It does not connect, so it sends no event.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(f.recorder.events(), []);

    let (agent, _) = relay.add_agent(key(1), serve(1));
    f.recorder.wait_for_matches(1, opened).await;
    assert_eq!(f.recorder.events(), [RelayEvent::SessionOpened { agent }]);
}

#[tokio::test(start_paused = true)]
async fn a_get_does_not_wait_for_the_warm_task_when_no_agent_is_connected() {
    let relay = FakeRelay::new(key(1));
    let config = Sizes {
        max_size: 1,
        warm: 1,
        agent_wait: Duration::from_millis(100),
        connect_attempts: 3,
    };
    let f = fixture(&relay, config);
    tokio::time::sleep(Duration::from_millis(30)).await;

    // The task of the pool does not hold the one place of the pool while it waits for an
    // agent. So `get` waits for `agent_wait`, and not longer.
    let start = tokio::time::Instant::now();
    let error = within(f.pool.get()).await.err().expect("an error");
    assert!(
        matches!(error, PoolError::Connect(ConnectError::NoAgents)),
        "{error:?}"
    );
    assert_eq!(start.elapsed(), Duration::from_millis(100));
}

#[tokio::test]
async fn the_pool_keeps_more_than_128_warm_sessions() {
    // 128 is the number of steps that tokio gives a task before the task must wait.
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(150, 150));

    wait_status(&f.pool, |status| status.size == 150 && status.idle == 150).await;
}

/// The scenario of `warm_sessions_that_close_at_once_do_not_make_a_fast_loop`.
async fn each_warm_session_closes_at_once() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), Behaviour::CloseAfterLogin);
    let f = fixture(&relay, pool_config(4, 1));

    // The pool opens the session again, but it waits 250 ms after each session that closes.
    f.recorder.wait_for_matches(2, opened).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let startups = log.startups();
    assert!((2..=6).contains(&startups), "{startups} startups");
}

#[test]
fn warm_sessions_that_close_at_once_do_not_make_a_fast_loop() {
    with_a_paused_clock(each_warm_session_closes_at_once);
}

#[tokio::test]
async fn a_pool_with_no_warm_sessions_opens_no_session() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(4, 0));

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(log.opens(), 0);
    assert_eq!(f.recorder.events(), []);
    assert_eq!(
        f.pool.status(),
        PoolStatus {
            max_size: 4,
            size: 0,
            idle: 0,
            waiting: 0
        }
    );
}

#[tokio::test]
async fn a_warm_number_above_max_size_opens_max_size_sessions() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(2, 5));

    f.recorder.wait_for_matches(2, opened).await;
    wait_status(&f.pool, |status| status.idle == 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(log.startups(), 2);
}

#[tokio::test]
async fn get_waits_for_an_agent() {
    let relay = FakeRelay::new(key(1));
    let f = fixture(&relay, Sizes::default());

    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await.map(|s| s.agent().clone()) });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());

    let (agent, _) = relay.add_agent(key(1), serve(1));
    assert_eq!(within(waiting).await.unwrap().unwrap(), agent);
}

#[tokio::test]
async fn get_gives_the_no_agents_error_after_the_wait() {
    let relay = FakeRelay::new(key(1));
    let config = Sizes {
        agent_wait: Duration::from_millis(50),
        ..Sizes::default()
    };
    let f = fixture(&relay, config);

    let start = tokio::time::Instant::now();
    let error = within(f.pool.get()).await.err().expect("an error");
    assert!(start.elapsed() >= Duration::from_millis(50));
    assert!(
        matches!(error, PoolError::Connect(ConnectError::NoAgents)),
        "{error:?}"
    );
    assert_eq!(
        f.recorder.events(),
        [RelayEvent::ConnectFailed {
            error: ConnectError::NoAgents.to_string()
        }]
    );
}

#[tokio::test]
async fn a_refused_login_fails_get_and_is_reported() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), Behaviour::Refuse("28P01"));
    let f = fixture(&relay, Sizes::default());

    let error = within(f.pool.get()).await.err().expect("an error");
    match &error {
        PoolError::Connect(ConnectError::Postgres(error)) => {
            assert_eq!(error.code(), Some(&SqlState::INVALID_PASSWORD));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        f.recorder.events(),
        [RelayEvent::ConnectFailed {
            error: error.to_string()
        }]
    );
    assert_eq!(f.pool.status().size, 0);
}

/// `get` on a pool with one agent of this kind, and the default settings. Returns the
/// error and the number of calls to `open`.
async fn get_with_a_fault(agent_key: u8, behaviour: Behaviour) -> (PoolError, usize) {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(agent_key), behaviour);
    let config = watch::Sender::new(pg_config("app"));
    let recorder = Recorder::default();
    // The default settings of `PoolConfig::new`, with no change.
    let pool = relay
        .clone()
        .make_pool(PoolConfig::new(config.subscribe(), emitter(&recorder)));

    let error = within(pool.get()).await.err().expect("an error");
    // The pool reports the error that `get` returns, one time.
    assert_eq!(
        recorder.events(),
        [RelayEvent::ConnectFailed {
            error: error.to_string()
        }]
    );
    (error, log.opens())
}

#[tokio::test]
async fn get_tries_a_connection_that_breaks_three_times_and_then_fails() {
    let (error, opens) = get_with_a_fault(1, Behaviour::Close).await;
    match &error {
        PoolError::Connect(ConnectError::Postgres(error)) => assert_eq!(error.code(), None),
        other => panic!("{other:?}"),
    }
    assert_eq!(opens, 3);
}

#[tokio::test]
async fn get_tries_an_agent_that_stopped_three_times_and_then_fails() {
    let (error, opens) = get_with_a_fault(1, Behaviour::Stopped).await;
    assert!(
        matches!(error, PoolError::Connect(ConnectError::Relay(_))),
        "{error:?}"
    );
    assert_eq!(opens, 3);
}

#[tokio::test]
async fn get_tries_a_handshake_that_fails_three_times_and_then_fails() {
    // The agent has a different key, so the handshake of the secure channel fails.
    let (error, opens) = get_with_a_fault(2, serve(1)).await;
    assert!(
        matches!(error, PoolError::Connect(ConnectError::Channel(_))),
        "{error:?}"
    );
    assert_eq!(opens, 3);
}

#[tokio::test(start_paused = true)]
async fn get_waits_100_ms_before_each_new_attempt() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), Behaviour::Stopped);
    let f = fixture(&relay, Sizes::default());

    let start = tokio::time::Instant::now();
    within(f.pool.get()).await.err().expect("an error");
    // Three attempts have two waits between them.
    assert_eq!(start.elapsed(), Duration::from_millis(200));
}

#[tokio::test(start_paused = true)]
async fn get_does_not_try_again_after_an_agent_that_does_not_answer() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), Behaviour::Silent);
    let f = fixture(&relay, Sizes::default());

    let start = tokio::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(120), f.pool.get()).await;
    result.expect("get ends").err().expect("an error");
    // The agent used its time limit of 10 seconds, so `get` makes no new attempt.
    assert_eq!(log.opens(), 1);
    assert_eq!(start.elapsed(), Duration::from_secs(10));
}

#[tokio::test(start_paused = true)]
async fn get_does_not_try_again_when_one_of_the_agents_does_not_answer() {
    // The agent with the wrong key fails at once, and gives the error of `connect`.
    let relay = FakeRelay::new(key(1));
    let (_, wrong_key) = relay.add_agent(key(2), serve(1));
    let (_, silent) = relay.add_agent(key(1), Behaviour::Silent);
    let f = fixture(&relay, Sizes::default());

    let start = tokio::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(120), f.pool.get()).await;
    let error = result.expect("get ends").err().expect("an error");
    assert!(
        matches!(error, PoolError::Connect(ConnectError::Channel(_))),
        "{error:?}"
    );
    assert_eq!((wrong_key.opens(), silent.opens()), (1, 1));
    assert_eq!(start.elapsed(), Duration::from_secs(10));
}

#[tokio::test(start_paused = true)]
async fn the_time_of_agent_wait_starts_when_the_wait_starts() {
    let relay = FakeRelay::new(key(1));
    let (silent, log) = relay.add_agent(key(1), Behaviour::Silent);
    let sizes = Sizes {
        agent_wait: Duration::from_secs(15),
        ..Sizes::default()
    };
    let f = fixture(&relay, sizes);

    let start = tokio::time::Instant::now();
    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await });
    // The first attempt is in progress for 5 seconds when the agent goes. Then no agent
    // is connected.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(log.opens(), 1);
    relay.remove_agent(&silent);

    let result = tokio::time::timeout(Duration::from_secs(120), waiting).await;
    let error = result.expect("get ends").unwrap().err().expect("an error");
    assert!(
        matches!(error, PoolError::Connect(ConnectError::NoAgents)),
        "{error:?}"
    );
    // The attempt (5 s), the wait before the new attempt (100 ms), then the full wait for
    // an agent (15 s).
    assert_eq!(start.elapsed(), Duration::from_millis(20_100));
}

#[tokio::test(start_paused = true)]
async fn two_waits_for_an_agent_have_the_time_of_agent_wait_together() {
    let relay = FakeRelay::new(key(1));
    let f = fixture(&relay, Sizes::default());

    let start = tokio::time::Instant::now();
    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await });
    // The first wait is 4 seconds. Then an agent comes, fails one attempt, and goes.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (stopped, log) = relay.add_agent(key(1), Behaviour::Stopped);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(log.opens(), 1);
    relay.remove_agent(&stopped);

    let result = tokio::time::timeout(Duration::from_secs(120), waiting).await;
    let error = result.expect("get ends").unwrap().err().expect("an error");
    assert!(
        matches!(error, PoolError::Connect(ConnectError::NoAgents)),
        "{error:?}"
    );
    // The second wait starts at 4.1 seconds, and has the 6 seconds that remain.
    assert_eq!(start.elapsed(), Duration::from_millis(10_100));
}

#[tokio::test]
async fn the_wait_for_an_agent_is_not_an_attempt() {
    let relay = FakeRelay::new(key(1));
    let (broken, log) = relay.add_agent(key(1), Behaviour::Stopped);
    let sizes = Sizes {
        connect_attempts: 2,
        ..Sizes::default()
    };
    let f = fixture(&relay, sizes);

    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await });
    // The first attempt fails. Then the agent goes, and `get` waits for an agent.
    within(async {
        while log.opens() < 1 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    relay.remove_agent(&broken);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(log.opens(), 1, "the test was too slow to remove the agent");
    assert!(!waiting.is_finished(), "get did not wait for an agent");

    // The second attempt is the last one, and it works.
    let (good, _) = relay.add_agent(key(1), serve(2));
    let session = within(waiting).await.unwrap().expect("a session");
    assert_eq!(*session.agent(), good);
    assert_eq!(
        f.recorder.events(),
        [RelayEvent::SessionOpened { agent: good }]
    );
}

#[tokio::test]
async fn get_tries_a_broken_connect_the_configured_number_of_times() {
    // 0 is not possible: the pool uses 1.
    for (attempts, opens) in [(0, 1), (1, 1), (5, 5)] {
        let relay = FakeRelay::new(key(1));
        let (_, log) = relay.add_agent(key(1), Behaviour::Close);
        let sizes = Sizes {
            connect_attempts: attempts,
            ..Sizes::default()
        };
        let f = fixture(&relay, sizes);

        within(f.pool.get()).await.err().expect("an error");
        assert_eq!(log.opens(), opens, "connect_attempts = {attempts}");
    }
}

#[tokio::test]
async fn get_does_not_try_a_refused_login_again() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), Behaviour::Refuse("28P01"));
    let f = fixture(&relay, Sizes::default());

    within(f.pool.get()).await.err().expect("an error");
    assert_eq!(log.startups(), 1);
    assert_eq!(f.recorder.events().len(), 1);
}

#[tokio::test]
async fn get_gives_a_session_when_a_later_attempt_works() {
    let relay = FakeRelay::new(key(1));
    let (broken, log) = relay.add_agent(key(1), Behaviour::Close);
    let sizes = Sizes {
        connect_attempts: 100,
        ..Sizes::default()
    };
    let f = fixture(&relay, sizes);

    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await });
    // The first attempts fail. Then a good agent replaces the broken agent.
    within(async {
        while log.opens() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    relay.remove_agent(&broken);
    let (good, _) = relay.add_agent(key(1), serve(2));

    let session = within(waiting)
        .await
        .unwrap()
        .expect("a later attempt gives a session");
    assert_eq!(*session.agent(), good);
    assert_eq!(select_one(&session).await, "1");
    // No attempt that failed is reported, because `get` did not fail.
    assert_eq!(
        f.recorder.events(),
        [RelayEvent::SessionOpened { agent: good }]
    );
}

#[tokio::test]
async fn the_pool_has_at_most_max_size_sessions() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(2, 0));

    let first = get(&f.pool).await;
    let _second = get(&f.pool).await;
    let third = tokio::time::timeout(Duration::from_millis(100), f.pool.get()).await;
    assert!(third.is_err(), "the third get did not wait");

    drop(first);
    let third = get(&f.pool).await;
    assert_eq!(select_one(&third).await, "1");
    assert_eq!(log.startups(), 2);
}

#[tokio::test]
async fn the_closed_event_has_the_byte_counts_of_the_session() {
    let relay = FakeRelay::new(key(1));
    let (agent, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, Sizes::default());

    let start = tokio::time::Instant::now();
    let session = get(&f.pool).await;
    assert_eq!(select_one(&session).await, "1");
    f.pool.close();
    drop(session);
    f.recorder.wait_for(2).await;
    let elapsed = start.elapsed();

    let agent_stats = log.stats.lock().unwrap()[0].clone();
    match &f.recorder.events()[1] {
        RelayEvent::SessionClosed {
            agent: closed_agent,
            bytes_sent,
            bytes_received,
            duration,
        } => {
            assert_eq!(*closed_agent, agent);
            assert!(*bytes_sent > 0);
            assert!(*bytes_received > 0);
            assert_eq!(*bytes_sent, agent_stats.bytes_received());
            assert_eq!(*bytes_received, agent_stats.bytes_sent());
            assert!(*duration <= elapsed, "{duration:?} > {elapsed:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn close_closes_the_idle_sessions_and_fails_each_get() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(4, 2));
    f.recorder.wait_for_matches(2, opened).await;
    wait_status(&f.pool, |status| status.idle == 2).await;

    f.pool.close();
    f.recorder.wait_for_matches(2, closed).await;
    let error = within(f.pool.get()).await.err().expect("an error");
    assert!(matches!(error, PoolError::Closed), "{error:?}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(f.recorder.events().len(), 4);
}

#[tokio::test]
async fn the_drop_of_the_pool_closes_its_sessions() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(4, 1));
    f.recorder.wait_for_matches(1, opened).await;
    let in_use = get(&f.pool).await;
    let second = get(&f.pool).await;
    drop(second);
    wait_status(&f.pool, |status| status.idle == 1).await;

    drop(f.pool);
    // The idle session closes. The session in use works until the consumer drops it.
    f.recorder.wait_for_matches(1, closed).await;
    assert_eq!(select_one(&in_use).await, "1");
    drop(in_use);
    f.recorder.wait_for_matches(2, closed).await;
}

#[tokio::test(start_paused = true)]
async fn a_session_whose_reset_does_not_finish_in_5_seconds_is_closed() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), Behaviour::SilentReset);
    let f = fixture(&relay, Sizes::default());

    drop(get(&f.pool).await);
    let start = tokio::time::Instant::now();
    f.recorder.wait_for_matches(1, closed).await;
    let elapsed = start.elapsed();
    // The reset has 5 seconds. Then the connection has 1 second to end.
    assert!(
        (Duration::from_secs(5)..=Duration::from_secs(6)).contains(&elapsed),
        "{elapsed:?}"
    );
    assert_eq!(f.pool.status().size, 0);
}

#[tokio::test]
async fn get_waits_for_an_agent_when_the_relay_makes_a_new_agent_list() {
    let relay = FakeRelay::new(key(1));
    let f = fixture(&relay, Sizes::default());

    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await.map(|s| s.agent().clone()) });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The receiver that `get` waits on stops. The agent is on the new list only.
    relay.replace_agent_list();
    let (agent, _) = relay.add_agent(key(1), serve(1));
    assert_eq!(within(waiting).await.unwrap().unwrap(), agent);
}

#[tokio::test]
async fn get_waits_for_an_agent_with_the_longest_agent_wait() {
    let relay = FakeRelay::new(key(1));
    let config = Sizes {
        agent_wait: Duration::MAX,
        ..Sizes::default()
    };
    let f = fixture(&relay, config);

    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await.map(|s| s.agent().clone()) });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());

    let (agent, _) = relay.add_agent(key(1), serve(1));
    assert_eq!(within(waiting).await.unwrap().unwrap(), agent);
}

#[tokio::test]
async fn the_sessions_in_use_count_as_warm_sessions() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), Behaviour::RefuseReset);
    let f = fixture(&relay, pool_config(4, 2));
    f.recorder.wait_for_matches(2, opened).await;
    wait_status(&f.pool, |status| status.idle == 2).await;

    // Two sessions are in use. One closes when it goes back, because its reset fails.
    let first = get(&f.pool).await;
    let _second = get(&f.pool).await;
    drop(first);
    f.recorder.wait_for_matches(1, closed).await;

    // The pool opens one session, not two: the session in use is one of the two.
    f.recorder.wait_for_matches(3, opened).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(log.startups(), 3);
    let status = f.pool.status();
    assert_eq!((status.size, status.idle), (2, 1));
}

#[tokio::test(start_paused = true)]
async fn warm_sessions_try_again_with_a_longer_wait_after_each_refused_login() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), Behaviour::Refuse("28P01"));
    let f = fixture(&relay, pool_config(4, 1));

    // The pool connects at 0 ms, 250 ms, 750 ms, 1750 ms and 3750 ms.
    tokio::time::sleep(Duration::from_millis(3600)).await;
    assert_eq!(log.startups(), 4);
    assert_eq!(f.recorder.events().len(), 4);
    assert!(f.recorder.events().iter().all(failed));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(log.startups(), 5);

    // The next connects are at 7.75 s, 15.75 s and 31.75 s. Then the wait stays at 30
    // seconds: 61.75 s and 91.75 s. Without the limit, they are at 63.75 s and 127.75 s.
    tokio::time::sleep(Duration::from_secs(58)).await;
    assert_eq!(log.startups(), 9);
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(log.startups(), 10);
}

#[tokio::test]
async fn the_pool_gives_an_idle_session_while_it_opens_a_warm_session() {
    let relay = FakeRelay::new(key(1));
    let (agent, _) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(2, 2));
    f.recorder.wait_for_matches(2, opened).await;
    wait_status(&f.pool, |status| status.idle == 2).await;

    // One warm session closes, and the connect for the new one does not finish.
    relay.hang_opens(true);
    relay.close_stream(&agent, 0);
    f.recorder.wait_for_matches(1, closed).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    // The other session is idle, so a consumer gets it at once.
    let session = tokio::time::timeout(Duration::from_secs(2), f.pool.get())
        .await
        .expect("get did not wait for the warm session")
        .unwrap();
    assert_eq!(select_one(&session).await, "1");
}

#[tokio::test(start_paused = true)]
async fn a_get_that_stops_during_the_opened_event_still_gives_a_closed_event() {
    let relay = FakeRelay::new(key(1));
    let (agent, log) = relay.add_agent(key(1), serve(1));
    let recorder = Recorder::default();
    let events = slow_emitter(&recorder, Duration::from_millis(300));
    let f = fixture_with(&relay, Sizes::default(), events, recorder);

    // The consumer stops `get` while the observer handles the opened event.
    let stopped = tokio::time::timeout(Duration::from_millis(100), f.pool.get()).await;
    assert!(stopped.is_err());
    assert_eq!(log.startups(), 1);

    f.recorder.wait_for_matches(1, closed).await;
    let events = f.recorder.events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0], RelayEvent::SessionOpened { agent });
    assert!(closed(&events[1]));
}

#[tokio::test]
async fn a_warm_session_that_closes_in_use_is_opened_again() {
    let relay = FakeRelay::new(key(1));
    let (agent, _) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(2, 1));
    f.recorder.wait_for_matches(1, opened).await;

    // The stream closes while a consumer has the session. The consumer drops it later.
    let session = get(&f.pool).await;
    relay.close_stream(&agent, 0);
    f.recorder.wait_for_matches(1, closed).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(f.recorder.events().len(), 2);
    drop(session);

    f.recorder.wait_for_matches(2, opened).await;
    wait_status(&f.pool, |status| status.size == 1 && status.idle == 1).await;
}

#[tokio::test]
async fn get_uses_the_config_of_the_moment_that_the_agent_connects() {
    let relay = FakeRelay::new(key(1));
    let f = fixture(&relay, Sizes::default());

    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await.map(|s| s.agent().clone()) });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The config changes while `get` waits for an agent.
    f.config.send_replace(pg_config("other"));
    let (agent, log) = relay.add_agent(key(1), serve(1));
    assert_eq!(within(waiting).await.unwrap().unwrap(), agent);
    assert_eq!(log.startups.lock().unwrap()[0]["database"], "other");
}

#[tokio::test]
async fn close_fails_a_get_that_waits_for_a_session() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(1, 0));

    let _in_use = get(&f.pool).await;
    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await.map(|_| ()) });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());

    f.pool.close();
    let error = within(waiting).await.unwrap().expect_err("an error");
    assert!(matches!(error, PoolError::Closed), "{error:?}");
}

/// The scenario of `the_warm_task_waits_when_the_pool_has_no_free_place`.
async fn consumers_hold_each_free_place() {
    let relay = FakeRelay::new(key(1));
    let (agent, _) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(2, 2));
    f.recorder.wait_for_matches(2, opened).await;
    wait_status(&f.pool, |status| status.idle == 2).await;

    // Two consumers have the two sessions. One session closes.
    let first = get(&f.pool).await;
    let second = get(&f.pool).await;
    relay.close_stream(&agent, 0);
    f.recorder.wait_for_matches(1, closed).await;
    let (dead, live) = if first.is_closed() {
        (first, second)
    } else {
        (second, first)
    };
    assert!(dead.is_closed() && !live.is_closed());

    // A third consumer waits. It gets the place of the dead session, and its connect does
    // not finish. Then the other session goes back to the pool and is idle.
    relay.hang_opens(true);
    let pool = f.pool.clone();
    let third = tokio::spawn(async move { pool.get().await.map(|_| ()) });
    tokio::task::yield_now().await;
    drop(dead);
    drop(live);

    // The pool has one session, and no free place for a second warm session. The task of
    // the pool must wait. The clock is paused, so it moves only when each task waits.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(f.pool.status().size, 1);
    third.abort();
}

#[test]
fn the_warm_task_waits_when_the_pool_has_no_free_place() {
    with_a_paused_clock(consumers_hold_each_free_place);
}

/// Runs `scenario` in a runtime with a paused clock, with a limit of 20 seconds of real
/// time. A paused clock moves only when each task waits. So with a task that runs a loop
/// with no wait, a sleep in the scenario does not end, and only real time can show that.
fn with_a_paused_clock<F: Future + 'static>(scenario: fn() -> F) {
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(scenario());
        let _ = done.send(());
    });
    match result.recv_timeout(Duration::from_secs(20)) {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("the scenario failed"),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("the clock did not move: a task of the pool runs a loop with no wait")
        }
    }
}

#[tokio::test]
async fn a_max_size_of_zero_gives_a_pool_with_one_session() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(0, 0));

    let session = get(&f.pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(f.pool.status().max_size, 1);
}

#[tokio::test]
async fn the_pool_stays_open_until_its_last_handle_drops() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, pool_config(4, 1));
    f.recorder.wait_for_matches(1, opened).await;
    wait_status(&f.pool, |status| status.idle == 1).await;

    let second = f.pool.clone();
    drop(f.pool);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.recorder.events().len(), 1);
    let session = get(&second).await;
    assert_eq!(select_one(&session).await, "1");
    drop(session);

    drop(second);
    f.recorder.wait_for_matches(1, closed).await;
}

#[tokio::test]
async fn get_does_not_give_an_idle_session_with_an_old_config() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let f = fixture(&relay, Sizes::default());

    drop(get(&f.pool).await);
    wait_status(&f.pool, |status| status.idle == 1).await;

    // The `get` runs at once, before the task of the pool removes the idle session.
    f.config.send_replace(pg_config("other"));
    let session = get(&f.pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(log.startups(), 2);
    assert_eq!(log.startups.lock().unwrap()[1]["database"], "other");
}

#[tokio::test]
async fn close_fails_a_get_that_waits_for_an_agent() {
    let relay = FakeRelay::new(key(1));
    let config = Sizes {
        agent_wait: Duration::MAX,
        ..Sizes::default()
    };
    let f = fixture(&relay, config);

    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await.map(|_| ()) });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());

    f.pool.close();
    let error = within(waiting).await.unwrap().expect_err("an error");
    assert!(matches!(error, PoolError::Closed), "{error:?}");
}

#[tokio::test]
async fn close_fails_a_get_that_connects() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    relay.hang_opens(true);
    let f = fixture(&relay, Sizes::default());

    let pool = f.pool.clone();
    let waiting = tokio::spawn(async move { pool.get().await.map(|_| ()) });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());

    f.pool.close();
    let error = within(waiting).await.unwrap().expect_err("an error");
    assert!(matches!(error, PoolError::Closed), "{error:?}");
    assert_eq!(log.startups(), 0);
    assert_eq!(f.recorder.events(), []);
}

#[tokio::test]
async fn pool_config_new_and_follow_have_the_default_settings() {
    let config = watch::Sender::new(pg_config("app"));
    for pool_config in [
        PoolConfig::new(config.subscribe(), emitter(&Recorder::new())),
        PoolConfig::follow(
            config.subscribe(),
            |config| config,
            emitter(&Recorder::new()),
        ),
    ] {
        assert_eq!(pool_config.max_size, 8);
        assert_eq!(pool_config.warm, 0);
        assert_eq!(pool_config.agent_wait, Duration::from_secs(10));
        assert_eq!(pool_config.connect_attempts, 3);
    }
}

#[tokio::test]
async fn make_pool_works_through_an_arc_dyn_relay() {
    let fake = FakeRelay::new(key(1));
    let (agent, _) = fake.add_agent(key(1), serve(1));
    let relay: Arc<dyn Relay> = fake;
    let recorder = Recorder::default();
    let config = watch::Sender::new(pg_config("app"));
    let pool = relay.make_pool(PoolConfig::new(config.subscribe(), emitter(&recorder)));

    let session = get(&pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(recorder.events(), [RelayEvent::SessionOpened { agent }]);
}

/// A larger config, as the engine has: the pool follows only its `postgres` part.
#[derive(Clone)]
struct Larger {
    postgres: tokio_postgres::Config,
    other: u32,
}

/// A pool made with `PoolConfig::follow` on a channel of `Larger`.
fn follow_fixture(relay: &Arc<FakeRelay>) -> (RelayPool, Recorder, watch::Sender<Larger>) {
    let recorder = Recorder::default();
    let config = watch::Sender::new(Larger {
        postgres: pg_config("app"),
        other: 0,
    });
    let pool = relay.clone().make_pool(PoolConfig::follow(
        config.subscribe(),
        |larger: &Larger| &larger.postgres,
        emitter(&recorder),
    ));
    (pool, recorder, config)
}

#[tokio::test]
async fn follow_uses_the_selected_config_and_each_change_to_it() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let (pool, recorder, config) = follow_fixture(&relay);

    drop(get(&pool).await);
    wait_status(&pool, |status| status.idle == 1).await;
    assert_eq!(log.startups.lock().unwrap()[0]["database"], "app");

    config.send_modify(|larger| larger.postgres = pg_config("other"));
    recorder.wait_for_matches(1, closed).await;
    assert_eq!(pool.status().size, 0);

    let session = get(&pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(log.startups(), 2);
    assert_eq!(log.startups.lock().unwrap()[1]["database"], "other");
}

// The paused clock advances only when each task waits, so the sleep below ends only after
// the task of the pool has handled the change.
#[tokio::test(start_paused = true)]
async fn follow_keeps_the_idle_sessions_when_another_part_changes() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let (pool, recorder, config) = follow_fixture(&relay);

    drop(get(&pool).await);
    wait_status(&pool, |status| status.idle == 1).await;

    config.send_modify(|larger| larger.other = 1);
    // The task of the pool wakes at each change (the test above shows it), and checks the idle
    // session. The sleep is longer than the settle time of the pool.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let session = get(&pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(log.startups(), 1, "the pool opened a new session");
    assert!(recorder.events().iter().all(|event| !closed(event)));
}

#[tokio::test]
async fn follow_keeps_working_after_the_sender_is_dropped() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));
    let (pool, _recorder, config) = follow_fixture(&relay);

    drop(config);
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(get(&pool).await);
    wait_status(&pool, |status| status.idle == 1).await;
    let session = get(&pool).await;
    assert_eq!(select_one(&session).await, "1");
    assert_eq!(log.startups(), 1, "the pool opened a new session");
    drop(session);

    within(pool.close_and_wait()).await;
}
