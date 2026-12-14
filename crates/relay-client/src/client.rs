//! The relay client for one instance of a relay service (sections 6.5 and 6.7).

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ductkit_relay_proto::frame::{Frame, Hello, Role, read_frame, write_frame};
use ductkit_relay_proto::{
    AgentId, ChannelKey, Connection, Duplex, Relay, RelayError, Token, Transport,
};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// The first wait before the client connects again.
const FIRST_WAIT: Duration = Duration::from_secs(1);
/// The longest wait before the client connects again.
const MAX_WAIT: Duration = Duration::from_secs(60);
/// The longest time that the client waits for the answer to its hello.
const WELCOME_TIME: Duration = Duration::from_secs(30);
/// The longest time that `open` waits for a stream and the answer of the relay.
const OPEN_TIME: Duration = Duration::from_secs(10);

/// A client of one relay service instance, for one token.
///
/// A background task keeps one connection to the relay. It reads the list of the
/// agents of the project from the control stream. When the connection is lost or the
/// relay refuses the client, the list becomes empty, and the task connects again with
/// backoff. Dropping the client stops the task and closes its connection.
///
/// The token does not change during the life of the client. To use a new token or
/// new settings, drop the client and make a new one. A host can keep the client in
/// its own `Relay` implementation and call [`agents`](Self::agents),
/// [`open`](Self::open) and [`channel_key`](Self::channel_key). The client also
/// implements `Relay` itself.
pub struct RelayClient<T: Transport> {
    shared: Arc<Shared<T>>,
    task: JoinHandle<()>,
    key: ChannelKey,
}

/// The state that the client and its task share.
struct Shared<T: Transport> {
    /// The agents that the relay lists now.
    agents: watch::Sender<Vec<AgentId>>,
    /// The connection after a welcome, until it is lost.
    connection: Mutex<Option<Current<T::Connection>>>,
    /// True after the client is dropped. Then the list stays empty.
    closed: AtomicBool,
}

/// The current connection, and the signal that tells its task to close it.
struct Current<C> {
    connection: Arc<C>,
    close: Arc<Notify>,
}

impl<C> Clone for Current<C> {
    fn clone(&self) -> Self {
        Current {
            connection: self.connection.clone(),
            close: self.close.clone(),
        }
    }
}

impl<T: Transport> Shared<T> {
    fn connection(&self) -> Option<Current<T::Connection>> {
        self.connection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_connection(&self, connection: Option<Current<T::Connection>>) {
        *self.connection.lock().unwrap_or_else(|e| e.into_inner()) = connection;
    }

    /// Sets the list, unless the client is dropped.
    ///
    /// The check is in the closure, which runs under the lock of the list. So a list
    /// from the task cannot replace the empty list of `close`, also when the task runs
    /// on a different thread at the time of the drop.
    fn set_agents(&self, agents: Vec<AgentId>) {
        self.agents.send_if_modified(|list| {
            if self.closed.load(Ordering::SeqCst) {
                return false;
            }
            *list = agents;
            true
        });
    }

    /// Empties the list for good. The client calls this when it is dropped.
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.disconnected();
    }

    /// Forgets the connection and empties the list.
    fn disconnected(&self) {
        self.set_connection(None);
        self.agents.send_if_modified(|list| {
            let changed = !list.is_empty();
            list.clear();
            changed
        });
    }
}

impl<T: Transport> RelayClient<T> {
    /// Makes the client and starts its task. The task connects with `transport`, and
    /// authenticates with the token ID and the engine auth key of `token`.
    ///
    /// The engine uses the channel key of `token` for the secure channel to the agents.
    /// The client keeps no other part of the token.
    ///
    /// # Panics
    ///
    /// This spawns a task, so call it in a tokio runtime.
    pub fn new(transport: T, token: &Token) -> Self {
        let shared = Arc::new(Shared {
            agents: watch::Sender::new(Vec::new()),
            connection: Mutex::new(None),
            closed: AtomicBool::new(false),
        });
        let hello = Hello {
            role: Role::Engine,
            token_id: token.id().to_string(),
            auth_key: token.engine_auth_key().to_hex(),
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "not in the supervision tree yet (docs/2026-12-14-supervisor-design.md, section 2)"
        )]
        let task = tokio::spawn(keep_connection(transport, hello, shared.clone()));
        RelayClient {
            shared,
            task,
            key: token.channel_key(),
        }
    }

    /// Returns a receiver of the list of the agents that the relay lists now.
    /// The list is empty while the client has no connection.
    pub async fn agents(&self) -> watch::Receiver<Vec<AgentId>> {
        self.shared.agents.subscribe()
    }

    /// Opens a stream to `agent` through the relay.
    ///
    /// It fails with `RelayError::NotConnected` if the client has no connection, or if
    /// the relay refuses the stream. It fails if the relay does not answer in 10 seconds.
    pub async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError> {
        let Some(current) = self.shared.connection() else {
            return Err(RelayError::NotConnected(agent.clone()));
        };
        match timeout(OPEN_TIME, open_stream(&current, agent)).await {
            Ok(result) => result,
            Err(_) => Err(RelayError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "the relay does not answer the open frame in 10 seconds",
            ))),
        }
    }

    /// Returns the channel key of the token, for the secure channel to the agents.
    pub fn channel_key(&self) -> ChannelKey {
        self.key.clone()
    }
}

