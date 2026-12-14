//! The relay server (sections 6.1 to 6.7).

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use ductkit_relay_proto::frame::{self, Frame, Hello, HelloError, RefuseReason, Role};
use ductkit_relay_proto::{AgentId, Connection, Duplex, Listener, verify_auth_key};
use tokio::io::{AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::tokens::{AgentEvents, ProjectId, TokenRecord, TokenStore};

/// The time that a new connection has to send its hello.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// The time between two checks of the tokens that have connections.
const TOKEN_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// The wait after a failed `accept` on a listener.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// The time limit for one frame that the relay writes, and for the close of one stream.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The time limit to open one stream on the connection of an agent. The engine gives
/// each agent the same time (section 9).
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// The size of the in-memory pipe that [`RelayServer::open`] returns.
const PIPE_BUFFER: usize = 256 * 1024;
/// The size of the read buffer of each direction of a byte copy.
const COPY_BUFFER: usize = 64 * 1024;

/// The error of [`RelayServer::open`].
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// The agent is not connected in the project.
    #[error("the agent is not connected")]
    NotConnected,
    /// The relay could not open a stream on the connection of the agent.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The relay server. Clones share the same state.
///
/// The server keeps one list of agents for each project. It learns the
/// project of each connection from its token.
#[derive(Clone)]
pub struct RelayServer {
    inner: Arc<Inner>,
}

struct Inner {
    tokens: Arc<dyn TokenStore>,
    events: Mutex<Option<Arc<dyn AgentEvents>>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    projects: HashMap<ProjectId, Project>,
    /// The tokens that have at least one connection.
    tokens: HashMap<String, TokenEntry>,
    /// The generation of the next token entry.
    next_generation: u64,
}

/// The agents of one project.
struct Project {
    list: watch::Sender<Vec<AgentId>>,
    agents: Vec<(AgentId, AgentHandle)>,
}

/// What the relay needs to open a stream to one agent.
#[derive(Clone)]
struct AgentHandle {
    conn: Arc<dyn OpenStream>,
    /// The relay cancels this token when the agent connection ends.
    closed: CancellationToken,
}

impl AgentHandle {
    /// Opens a stream on the connection of the agent, with a time limit.
    ///
    /// A transport can wait for the agent before it gives the stream. Without the limit,
    /// an agent that does not answer keeps the stream of the engine open with no end.
    async fn open_stream(&self) -> io::Result<Box<dyn Duplex>> {
        timeout(OPEN_TIMEOUT, self.conn.open_stream())
            .await
            .unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the agent gives no stream in 10 seconds",
                ))
            })
    }
}

/// One token with connections.
struct TokenEntry {
    /// Tells this entry from an older entry of the same token, after a removal.
    generation: u64,
    /// The number of connections of the token.
    connections: usize,
    /// The parent of the token of each connection. The relay cancels it when
    /// the token is removed, or when its last connection ends.
    revoked: CancellationToken,
}

/// Opens a stream on a connection of any type.
#[async_trait]
trait OpenStream: Send + Sync + 'static {
    async fn open_stream(&self) -> io::Result<Box<dyn Duplex>>;
}

#[async_trait]
impl<C: Connection> OpenStream for C {
    async fn open_stream(&self) -> io::Result<Box<dyn Duplex>> {
        Ok(Box::new(self.open().await?))
    }
}

impl RelayServer {
    /// Makes a relay that gets its token records from `tokens`.
    pub fn new(tokens: Arc<dyn TokenStore>) -> Self {
        RelayServer {
            inner: Arc::new(Inner {
                tokens,
                events: Mutex::new(None),
                state: Mutex::new(State::default()),
            }),
        }
    }

    /// Makes the relay call `events` for each agent that connects or disconnects.
    ///
    /// Call it before the relay is in use. Each clone of the relay gets the events.
    pub fn with_events(self, events: Arc<dyn AgentEvents>) -> Self {
        *self.inner.events.lock().unwrap_or_else(|e| e.into_inner()) = Some(events);
        self
    }

