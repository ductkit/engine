//! Tests for the relay server (section 13, test item 1), with the in-memory
//! transport. The agent side and the engine side are raw-frame test clients.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ductkit_relay::{
    AgentEvents, OpenError, ProjectId, RelayServer, StaticTokens, TokenRecord, TokenStore,
};
use ductkit_relay_proto::frame::{self, Frame, Hello, RefuseReason, Role};
use ductkit_relay_proto::memory::{self, MemoryConnection, MemoryListener, MemoryTransport};
use ductkit_relay_proto::{AgentId, Connection, Duplex, Listener, Token, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout};

/// The limit for each wait in a test, so that a bug fails the test instead of hanging it.
const WAIT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Token stores and agent events for the tests.

fn record(project: &str, token: &Token) -> TokenRecord {
    TokenRecord {
        project: ProjectId(project.into()),
        agent_auth_hash: token.agent_auth_key().hash(),
        engine_auth_hash: token.engine_auth_key().hash(),
    }
}

fn project(name: &str) -> ProjectId {
    ProjectId(name.into())
}

/// A token store whose records a test can remove, and that a test can make fail.
#[derive(Default)]
struct MutableTokens {
    records: Mutex<HashMap<String, TokenRecord>>,
    /// While this is true, each `lookup` fails.
    down: AtomicBool,
}

impl MutableTokens {
    fn add(&self, project: &str, token: &Token) {
        self.records
            .lock()
            .unwrap()
            .insert(token.id().to_string(), record(project, token));
    }

    fn remove(&self, token: &Token) {
        self.records.lock().unwrap().remove(token.id());
    }

    fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }
}

