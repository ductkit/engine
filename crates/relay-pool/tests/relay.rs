//! Tests of `RelayExt` (section 9 of the relay design) with a fake relay and fake agents.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use common::{Behaviour, FakeRelay, key};
use ductkit_relay_pool::{ConnectError, Relay, RelayError, RelayExt, RelaySession};
use ductkit_relay_proto::AgentId;
use tokio_postgres::SimpleQueryMessage;
use tokio_postgres::error::SqlState;

/// The number of times that a test with a random agent order runs `connect`.
const TRIES: usize = 32;

fn serve(process_id: i32) -> Behaviour {
    Behaviour::Serve {
        process_id,
        secret_key: process_id * 1000 + 7,
    }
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

fn spawn_connection(session: RelaySession) -> (tokio_postgres::Client, AgentId) {
    tokio::spawn(session.connection);
    (session.client, session.agent)
}

fn expect_err(result: Result<RelaySession, ConnectError>) -> ConnectError {
    match result {
        Ok(session) => panic!("connect gave a session with agent {}", session.agent),
        Err(error) => error,
    }
}

fn sqlstate(error: &ConnectError) -> Option<SqlState> {
    match error {
        ConnectError::Postgres(error) => error.code().cloned(),
        _ => None,
    }
}

#[tokio::test]
async fn a_session_works_end_to_end() {
    let relay = FakeRelay::new(key(1));
    let (agent, _) = relay.add_agent(key(1), serve(1));

    let session = within(relay.connect(&pg_config())).await.unwrap();
    let rows = session.client.simple_query("SELECT 1");
    tokio::spawn(session.connection);
    let rows = within(rows).await.unwrap();
    let value = rows.iter().find_map(|message| match message {
        SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
        _ => None,
    });
    assert_eq!(value.as_deref(), Some("1"));
    assert_eq!(session.agent, agent);
}

#[tokio::test]
async fn the_session_names_the_agent_that_served_it() {
    let relay = FakeRelay::new(key(1));
    let (a, log_a) = relay.add_agent(key(1), serve(1));
    let (b, log_b) = relay.add_agent(key(1), serve(2));

    for _ in 0..TRIES {
        let before = (
            log_a.startups.lock().unwrap().len(),
            log_b.startups.lock().unwrap().len(),
        );
        let session = within(relay.connect(&pg_config())).await.unwrap();
        let after = (
            log_a.startups.lock().unwrap().len(),
            log_b.startups.lock().unwrap().len(),
        );
        if after.0 > before.0 {
            assert_eq!(session.agent, a);
        } else {
            assert!(after.1 > before.1);
            assert_eq!(session.agent, b);
        }
        let (client, _) = spawn_connection(session);
        drop(client);
    }
}

#[tokio::test]
async fn a_full_agent_makes_connect_try_the_next_agent() {
    let relay = FakeRelay::new(key(1));
    let (_, full_log) = relay.add_agent(key(1), Behaviour::Refuse("53300"));
    let (good, _) = relay.add_agent(key(1), serve(1));

    for _ in 0..TRIES {
        let session = within(relay.connect(&pg_config())).await.unwrap();
        assert_eq!(session.agent, good);
        assert_eq!(within(select_one_spawned(session)).await, "1");
    }
    // The random order put the full agent first at least one time.
    assert!(full_log.opens() > 0);
}

/// Spawns the connection of the session, and returns the result of `SELECT 1`.
async fn select_one_spawned(session: RelaySession) -> String {
    tokio::spawn(session.connection);
    select_one(&session.client).await
}

async fn select_one(client: &tokio_postgres::Client) -> String {
    let rows = client.simple_query("SELECT 1").await.unwrap();
    rows.iter()
        .find_map(|message| match message {
            SimpleQueryMessage::Row(row) => row.get(0).map(str::to_owned),
            _ => None,
        })
        .expect("a row")
}

#[tokio::test]
async fn all_agents_full_gives_the_53300_error() {
    let relay = FakeRelay::new(key(1));
    let (_, log_a) = relay.add_agent(key(1), Behaviour::Refuse("53300"));
    let (_, log_b) = relay.add_agent(key(1), Behaviour::Refuse("53300"));

    let error = expect_err(within(relay.connect(&pg_config())).await);
    assert_eq!(sqlstate(&error), Some(SqlState::TOO_MANY_CONNECTIONS));
    assert_eq!((log_a.opens(), log_b.opens()), (1, 1));
}

#[tokio::test]
async fn an_agent_whose_open_fails_is_skipped() {
    let relay = FakeRelay::new(key(1));
    let (_, stopped_log) = relay.add_agent(key(1), Behaviour::Stopped);
    let (good, _) = relay.add_agent(key(1), serve(1));

    for _ in 0..TRIES {
        let session = within(relay.connect(&pg_config())).await.unwrap();
        assert_eq!(session.agent, good);
    }
    assert!(stopped_log.opens() > 0);
}

#[tokio::test]
async fn an_agent_that_closes_the_stream_before_the_login_is_skipped() {
    let relay = FakeRelay::new(key(1));
    let (_, closed_log) = relay.add_agent(key(1), Behaviour::Close);
    let (good, _) = relay.add_agent(key(1), serve(1));

    for _ in 0..TRIES {
        let session = within(relay.connect(&pg_config())).await.unwrap();
        assert_eq!(session.agent, good);
    }
    assert!(closed_log.opens() > 0);
}

#[tokio::test]
async fn only_stopped_agents_give_the_last_error() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), Behaviour::Stopped);

    let error = expect_err(within(relay.connect(&pg_config())).await);
    assert!(
        matches!(error, ConnectError::Relay(RelayError::NotConnected(_))),
        "{error:?}"
    );
}