impl<T: Transport> Drop for RelayClient<T> {
    fn drop(&mut self) {
        self.task.abort();
        // A receiver of the list that the host keeps sees no agents of this client.
        self.shared.close();
    }
}

#[async_trait]
impl<T: Transport> Relay for RelayClient<T> {
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>> {
        RelayClient::agents(self).await
    }

    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError> {
        RelayClient::open(self, agent).await
    }

    fn channel_key(&self) -> ChannelKey {
        RelayClient::channel_key(self)
    }
}

/// Opens a stream, sends the `open` frame, and reads the answer of the relay.
///
/// If the answer is larger than 1 MiB, this tells the task to close the connection
/// (section 6.7).
async fn open_stream<C: Connection>(
    current: &Current<C>,
    agent: &AgentId,
) -> Result<Box<dyn Duplex>, RelayError> {
    let mut stream = current.connection.open().await?;
    let open = Frame::Open {
        agent_id: agent.clone(),
    };
    write_frame(&mut stream, &open.encode()).await?;
    let body = match read_frame(&mut stream).await {
        Ok(body) => body,
        // `read_frame` gives `InvalidData` only for a frame that is larger than 1 MiB.
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            tracing::warn!("the relay answers an open frame with a frame larger than 1 MiB");
            current.close.notify_one();
            return Err(error.into());
        }
        Err(error) => return Err(error.into()),
    };
    let answer =
        Frame::decode(&body).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    match answer {
        Frame::Ok => Ok(Box::new(stream)),
        Frame::Refused { reason } => {
            tracing::debug!(%agent, ?reason, "the relay refuses the stream");
            Err(RelayError::NotConnected(agent.clone()))
        }
        other => Err(RelayError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the relay answers the open frame with {other:?}"),
        ))),
    }
}

/// Keeps one connection to the relay. It connects again with backoff when the
/// connection is lost or the relay refuses the client.
async fn keep_connection<T: Transport>(transport: T, hello: Hello, shared: Arc<Shared<T>>) {
    let mut wait = FIRST_WAIT;
    loop {
        match run_connection(&transport, &hello, &shared).await {
            Ok(Ended::AfterWelcome(error)) => {
                tracing::warn!(%error, "the connection to the relay is lost");
                wait = FIRST_WAIT;
            }
            Ok(Ended::Refused(frame)) => {
                tracing::error!(answer = ?frame, "the relay refuses the client");
            }
            Err(error) => {
                tracing::warn!(%error, "the client cannot connect to the relay");
            }
        }
        shared.disconnected();
        tokio::time::sleep(with_random_part(wait)).await;
        wait = (wait * 2).min(MAX_WAIT);
    }
}

/// Returns `wait` less a random part of at most 20%.
fn with_random_part(wait: Duration) -> Duration {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).expect("the operating system gives random bytes");
    let fraction = f64::from(u32::from_be_bytes(bytes)) / f64::from(u32::MAX);
    wait.mul_f64(1.0 - 0.2 * fraction)
}

/// How a connection to the relay ended.
enum Ended {
    /// The relay did not welcome the client. The frame is the relay's answer.
    Refused(Frame),
    /// The relay welcomed the client, and later the connection failed.
    AfterWelcome(io::Error),
}

/// Connects to the relay, sends the hello, and reads the control stream until the
/// connection fails.
async fn run_connection<T: Transport>(
    transport: &T,
    hello: &Hello,
    shared: &Shared<T>,
) -> io::Result<Ended> {
    let connection = Arc::new(transport.connect().await?);
    let mut control = connection.open().await?;
    write_frame(&mut control, &hello.encode()).await?;
    let body = timeout(WELCOME_TIME, read_frame(&mut control))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "the relay does not answer the hello",
            )
        })??;
    let frame =
        Frame::decode(&body).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if !matches!(frame, Frame::Welcome { .. }) {
        return Ok(Ended::Refused(frame));
    }
    tracing::info!("the relay welcomes the client");
    let close = Arc::new(Notify::new());
    shared.set_connection(Some(Current {
        connection: connection.clone(),
        close: close.clone(),
    }));

    loop {
        let read = tokio::select! {
            read = read_frame(&mut control) => read,
            _ = close.notified() => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the relay sent a frame larger than 1 MiB on a stream",
            )),
        };
        let body = match read {
            Ok(body) => body,
            Err(error) => return Ok(Ended::AfterWelcome(error)),
        };
        match Frame::decode(&body) {
            Ok(Frame::Agents { agents }) => {
                shared.set_agents(agents);
            }
            Ok(frame) => {
                tracing::debug!(?frame, "the client ignores a frame on the control stream")
            }
            Err(error) => {
                tracing::debug!(%error, "the client ignores a frame that it cannot read")
            }
        }
    }
}
