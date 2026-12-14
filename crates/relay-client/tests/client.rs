//! Tests for `RelayClient`, with the in-memory transport, the real `RelayServer`,
//! raw agents, and a raw test relay where a test needs exact frames.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::*;
use ductkit_relay::RelayServer;
use ductkit_relay_client::RelayClient;
use ductkit_relay_proto::frame::{self, Frame, Hello, Role};
use ductkit_relay_proto::memory::{self, MemoryConnection, MemoryListener, MemoryTransport};
use ductkit_relay_proto::{AgentId, RelayError};
use ductkit_relay_proto::{Connection, Listener, Token, Transport, verify_auth_key};
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::time::{Instant, timeout};

/// Makes a client for `token` on `transport`.
fn client<T: Transport>(transport: T, token: &Token) -> RelayClient<T> {
    RelayClient::new(transport, token)
}

/// Accepts the next connection on a raw test relay, reads the hello, and checks it.
async fn accept_engine(
    listener: &mut MemoryListener,
    token: &Token,
) -> (MemoryConnection, DuplexStream) {
    let conn = timeout(WAIT, listener.accept())
        .await
        .expect("the client connects in time")
        .unwrap();
    let mut control = timeout(WAIT, conn.accept())
        .await
        .expect("the client opens the control stream")
        .unwrap();
    let body = timeout(WAIT, frame::read_frame(&mut control))
        .await
        .expect("the client sends a hello")
        .unwrap();
    let hello = Hello::decode(&body).unwrap();
    assert_eq!(hello.role, Role::Engine);
    assert_eq!(hello.token_id, token.id());
    assert!(verify_auth_key(
        &hello.auth_key,
        &token.engine_auth_key().hash()
    ));
    (conn, control)
}

async fn send_frame(stream: &mut DuplexStream, frame: &Frame) {
    frame::write_frame(stream, &frame.encode()).await.unwrap();
}

/// Accepts a client on a raw test relay and welcomes it.
async fn welcome_engine(
    listener: &mut MemoryListener,
    token: &Token,
) -> (MemoryConnection, DuplexStream) {
    let (conn, mut control) = accept_engine(listener, token).await;
    send_frame(&mut control, &Frame::Welcome { agent_id: None }).await;
    (conn, control)
}

/// Starts a relay with one project `p` and its token.
fn relay(token: &Token) -> (RelayServer, MemoryTransport, Serving) {
    let server = RelayServer::new(Tokens::with("p", token));
    let (transport, serving) = serve(&server);
    (server, transport, serving)
}

#[tokio::test(start_paused = true)]
async fn the_list_follows_agents_that_connect_and_disconnect() {
    let token = Token::generate();
    let (_server, transport, _serving) = relay(&token);
    let client = client(transport.clone(), &token);

    let a = RawAgent::connect(&transport, &token).await;
    wait_agents(&client, &[&a.id]).await;
    let b = RawAgent::connect(&transport, &token).await;
    wait_agents(&client, &[&a.id, &b.id]).await;

    drop(a);
    wait_agents(&client, &[&b.id]).await;
    drop(b);
    wait_agents(&client, &[]).await;
}

#[tokio::test(start_paused = true)]
async fn open_gives_a_stream_with_bytes_in_both_directions() {
    let token = Token::generate();
    let (_server, transport, _serving) = relay(&token);
    let client = client(transport.clone(), &token);
    let a = RawAgent::connect(&transport, &token).await;
    let b = RawAgent::connect(&transport, &token).await;
    wait_agents(&client, &[&a.id, &b.id]).await;

    open_and_round_trip(&client, &a).await;
    open_and_round_trip(&client, &b).await;
    open_and_round_trip(&client, &a).await;
}