    /// Accepts connections from one listener, with no end. Call it one time for each listener.
    ///
    /// Each connection runs in its own task. If `accept` fails, the relay logs
    /// the error and tries again after a short wait.
    ///
    /// To stop the relay on this listener, drop the future. This closes each
    /// connection from this listener and its streams (section 6.6).
    pub async fn serve<L: Listener>(&self, mut listener: L) {
        let stop = CancellationToken::new();
        let _stop_on_drop = stop.clone().drop_guard();
        loop {
            match listener.accept().await {
                Ok(conn) => {
                    let inner = self.inner.clone();
                    let stop = stop.clone();
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "not in the supervision tree yet: this crate runs in a separate process"
                    )]
                    tokio::spawn(async move { inner.handle(conn, stop).await });
                }
                Err(error) => {
                    warn!(%error, "the listener failed to accept a connection");
                    sleep(ACCEPT_RETRY).await;
                }
            }
        }
    }

    /// Returns the list of the connected agents of `project`. The relay updates it on each change.
    pub fn agents(&self, project: &ProjectId) -> watch::Receiver<Vec<AgentId>> {
        self.inner.lock().project(project).list.subscribe()
    }

    /// Opens a new stream to an agent of `project`, and returns the engine end of it.
    ///
    /// An agent of a different project is not connected for this call. If the agent gives
    /// no stream in 10 seconds, the error is an I/O error of the kind `TimedOut`.
    pub async fn open(
        &self,
        project: &ProjectId,
        agent: &AgentId,
    ) -> Result<Box<dyn Duplex>, OpenError> {
        let handle = self
            .inner
            .find_agent(project, agent)
            .ok_or(OpenError::NotConnected)?;
        let agent_end = handle.open_stream().await?;
        let (engine_end, relay_end) = tokio::io::duplex(PIPE_BUFFER);
        #[expect(
            clippy::disallowed_methods,
            reason = "not in the supervision tree yet: this crate runs in a separate process"
        )]
        tokio::spawn(copy_both(
            Box::new(relay_end),
            agent_end,
            handle.closed,
            CancellationToken::new(),
        ));
        Ok(Box::new(engine_end))
    }
}

impl State {
    /// Returns the project, and makes it if it is not there.
    fn project(&mut self, project: &ProjectId) -> &mut Project {
        self.projects
            .entry(project.clone())
            .or_insert_with(|| Project {
                list: watch::Sender::new(Vec::new()),
                agents: Vec::new(),
            })
    }
}

impl Project {
    /// Sends the current list to each receiver.
    fn publish(&self) {
        let list = self.agents.iter().map(|(id, _)| id.clone()).collect();
        self.list.send_replace(list);
    }
}

/// The result of a hello that the relay accepts.
struct Accepted {
    token_id: String,
    record: TokenRecord,
    role: Role,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn events(&self) -> Option<Arc<dyn AgentEvents>> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn find_agent(&self, project: &ProjectId, agent: &AgentId) -> Option<AgentHandle> {
        let state = self.lock();
        let project = state.projects.get(project)?;
        project
            .agents
            .iter()
            .find(|(id, _)| id == agent)
            .map(|(_, handle)| handle.clone())
    }