#[tokio::test]
async fn another_postgres_error_goes_to_the_caller_at_once() {
    let relay = FakeRelay::new(key(1));
    let logs: Vec<_> = (0..3)
        .map(|_| relay.add_agent(key(1), Behaviour::Refuse("3D000")).1)
        .collect();

    let error = expect_err(within(relay.connect(&pg_config())).await);
    assert_eq!(sqlstate(&error), Some(SqlState::INVALID_CATALOG_NAME));
    let opens: usize = logs.iter().map(|log| log.opens()).sum();
    assert_eq!(opens, 1, "connect tried more than one agent");
}

/// The codes that an agent sends when it cannot connect to Postgres, or when its
/// connection to Postgres fails during the login.
const UNREACHABLE: [&str; 2] = ["08001", "08006"];

/// A different agent can have a good network path to Postgres.
#[tokio::test]
async fn an_agent_that_cannot_reach_postgres_makes_connect_try_the_next_agent() {
    for code in UNREACHABLE {
        let relay = FakeRelay::new(key(1));
        let (_, unreachable_log) = relay.add_agent(key(1), Behaviour::Refuse(code));
        let (good, _) = relay.add_agent(key(1), serve(1));

        for _ in 0..TRIES {
            let session = within(relay.connect(&pg_config())).await.unwrap();
            assert_eq!(session.agent, good);
            assert_eq!(within(select_one_spawned(session)).await, "1");
        }
        // The random order put the agent with no path to Postgres first at least one time.
        assert!(unreachable_log.opens() > 0, "{code}");
    }
}

#[tokio::test]
async fn all_agents_that_cannot_reach_postgres_give_the_postgres_error() {
    for code in UNREACHABLE {
        let relay = FakeRelay::new(key(1));
        let (_, log_a) = relay.add_agent(key(1), Behaviour::Refuse(code));
        let (_, log_b) = relay.add_agent(key(1), Behaviour::Refuse(code));

        let error = expect_err(within(relay.connect(&pg_config())).await);
        assert_eq!(sqlstate(&error), Some(SqlState::from_code(code)));
        assert_eq!((log_a.opens(), log_b.opens()), (1, 1));
    }
}

/// An agent with the right key answered that it cannot reach Postgres. So that error is
/// the true answer: a wrong key, or an agent that stops, is silent or closes the stream,
/// must not hide it.
#[tokio::test(start_paused = true)]
async fn an_unreachable_postgres_is_not_hidden_by_an_agent_that_fails_in_a_different_way() {
    for code in UNREACHABLE {
        let others = [
            (2, serve(1)),
            (1, Behaviour::Stopped),
            (1, Behaviour::Silent),
            (1, Behaviour::Close),
        ];
        for (other_key, other) in others {
            let relay = FakeRelay::new(key(1));
            relay.add_agent(key(1), Behaviour::Refuse(code));
            relay.add_agent(key(other_key), other);
            for _ in 0..TRIES {
                let error = expect_err(within(relay.connect(&pg_config())).await);
                assert_eq!(sqlstate(&error), Some(SqlState::from_code(code)));
            }
        }
    }
}