#[async_trait]
impl TokenStore for MutableTokens {
    async fn lookup(&self, token_id: &str) -> io::Result<Option<TokenRecord>> {
        if self.down.load(Ordering::SeqCst) {
            return Err(io::Error::other("the database is down"));
        }
        Ok(self.records.lock().unwrap().get(token_id).cloned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Connected(ProjectId, AgentId),
    Disconnected(ProjectId, AgentId),
}

/// Agent events that a test can read, and that can fail `connected`.
struct RecordedEvents {
    fail: bool,
    events: mpsc::UnboundedSender<Event>,
}

#[async_trait]
impl AgentEvents for RecordedEvents {
    async fn connected(&self, project: &ProjectId, agent: &AgentId) -> io::Result<()> {
        let _ = self
            .events
            .send(Event::Connected(project.clone(), agent.clone()));
        if self.fail {
            Err(io::Error::other("the database is down"))
        } else {
            Ok(())
        }
    }

    async fn disconnected(&self, project: &ProjectId, agent: &AgentId) {
        let _ = self
            .events
            .send(Event::Disconnected(project.clone(), agent.clone()));
    }
}

// ---------------------------------------------------------------------------
// The relay and the raw-frame clients.

/// Starts `server` on a new in-memory listener and returns the transport to it.
fn start(server: &RelayServer) -> MemoryTransport {
    let (transport, listener) = memory::pair();
    let server = server.clone();
    tokio::spawn(async move { server.serve(listener).await });
    transport
}

/// Starts a relay with a fixed set of tokens.
fn start_static(tokens: &[(&str, &Token)]) -> (RelayServer, MemoryTransport) {
    let store = StaticTokens::new(
        tokens
            .iter()
            .map(|(project, token)| (token.id().to_string(), record(project, token))),
    );
    let server = RelayServer::new(Arc::new(store));
    let transport = start(&server);
    (server, transport)
}

async fn send(stream: &mut DuplexStream, body: &[u8]) {
    frame::write_frame(stream, body).await.unwrap();
}

async fn send_frame(stream: &mut DuplexStream, frame: &Frame) {
    send(stream, &frame.encode()).await;
}

/// Reads the next frame, or `None` if the stream ends.
async fn recv(stream: &mut DuplexStream) -> Option<Frame> {
    match timeout(WAIT, frame::read_frame(stream))
        .await
        .expect("a frame or the end of the stream in time")
    {
        Ok(body) => Some(Frame::decode(&body).unwrap()),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => None,
        Err(e) => panic!("the stream failed: {e}"),
    }
}

/// Asserts that the stream ends: a read gives the end of the stream or an error.
async fn assert_ends(stream: &mut (impl Duplex + ?Sized)) {
    let mut buf = [0u8; 64];
    loop {
        match timeout(WAIT, stream.read(&mut buf))
            .await
            .expect("the stream ends in time")
        {
            Ok(0) | Err(_) => return,
            // Bytes that were already in flight are permitted.
            Ok(_) => continue,
        }
    }
}

fn hello(role: Role, token: &Token, auth_key: String) -> Vec<u8> {
    Hello {
        role,
        token_id: token.id().to_string(),
        auth_key,
    }
    .encode()
}

fn agent_hello(token: &Token) -> Vec<u8> {
    hello(Role::Agent, token, token.agent_auth_key().to_hex())
}

fn engine_hello(token: &Token) -> Vec<u8> {
    hello(Role::Engine, token, token.engine_auth_key().to_hex())
}

/// Connects, opens the control stream, sends `hello_body`, and returns the answer.
async fn dial(
    transport: &MemoryTransport,
    hello_body: &[u8],
) -> (MemoryConnection, DuplexStream, Option<Frame>) {
    let conn = transport.connect().await.unwrap();
    let mut control = conn.open().await.unwrap();
    send(&mut control, hello_body).await;
    let answer = recv(&mut control).await;
    (conn, control, answer)
}

/// A raw agent: its connection, its control stream and its agent ID.
struct TestAgent {
    conn: MemoryConnection,
    control: DuplexStream,
    id: AgentId,
}

impl TestAgent {
    async fn connect(transport: &MemoryTransport, token: &Token) -> TestAgent {
        let (conn, control, answer) = dial(transport, &agent_hello(token)).await;
        let Some(Frame::Welcome { agent_id: Some(id) }) = answer else {
            panic!("expected a welcome with an agent ID, got {answer:?}");
        };
        TestAgent { conn, control, id }
    }

    /// Accepts the next stream that the relay opens to this agent.
    async fn accept(&self) -> DuplexStream {
        timeout(WAIT, self.conn.accept())
            .await
            .expect("a stream in time")
            .unwrap()
    }
}

/// A raw relay client: its connection and its control stream.
struct TestEngine {
    conn: MemoryConnection,
    control: DuplexStream,
}

impl TestEngine {
    async fn connect(transport: &MemoryTransport, token: &Token) -> TestEngine {
        let (conn, control, answer) = dial(transport, &engine_hello(token)).await;
        assert_eq!(answer, Some(Frame::Welcome { agent_id: None }));
        TestEngine { conn, control }
    }

    /// Reads the next `agents` frame from the control stream.
    async fn next_agents(&mut self) -> Vec<AgentId> {
        loop {
            match recv(&mut self.control).await {
                Some(Frame::Agents { agents }) => return agents,
                Some(Frame::Unknown) => continue,
                other => panic!("expected an agents frame, got {other:?}"),
            }
        }
    }

    /// Reads `agents` frames until the list is `expected`, in any order.
    async fn wait_for_agents(&mut self, expected: &[&AgentId]) {
        let mut expected: Vec<AgentId> = expected.iter().map(|a| (*a).clone()).collect();
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        loop {
            let mut agents = self.next_agents().await;
            agents.sort_by(|a, b| a.0.cmp(&b.0));
            if agents == expected {
                return;
            }
        }
    }

    /// Opens a stream, sends the `open` frame, and returns the stream and the answer.
    async fn open(&self, agent: &AgentId) -> (DuplexStream, Option<Frame>) {
        let mut stream = self.conn.open().await.unwrap();
        send_frame(
            &mut stream,
            &Frame::Open {
                agent_id: agent.clone(),
            },
        )
        .await;
        let answer = recv(&mut stream).await;
        (stream, answer)
    }
}

/// Waits until the list of the receiver satisfies `check`.
async fn wait_list(rx: &mut watch::Receiver<Vec<AgentId>>, check: impl Fn(&[AgentId]) -> bool) {
    timeout(WAIT, rx.wait_for(|list| check(list)))
        .await
        .expect("the list changes in time")
        .unwrap();
}

/// Sends bytes in both directions between `a` and `b` and checks them.
async fn round_trip(a: &mut (impl Duplex + ?Sized), b: &mut (impl Duplex + ?Sized)) {
    let to_b = b"from the engine";
    a.write_all(to_b).await.unwrap();
    a.flush().await.unwrap();
    let mut got = [0u8; 15];
    timeout(WAIT, b.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, to_b);

    let to_a = b"from the agent!";
    b.write_all(to_a).await.unwrap();
    b.flush().await.unwrap();
    timeout(WAIT, a.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, to_a);
}

// ---------------------------------------------------------------------------
// The list of agents.

#[tokio::test]
async fn one_agent_is_in_the_list_of_its_project() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let mut list = server.agents(&project("p"));
    assert!(list.borrow().is_empty());

    let agent = TestAgent::connect(&transport, &token).await;
    assert!(agent.id.0.starts_with("agt_") && agent.id.0.len() == 36);
    wait_list(&mut list, |l| l == [agent.id.clone()]).await;
}

#[tokio::test]
async fn two_agents_get_different_ids_and_are_both_in_the_list() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let mut list = server.agents(&project("p"));

    let a = TestAgent::connect(&transport, &token).await;
    let b = TestAgent::connect(&transport, &token).await;
    assert_ne!(a.id, b.id);
    wait_list(&mut list, |l| {
        l.len() == 2 && l.contains(&a.id) && l.contains(&b.id)
    })
    .await;
}

#[tokio::test]
async fn the_agents_frame_comes_at_once_and_on_each_change() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let mut engine = TestEngine::connect(&transport, &token).await;
    assert_eq!(engine.next_agents().await, Vec::<AgentId>::new());

    let a = TestAgent::connect(&transport, &token).await;
    engine.wait_for_agents(&[&a.id]).await;
    let b = TestAgent::connect(&transport, &token).await;
    engine.wait_for_agents(&[&a.id, &b.id]).await;

    drop(a);
    engine.wait_for_agents(&[&b.id]).await;
    drop(b);
    engine.wait_for_agents(&[]).await;
}

