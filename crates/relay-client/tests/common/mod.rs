//! Test helpers: a relay on the in-memory transport, raw agents, and checks.

#![allow(dead_code)]

pub mod pg;

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ductkit_relay::{ProjectId, RelayServer, TokenRecord, TokenStore};
use ductkit_relay_proto::frame::{self, Frame, Hello, Role};
use ductkit_relay_proto::memory::{self, MemoryConnection, MemoryTransport};
use ductkit_relay_proto::{AgentId, Duplex, Relay};
use ductkit_relay_proto::{Connection, Token, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

/// The limit for each wait in a test, so that a bug fails the test instead of hanging it.
///
/// It is long, because some tests wait for a reconnection with backoff on paused time.
pub const WAIT: Duration = Duration::from_secs(300);

/// Returns the project with this name.
pub fn project(name: &str) -> ProjectId {
    ProjectId(name.into())
}

/// Returns the token record of `token` for `project`.
pub fn record(project: &str, token: &Token) -> TokenRecord {
    TokenRecord {
        project: ProjectId(project.into()),
        agent_auth_hash: token.agent_auth_key().hash(),
        engine_auth_hash: token.engine_auth_key().hash(),
    }
}

/// A token store whose records a test can add and remove.
#[derive(Default)]
pub struct Tokens {
    records: Mutex<HashMap<String, TokenRecord>>,
}

impl Tokens {
    /// Makes a store with the token of `project`.
    pub fn with(project: &str, token: &Token) -> Arc<Tokens> {
        let tokens = Arc::new(Tokens::default());
        tokens.add(project, token);
        tokens
    }

    pub fn add(&self, project: &str, token: &Token) {
        self.records
            .lock()
            .unwrap()
            .insert(token.id().to_string(), record(project, token));
    }
}

#[async_trait]
impl TokenStore for Tokens {
    async fn lookup(&self, token_id: &str) -> std::io::Result<Option<TokenRecord>> {
        Ok(self.records.lock().unwrap().get(token_id).cloned())
    }
}

/// A `serve` future of a relay in its own task. Dropping it stops the relay on that listener.
pub struct Serving(JoinHandle<()>);

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Starts `server` on a new in-memory listener. Returns the transport to it and the task.
pub fn serve(server: &RelayServer) -> (MemoryTransport, Serving) {
    let (transport, listener) = memory::pair();
    let server = server.clone();
    let task = tokio::spawn(async move { server.serve(listener).await });
    (transport, Serving(task))
}

/// A transport that a test can point at a different listener. It records the time of each connection.
#[derive(Clone)]
pub struct Switchable {
    target: Arc<Mutex<MemoryTransport>>,
    connects: Arc<watch::Sender<Vec<Instant>>>,
}

impl Switchable {
    pub fn new(target: MemoryTransport) -> Self {
        Switchable {
            target: Arc::new(Mutex::new(target)),
            connects: Arc::new(watch::Sender::new(Vec::new())),
        }
    }

    /// Makes each later connection go to `target`.
    pub fn switch(&self, target: MemoryTransport) {
        *self.target.lock().unwrap() = target;
    }

    /// Returns the time of each call to `connect`.
    pub fn connects(&self) -> Vec<Instant> {
        self.connects.borrow().clone()
    }

    /// Waits until `connect` has `count` calls.
    pub async fn wait_connects(&self, count: usize) {
        let mut rx = self.connects.subscribe();
        timeout(WAIT, rx.wait_for(|times| times.len() >= count))
            .await
            .expect("the client connects in time")
            .unwrap();
    }
}

#[async_trait]
impl Transport for Switchable {
    type Connection = MemoryConnection;

    async fn connect(&self) -> io::Result<MemoryConnection> {
        self.connects
            .send_modify(|times| times.push(Instant::now()));
        let target = self.target.lock().unwrap().clone();
        target.connect().await
    }
}

/// A raw agent: its connection, its control stream and its agent ID.
pub struct RawAgent {
    pub conn: MemoryConnection,
    pub control: DuplexStream,
    pub id: AgentId,
}

impl RawAgent {
    /// Connects to the relay as an agent of `token`.
    pub async fn connect(transport: &MemoryTransport, token: &Token) -> RawAgent {
        let conn = transport.connect().await.unwrap();
        let mut control = conn.open().await.unwrap();
        let hello = Hello {
            role: Role::Agent,
            token_id: token.id().to_string(),
            auth_key: token.agent_auth_key().to_hex(),
        };
        frame::write_frame(&mut control, &hello.encode())
            .await
            .unwrap();
        let body = timeout(WAIT, frame::read_frame(&mut control))
            .await
            .expect("the relay answers the hello in time")
            .unwrap();
        let Frame::Welcome { agent_id: Some(id) } = Frame::decode(&body).unwrap() else {
            panic!("the relay does not welcome the agent");
        };
        RawAgent { conn, control, id }
    }

    /// Accepts the next stream that the relay opens to this agent.
    pub async fn accept(&self) -> DuplexStream {
        timeout(WAIT, self.conn.accept())
            .await
            .expect("a stream arrives in time")
            .unwrap()
    }
}

/// Waits until the list of the receiver satisfies `check`.
pub async fn wait_list(rx: &mut watch::Receiver<Vec<AgentId>>, check: impl Fn(&[AgentId]) -> bool) {
    let waited = timeout(WAIT, rx.wait_for(|list| check(list)))
        .await
        .map(|result| result.is_ok());
    match waited {
        Ok(true) => {}
        Ok(false) => panic!("the sender of the list is dropped"),
        Err(_) => panic!("the list does not change in time: {:?}", *rx.borrow()),
    }
}

/// Returns true if `list` has exactly the agents of `expected`, in any order.
pub fn same(list: &[AgentId], expected: &[&AgentId]) -> bool {
    list.len() == expected.len() && expected.iter().all(|agent| list.contains(agent))
}

/// Waits until the relay lists exactly the agents of `expected`, in any order.
pub async fn wait_agents(relay: &dyn Relay, expected: &[&AgentId]) {
    let mut rx = relay.agents().await;
    wait_list(&mut rx, |list| same(list, expected)).await;
}

/// Sends bytes in both directions between `a` and `b` and checks them.
pub async fn round_trip(a: &mut (impl Duplex + ?Sized), b: &mut (impl Duplex + ?Sized)) {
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

/// Opens a stream to `agent` through `relay`, and checks bytes in both directions.
pub async fn open_and_round_trip(relay: &dyn Relay, agent: &RawAgent) {
    let mut engine_end = timeout(WAIT, relay.open(&agent.id))
        .await
        .expect("open finishes in time")
        .expect("the relay opens the stream");
    let mut agent_end = agent.accept().await;
    round_trip(&mut engine_end, &mut agent_end).await;
}

/// Asserts that the stream ends: a read gives the end of the stream or an error.
pub async fn assert_ends(stream: &mut (impl Duplex + ?Sized)) {
    let mut buf = [0u8; 64];
    loop {
        match timeout(WAIT, stream.read(&mut buf))
            .await
            .expect("the stream ends in time")
        {
            Ok(0) | Err(_) => return,
            Ok(_) => continue,
        }
    }
}