#[tokio::test(start_paused = true)]
async fn open_to_an_agent_that_is_not_connected_is_not_connected() {
    let token = Token::generate();
    let other = Token::generate();
    let tokens = Tokens::with("p", &token);
    tokens.add("q", &other);
    let server = RelayServer::new(tokens);
    let (transport, _serving) = serve(&server);
    let client = client(transport.clone(), &token);
    let own = RawAgent::connect(&transport, &token).await;
    let foreign = RawAgent::connect(&transport, &other).await;
    wait_agents(&client, &[&own.id]).await;

    for agent in [AgentId::generate(), foreign.id.clone()] {
        let result = timeout(WAIT, client.open(&agent)).await.unwrap();
        assert!(
            matches!(&result, Err(RelayError::NotConnected(id)) if *id == agent),
            "{:?}",
            result.err()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn open_with_no_connection_is_not_connected() {
    let token = Token::generate();
    let (transport, listener) = memory::pair();
    drop(listener);
    let client = client(transport, &token);
    let agent = AgentId::generate();

    let result = timeout(WAIT, client.open(&agent)).await.unwrap();
    assert!(matches!(result, Err(RelayError::NotConnected(id)) if id == agent));
    assert!(client.agents().await.borrow().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_bad_token_gives_an_empty_list_and_the_client_tries_again() {
    let token = Token::generate();
    let client_token = Token::generate();
    let tokens = Tokens::with("p", &token);
    let server = RelayServer::new(tokens.clone());
    let (target, _serving) = serve(&server);
    let transport = Switchable::new(target.clone());
    let a = RawAgent::connect(&target, &token).await;
    let client = client(transport.clone(), &client_token);

    // The relay does not know the token of the client, so it refuses each hello.
    transport.wait_connects(3).await;
    assert!(client.agents().await.borrow().is_empty());
    let result = client.open(&a.id).await;
    assert!(matches!(result, Err(RelayError::NotConnected(_))));

    // The client tries again, and the relay now knows the token.
    tokens.add("p", &client_token);
    wait_agents(&client, &[&a.id]).await;
    open_and_round_trip(&client, &a).await;
}

#[tokio::test(start_paused = true)]
async fn the_client_connects_again_with_backoff() {
    let token = Token::generate();
    let tokens = std::sync::Arc::new(Tokens::default());
    let server = RelayServer::new(tokens.clone());
    let (target, serving) = serve(&server);
    let transport = Switchable::new(target.clone());
    let client = client(transport.clone(), &token);

    // Each hello is refused. The waits are 1, 2, 4 ... seconds, at most 60, less up to 20%.
    transport.wait_connects(9).await;
    let times = transport.connects();
    let expected = [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 60.0, 60.0];
    for (i, max) in expected.iter().enumerate() {
        let gap = (times[i + 1] - times[i]).as_secs_f64();
        assert!(
            gap >= max * 0.8 - 0.01 && gap <= max + 0.01,
            "wait {i} is {gap} s; expected {} to {max} s",
            max * 0.8
        );
    }

    // After a welcome, the first wait is 1 second again.
    tokens.add("p", &token);
    let a = RawAgent::connect(&target, &token).await;
    wait_agents(&client, &[&a.id]).await;
    assert_eq!(transport.connects().len(), 10);
    drop(serving);
    let lost = Instant::now();
    let (target, _serving) = serve(&server);
    transport.switch(target);
    transport.wait_connects(11).await;
    let gap = (transport.connects()[10] - lost).as_secs_f64();
    assert!(gap <= 1.01, "the wait after a welcome is {gap} s");
}

#[tokio::test(start_paused = true)]
async fn the_client_connects_again_after_the_relay_restarts() {
    let token = Token::generate();
    let server = RelayServer::new(Tokens::with("p", &token));
    let (first, serving) = serve(&server);
    let transport = Switchable::new(first.clone());
    let client = client(transport.clone(), &token);
    let a = RawAgent::connect(&first, &token).await;
    wait_agents(&client, &[&a.id]).await;

    // The relay stops: its connections close, and the list becomes empty.
    drop(serving);
    wait_agents(&client, &[]).await;
    let result = client.open(&a.id).await;
    assert!(matches!(result, Err(RelayError::NotConnected(_))));

    // A new relay starts on a new listener. An agent connects to it, and the client follows.
    let (second, _serving) = serve(&server);
    transport.switch(second.clone());
    let b = RawAgent::connect(&second, &token).await;
    wait_agents(&client, &[&b.id]).await;
    open_and_round_trip(&client, &b).await;
}

#[tokio::test(start_paused = true)]
async fn an_unknown_control_frame_is_ignored() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let client = client(transport, &token);
    let (_conn, mut control) = welcome_engine(&mut listener, &token).await;

    let x = AgentId::generate();
    let y = AgentId::generate();
    frame::write_frame(&mut control, br#"{"v":1,"type":"drain","when":"now"}"#)
        .await
        .unwrap();
    send_frame(
        &mut control,
        &Frame::Agents {
            agents: vec![x.clone()],
        },
    )
    .await;
    wait_agents(&client, &[&x]).await;
    frame::write_frame(
        &mut control,
        br#"{"v":1,"type":"agents","agents":[],"new":1}"#,
    )
    .await
    .unwrap();
    wait_agents(&client, &[]).await;
    let agents = Frame::Agents {
        agents: vec![x.clone(), y.clone()],
    };
    send_frame(&mut control, &agents).await;
    wait_agents(&client, &[&x, &y]).await;

    // The client kept its connection: it does not connect again.
    let again = timeout(Duration::from_secs(120), listener.accept()).await;
    assert!(again.is_err(), "the client connected again");
}

#[tokio::test(start_paused = true)]
async fn open_sends_the_open_frame_and_reads_the_answer() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let client = std::sync::Arc::new(client(transport, &token));
    let (conn, mut control) = welcome_engine(&mut listener, &token).await;
    let x = AgentId::generate();
    send_frame(
        &mut control,
        &Frame::Agents {
            agents: vec![x.clone()],
        },
    )
    .await;
    wait_agents(&*client, &[&x]).await;

    // `ok`: then only bytes follow.
    let opening = tokio::spawn({
        let client = client.clone();
        let x = x.clone();
        async move { client.open(&x).await }
    });
    let mut relay_end = timeout(WAIT, conn.accept()).await.unwrap().unwrap();
    let body = frame::read_frame(&mut relay_end).await.unwrap();
    assert_eq!(
        Frame::decode(&body).unwrap(),
        Frame::Open {
            agent_id: x.clone()
        }
    );
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains(r#""v":1"#), "{text}");
    send_frame(&mut relay_end, &Frame::Ok).await;
    let mut engine_end = opening.await.unwrap().expect("the open succeeds");
    round_trip(&mut engine_end, &mut relay_end).await;

    // `refused` with `not_connected`.
    let opening = tokio::spawn({
        let client = client.clone();
        let x = x.clone();
        async move { client.open(&x).await }
    });
    let mut relay_end = timeout(WAIT, conn.accept()).await.unwrap().unwrap();
    frame::read_frame(&mut relay_end).await.unwrap();
    frame::write_frame(
        &mut relay_end,
        br#"{"v":1,"type":"refused","reason":"not_connected"}"#,
    )
    .await
    .unwrap();
    let result = opening.await.unwrap();
    assert!(matches!(result, Err(RelayError::NotConnected(id)) if id == x));

    // No answer: the open fails after its time limit.
    let opening = tokio::spawn({
        let client = client.clone();
        let x = x.clone();
        async move { client.open(&x).await }
    });
    let mut relay_end = timeout(WAIT, conn.accept()).await.unwrap().unwrap();
    frame::read_frame(&mut relay_end).await.unwrap();
    let start = Instant::now();
    let result = timeout(WAIT, opening).await.unwrap().unwrap();
    assert!(
        matches!(result, Err(RelayError::Io(_))),
        "{:?}",
        result.err()
    );
    assert!(start.elapsed() <= Duration::from_secs(11));
    drop(relay_end);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_client_closes_its_connection_and_stops_its_task() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    // The test keeps a transport, so the listener stays open after the drop.
    let client = client(transport.clone(), &token);
    let (conn, mut control) = welcome_engine(&mut listener, &token).await;
    let x = AgentId::generate();
    send_frame(
        &mut control,
        &Frame::Agents {
            agents: vec![x.clone()],
        },
    )
    .await;
    wait_agents(&client, &[&x]).await;

    drop(client);
    assert_ends(&mut control).await;
    let accepted = timeout(WAIT, conn.accept()).await.unwrap();
    assert!(accepted.is_err(), "the connection is closed");

    // The task stopped: it does not connect again, also after the longest backoff.
    let again = timeout(Duration::from_secs(120), listener.accept()).await;
    assert!(again.is_err(), "the dropped client connected again");
    drop(transport);
}

/// Sends the length prefix of a frame that is larger than 1 MiB, and no body.
async fn send_too_large_prefix(stream: &mut DuplexStream) {
    let len = (frame::MAX_FRAME_LEN + 1) as u32;
    stream.write_all(&len.to_be_bytes()).await.unwrap();
    stream.flush().await.unwrap();
}

/// Starts a client on a raw test relay, and makes it list one agent.
async fn listed_client(
    token: &Token,
) -> (
    std::sync::Arc<RelayClient<MemoryTransport>>,
    MemoryListener,
    MemoryConnection,
    DuplexStream,
    AgentId,
) {
    let (transport, mut listener) = memory::pair();
    let client = std::sync::Arc::new(client(transport, token));
    let (conn, mut control) = welcome_engine(&mut listener, token).await;
    let x = AgentId::generate();
    send_frame(
        &mut control,
        &Frame::Agents {
            agents: vec![x.clone()],
        },
    )
    .await;
    wait_agents(&*client, &[&x]).await;
    (client, listener, conn, control, x)
}

#[tokio::test(start_paused = true)]
async fn a_control_frame_larger_than_1_mib_closes_the_connection() {
    let token = Token::generate();
    let (client, mut listener, _conn, mut control, _x) = listed_client(&token).await;

    send_too_large_prefix(&mut control).await;
    assert_ends(&mut control).await;
    wait_agents(&*client, &[]).await;

    // The client connects again, and gets the new list.
    let (_conn, mut control) = welcome_engine(&mut listener, &token).await;
    let y = AgentId::generate();
    send_frame(
        &mut control,
        &Frame::Agents {
            agents: vec![y.clone()],
        },
    )
    .await;
    wait_agents(&*client, &[&y]).await;
}

#[tokio::test(start_paused = true)]
async fn a_malformed_control_frame_is_ignored() {
    let token = Token::generate();
    let (client, mut listener, _conn, mut control, x) = listed_client(&token).await;

    for body in [
        &br#"{"v":1,"type":"agents","agents":5}"#[..],
        &b"this is not JSON"[..],
        &br#"{"v":1}"#[..],
    ] {
        frame::write_frame(&mut control, body).await.unwrap();
    }
    let y = AgentId::generate();
    send_frame(
        &mut control,
        &Frame::Agents {
            agents: vec![x.clone(), y.clone()],
        },
    )
    .await;
    wait_agents(&*client, &[&x, &y]).await;

    // The client kept its connection: it does not connect again.
    let again = timeout(Duration::from_secs(120), listener.accept()).await;
    assert!(again.is_err(), "the client connected again");
}

/// Calls `open` in a task, and returns the task and the stream that the relay receives.
async fn start_open(
    client: &std::sync::Arc<RelayClient<MemoryTransport>>,
    conn: &MemoryConnection,
    agent: &AgentId,
) -> (
    tokio::task::JoinHandle<Result<Box<dyn ductkit_relay_proto::Duplex>, RelayError>>,
    DuplexStream,
) {
    let opening = tokio::spawn({
        let client = client.clone();
        let agent = agent.clone();
        async move { client.open(&agent).await }
    });
    let mut relay_end = timeout(WAIT, conn.accept()).await.unwrap().unwrap();
    frame::read_frame(&mut relay_end).await.unwrap();
    (opening, relay_end)
}

#[tokio::test(start_paused = true)]
async fn an_open_answer_larger_than_1_mib_closes_the_connection() {
    let token = Token::generate();
    let (client, mut listener, conn, mut control, x) = listed_client(&token).await;

    let (opening, mut relay_end) = start_open(&client, &conn, &x).await;
    send_too_large_prefix(&mut relay_end).await;
    let result = timeout(WAIT, opening).await.unwrap().unwrap();
    assert!(
        matches!(result, Err(RelayError::Io(_))),
        "{:?}",
        result.err()
    );

    // The client closes the relay connection, and connects again.
    assert_ends(&mut control).await;
    wait_agents(&*client, &[]).await;
    let accepted = timeout(WAIT, conn.accept()).await.unwrap();
    assert!(accepted.is_err(), "the old connection is closed");
    let (_conn, mut control) = welcome_engine(&mut listener, &token).await;
    send_frame(
        &mut control,
        &Frame::Agents {
            agents: vec![x.clone()],
        },
    )
    .await;
    wait_agents(&*client, &[&x]).await;
}

#[tokio::test(start_paused = true)]
async fn an_open_answer_with_an_unknown_type_fails_only_that_stream() {
    let token = Token::generate();
    let (client, mut listener, conn, _control, x) = listed_client(&token).await;

    let (opening, mut relay_end) = start_open(&client, &conn, &x).await;
    frame::write_frame(&mut relay_end, br#"{"v":1,"type":"maybe"}"#)
        .await
        .unwrap();
    let result = timeout(WAIT, opening).await.unwrap().unwrap();
    assert!(
        matches!(result, Err(RelayError::Io(_))),
        "{:?}",
        result.err()
    );

    // The connection stays: a new open works on it, and the client does not connect again.
    let (opening, mut relay_end) = start_open(&client, &conn, &x).await;
    send_frame(&mut relay_end, &Frame::Ok).await;
    let mut engine_end = opening.await.unwrap().expect("the open succeeds");
    round_trip(&mut engine_end, &mut relay_end).await;
    let again = timeout(Duration::from_secs(120), listener.accept()).await;
    assert!(again.is_err(), "the client connected again");
}

#[tokio::test]
async fn the_client_uses_the_keys_of_its_token() {
    let (transport, mut listener) = memory::pair();
    let token = Token::generate();
    let relay = client(transport, &token);
    // The hello has the token ID and the engine auth key of the token.
    let (_conn, _control) = accept_engine(&mut listener, &token).await;
    assert_eq!(
        RelayClient::channel_key(&relay).as_bytes(),
        token.channel_key().as_bytes()
    );
}

/// The methods of the client work without the `Relay` trait, so a host can wrap the
/// client in its own `Relay`.
mod without_the_relay_trait {
    use super::common::*;
    use ductkit_relay::RelayServer;
    use ductkit_relay_client::RelayClient;
    use ductkit_relay_proto::Token;

    #[tokio::test]
    async fn the_client_lists_the_agents_and_opens_a_stream() {
        let token = Token::generate();
        let server = RelayServer::new(Tokens::with("p", &token));
        let (transport, _serving) = serve(&server);
        let agent = RawAgent::connect(&transport, &token).await;
        let relay = RelayClient::new(transport, &token);
        let mut agents = relay.agents().await;
        wait_list(&mut agents, |list| list == [agent.id.clone()]).await;
        let key = relay.channel_key();
        assert_eq!(key.as_bytes(), token.channel_key().as_bytes());
        relay.open(&agent.id).await.expect("the open works");
    }
}

#[tokio::test]
async fn dropping_the_client_empties_its_list() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let client = client(transport.clone(), &token);
    let (_conn, mut control) = welcome_engine(&mut listener, &token).await;
    let x = AgentId::generate();
    send_frame(
        &mut control,
        &Frame::Agents {
            agents: vec![x.clone()],
        },
    )
    .await;
    // A host keeps a receiver of the list, and then swaps the client for a new one.
    let mut list = client.agents().await;
    wait_list(&mut list, |agents| agents == [x.clone()]).await;
    drop(client);
    assert!(
        list.borrow().is_empty(),
        "the list of a dropped client is empty"
    );
}

#[tokio::test]
async fn the_sessions_of_a_dropped_client_end() {
    let token = Token::generate();
    let server = RelayServer::new(Tokens::with("p", &token));
    let (transport, _serving) = serve(&server);
    let agent = RawAgent::connect(&transport, &token).await;
    let relay = client(transport, &token);
    wait_agents(&relay, &[&agent.id]).await;
    let mut engine_end = timeout(WAIT, relay.open(&agent.id))
        .await
        .expect("open finishes in time")
        .expect("the relay opens the stream");
    let mut agent_end = agent.accept().await;
    round_trip(&mut engine_end, &mut agent_end).await;

    // A host swaps the client for a new one. The session of the old client ends.
    drop(relay);
    assert_ends(&mut agent_end).await;
    assert_ends(&mut engine_end).await;
}

/// Two relay instances with one token store, and one client for each instance, as a
/// host's own `Relay` keeps them (section 6.8).
#[tokio::test(start_paused = true)]
async fn each_client_of_two_instances_lists_and_opens_only_the_agents_of_its_instance() {
    let token = Token::generate();
    let tokens = Tokens::with("p", &token);
    let first = RelayServer::new(tokens.clone());
    let second = RelayServer::new(tokens);
    let (to_first, serving_first) = serve(&first);
    let (to_second, _serving_second) = serve(&second);
    let a = RawAgent::connect(&to_first, &token).await;
    let c = RawAgent::connect(&to_second, &token).await;
    let client_first = client(to_first, &token);
    let client_second = client(to_second, &token);
    wait_agents(&client_first, &[&a.id]).await;
    wait_agents(&client_second, &[&c.id]).await;
    open_and_round_trip(&client_first, &a).await;
    open_and_round_trip(&client_second, &c).await;
    // An agent of the other instance is not connected through this client.
    let result = timeout(WAIT, client_first.open(&c.id)).await.unwrap();
    assert!(matches!(result, Err(RelayError::NotConnected(id)) if id == c.id));

    // The first instance stops. Its client lists no agents, and the other client continues.
    drop(serving_first);
    wait_agents(&client_first, &[]).await;
    let result = timeout(WAIT, client_first.open(&a.id)).await.unwrap();
    assert!(matches!(result, Err(RelayError::NotConnected(_))));
    open_and_round_trip(&client_second, &c).await;
}

/// The task of the client can update the list on another thread at the time of the drop.
/// The list of a dropped client must stay empty also then. The race is short, so the
/// test drops many clients while their relay sends lists without a pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_list_of_a_client_dropped_during_an_update_stays_empty() {
    const ROUNDS: usize = 300;
    let token = Token::generate();
    let agent = AgentId::generate();
    let mut stale = 0;
    for _ in 0..ROUNDS {
        let (transport, mut listener) = memory::pair();
        let client = client(transport, &token);
        let (_conn, mut control) = welcome_engine(&mut listener, &token).await;
        let agents = vec![agent.clone()];
        let sender = tokio::spawn(async move {
            loop {
                let frame = Frame::Agents {
                    agents: agents.clone(),
                };
                if frame::write_frame(&mut control, &frame.encode())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        let mut list = client.agents().await;
        wait_list(&mut list, |list| !list.is_empty()).await;
        drop(client);
        // A late update comes at once, if it comes.
        tokio::time::sleep(Duration::from_millis(1)).await;
        if !list.borrow().is_empty() {
            stale += 1;
        }
        sender.abort();
    }
    assert_eq!(stale, 0, "{stale} of {ROUNDS} dropped clients kept a list");
}