#[tokio::test]
async fn a_relay_client_gets_the_agents_that_connected_before_it() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let a = TestAgent::connect(&transport, &token).await;
    let mut list = _server.agents(&project("p"));
    wait_list(&mut list, |l| l.len() == 1).await;

    let mut engine = TestEngine::connect(&transport, &token).await;
    assert_eq!(engine.next_agents().await, vec![a.id.clone()]);
}

// ---------------------------------------------------------------------------
// Streams.

#[tokio::test]
async fn a_relay_client_opens_a_stream_to_an_agent() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;

    let (mut engine_end, answer) = engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut agent_end = agent.accept().await;
    round_trip(&mut engine_end, &mut agent_end).await;
}

#[tokio::test]
async fn bytes_that_follow_the_open_frame_at_once_reach_the_agent() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;

    let mut stream = engine.conn.open().await.unwrap();
    let mut body = Vec::new();
    frame::write_frame(
        &mut body,
        &Frame::Open {
            agent_id: agent.id.clone(),
        }
        .encode(),
    )
    .await
    .unwrap();
    body.extend_from_slice(b"handshake");
    stream.write_all(&body).await.unwrap();

    let mut agent_end = agent.accept().await;
    let mut got = [0u8; 9];
    timeout(WAIT, agent_end.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, b"handshake");
    assert_eq!(recv(&mut stream).await, Some(Frame::Ok));
}

#[tokio::test]
async fn many_streams_to_one_agent_are_independent() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;

    let mut pairs = Vec::new();
    for _ in 0..5 {
        let (engine_end, answer) = engine.open(&agent.id).await;
        assert_eq!(answer, Some(Frame::Ok));
        pairs.push((engine_end, agent.accept().await));
    }
    for (i, (engine_end, agent_end)) in pairs.iter_mut().enumerate().rev() {
        engine_end.write_u8(i as u8).await.unwrap();
        assert_eq!(
            timeout(WAIT, agent_end.read_u8()).await.unwrap().unwrap(),
            i as u8
        );
    }
}

#[tokio::test]
async fn the_server_opens_a_stream_to_an_agent() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    wait_list(&mut server.agents(&project("p")), |l| l.len() == 1).await;

    let mut engine_end = server.open(&project("p"), &agent.id).await.unwrap();
    let mut agent_end = agent.accept().await;
    round_trip(&mut *engine_end, &mut agent_end).await;
}

#[tokio::test]
async fn a_large_transfer_goes_through_in_both_directions() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    wait_list(&mut server.agents(&project("p")), |l| l.len() == 1).await;

    let engine_end = server.open(&project("p"), &agent.id).await.unwrap();
    let agent_end = agent.accept().await;
    let data: Vec<u8> = (0..4_000_000u32).map(|i| (i % 251) as u8).collect();

    let (mut er, mut ew) = tokio::io::split(engine_end);
    let (mut ar, mut aw) = tokio::io::split(agent_end);
    let sent = data.clone();
    // The writer does not close its side: the relay closes the other side when one side closes.
    let writer = tokio::spawn(async move {
        ew.write_all(&sent).await.unwrap();
        ew
    });
    let echo = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut ar, &mut aw).await;
    });
    let mut got = vec![0u8; data.len()];
    timeout(Duration::from_secs(30), er.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert!(got == data);

    // Closing the engine side ends the agent side, so the echo ends.
    let ew = writer.await.unwrap();
    drop((er, ew));
    timeout(WAIT, echo).await.unwrap().unwrap();
}

#[tokio::test]
async fn an_unknown_agent_is_not_connected() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let engine = TestEngine::connect(&transport, &token).await;

    let (mut stream, answer) = engine.open(&AgentId::generate()).await;
    assert_eq!(
        answer,
        Some(Frame::Refused {
            reason: RefuseReason::NotConnected
        })
    );
    assert_ends(&mut stream).await;

    let result = server.open(&project("p"), &AgentId::generate()).await;
    assert!(matches!(result, Err(OpenError::NotConnected)));
}

#[tokio::test]
async fn closing_the_engine_side_closes_the_agent_side() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;

    let (engine_end, answer) = engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut agent_end = agent.accept().await;
    drop(engine_end);
    assert_ends(&mut agent_end).await;
}

#[tokio::test]
async fn closing_the_agent_side_closes_the_engine_side() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;

    let (mut engine_end, answer) = engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    drop(agent.accept().await);
    assert_ends(&mut engine_end).await;

    let mut local_end = server.open(&project("p"), &agent.id).await.unwrap();
    let mut agent_end = agent.accept().await;
    agent_end.shutdown().await.unwrap();
    assert_ends(&mut *local_end).await;
}

#[tokio::test]
async fn closing_a_local_stream_closes_the_agent_side() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    wait_list(&mut server.agents(&project("p")), |l| l.len() == 1).await;

    let local_end = server.open(&project("p"), &agent.id).await.unwrap();
    let mut agent_end = agent.accept().await;
    drop(local_end);
    assert_ends(&mut agent_end).await;
}

// ---------------------------------------------------------------------------
// Refused hellos.

async fn assert_refused(transport: &MemoryTransport, hello_body: &[u8], reason: RefuseReason) {
    let (conn, mut control, answer) = dial(transport, hello_body).await;
    assert_eq!(answer, Some(Frame::Refused { reason }));
    assert_eq!(
        recv(&mut control).await,
        None,
        "the relay closes the control stream"
    );
    let accepted = timeout(WAIT, conn.accept())
        .await
        .expect("the connection closes in time");
    assert!(accepted.is_err(), "the relay closes the connection");
}

