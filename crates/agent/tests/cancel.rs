//! Tests for the cancel map (section 8.5 of the design) and for the session limits,
//! with a fake Postgres server that accepts each login.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::*;
use ductkit_relay_proto::Token;
use ductkit_relay_proto::memory;
use tokio::time::timeout;

/// How long a test waits to see that no cancel request reaches the server.
const QUIET: Duration = Duration::from_secs(1);

#[tokio::test]
async fn the_engine_gets_the_agents_cancel_key_and_a_cancel_sends_the_servers_key() {
    let (port, mut cancels) = fake_login_server().await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", port), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let (_session, key) = raw_login(&relay, "app").await;
    assert_eq!(key.len(), 8, "the engine gets a key of protocol 3.0");
    assert_ne!(
        &key[..4],
        &FAKE_PID.to_be_bytes(),
        "the engine gets the server's process ID"
    );
    assert_ne!(
        &key[4..],
        &FAKE_SECRET[..4],
        "the engine gets the server's secret key"
    );

    let mut stream = relay.open_secure().await;
    send(&mut stream, &cancel_request(&key)).await;
    timeout(STEP, wait_closed(&mut stream))
        .await
        .expect("the cancel stream closes");
    let received = timeout(STEP, cancels.recv()).await.unwrap().unwrap();
    let mut expected = FAKE_PID.to_be_bytes().to_vec();
    expected.extend_from_slice(&FAKE_SECRET);
    assert_eq!(
        received, expected,
        "the server gets its own process ID and key"
    );
}

#[tokio::test]
async fn a_cancel_with_an_unknown_key_cancels_nothing_and_the_stream_closes() {
    let (port, mut cancels) = fake_login_server().await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", port), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let (_session, key) = raw_login(&relay, "app").await;
    let mut unknown = key.clone();
    unknown[7] ^= 0xff;
    let mut stream = relay.open_secure().await;
    send(&mut stream, &cancel_request(&unknown)).await;
    timeout(STEP, wait_closed(&mut stream))
        .await
        .expect("the cancel stream closes");
    assert!(
        timeout(QUIET, cancels.recv()).await.is_err(),
        "a cancel request reaches the server"
    );
}

#[tokio::test]
async fn after_a_session_ends_its_key_cancels_nothing() {
    let (port, mut cancels) = fake_login_server().await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.rules.max_sessions = 1;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let (session, key) = raw_login(&relay, "app").await;
    drop(session);
    // A new login succeeds only after the first session ends.
    let next = async {
        loop {
            let mut stream = relay.open_secure().await;
            send(
                &mut stream,
                &startup_message(&[("user", "u"), ("database", "app")]),
            )
            .await;
            let (kind, _) = timeout(STEP, read_message(&mut stream)).await.unwrap();
            if kind == b'R' {
                return stream;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let _next = timeout(STEP, next).await.expect("the first session ends");

    let mut stream = relay.open_secure().await;
    send(&mut stream, &cancel_request(&key)).await;
    timeout(STEP, wait_closed(&mut stream))
        .await
        .expect("the cancel stream closes");
    assert!(
        timeout(QUIET, cancels.recv()).await.is_err(),
        "the key of an ended session reaches the server"
    );
}

#[tokio::test]
async fn more_than_32_sessions_can_be_logged_in_at_the_same_time() {
    let (port, _cancels) = fake_login_server().await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.rules.max_sessions = 40;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let mut sessions = Vec::new();
    for _ in 0..40 {
        sessions.push(raw_login(&relay, "app").await);
    }
    // One more is above `max_sessions`.
    let mut stream = relay.open_secure().await;
    send(
        &mut stream,
        &startup_message(&[("user", "u"), ("database", "app")]),
    )
    .await;
    assert_eq!(read_error_code(&mut stream).await, "53300");
}

#[tokio::test]
async fn a_full_agent_still_refuses_a_bad_database_and_replication_first() {
    let (port, _cancels) = fake_login_server().await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.rules.max_sessions = 1;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let _session = raw_login(&relay, "app").await;
    for (params, code) in [
        (vec![("user", "u"), ("database", "secret")], "3D000"),
        (
            vec![("user", "u"), ("database", "app"), ("replication", "true")],
            "0A000",
        ),
        (vec![("user", "u"), ("database", "app")], "53300"),
    ] {
        let mut stream = relay.open_secure().await;
        send(&mut stream, &startup_message(&params)).await;
        assert_eq!(read_error_code(&mut stream).await, code);
    }
}