/// A full agent comes before an agent that cannot reach Postgres, as before each other error.
#[tokio::test]
async fn a_full_agent_comes_before_an_unreachable_postgres() {
    for code in UNREACHABLE {
        let relay = FakeRelay::new(key(1));
        relay.add_agent(key(1), Behaviour::Refuse("53300"));
        relay.add_agent(key(1), Behaviour::Refuse(code));
        for _ in 0..TRIES {
            let error = expect_err(within(relay.connect(&pg_config())).await);
            assert_eq!(sqlstate(&error), Some(SqlState::TOO_MANY_CONNECTIONS));
        }
    }
}

#[tokio::test]
async fn no_agents_gives_no_agents_at_once() {
    let relay = FakeRelay::new(key(1));
    let error = expect_err(within(relay.connect(&pg_config())).await);
    assert!(matches!(error, ConnectError::NoAgents), "{error:?}");
}

#[tokio::test]
async fn an_agent_with_a_different_key_is_skipped() {
    let relay = FakeRelay::new(key(1));
    let (_, other_key_log) = relay.add_agent(key(2), serve(1));
    let (good, _) = relay.add_agent(key(1), serve(2));

    for _ in 0..TRIES {
        let session = within(relay.connect(&pg_config())).await.unwrap();
        assert_eq!(session.agent, good);
    }
    assert!(other_key_log.opens() > 0);
    // The agent with the other key never got a startup message.
    assert!(other_key_log.startups.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_wrong_keys_give_a_channel_error() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(2), serve(1));
    relay.add_agent(key(3), serve(2));
    let error = expect_err(within(relay.connect(&pg_config())).await);
    assert!(matches!(error, ConnectError::Channel(_)), "{error:?}");

    // A wrong key and a full agent: the error is the Postgres error, not a channel error.
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(2), serve(1));
    relay.add_agent(key(1), Behaviour::Refuse("53300"));
    for _ in 0..TRIES {
        let error = expect_err(within(relay.connect(&pg_config())).await);
        assert_eq!(sqlstate(&error), Some(SqlState::TOO_MANY_CONNECTIONS));
    }
}

/// The engine cannot tell a wrong key from an agent that closes the stream for a different
/// reason. So the message names each possible cause.
#[tokio::test]
async fn the_channel_error_names_each_cause_of_a_closed_stream() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(2), serve(1));

    let error = expect_err(within(relay.connect(&pg_config())).await);
    let ConnectError::Channel(message) = &error else {
        panic!("{error:?}");
    };
    assert!(
        message.starts_with(
            "the stream closed during the handshake: \
             a wrong key, or an agent that stops or is busy"
        ),
        "{message}"
    );
    assert!(
        message.ends_with("(the handshake failed for 1 of 1 agents)"),
        "{message}"
    );
}

/// A wrong key is a fault of the config. A stopped, silent or closing agent must not hide it.
#[tokio::test(start_paused = true)]
async fn a_wrong_key_is_not_hidden_by_an_agent_that_fails_in_a_different_way() {
    for other in [Behaviour::Stopped, Behaviour::Silent, Behaviour::Close] {
        let relay = FakeRelay::new(key(1));
        relay.add_agent(key(2), serve(1));
        relay.add_agent(key(1), other);
        for _ in 0..TRIES {
            let error = expect_err(within(relay.connect(&pg_config())).await);
            assert!(matches!(error, ConnectError::Channel(_)), "{error:?}");
        }
    }
}

/// During a rotation, the agents with the engine's key can be down. Then the channel error
/// also tells the other error, so the operator sees that the key can be correct.
/// One case: the key byte and the behaviour of each agent, a part of the message, and its end.
type Case = (Vec<(u8, Behaviour)>, &'static str, Option<&'static str>);