#[tokio::test]
async fn an_unknown_token_id_is_a_bad_token() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let other = Token::generate();
    assert_refused(&transport, &agent_hello(&other), RefuseReason::BadToken).await;
    assert_refused(&transport, &engine_hello(&other), RefuseReason::BadToken).await;
    assert!(server.agents(&project("p")).borrow().is_empty());
}

#[tokio::test]
async fn a_wrong_auth_key_is_a_bad_token() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let other = Token::generate();
    let wrong = hello(Role::Agent, &token, other.agent_auth_key().to_hex());
    assert_refused(&transport, &wrong, RefuseReason::BadToken).await;
    let not_hex = hello(Role::Agent, &token, "zz".repeat(32));
    assert_refused(&transport, &not_hex, RefuseReason::BadToken).await;
    let wrong_engine = hello(Role::Engine, &token, other.engine_auth_key().to_hex());
    assert_refused(&transport, &wrong_engine, RefuseReason::BadToken).await;
    assert!(server.agents(&project("p")).borrow().is_empty());
}

#[tokio::test]
async fn an_auth_key_of_the_other_role_is_a_bad_token() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let agent_key_as_engine = hello(Role::Engine, &token, token.agent_auth_key().to_hex());
    assert_refused(&transport, &agent_key_as_engine, RefuseReason::BadToken).await;
    let engine_key_as_agent = hello(Role::Agent, &token, token.engine_auth_key().to_hex());
    assert_refused(&transport, &engine_key_as_agent, RefuseReason::BadToken).await;
}

#[tokio::test]
async fn a_hello_with_another_version_is_a_bad_version() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let body = serde_json::json!({
        "v": 2,
        "role": "agent",
        "token_id": token.id(),
        "auth_key": token.agent_auth_key().to_hex(),
    });
    assert_refused(
        &transport,
        body.to_string().as_bytes(),
        RefuseReason::BadVersion,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_relay_closes_a_connection_with_no_hello_after_10_seconds() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let started = Instant::now();
    let conn = transport.connect().await.unwrap();
    let mut control = conn.open().await.unwrap();

    let mut buf = [0u8; 1];
    let read = timeout(Duration::from_secs(60), control.read(&mut buf))
        .await
        .expect("the relay closes the control stream");
    assert!(matches!(read, Ok(0) | Err(_)));
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(10),
        "closed after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(11),
        "closed after {elapsed:?}"
    );
    assert!(timeout(WAIT, conn.accept()).await.unwrap().is_err());
}

#[tokio::test(start_paused = true)]
async fn the_relay_closes_a_connection_with_no_control_stream_after_10_seconds() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let started = Instant::now();
    let conn = transport.connect().await.unwrap();
    let closed = timeout(Duration::from_secs(60), conn.accept())
        .await
        .expect("the relay closes the connection");
    assert!(closed.is_err());
    assert!(started.elapsed() >= Duration::from_secs(10));
}

// ---------------------------------------------------------------------------
// Frames with an unknown type.

#[tokio::test]
async fn the_relay_ignores_a_frame_with_an_unknown_type_from_an_agent() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let mut agent = TestAgent::connect(&transport, &token).await;
    send(
        &mut agent.control,
        br#"{"v":1,"type":"drain_soon","after":5}"#,
    )
    .await;
    send(&mut agent.control, br#"{"v":1,"type":"another"}"#).await;

    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;
    let (mut engine_end, answer) = engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut agent_end = agent.accept().await;
    round_trip(&mut engine_end, &mut agent_end).await;
}

#[tokio::test]
async fn the_relay_ignores_a_frame_with_an_unknown_type_from_a_relay_client() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let mut engine = TestEngine::connect(&transport, &token).await;
    assert!(engine.next_agents().await.is_empty());
    send(&mut engine.control, br#"{"v":1,"type":"subscribe_more"}"#).await;

    let agent = TestAgent::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;
    let (_stream, answer) = engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
}

// ---------------------------------------------------------------------------
// Disconnects and removed tokens.

#[tokio::test]
async fn an_agent_that_disconnects_leaves_the_list_and_its_streams_end() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;

    let (mut engine_end, answer) = engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut local_end = server.open(&project("p"), &agent.id).await.unwrap();
    // The agent keeps its ends of the streams, but drops its connection.
    let kept = (agent.accept().await, agent.accept().await);
    let id = agent.id.clone();
    drop(agent.conn);
    drop(agent.control);

    engine.wait_for_agents(&[]).await;
    assert!(server.agents(&project("p")).borrow().is_empty());
    assert_ends(&mut engine_end).await;
    assert_ends(&mut *local_end).await;

    let (_stream, answer) = engine.open(&id).await;
    assert_eq!(
        answer,
        Some(Frame::Refused {
            reason: RefuseReason::NotConnected
        })
    );
    assert!(matches!(
        server.open(&project("p"), &id).await,
        Err(OpenError::NotConnected)
    ));
    drop(kept);
}

