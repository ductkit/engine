//! The agent: its connections to the relay and its limits (sections 6.1, 8.1 and 8.4 of the design).

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ductkit_relay_proto::frame::{Frame, Hello, Role, read_frame, write_frame};
use ductkit_relay_proto::{AgentId, ChannelKey, Connection, Transport};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::AgentConfig;
use crate::session;
use crate::tls::TlsConfigs;

/// The first wait before the agent connects again.
const FIRST_WAIT: Duration = Duration::from_secs(1);
/// The longest wait before the agent connects again.
const MAX_WAIT: Duration = Duration::from_secs(60);
/// The longest time that the agent waits for the answer to its hello.
const WELCOME_TIME: Duration = Duration::from_secs(30);
/// The largest number of streams that are not yet sessions, for the agent process.
pub(crate) const MAX_PENDING_STREAMS: usize = 32;

/// The agent. It keeps connections to a relay and connects each stream to Postgres.
pub struct Agent<T: Transport> {
    transport: Arc<T>,
    shared: Arc<Shared>,
}

/// The state that all connections of one agent share.
pub(crate) struct Shared {
    pub(crate) config: AgentConfig,
    pub(crate) channel_key: ChannelKey,
    pub(crate) tls: TlsConfigs,
    /// One permit for each session that can start.
    pub(crate) sessions: Arc<Semaphore>,
    /// One permit for each stream that is not yet a session.
    pub(crate) pending: Arc<Semaphore>,
    /// The map from the agent's cancel keys to the server's cancel keys (section 8.5).
    pub(crate) cancel_keys: Mutex<HashMap<[u8; 8], session::ServerKey>>,
}

impl<T: Transport> Agent<T> {
    /// Makes an agent. It does not connect until [`Agent::start`].
    pub fn new(config: AgentConfig, transport: T) -> Self {
        let tls = TlsConfigs::new(&config.postgres);
        let shared = Shared {
            channel_key: config.token.channel_key(),
            // A semaphore has a largest number of permits. A larger limit is the same as no limit.
            sessions: Arc::new(Semaphore::new(
                config.rules.max_sessions.min(Semaphore::MAX_PERMITS),
            )),
            pending: Arc::new(Semaphore::new(MAX_PENDING_STREAMS)),
            cancel_keys: Mutex::new(HashMap::new()),
            tls,
            config,
        };
        Agent {
            transport: Arc::new(transport),
            shared: Arc::new(shared),
        }
    }

    /// Runs the agent. The future has no result and no end.
    ///
    /// To stop the agent, drop the future. This closes the connections to the
    /// relay and to Postgres.
    pub async fn start(&self) {
        let mut connections = JoinSet::new();
        for _ in 0..self.shared.config.connections.max(1) {
            #[expect(
                clippy::disallowed_methods,
                reason = "not in the supervision tree yet: this crate runs in a separate process"
            )]
            connections.spawn(keep_connection(self.transport.clone(), self.shared.clone()));
        }
        while connections.join_next().await.is_some() {}
        std::future::pending::<()>().await;
    }
}

/// Keeps one connection to the relay. It connects again with backoff when the connection is lost.
async fn keep_connection<T: Transport>(transport: Arc<T>, shared: Arc<Shared>) {
    let mut wait = FIRST_WAIT;
    loop {
        match run_connection(&*transport, &shared).await {
            Ok(Ended::AfterWelcome(error)) => {
                tracing::warn!(%error, "the connection to the relay is lost");
                wait = FIRST_WAIT;
            }
            Ok(Ended::Refused(frame)) => {
                tracing::error!(answer = ?frame, "the relay refuses the agent");
            }
            Err(error) => {
                tracing::warn!(%error, "the agent cannot connect to the relay");
            }
        }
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
    /// The relay did not welcome the agent. The frame is the relay's answer.
    Refused(Frame),
    /// The relay welcomed the agent, and later the connection failed.
    AfterWelcome(io::Error),
}

/// Connects to the relay, sends the hello, and serves streams until the connection fails.
async fn run_connection<T: Transport>(transport: &T, shared: &Arc<Shared>) -> io::Result<Ended> {
    let connection = transport.connect().await?;
    let mut control = connection.open().await?;
    let hello = Hello {
        role: Role::Agent,
        token_id: shared.config.token.id().to_string(),
        auth_key: shared.config.token.agent_auth_key().to_hex(),
    };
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
    let agent_id = match frame {
        Frame::Welcome {
            agent_id: Some(agent_id),
        } => agent_id,
        other => return Ok(Ended::Refused(other)),
    };
    tracing::info!(agent = %agent_id, "the relay welcomes the agent");

    let read_control = async {
        loop {
            let body = match read_frame(&mut control).await {
                Ok(body) => body,
                Err(error) => return error,
            };
            match Frame::decode(&body) {
                Ok(frame) => {
                    tracing::debug!(?frame, "the agent ignores a frame on the control stream")
                }
                Err(error) => {
                    tracing::debug!(%error, "the agent ignores a frame that it cannot read")
                }
            }
        }
    };
    let accept_streams = accept_streams(&connection, shared, &agent_id);
    let error: io::Error = tokio::select! {
        error = read_control => error,
        error = accept_streams => error,
    };
    Ok(Ended::AfterWelcome(error))
}

/// Accepts each stream that the relay opens, and handles it in its own task.
///
/// Returns the error when the connection fails. Then the tasks stop.
async fn accept_streams<C: Connection>(
    connection: &C,
    shared: &Arc<Shared>,
    agent_id: &AgentId,
) -> io::Error {
    let mut tasks = JoinSet::new();
    loop {
        let stream = match connection.accept().await {
            Ok(stream) => stream,
            Err(error) => return error,
        };
        while tasks.try_join_next().is_some() {}
        let Ok(permit) = shared.pending.clone().try_acquire_owned() else {
            tracing::warn!(
                "the agent closes a stream, because it has 32 streams that are not yet sessions"
            );
            continue;
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "not in the supervision tree yet: this crate runs in a separate process"
        )]
        tasks.spawn(session::handle_stream(
            shared.clone(),
            agent_id.clone(),
            Box::new(stream),
            permit,
        ));
    }
}