#[tokio::test(start_paused = true)]
async fn the_channel_error_also_tells_the_other_error_and_the_count() {
    // A wrong key and a stopped agent; a wrong key and a silent agent; only wrong keys.
    let cases: [Case; 3] = [
        (
            vec![(2, serve(1)), (1, Behaviour::Stopped)],
            "the handshake failed for 1 of 2 agents; the last other error: agent ",
            Some("is not connected)"),
        ),
        (
            vec![(2, serve(1)), (1, Behaviour::Silent)],
            "the handshake failed for 1 of 2 agents; the last other error: ",
            Some("10 seconds)"),
        ),
        (
            vec![(2, serve(1)), (3, serve(2))],
            "the handshake failed for 2 of 2 agents)",
            None,
        ),
    ];
    for (agents, part, end) in cases {
        let relay = FakeRelay::new(key(1));
        for (agent_key, behaviour) in agents {
            relay.add_agent(key(agent_key), behaviour);
        }
        for _ in 0..TRIES {
            let error = expect_err(within(relay.connect(&pg_config())).await);
            let ConnectError::Channel(message) = &error else {
                panic!("{error:?}");
            };
            assert!(message.contains(part), "{message}");
            assert!(!message.contains("  "), "two spaces: {message}");
            match end {
                Some(end) => assert!(message.ends_with(end), "{message}"),
                None => assert!(!message.contains("other error"), "{message}"),
            }
        }
    }
}

/// An agent with the right key is full, so `53300` is the true answer.
#[tokio::test(start_paused = true)]
async fn a_full_agent_is_not_hidden_by_an_agent_that_fails_in_a_different_way() {
    for other in [Behaviour::Stopped, Behaviour::Silent, Behaviour::Close] {
        let relay = FakeRelay::new(key(1));
        relay.add_agent(key(1), Behaviour::Refuse("53300"));
        relay.add_agent(key(1), other);
        for _ in 0..TRIES {
            let error = expect_err(within(relay.connect(&pg_config())).await);
            assert_eq!(sqlstate(&error), Some(SqlState::TOO_MANY_CONNECTIONS));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_silent_agent_alone_times_out_after_10_seconds() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), Behaviour::Silent);

    let start = tokio::time::Instant::now();
    let error = expect_err(within(relay.connect(&pg_config())).await);
    let elapsed = start.elapsed();
    assert!(
        (Duration::from_secs(10)..Duration::from_secs(11)).contains(&elapsed),
        "{elapsed:?}"
    );
    match error {
        ConnectError::Relay(RelayError::Io(error)) => {
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut)
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_cancel_reaches_the_agent_of_the_session_with_its_key_data() {
    let relay = FakeRelay::new(key(1));
    let (a, log_a) = relay.add_agent(key(1), serve(11));
    let (_b, log_b) = relay.add_agent(key(1), serve(22));

    let session = within(relay.connect(&pg_config())).await.unwrap();
    let (log, other, expected) = if session.agent == a {
        (&log_a, &log_b, (11, 11 * 1000 + 7))
    } else {
        (&log_b, &log_a, (22, 22 * 1000 + 7))
    };
    let token = session.client.cancel_token();
    let (_client, agent) = spawn_connection(session);

    within(relay.cancel(&agent, token)).await.unwrap();

    let mut cancels = log.cancels.subscribe();
    within(cancels.wait_for(|cancels| !cancels.is_empty()))
        .await
        .unwrap();
    assert_eq!(*log.cancels.borrow(), [expected]);
    assert!(other.cancels.borrow().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_config_that_requires_channel_binding_still_connects() {
    // Channel binding belongs to TLS. The secure channel replaces TLS, so `connect` turns it off.
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve(6));
    let mut config = pg_config();
    config.channel_binding(tokio_postgres::config::ChannelBinding::Require);

    let session = within(relay.connect(&config)).await.unwrap();
    assert_eq!(select_one_spawned(session).await, "1");
}

#[tokio::test]
async fn a_config_that_requires_tls_still_connects_and_cancels() {
    // The secure channel already encrypts the stream, so `connect` must not ask for TLS.
    let relay = FakeRelay::new(key(1));
    let (_agent, log) = relay.add_agent(key(1), serve(5));
    let mut config = pg_config();
    config.ssl_mode(tokio_postgres::config::SslMode::Require);

    let session = within(relay.connect(&config)).await.unwrap();
    let token = session.client.cancel_token();
    let (_client, agent) = spawn_connection(session);
    within(relay.cancel(&agent, token)).await.unwrap();

    let mut cancels = log.cancels.subscribe();
    within(cancels.wait_for(|cancels| !cancels.is_empty()))
        .await
        .unwrap();
    assert_eq!(*log.cancels.borrow(), [(5, 5 * 1000 + 7)]);
}

#[tokio::test]
async fn a_cancel_stops_after_10_seconds() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve(1));
    let session = within(relay.connect(&pg_config())).await.unwrap();
    let token = session.client.cancel_token();
    let (mute, _) = relay.add_agent(key(1), Behaviour::NoHandshake);

    let start = tokio::time::Instant::now();
    let error = within(relay.cancel(&mute, token)).await.unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        (Duration::from_secs(10)..Duration::from_secs(11)).contains(&elapsed),
        "{elapsed:?}"
    );
    match error {
        ConnectError::Relay(RelayError::Io(error)) => {
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut)
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_cancel_to_an_agent_with_a_different_key_names_each_cause() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve(1));
    let session = within(relay.connect(&pg_config())).await.unwrap();
    let token = session.client.cancel_token();
    let (other_key, _) = relay.add_agent(key(2), serve(2));

    let error = within(relay.cancel(&other_key, token)).await.unwrap_err();
    let ConnectError::Channel(message) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(
        message,
        "the stream closed during the handshake: \
         a wrong key, or an agent that stops or is busy"
    );
}