    /// Runs one connection from its first stream to its end.
    ///
    /// When `stop` is cancelled, the relay closes the connection.
    async fn handle<C: Connection>(self: Arc<Self>, conn: C, stop: CancellationToken) {
        let conn = Arc::new(conn);
        let hello = timeout(HELLO_TIMEOUT, async {
            let mut control = conn.accept().await?;
            let body = frame::read_frame(&mut control).await?;
            io::Result::Ok((control, body))
        });
        let first = tokio::select! {
            first = hello => first,
            _ = stop.cancelled() => return,
        };
        let (mut control, body) = match first {
            Ok(Ok(first)) => first,
            Ok(Err(error)) => {
                debug!(%error, "a connection ended before its hello");
                return;
            }
            Err(_) => {
                debug!("a connection sent no hello in 10 seconds");
                return;
            }
        };
        let accepted = match self.check_hello(&body).await {
            Ok(accepted) => accepted,
            Err(Some(reason)) => {
                refuse(&mut control, reason).await;
                return;
            }
            Err(None) => {
                debug!("a connection sent a hello that is not correct");
                return;
            }
        };
        let (closed, generation) = self.register_token(&accepted.token_id);
        // When the listener stops, close this connection.
        #[expect(
            clippy::disallowed_methods,
            reason = "not in the supervision tree yet: this crate runs in a separate process"
        )]
        tokio::spawn({
            let closed = closed.clone();
            async move {
                tokio::select! {
                    _ = stop.cancelled() => closed.cancel(),
                    _ = closed.cancelled() => {}
                }
            }
        });
        match accepted.role {
            Role::Agent => {
                self.run_agent(conn, control, &accepted.record.project, &closed)
                    .await
            }
            Role::Engine => {
                self.run_engine(conn, control, &accepted.record.project, &closed)
                    .await
            }
        }
        // This stops the byte copies of the streams of the connection.
        closed.cancel();
        self.unregister_token(&accepted.token_id, generation);
    }

    /// Checks a hello. An error with no reason means: close with no answer.
    async fn check_hello(&self, body: &[u8]) -> Result<Accepted, Option<RefuseReason>> {
        let hello = match Hello::decode(body) {
            Ok(hello) => hello,
            Err(HelloError::BadVersion) => return Err(Some(RefuseReason::BadVersion)),
            Err(HelloError::Malformed(_)) => return Err(None),
        };
        let record = match self.tokens.lookup(&hello.token_id).await {
            Ok(record) => record,
            // The store cannot answer now, so the relay does not know if the token is good.
            Err(error) => {
                warn!(%error, "refused a connection, because the token store failed");
                return Err(Some(RefuseReason::Unavailable));
            }
        };
        let Some(record) = record else {
            // The peer is not authenticated yet, so log its token ID only if it has the
            // format of a token ID (16 lowercase hexadecimal characters).
            if is_token_id(&hello.token_id) {
                info!(token_id = %hello.token_id, "refused a connection with an unknown token");
            } else {
                info!("refused a connection with a token ID that is not correct");
            }
            return Err(Some(RefuseReason::BadToken));
        };
        let expected = match hello.role {
            Role::Agent => &record.agent_auth_hash,
            Role::Engine => &record.engine_auth_hash,
        };
        if !verify_auth_key(&hello.auth_key, expected) {
            info!(token_id = %hello.token_id, role = ?hello.role, "refused a connection with a wrong auth key");
            return Err(Some(RefuseReason::BadToken));
        }
        Ok(Accepted {
            token_id: hello.token_id,
            record,
            role: hello.role,
        })
    }

    /// Counts one more connection of the token. Returns the token of the
    /// connection and the generation of the token entry.
    ///
    /// For the first connection of a token, this starts the check of section 6.3.
    /// If the token was removed and is now back, this makes a new entry. The
    /// connections of the old entry still close.
    fn register_token(self: &Arc<Self>, token_id: &str) -> (CancellationToken, u64) {
        let mut state = self.lock();
        let current = state
            .tokens
            .get(token_id)
            .is_some_and(|entry| !entry.revoked.is_cancelled());
        if !current {
            let revoked = CancellationToken::new();
            #[expect(
                clippy::disallowed_methods,
                reason = "not in the supervision tree yet: this crate runs in a separate process"
            )]
            tokio::spawn(check_token(
                Arc::downgrade(self),
                token_id.to_string(),
                revoked.clone(),
            ));
            let generation = state.next_generation;
            state.next_generation += 1;
            let entry = TokenEntry {
                generation,
                connections: 0,
                revoked,
            };
            state.tokens.insert(token_id.to_string(), entry);
        }
        let entry = state.tokens.get_mut(token_id).expect("the entry is there");
        entry.connections += 1;
        (entry.revoked.child_token(), entry.generation)
    }

    /// Counts one connection less of the token entry of `generation`.
    fn unregister_token(&self, token_id: &str, generation: u64) {
        let mut state = self.lock();
        let Some(entry) = state.tokens.get_mut(token_id) else {
            return;
        };
        if entry.generation != generation {
            return;
        }
        entry.connections -= 1;
        if entry.connections == 0 {
            // This also stops the check of the token.
            entry.revoked.cancel();
            state.tokens.remove(token_id);
        }
    }

    /// Serves an agent connection until it ends or the relay closes it.
    async fn run_agent<C: Connection>(
        &self,
        conn: Arc<C>,
        mut control: C::Stream,
        project: &ProjectId,
        closed: &CancellationToken,
    ) {
        let id = AgentId::generate();
        let events = self.events();
        if let Some(events) = &events
            && let Err(error) = events.connected(project, &id).await
        {
            warn!(%error, agent = %id, "refused an agent, because the agent events failed");
            refuse(&mut control, RefuseReason::Unavailable).await;
            return;
        }
        let welcome = Frame::Welcome {
            agent_id: Some(id.clone()),
        };
        if write_frame(&mut control, &welcome).await.is_ok() {
            info!(agent = %id, "an agent connected");
            {
                let mut state = self.lock();
                let project = state.project(project);
                let handle = AgentHandle {
                    conn: conn.clone(),
                    closed: closed.clone(),
                };
                project.agents.push((id.clone(), handle));
                project.publish();
            }
            tokio::select! {
                _ = closed.cancelled() => {}
                _ = read_until_end(&mut control) => {}
                _ = refuse_streams(&*conn) => {}
            }
            {
                let mut state = self.lock();
                let project = state.project(project);
                project.agents.retain(|(agent, _)| *agent != id);
                project.publish();
            }
            info!(agent = %id, "an agent disconnected");
        }
        // Close the connection and its streams before the call to `disconnected`.
        closed.cancel();
        drop(control);
        drop(conn);
        if let Some(events) = &events {
            events.disconnected(project, &id).await;
        }
    }

    /// Serves a relay client connection until it ends or the relay closes it.
    async fn run_engine<C: Connection>(
        self: &Arc<Self>,
        conn: Arc<C>,
        mut control: C::Stream,
        project: &ProjectId,
        closed: &CancellationToken,
    ) {
        if write_frame(&mut control, &Frame::Welcome { agent_id: None })
            .await
            .is_err()
        {
            return;
        }
        debug!("a relay client connected");
        let list = self.lock().project(project).list.subscribe();
        let (mut reader, mut writer) = tokio::io::split(control);
        tokio::select! {
            _ = closed.cancelled() => {}
            _ = read_until_end(&mut reader) => {}
            _ = send_agents(&mut writer, list) => {}
            _ = self.accept_opens(&*conn, project, closed) => {}
        }
        debug!("a relay client disconnected");
    }

    /// Accepts the streams that a relay client opens, until the connection fails.
    async fn accept_opens<C: Connection>(
        self: &Arc<Self>,
        conn: &C,
        project: &ProjectId,
        closed: &CancellationToken,
    ) {
        while let Ok(stream) = conn.accept().await {
            let inner = self.clone();
            let project = project.clone();
            let closed = closed.clone();
            #[expect(
                clippy::disallowed_methods,
                reason = "not in the supervision tree yet: this crate runs in a separate process"
            )]
            tokio::spawn(async move {
                let canceled = closed.clone();
                tokio::select! {
                    _ = canceled.cancelled() => {}
                    _ = inner.serve_open(Box::new(stream), &project, closed) => {}
                }
            });
        }
    }

    /// Reads the `open` frame of a stream from a relay client, and connects the stream.
    async fn serve_open(
        &self,
        mut stream: Box<dyn Duplex>,
        project: &ProjectId,
        engine_closed: CancellationToken,
    ) {
        let agent_id = match frame::read_frame(&mut stream).await {
            Ok(body) => match Frame::decode(&body) {
                Ok(Frame::Open { agent_id }) => agent_id,
                _ => {
                    debug!("a stream from a relay client has no open frame");
                    return;
                }
            },
            // `read_frame` gives `InvalidData` for a frame that is larger than 1 MiB.
            // Then the relay closes the connection (section 6.7).
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                debug!("a relay client sent a frame that is too large");
                engine_closed.cancel();
                return;
            }
            Err(_) => return,
        };
        let opened = match self.find_agent(project, &agent_id) {
            Some(handle) => match handle.open_stream().await {
                Ok(agent_end) => Some((agent_end, handle.closed)),
                Err(error) => {
                    debug!(%error, agent = %agent_id, "could not open a stream to an agent");
                    None
                }
            },
            None => None,
        };
        let Some((agent_end, agent_closed)) = opened else {
            refuse(&mut stream, RefuseReason::NotConnected).await;
            return;
        };
        if write_frame(&mut stream, &Frame::Ok).await.is_err() {
            return;
        }
        copy_both(stream, agent_end, engine_closed, agent_closed).await;
    }
}

