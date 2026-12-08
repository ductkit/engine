//! The relay host trait and the code that connects to Postgres through it (sections 4 and 9
//! of `docs/2026-12-07-relay-design.md`).

use std::time::Duration;

use async_trait::async_trait;
use ductkit_relay_proto::{AgentId, ChannelKey, Duplex, SecureStream, SessionStats};
use rand::seq::SliceRandom;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_postgres::NoTls;
use tokio_postgres::config::{ChannelBinding, SslMode};
use tokio_postgres::error::SqlState;
use tokio_postgres::tls::NoTlsStream;

/// An error from a [`Relay`].
#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    /// The agent is not connected.
    #[error("agent {0:?} is not connected")]
    NotConnected(AgentId),
    /// An I/O error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// A Postgres session through the relay.
pub struct RelaySession {
    /// The `tokio-postgres` client of the session.
    pub client: tokio_postgres::Client,
    /// The caller spawns this, as for each `tokio-postgres` connection.
    pub connection: tokio_postgres::Connection<SecureStream, NoTlsStream>,
    /// The agent that serves the session. A cancel goes to this agent.
    pub agent: AgentId,
    /// The bytes that the session sent and received. The secure channel counts them.
    pub stats: SessionStats,
}

/// An error from [`RelayExt::connect`] or [`RelayExt::cancel`].
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// No agent is connected.
    #[error("no agent is connected")]
    NoAgents,
    /// The handshake of the secure channel failed for each agent.
    #[error("the secure channel failed: {0}")]
    Channel(String),
    /// The relay failed.
    #[error(transparent)]
    Relay(#[from] RelayError),
    /// Postgres or the agent refused the session.
    #[error(transparent)]
    Postgres(#[from] tokio_postgres::Error),
}

/// The host implements this trait. It gives the engine its agents.
#[async_trait]
pub trait Relay: Send + Sync + 'static {
    /// Returns a receiver that holds the agents that are connected now.
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>>;

    /// Opens one new byte stream to an agent. The stream is not encrypted yet.
    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError>;

    /// Returns the current key of the secure channel.
    fn channel_key(&self) -> ChannelKey;
}

/// The engine calls only this trait. Each `Relay` gets it automatically.
#[async_trait]
pub trait RelayExt: Relay {
    /// Picks an agent, opens a stream, does the secure channel, and logs in to Postgres.
    async fn connect(&self, config: &tokio_postgres::Config) -> Result<RelaySession, ConnectError>;

    /// Cancels the query that runs on a session.
    async fn cancel(
        &self,
        agent: &AgentId,
        token: tokio_postgres::CancelToken,
    ) -> Result<(), ConnectError>;
}

#[async_trait]
impl<R: Relay + ?Sized> RelayExt for R {
    async fn connect(&self, config: &tokio_postgres::Config) -> Result<RelaySession, ConnectError> {
        let key = self.channel_key();
        let mut agents = self.agents().await.borrow().clone();
        if agents.is_empty() {
            return Err(ConnectError::NoAgents);
        }
        agents.shuffle(&mut rand::rng());
        let config = login_config(config);

        // The last error that is not a handshake failure, and the last handshake failure.
        let mut last_error: Option<ConnectError> = None;
        let mut last_channel_error: Option<String> = None;
        for agent in agents {
            let attempt = timeout(AGENT_TIME_LIMIT, try_agent(self, &config, &key, &agent));
            match attempt.await {
                Ok(Ok(session)) => return Ok(session),
                Ok(Err(Attempt::Fatal(error))) => return Err(ConnectError::Postgres(error)),
                Ok(Err(Attempt::Next(error))) => {
                    tracing::debug!(%agent, %error, "the agent did not accept the session");
                    last_error = Some(error);
                }
                Ok(Err(Attempt::Channel(error))) => {
                    tracing::debug!(%agent, %error, "the secure channel to the agent failed");
                    last_channel_error = Some(error.to_string());
                }
                Err(_) => {
                    tracing::debug!(%agent, "the agent did not answer in time");
                    last_error = Some(timed_out().into());
                }
            }
        }
        Err(match (last_error, last_channel_error) {
            (Some(error), _) => error,
            (None, Some(error)) => ConnectError::Channel(error),
            (None, None) => unreachable!("the list of agents is not empty"),
        })
    }

    async fn cancel(
        &self,
        agent: &AgentId,
        token: tokio_postgres::CancelToken,
    ) -> Result<(), ConnectError> {
        let key = self.channel_key();
        let cancel = async {
            let stream = self.open(agent).await?;
            let stream = SecureStream::connect(stream, &key, agent)
                .await
                .map_err(|error| ConnectError::Channel(error.to_string()))?;
            token.cancel_query_raw(stream, NoTls).await?;
            Ok(())
        };
        match timeout(AGENT_TIME_LIMIT, cancel).await {
            Ok(result) => result,
            Err(_) => Err(timed_out().into()),
        }
    }
}

/// The time limit for one agent: to open the stream, do the handshake and log in.
const AGENT_TIME_LIMIT: Duration = Duration::from_secs(10);

/// The user name that the engine sends when the config has none. The agent ignores it.
const DEFAULT_USER: &str = "ductkit";

/// Why one agent did not give a session.
enum Attempt {
    /// A different agent can give a session.
    Next(ConnectError),
    /// The handshake of the secure channel failed.
    Channel(std::io::Error),
    /// A different agent gives the same error.
    Fatal(tokio_postgres::Error),
}

/// Opens a stream to one agent, does the handshake and logs in to Postgres.
async fn try_agent<R: Relay + ?Sized>(
    relay: &R,
    config: &tokio_postgres::Config,
    key: &ChannelKey,
    agent: &AgentId,
) -> Result<RelaySession, Attempt> {
    let stream = relay
        .open(agent)
        .await
        .map_err(|error| Attempt::Next(error.into()))?;
    let stream = SecureStream::connect(stream, key, agent)
        .await
        .map_err(Attempt::Channel)?;
    let stats = stream.stats();
    match config.connect_raw(stream, NoTls).await {
        Ok((client, connection)) => Ok(RelaySession {
            client,
            connection,
            agent: agent.clone(),
            stats,
        }),
        Err(error) if another_agent_can_help(&error) => Err(Attempt::Next(error.into())),
        Err(error) => Err(Attempt::Fatal(error)),
    }
}

/// Returns true if the login failed because the agent is full, or because the stream failed.
fn another_agent_can_help(error: &tokio_postgres::Error) -> bool {
    if let Some(db_error) = error.as_db_error() {
        return *db_error.code() == SqlState::TOO_MANY_CONNECTIONS;
    }
    error.is_closed()
        || std::error::Error::source(error).is_some_and(|source| source.is::<std::io::Error>())
}

/// Returns the config for the login through the secure channel.
///
/// The stream is already encrypted, so the copy does not ask for TLS. If the config has no
/// user, the copy has a fixed user, because `tokio-postgres` needs one.
fn login_config(config: &tokio_postgres::Config) -> tokio_postgres::Config {
    let mut config = config.clone();
    config.ssl_mode(SslMode::Disable);
    // Channel binding needs TLS. The agent does the login, so the engine turns it off.
    config.channel_binding(ChannelBinding::Disable);
    if config.get_user().is_none() {
        config.user(DEFAULT_USER);
    }
    config
}

fn timed_out() -> RelayError {
    RelayError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "the agent did not answer in 10 seconds",
    ))
}