#[tokio::test]
async fn dropping_serve_stops_the_connections_of_its_listener() {
    // Section 6.6: when a relay stops, its streams fail.
    let token = Token::generate();
    let server = RelayServer::new(Arc::new(StaticTokens::new([(
        token.id().to_string(),
        record("p", &token),
    )])));
    let (transport, listener) = memory::pair();
    let serving = tokio::spawn({
        let server = server.clone();
        async move { server.serve(listener).await }
    });
    // A second listener of the same relay keeps working.
    let other_transport = start(&server);

    let mut agent = TestAgent::connect(&transport, &token).await;
    let mut other = TestAgent::connect(&other_transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id, &other.id]).await;
    let (mut client_stream, answer) = engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut local_stream = server.open(&project("p"), &agent.id).await.unwrap();
    let mut list = server.agents(&project("p"));

    serving.abort();
    let _ = serving.await;

    assert_ends(&mut agent.control).await;
    assert_ends(&mut engine.control).await;
    assert_ends(&mut client_stream).await;
    assert_ends(&mut *local_stream).await;
    wait_list(&mut list, |l| l == [other.id.clone()]).await;
    // The agent of the other listener is not affected.
    let mut engine_end = server.open(&project("p"), &other.id).await.unwrap();
    let mut agent_end = other.accept().await;
    round_trip(&mut *engine_end, &mut agent_end).await;
    assert!(
        timeout(Duration::from_millis(100), recv(&mut other.control))
            .await
            .is_err(),
        "the other agent stays connected"
    );
}

#[tokio::test]
async fn an_oversized_hello_closes_the_connection() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let conn = transport.connect().await.unwrap();
    let mut control = conn.open().await.unwrap();
    control.write_all(&too_large_length()).await.unwrap();
    assert_ends(&mut control).await;
    assert_connection_closed(&conn).await;
}

#[tokio::test]
async fn an_oversized_frame_on_the_control_stream_closes_the_connection() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.next_agents().await;
    engine.control.write_all(&too_large_length()).await.unwrap();
    assert_ends(&mut engine.control).await;
    assert_connection_closed(&engine.conn).await;
}

#[tokio::test]
async fn an_oversized_open_frame_closes_the_connection() {
    // Section 6.7: a side closes the connection if a frame is larger than 1 MiB.
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;

    let mut stream = engine.conn.open().await.unwrap();
    stream.write_all(&too_large_length()).await.unwrap();
    assert_ends(&mut stream).await;
    assert_ends(&mut engine.control).await;
    assert_connection_closed(&engine.conn).await;
}

/// A frame length of 1 MiB plus one byte.
fn too_large_length() -> [u8; 4] {
    ((frame::MAX_FRAME_LEN + 1) as u32).to_be_bytes()
}

/// Asserts that the relay dropped its side of the connection.
async fn assert_connection_closed(conn: &MemoryConnection) {
    let accepted = timeout(WAIT, conn.accept())
        .await
        .expect("the connection closes in time");
    assert!(accepted.is_err(), "the relay keeps the connection open");
}

#[tokio::test]
async fn a_relay_client_that_disconnects_ends_its_streams() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;

    let (engine_end, answer) = engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut agent_end = agent.accept().await;
    // The relay client keeps its end of the stream, but drops its connection.
    drop(engine.conn);
    drop(engine.control);
    assert_ends(&mut agent_end).await;
    drop(engine_end);
}

#[tokio::test]
async fn an_agent_that_closes_only_its_control_stream_disconnects() {
    let token = Token::generate();
    let (server, transport) = start_static(&[("p", &token)]);
    let agent = TestAgent::connect(&transport, &token).await;
    let mut list = server.agents(&project("p"));
    wait_list(&mut list, |l| l.len() == 1).await;
    drop(agent.control);
    wait_list(&mut list, |l| l.is_empty()).await;
    drop(agent.conn);
}