#[tokio::test]
async fn a_cancel_to_an_agent_that_is_not_connected_fails() {
    let relay = FakeRelay::new(key(1));
    relay.add_agent(key(1), serve(1));
    let session = within(relay.connect(&pg_config())).await.unwrap();
    let token = session.client.cancel_token();

    let error = within(relay.cancel(&AgentId::generate(), token))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ConnectError::Relay(RelayError::NotConnected(_))),
        "{error:?}"
    );
}

#[tokio::test]
async fn the_stats_count_the_bytes_of_the_session() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));

    let session = within(relay.connect(&pg_config())).await.unwrap();
    let stats = session.stats.clone();
    let connection = tokio::spawn(session.connection);
    assert_eq!(within(select_one(&session.client)).await, "1");
    drop(session.client);
    within(connection).await.unwrap().unwrap();

    let agent_stats = log.stats.lock().unwrap()[0].clone();
    assert!(stats.bytes_sent() > 0);
    assert!(stats.bytes_received() > 0);
    assert_eq!(stats.bytes_sent(), agent_stats.bytes_received());
    assert_eq!(stats.bytes_received(), agent_stats.bytes_sent());
}

#[tokio::test]
async fn connect_works_through_an_arc_dyn_relay() {
    let fake = FakeRelay::new(key(1));
    let (agent, _) = fake.add_agent(key(1), serve(1));
    let relay: Arc<dyn Relay> = fake;

    let session = within(relay.connect(&pg_config())).await.unwrap();
    assert_eq!(session.agent, agent);
    assert_eq!(within(select_one_spawned(session)).await, "1");
}

#[tokio::test]
async fn the_login_uses_a_fixed_user_when_the_config_has_none() {
    let relay = FakeRelay::new(key(1));
    let (_, log) = relay.add_agent(key(1), serve(1));

    within(relay.connect(&pg_config())).await.unwrap();
    let mut config = pg_config();
    config.user("sync_user");
    within(relay.connect(&config)).await.unwrap();

    let startups = log.startups.lock().unwrap();
    assert_eq!(startups[0]["user"], "ductkit");
    assert_eq!(startups[0]["database"], "app");
    assert_eq!(startups[1]["user"], "sync_user");
}

/// `connect` starts the next agent when an agent gives no answer in 500 ms. So an agent
/// that does not answer costs 500 ms at most, not its 10 seconds.
#[tokio::test(start_paused = true)]
async fn an_agent_that_does_not_answer_delays_connect_by_500_ms_at_most() {
    for behaviour in [Behaviour::Silent, Behaviour::NoHandshake] {
        let relay = FakeRelay::new(key(1));
        relay.add_agent(key(1), behaviour);
        let (good, _) = relay.add_agent(key(1), serve(1));
        let mut delays = Vec::new();
        for _ in 0..TRIES {
            let start = tokio::time::Instant::now();
            let session = within(relay.connect(&pg_config()))
                .await
                .expect("a session");
            assert_eq!(session.agent, good);
            delays.push(start.elapsed());
        }
        // The order of the agents is random: the good agent is first, or it starts after 500 ms.
        assert!(delays.contains(&Duration::ZERO), "{delays:?}");
        assert!(delays.contains(&Duration::from_millis(500)), "{delays:?}");
        assert!(
            delays
                .iter()
                .all(|delay| *delay == Duration::ZERO || *delay == Duration::from_millis(500)),
            "{delays:?}"
        );
    }
}