/// Calls `lookup` for the token every 30 seconds, and cancels `revoked` when the token is gone.
/// A `lookup` that fails changes nothing.
///
/// The check ends when `revoked` is cancelled or the relay is dropped.
async fn check_token(inner: std::sync::Weak<Inner>, token_id: String, revoked: CancellationToken) {
    loop {
        tokio::select! {
            _ = revoked.cancelled() => return,
            _ = sleep(TOKEN_CHECK_INTERVAL) => {}
        }
        let Some(strong) = inner.upgrade() else {
            return;
        };
        let tokens = strong.tokens.clone();
        drop(strong);
        match tokens.lookup(&token_id).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                info!(%token_id, "a token is removed; the relay closes its connections");
                revoked.cancel();
                return;
            }
            // The store cannot answer now. This does not say that the token is removed, so
            // the connections stay. The next check asks again.
            Err(error) => warn!(%error, %token_id, "the token store failed in a token check"),
        }
    }
}

/// Returns true if `id` has the format of a token ID: 16 lowercase hexadecimal characters.
fn is_token_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Writes one frame with a time limit.
async fn write_frame<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    frame: &Frame,
) -> io::Result<()> {
    timeout(WRITE_TIMEOUT, frame::write_frame(writer, &frame.encode()))
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

/// Sends a `refused` frame, then closes the stream.
async fn refuse<S: Duplex + ?Sized>(stream: &mut S, reason: RefuseReason) {
    if write_frame(stream, &Frame::Refused { reason })
        .await
        .is_ok()
    {
        let _ = timeout(WRITE_TIMEOUT, stream.shutdown()).await;
    }
}

/// Reads and ignores each frame of a control stream until the stream ends or fails.
async fn read_until_end<R: tokio::io::AsyncRead + Unpin + ?Sized>(reader: &mut R) {
    while frame::read_frame(reader).await.is_ok() {}
}

/// Closes each stream that an agent opens, until the connection fails.
async fn refuse_streams<C: Connection>(conn: &C) {
    while let Ok(stream) = conn.accept().await {
        drop(stream);
    }
}

/// Sends an `agents` frame at once, and again on each change of the list.
async fn send_agents<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut list: watch::Receiver<Vec<AgentId>>,
) {
    loop {
        let agents = list.borrow_and_update().clone();
        // This write has no time limit: a slow relay client slows only its own task.
        if frame::write_frame(writer, &Frame::Agents { agents }.encode())
            .await
            .is_err()
        {
            return;
        }
        if list.changed().await.is_err() {
            return;
        }
    }
}

/// Copies bytes in both directions until one side closes or fails, or a token
/// is cancelled. Then it closes both sides.
async fn copy_both(
    a: Box<dyn Duplex>,
    b: Box<dyn Duplex>,
    a_closed: CancellationToken,
    b_closed: CancellationToken,
) {
    let (a_read, mut a_write) = tokio::io::split(a);
    let (b_read, mut b_write) = tokio::io::split(b);
    let mut a_read = BufReader::with_capacity(COPY_BUFFER, a_read);
    let mut b_read = BufReader::with_capacity(COPY_BUFFER, b_read);
    tokio::select! {
        _ = tokio::io::copy_buf(&mut a_read, &mut b_write) => {}
        _ = tokio::io::copy_buf(&mut b_read, &mut a_write) => {}
        _ = a_closed.cancelled() => {}
        _ = b_closed.cancelled() => {}
    }
    let _ = timeout(WRITE_TIMEOUT, a_write.shutdown()).await;
    let _ = timeout(WRITE_TIMEOUT, b_write.shutdown()).await;
}