#[tokio::test(start_paused = true)]
async fn a_removed_token_closes_its_agents_and_relay_clients() {
    let token = Token::generate();
    let other = Token::generate();
    let tokens = Arc::new(MutableTokens::default());
    tokens.add("p", &token);
    tokens.add("p", &other);
    let server = RelayServer::new(tokens.clone());
    let transport = start(&server);

    let mut agent = TestAgent::connect(&transport, &token).await;
    let mut kept_agent = TestAgent::connect(&transport, &other).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id, &kept_agent.id]).await;
    let mut other_engine = TestEngine::connect(&transport, &other).await;
    other_engine
        .wait_for_agents(&[&agent.id, &kept_agent.id])
        .await;

    // A stream of the removed engine to the kept agent, and a stream of the
    // kept engine to the removed agent.
    let (mut removed_engine_end, answer) = engine.open(&kept_agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut kept_agent_end = kept_agent.accept().await;
    let (mut kept_engine_end, answer) = other_engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut removed_agent_end = agent.accept().await;
    let mut local_end = server.open(&project("p"), &agent.id).await.unwrap();
    let _removed_agent_local = agent.accept().await;

    let removed_at = Instant::now();
    tokens.remove(&token);

    // The agent and the relay client of the removed token are closed.
    let mut buf = [0u8; 1];
    let read = timeout(Duration::from_secs(60), agent.control.read(&mut buf))
        .await
        .expect("the relay closes the agent");
    assert!(matches!(read, Ok(0) | Err(_)));
    assert!(removed_at.elapsed() <= Duration::from_secs(31));
    // The relay client can get `agents` frames before the end.
    while timeout(
        Duration::from_secs(60),
        frame::read_frame(&mut engine.control),
    )
    .await
    .expect("the relay closes the relay client")
    .is_ok()
    {}
    assert!(timeout(WAIT, agent.conn.accept()).await.unwrap().is_err());
    assert!(timeout(WAIT, engine.conn.accept()).await.unwrap().is_err());

    // Their open streams end.
    assert_ends(&mut removed_engine_end).await;
    assert_ends(&mut kept_agent_end).await;
    assert_ends(&mut kept_engine_end).await;
    assert_ends(&mut removed_agent_end).await;
    assert_ends(&mut *local_end).await;

    // The other token keeps its agent and its relay client.
    other_engine.wait_for_agents(&[&kept_agent.id]).await;
    let (mut engine_end, answer) = other_engine.open(&kept_agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut agent_end = kept_agent.accept().await;
    round_trip(&mut engine_end, &mut agent_end).await;
    send(&mut kept_agent.control, br#"{"v":1,"type":"still_here"}"#).await;

    // A new connection with the removed token is refused.
    assert_refused(&transport, &agent_hello(&token), RefuseReason::BadToken).await;
}

#[tokio::test(start_paused = true)]
async fn a_token_that_stays_keeps_its_connections() {
    let token = Token::generate();
    let tokens = Arc::new(MutableTokens::default());
    tokens.add("p", &token);
    let server = RelayServer::new(tokens.clone());
    let transport = start(&server);
    let agent = TestAgent::connect(&transport, &token).await;

    tokio::time::sleep(Duration::from_secs(95)).await;
    assert_eq!(
        *server.agents(&project("p")).borrow(),
        vec![agent.id.clone()]
    );
    let mut local_end = server.open(&project("p"), &agent.id).await.unwrap();
    let mut agent_end = agent.accept().await;
    round_trip(&mut *local_end, &mut agent_end).await;
}

#[tokio::test]
async fn a_token_store_that_fails_refuses_a_new_connection_with_unavailable() {
    let token = Token::generate();
    let tokens = Arc::new(MutableTokens::default());
    tokens.add("p", &token);
    let server = RelayServer::new(tokens.clone());
    let transport = start(&server);

    tokens.set_down(true);
    assert_refused(&transport, &agent_hello(&token), RefuseReason::Unavailable).await;
    assert_refused(&transport, &engine_hello(&token), RefuseReason::Unavailable).await;
    // The answer is the same for a token that the store does not have.
    let unknown = Token::generate();
    assert_refused(
        &transport,
        &agent_hello(&unknown),
        RefuseReason::Unavailable,
    )
    .await;
    assert!(server.agents(&project("p")).borrow().is_empty());

    // When the store answers again, the relay accepts the token.
    tokens.set_down(false);
    let agent = TestAgent::connect(&transport, &token).await;
    wait_list(&mut server.agents(&project("p")), |l| {
        l == [agent.id.clone()]
    })
    .await;
}

/// A store that fails says nothing about the token. So the relay keeps the connections.
#[tokio::test(start_paused = true)]
async fn a_token_store_that_fails_keeps_the_open_connections() {
    let token = Token::generate();
    let tokens = Arc::new(MutableTokens::default());
    tokens.add("p", &token);
    let server = RelayServer::new(tokens.clone());
    let transport = start(&server);
    let agent = TestAgent::connect(&transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;
    let (mut engine_end, answer) = engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut agent_end = agent.accept().await;

    // The store fails for three checks of the token.
    tokens.set_down(true);
    tokio::time::sleep(Duration::from_secs(95)).await;
    assert_eq!(
        *server.agents(&project("p")).borrow(),
        vec![agent.id.clone()]
    );
    round_trip(&mut engine_end, &mut agent_end).await;
    let (mut second_engine_end, answer) = engine.open(&agent.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut second_agent_end = agent.accept().await;
    round_trip(&mut second_engine_end, &mut second_agent_end).await;

    // The check still runs: after the store answers again, a removed token closes its connections.
    tokens.set_down(false);
    tokens.remove(&token);
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_ends(&mut engine_end).await;
    assert_ends(&mut agent_end).await;
    wait_list(&mut server.agents(&project("p")), |l| l.is_empty()).await;
}

// ---------------------------------------------------------------------------
// Projects and tokens.

#[tokio::test]
async fn two_projects_cannot_see_each_others_agents() {
    let token_a = Token::generate();
    let token_b = Token::generate();
    let (server, transport) = start_static(&[("a", &token_a), ("b", &token_b)]);
    let agent_a = TestAgent::connect(&transport, &token_a).await;
    let agent_b = TestAgent::connect(&transport, &token_b).await;

    let mut engine_a = TestEngine::connect(&transport, &token_a).await;
    engine_a.wait_for_agents(&[&agent_a.id]).await;
    let mut engine_b = TestEngine::connect(&transport, &token_b).await;
    engine_b.wait_for_agents(&[&agent_b.id]).await;
    wait_list(&mut server.agents(&project("a")), |l| {
        l == [agent_a.id.clone()]
    })
    .await;
    wait_list(&mut server.agents(&project("b")), |l| {
        l == [agent_b.id.clone()]
    })
    .await;

    let (mut stream, answer) = engine_a.open(&agent_b.id).await;
    assert_eq!(
        answer,
        Some(Frame::Refused {
            reason: RefuseReason::NotConnected
        })
    );
    assert_ends(&mut stream).await;
    assert!(matches!(
        server.open(&project("a"), &agent_b.id).await,
        Err(OpenError::NotConnected)
    ));
    assert!(matches!(
        server.open(&project("c"), &agent_a.id).await,
        Err(OpenError::NotConnected)
    ));
}

#[tokio::test]
async fn two_tokens_of_one_project_share_one_list() {
    let old = Token::generate();
    let new = Token::generate();
    let (server, transport) = start_static(&[("p", &old), ("p", &new)]);
    let a = TestAgent::connect(&transport, &old).await;
    let b = TestAgent::connect(&transport, &new).await;

    wait_list(&mut server.agents(&project("p")), |l| l.len() == 2).await;
    let mut engine = TestEngine::connect(&transport, &new).await;
    engine.wait_for_agents(&[&a.id, &b.id]).await;
    let (_stream, answer) = engine.open(&a.id).await;
    assert_eq!(answer, Some(Frame::Ok));
    let mut engine_old = TestEngine::connect(&transport, &old).await;
    engine_old.wait_for_agents(&[&a.id, &b.id]).await;
}

// ---------------------------------------------------------------------------
// Agent events.

fn start_with_events(
    token: &Token,
    fail: bool,
) -> (RelayServer, MemoryTransport, mpsc::UnboundedReceiver<Event>) {
    let store = StaticTokens::new([(token.id().to_string(), record("p", token))]);
    let (events, rx) = mpsc::unbounded_channel();
    let server =
        RelayServer::new(Arc::new(store)).with_events(Arc::new(RecordedEvents { fail, events }));
    let transport = start(&server);
    (server, transport, rx)
}

async fn next_event(rx: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    timeout(WAIT, rx.recv())
        .await
        .expect("an event in time")
        .unwrap()
}

#[tokio::test]
async fn the_relay_calls_the_agent_events() {
    let token = Token::generate();
    let (server, transport, mut events) = start_with_events(&token, false);
    let agent = TestAgent::connect(&transport, &token).await;
    assert_eq!(
        next_event(&mut events).await,
        Event::Connected(project("p"), agent.id.clone())
    );

    // A relay client is not an agent.
    let _engine = TestEngine::connect(&transport, &token).await;

    let id = agent.id.clone();
    drop(agent);
    assert_eq!(
        next_event(&mut events).await,
        Event::Disconnected(project("p"), id)
    );
    assert!(server.agents(&project("p")).borrow().is_empty());
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn the_relay_refuses_an_agent_when_connected_fails() {
    let token = Token::generate();
    let (server, transport, mut events) = start_with_events(&token, true);
    assert_refused(&transport, &agent_hello(&token), RefuseReason::Unavailable).await;
    assert!(matches!(
        next_event(&mut events).await,
        Event::Connected(..)
    ));
    assert!(server.agents(&project("p")).borrow().is_empty());
    // The relay does not call `disconnected` for an agent that it refused.
    tokio::task::yield_now().await;
    assert!(events.try_recv().is_err());
}

// ---------------------------------------------------------------------------
// The listener.

/// A listener whose first `failures` calls to `accept` fail.
struct FlakyListener {
    inner: MemoryListener,
    failures: usize,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Listener for FlakyListener {
    type Connection = MemoryConnection;

    async fn accept(&mut self) -> io::Result<MemoryConnection> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call < self.failures {
            Err(io::Error::other("the listener is broken for now"))
        } else {
            self.inner.accept().await
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_relay_waits_after_a_failed_accept_and_continues() {
    let token = Token::generate();
    let store = StaticTokens::new([(token.id().to_string(), record("p", &token))]);
    let server = RelayServer::new(Arc::new(store));
    let (transport, inner) = memory::pair();
    let calls = Arc::new(AtomicUsize::new(0));
    let listener = FlakyListener {
        inner,
        failures: 20,
        calls: calls.clone(),
    };
    let serving = server.clone();
    tokio::spawn(async move { serving.serve(listener).await });

    // In one second, the relay tries again only a few times.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let tries = calls.load(Ordering::SeqCst);
    assert!(
        (2..=20).contains(&tries),
        "{tries} calls to accept in one second"
    );

    // After the failures (about 2 seconds), the relay accepts connections again.
    let agent = timeout(
        Duration::from_secs(600),
        TestAgent::connect(&transport, &token),
    )
    .await
    .expect("the relay accepts the agent");
    wait_list(&mut server.agents(&project("p")), |l| {
        l == [agent.id.clone()]
    })
    .await;
}

#[tokio::test]
async fn a_silent_connection_does_not_block_the_others() {
    let token = Token::generate();
    let (_server, transport) = start_static(&[("p", &token)]);
    let silent = transport.connect().await.unwrap();
    let _silent_control = silent.open().await.unwrap();
    let _no_stream = transport.connect().await.unwrap();

    let agent = TestAgent::connect(&transport, &token).await;
    let mut engine = TestEngine::connect(&transport, &token).await;
    engine.wait_for_agents(&[&agent.id]).await;
}

/// Agent events whose `disconnected` waits until the test lets it finish.
struct SlowDisconnect {
    release: tokio::sync::Notify,
    disconnecting: tokio::sync::Notify,
}

#[async_trait]
impl AgentEvents for SlowDisconnect {
    async fn connected(&self, _project: &ProjectId, _agent: &AgentId) -> io::Result<()> {
        Ok(())
    }

    async fn disconnected(&self, _project: &ProjectId, _agent: &AgentId) {
        self.disconnecting.notify_one();
        self.release.notified().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_token_that_is_added_again_works_while_its_old_connections_close() {
    let token = Token::generate();
    let tokens = Arc::new(MutableTokens::default());
    tokens.add("p", &token);
    let events = Arc::new(SlowDisconnect {
        release: tokio::sync::Notify::new(),
        disconnecting: tokio::sync::Notify::new(),
    });
    let server = RelayServer::new(tokens.clone()).with_events(events.clone());
    let transport = start(&server);
    let mut old = TestAgent::connect(&transport, &token).await;

    tokens.remove(&token);
    // The relay closes the old agent, and its `disconnected` call waits.
    timeout(Duration::from_secs(60), events.disconnecting.notified())
        .await
        .expect("the relay closes the old agent");
    assert_eq!(recv(&mut old.control).await, None);

    tokens.add("p", &token);
    let new = TestAgent::connect(&transport, &token).await;
    let mut list = server.agents(&project("p"));
    wait_list(&mut list, |l| l == [new.id.clone()]).await;
    // The new agent stays connected.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(*list.borrow(), vec![new.id.clone()]);
    events.release.notify_one();
    // The old connection now finishes its close. This must not close the new agent.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        *list.borrow(),
        vec![new.id.clone()],
        "the end of the old connection closed the new agent"
    );
}

/// A connection whose `open` never returns, like a TCP transport connection whose
/// dialing side sends no spare request.
struct StalledConnection(MemoryConnection);

#[async_trait]
impl Connection for StalledConnection {
    type Stream = DuplexStream;

    async fn open(&self) -> io::Result<DuplexStream> {
        std::future::pending().await
    }

    async fn accept(&self) -> io::Result<DuplexStream> {
        self.0.accept().await
    }
}

/// A listener that gives only stalled connections.
struct StalledListener(MemoryListener);

#[async_trait]
impl Listener for StalledListener {
    type Connection = StalledConnection;

    async fn accept(&mut self) -> io::Result<StalledConnection> {
        self.0.accept().await.map(StalledConnection)
    }
}

/// Starts a relay whose connections cannot open a stream. Returns it with one connected agent.
async fn start_stalled(token: &Token) -> (RelayServer, MemoryTransport, TestAgent) {
    let store = StaticTokens::new([(token.id().to_string(), record("p", token))]);
    let server = RelayServer::new(Arc::new(store));
    let (transport, inner) = memory::pair();
    let serving = server.clone();
    tokio::spawn(async move { serving.serve(StalledListener(inner)).await });
    let agent = TestAgent::connect(&transport, token).await;
    wait_list(&mut server.agents(&project("p")), |l| l.len() == 1).await;
    (server, transport, agent)
}

#[tokio::test(start_paused = true)]
async fn the_relay_refuses_an_open_frame_when_the_agent_gives_no_stream_in_10_seconds() {
    let token = Token::generate();
    let (_server, transport, agent) = start_stalled(&token).await;
    let engine = TestEngine::connect(&transport, &token).await;

    let mut stream = engine.conn.open().await.unwrap();
    let open = Frame::Open {
        agent_id: agent.id.clone(),
    };
    send_frame(&mut stream, &open).await;
    let start = Instant::now();
    let body = timeout(Duration::from_secs(60), frame::read_frame(&mut stream))
        .await
        .expect("the relay answers the open frame")
        .unwrap();
    let waited = start.elapsed();

    assert_eq!(
        Frame::decode(&body).unwrap(),
        Frame::Refused {
            reason: RefuseReason::NotConnected
        }
    );
    assert!(
        (Duration::from_secs(10)..Duration::from_secs(11)).contains(&waited),
        "the relay answered after {waited:?}"
    );
    // The relay closes the stream, so the stream frees its place on the connection.
    assert_ends(&mut stream).await;
}

#[tokio::test(start_paused = true)]
async fn the_server_open_fails_when_the_agent_gives_no_stream_in_10_seconds() {
    let token = Token::generate();
    let (server, _transport, agent) = start_stalled(&token).await;

    let start = Instant::now();
    let result = timeout(
        Duration::from_secs(60),
        server.open(&project("p"), &agent.id),
    )
    .await
    .expect("open returns");
    let waited = start.elapsed();

    match result {
        Err(OpenError::Io(error)) => assert_eq!(error.kind(), io::ErrorKind::TimedOut),
        Err(other) => panic!("expected a timeout, got {other:?}"),
        Ok(_) => panic!("expected a timeout, got a stream"),
    }
    assert!(
        (Duration::from_secs(10)..Duration::from_secs(11)).contains(&waited),
        "open returned after {waited:?}"
    );
}