/// An agent that fails makes `connect` start the next agent at once.
#[tokio::test(start_paused = true)]
async fn an_agent_that_fails_does_not_delay_connect() {
    for (agent_key, behaviour) in [
        (1, Behaviour::Stopped),
        (1, Behaviour::Close),
        (2, serve(2)),
        (1, Behaviour::Refuse("53300")),
    ] {
        let relay = FakeRelay::new(key(1));
        relay.add_agent(key(agent_key), behaviour);
        relay.add_agent(key(1), serve(1));
        for _ in 0..TRIES {
            let start = tokio::time::Instant::now();
            within(relay.connect(&pg_config()))
                .await
                .expect("a session");
            assert_eq!(start.elapsed(), Duration::ZERO);
        }
    }
}

/// An agent that answers fast is the only agent that `connect` uses.
#[tokio::test(start_paused = true)]
async fn connect_does_not_start_a_second_agent_when_the_first_is_fast() {
    let relay = FakeRelay::new(key(1));
    let (_, first) = relay.add_agent(key(1), serve(1));
    let (_, second) = relay.add_agent(key(1), serve(2));
    for tries in 1..=TRIES {
        within(relay.connect(&pg_config()))
            .await
            .expect("a session");
        assert_eq!(first.opens() + second.opens(), tries);
    }
}

/// Each agent has its own 10 seconds, and the agents start 500 ms apart.
#[tokio::test(start_paused = true)]
async fn agents_that_do_not_answer_fail_connect_after_their_time_limits() {
    let relay = FakeRelay::new(key(1));
    let logs: Vec<_> = (0..3)
        .map(|_| relay.add_agent(key(1), Behaviour::Silent).1)
        .collect();
    let start = tokio::time::Instant::now();
    let error = expect_err(within(relay.connect(&pg_config())).await);
    assert!(
        matches!(&error, ConnectError::Relay(RelayError::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut),
        "{error:?}"
    );
    // The third agent starts after 1 second, and has 10 seconds.
    assert_eq!(start.elapsed(), Duration::from_secs(11));
    assert!(logs.iter().all(|log| log.opens() == 1));
}

/// Two attempts are in progress, and the first one gives a session. `connect` returns that
/// session, and closes the stream of the other attempt.
#[tokio::test(start_paused = true)]
async fn the_first_session_wins_and_connect_closes_the_other_attempt() {
    let relay = FakeRelay::new(key(1));
    let slow = Duration::from_millis(700);
    let agents = [
        relay.add_agent(key(1), Behaviour::Slow(slow)),
        relay.add_agent(key(1), Behaviour::Slow(slow)),
    ];

    let start = tokio::time::Instant::now();
    let session = within(relay.connect(&pg_config()))
        .await
        .expect("a session");
    // The second agent starts after 500 ms. The first agent answers after 700 ms and wins.
    assert_eq!(start.elapsed(), slow);
    let (winner, loser) = match &agents {
        [(id, winner), (_, loser)] if *id == session.agent => (winner, loser),
        [(_, loser), (_, winner)] => (winner, loser),
    };
    assert_eq!((winner.opens(), loser.opens()), (1, 1));

    // The session works. The other agent sees that its stream closed.
    let RelaySession {
        client, connection, ..
    } = session;
    tokio::spawn(connection);
    within(client.simple_query("SELECT 1")).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!((winner.ended(), loser.ended()), (0, 1));
    assert_eq!(loser.queries(), Vec::<String>::new());
}

/// The 500 ms start again when an agent fails and the next agent starts.
#[tokio::test(start_paused = true)]
async fn the_next_agent_starts_500_ms_after_the_last_start() {
    let fails = Duration::from_millis(300);
    let mut delays = Vec::new();
    for _ in 0..TRIES {
        let relay = FakeRelay::new(key(1));
        relay.add_agent(key(1), Behaviour::SlowClose(fails));
        relay.add_agent(key(1), Behaviour::SlowClose(fails));
        let (good, _) = relay.add_agent(key(1), serve(1));
        let start = tokio::time::Instant::now();
        let session = within(relay.connect(&pg_config()))
            .await
            .expect("a session");
        assert_eq!(session.agent, good);
        delays.push(start.elapsed());
    }
    // The good agent is first, or it starts when one or two agents failed. It never
    // starts 500 ms after the first agent, because the second agent started after that.
    let permitted = [Duration::ZERO, fails, fails * 2];
    assert!(
        delays.iter().all(|delay| permitted.contains(delay)),
        "{delays:?}"
    );
    assert!(delays.contains(&(fails * 2)), "{delays:?}");
}
