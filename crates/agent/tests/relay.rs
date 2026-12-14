//! Tests for the agent's connections to the relay, with the in-memory transport and paused time.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::*;
use ductkit_relay_proto::frame::write_frame;
use ductkit_relay_proto::memory;
use ductkit_relay_proto::{AgentId, Listener, SecureStream, Token};
use tokio::time::{Instant, timeout};

/// Checks that `wait` is the backoff wait `base` seconds, less a random part of at most 20%.
fn assert_wait(wait: Duration, base: f64) {
    let secs = wait.as_secs_f64();
    assert!(
        secs >= base * 0.8 - 0.01 && secs <= base + 0.01,
        "the wait is {secs} s, but it must be between {} s and {base} s",
        base * 0.8
    );
}

#[tokio::test(start_paused = true)]
async fn a_refused_hello_makes_the_agent_connect_again_with_backoff() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);

    let mut times = Vec::new();
    for _ in 0..9 {
        refuse_agent(&mut listener, &token).await;
        times.push(Instant::now());
    }
    let bases = [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 60.0, 60.0];
    for (pair, base) in times.windows(2).zip(bases) {
        assert_wait(pair[1] - pair[0], base);
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_connection_makes_the_agent_connect_again_and_a_welcome_resets_the_wait() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);

    // A welcome, then the relay closes the connection.
    let relay = accept_agent(&mut listener, &token).await;
    drop(relay);
    let lost = Instant::now();

    refuse_agent(&mut listener, &token).await;
    assert_wait(Instant::now() - lost, 1.0);
    let refused = Instant::now();

    refuse_agent(&mut listener, &token).await;
    assert_wait(Instant::now() - refused, 2.0);
    let refused = Instant::now();

    let relay = accept_agent(&mut listener, &token).await;
    assert_wait(Instant::now() - refused, 4.0);
    drop(relay);
    let lost = Instant::now();

    let _relay = accept_agent(&mut listener, &token).await;
    assert_wait(Instant::now() - lost, 1.0);
}

#[tokio::test(start_paused = true)]
async fn a_lost_connection_ends_its_streams() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);

    let relay = accept_agent(&mut listener, &token).await;
    let mut stream = relay.open_secure().await;
    drop(relay);
    timeout(Duration::from_secs(5), wait_closed(&mut stream))
        .await
        .expect("the agent closes the stream when its connection is lost");
}

#[tokio::test(start_paused = true)]
async fn the_agent_ignores_an_unknown_frame_type_on_the_control_stream() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);

    let mut relay = accept_agent(&mut listener, &token).await;
    write_frame(&mut relay.control, br#"{"v":1,"type":"drain","after":30}"#)
        .await
        .unwrap();

    // The agent still serves streams on the same connection.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &[0, 0, 0, 8, 0, 0, 0, 1]).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");

    // The agent does not connect again.
    assert!(
        timeout(Duration::from_secs(300), listener.accept())
            .await
            .is_err(),
        "the agent connects again after an unknown frame"
    );
}

#[tokio::test(start_paused = true)]
async fn a_wrong_channel_key_fails_the_handshake() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);

    let relay = accept_agent(&mut listener, &token).await;
    let raw = relay.open_raw().await;
    let other = Token::generate();
    let result = timeout(
        STEP,
        SecureStream::connect(Box::new(raw), &other.channel_key(), &relay.agent_id),
    )
    .await
    .expect("the handshake ends in time");
    assert!(result.is_err(), "the handshake succeeds with a wrong key");
}

#[tokio::test(start_paused = true)]
async fn the_agent_uses_the_agent_id_of_its_welcome() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);

    let relay = accept_agent(&mut listener, &token).await;
    let raw = relay.open_raw().await;
    let result = timeout(
        STEP,
        SecureStream::connect(Box::new(raw), &relay.key, &AgentId::generate()),
    )
    .await
    .expect("the handshake ends in time");
    assert!(
        result.is_err(),
        "the handshake succeeds with a different agent ID"
    );
}

#[tokio::test(start_paused = true)]
async fn connections_setting_keeps_that_number_of_connections() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", 1);
    config.connections = 3;
    let _agent = start_agent(config, transport);

    let _a = accept_agent(&mut listener, &token).await;
    let _b = accept_agent(&mut listener, &token).await;
    let _c = accept_agent(&mut listener, &token).await;
    assert!(
        timeout(Duration::from_secs(300), listener.accept())
            .await
            .is_err(),
        "the agent makes more connections than the setting"
    );
}

#[tokio::test(start_paused = true)]
async fn dropping_the_start_future_closes_the_connections() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let agent = start_agent(config(&token, "127.0.0.1", 1), transport);

    let mut relay = accept_agent(&mut listener, &token).await;
    let mut stream = relay.open_secure().await;
    drop(agent);
    timeout(Duration::from_secs(5), wait_closed(&mut relay.control))
        .await
        .expect("the control stream closes");
    timeout(Duration::from_secs(5), wait_closed(&mut stream))
        .await
        .expect("the stream closes");
}

#[tokio::test(start_paused = true)]
async fn a_very_large_max_sessions_in_the_struct_does_not_panic() {
    let token = Token::generate();
    let (transport, _listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", 1);
    config.rules.max_sessions = usize::MAX;
    let _agent = ductkit_agent::Agent::new(config, transport);
}
