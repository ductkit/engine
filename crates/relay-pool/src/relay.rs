//! The code that connects to Postgres through a [`Relay`] (section 9 of
//! `docs/2026-12-07-relay-design.md`).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ductkit_relay_proto::{
    AgentId, ChannelKey, Duplex, Relay, RelayError, SecureStream, SessionStats,
};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use rand::seq::SliceRandom;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_postgres::NoTls;
use tokio_postgres::config::{ChannelBinding, SslMode};
use tokio_postgres::error::SqlState;
use tokio_postgres::tls::NoTlsStream;

use crate::{PoolConfig, RelayPool, SessionConfig};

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
    /// The handshake of the secure channel failed.
    ///
    /// From `connect`: the handshake failed for at least one agent, and no agent with the
    /// right key was full or could not reach Postgres. A wrong `channel_key` is the usual
    /// cause, but an agent that stops or is busy closes the stream in the same way, and
    /// the message says so. The message also tells the number of failed handshakes and
    /// the last other error, if there is one.
    /// From `cancel`: the handshake with the agent of the session failed.
    #[error("the secure channel failed: {0}")]
    Channel(String),
    /// The relay failed.
    #[error(transparent)]
    Relay(#[from] RelayError),
    /// Postgres or the agent refused the session.
    #[error(transparent)]
    Postgres(#[from] tokio_postgres::Error),
}

/// The engine calls only this trait. Each `Relay` gets it automatically.
#[async_trait]
pub trait RelayExt: Relay {
    /// Picks an agent, opens a stream, does the secure channel, and logs in to Postgres.
    async fn connect(&self, config: &SessionConfig) -> Result<RelaySession, ConnectError>;

    /// Cancels the query that runs on a session.
    async fn cancel(
        &self,
        agent: &AgentId,
        token: tokio_postgres::CancelToken,
    ) -> Result<(), ConnectError>;

    /// Makes a pool of Postgres sessions through this relay.
    ///
    /// `config` holds the session config, the emitter of the events and the settings of the
    /// pool. The pool calls [`RelayExt::connect`] for each new session. It opens a new
    /// session when an agent or the relay stops, and when the session config changes.
    ///
    /// The engine makes a new pool at each start of its child `stack`, and closes it with
    /// [`RelayPool::close_and_wait`]. Call this function in a Tokio runtime, because the pool
    /// spawns its tasks there.
    fn make_pool(self: Arc<Self>, config: PoolConfig) -> RelayPool;
}

/// A sized `Relay` around a relay that can be a `dyn Relay`. The pool keeps it as an
/// `Arc<dyn Relay>`.
struct Shared<R: ?Sized>(Arc<R>);

#[async_trait]
impl<R: Relay + ?Sized> Relay for Shared<R> {
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>> {
        self.0.agents().await
    }

    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError> {
        self.0.open(agent).await
    }

    fn channel_key(&self) -> ChannelKey {
        self.0.channel_key()
    }
}

#[async_trait]
impl<R: Relay + ?Sized> RelayExt for R {
    async fn connect(&self, config: &SessionConfig) -> Result<RelaySession, ConnectError> {
        let key = self.channel_key();
        let mut agents = self.agents().await.borrow().clone();
        if agents.is_empty() {
            return Err(ConnectError::NoAgents);
        }
        agents.shuffle(&mut rand::rng());
        let config = login_config(config);

        // The last error of each kind. The error of `connect` is the first that is set of:
        // a full agent (the agents with the right key are full), an agent that cannot
        // reach Postgres (it has the right key too), a failed handshake (a wrong key is
        // a fault of the config), and any other error.
        let mut last_full: Option<ConnectError> = None;
        let mut last_unreachable: Option<ConnectError> = None;
        let mut last_channel_error: Option<String> = None;
        let mut channel_failures = 0usize;
        let mut last_error: Option<ConnectError> = None;
        let total = agents.len();

        // The agents start one after the other. The next agent starts when an agent
        // fails, or when no agent started in the last `AGENT_START_INTERVAL`. So an agent
        // that does not answer costs that interval, not its time limit. The first session
        // wins, and the drop of the other attempts closes their streams.
        let (config, key) = (&config, &key);
        let attempt = |agent: AgentId| async move {
            let result = timeout(AGENT_TIME_LIMIT, try_agent(self, config, key, &agent)).await;
            (agent, result)
        };
        let mut waiting = agents.into_iter();
        let mut running = FuturesUnordered::new();
        let mut next_start = Instant::now();
        loop {
            if running.is_empty() {
                match waiting.next() {
                    Some(agent) => {
                        running.push(attempt(agent));
                        next_start = Instant::now() + AGENT_START_INTERVAL;
                    }
                    None => break,
                }
            }
            let (agent, result) = tokio::select! {
                biased;
                Some(finished) = running.next() => finished,
                _ = sleep_until(next_start), if waiting.len() > 0 => {
                    if let Some(agent) = waiting.next() {
                        tracing::debug!(%agent, "an agent is slow: the next agent starts");
                        running.push(attempt(agent));
                        next_start = Instant::now() + AGENT_START_INTERVAL;
                    }
                    continue;
                }
            };
            match result {
                Ok(Ok(session)) => return Ok(session),
                Ok(Err(Attempt::Fatal(error))) => return Err(ConnectError::Postgres(error)),
                Ok(Err(Attempt::Full(error))) => {
                    tracing::debug!(%agent, "the agent is full");
                    last_full = Some(ConnectError::Postgres(error));
                }
                Ok(Err(Attempt::Unreachable(error))) => {
                    tracing::debug!(%agent, %error, "the agent cannot reach Postgres");
                    last_unreachable = Some(ConnectError::Postgres(error));
                }
                Ok(Err(Attempt::Next(error))) => {
                    tracing::debug!(%agent, %error, "the agent did not accept the session");
                    last_error = Some(error);
                }
                Ok(Err(Attempt::Channel(error))) => {
                    tracing::debug!(%agent, %error, "the secure channel to the agent failed");
                    last_channel_error = Some(channel_error_text(&error));
                    channel_failures += 1;
                }
                Err(_) => {
                    tracing::debug!(%agent, "the agent did not answer in time");
                    last_error = Some(timed_out().into());
                }
            }
            // This agent failed, so the next agent starts at once.
            if let Some(agent) = waiting.next() {
                running.push(attempt(agent));
                next_start = Instant::now() + AGENT_START_INTERVAL;
            }
        }
        if let Some(error) = last_full.or(last_unreachable) {
            return Err(error);
        }
        Err(match (last_channel_error, last_error) {
            // During a rotation, the agents with the right key can be down. So the
            // message also tells the count and the other error.
            (Some(error), other) => ConnectError::Channel(match other {
                Some(other) => format!(
                    "{error} (the handshake failed for {channel_failures} of {total} agents; the last other error: {other})"
                ),
                None => format!(
                    "{error} (the handshake failed for {channel_failures} of {total} agents)"
                ),
            }),
            (None, Some(error)) => error,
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
                .map_err(|error| ConnectError::Channel(channel_error_text(&error)))?;
            token.cancel_query_raw(stream, NoTls).await?;
            Ok(())
        };
        match timeout(AGENT_TIME_LIMIT, cancel).await {
            Ok(result) => result,
            Err(_) => Err(timed_out().into()),
        }
    }

    fn make_pool(self: Arc<Self>, config: PoolConfig) -> RelayPool {
        RelayPool::new(Arc::new(Shared(self)), config)
    }
}

/// `connect` starts the next agent when no agent started in this time, and no agent gave a
/// session.
const AGENT_START_INTERVAL: Duration = Duration::from_millis(500);

/// The time limit for one agent: to open the stream, do the handshake and log in.
pub(crate) const AGENT_TIME_LIMIT: Duration = Duration::from_secs(10);

/// The user name that the engine sends, because `tokio-postgres` needs one. The agent
/// ignores it and logs in with its own user.
const DEFAULT_USER: &str = "ductkit";

/// Why one agent did not give a session.
enum Attempt {
    /// A different agent can give a session.
    Next(ConnectError),
    /// The agent is full (SQLSTATE `53300`). A different agent can give a session.
    Full(tokio_postgres::Error),
    /// The agent cannot reach Postgres (SQLSTATE `08001` or `08006`). A different agent
    /// can have a good network path.
    Unreachable(tokio_postgres::Error),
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
        Err(error) if is_full(&error) => Err(Attempt::Full(error)),
        Err(error) if is_unreachable(&error) => Err(Attempt::Unreachable(error)),
        Err(error) if another_agent_can_help(&error) => Err(Attempt::Next(error.into())),
        Err(error) => Err(Attempt::Fatal(error)),
    }
}

/// Returns the text for a handshake that failed.
///
/// An agent with a different key cannot answer the handshake, so it closes the stream.
/// The stream closes in the same way when the agent stops, when the agent has too many
/// streams that are not yet sessions, and when the connection to the relay fails. The
/// engine cannot tell these causes apart, so the text names them.
fn channel_error_text(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::UnexpectedEof
        | ErrorKind::BrokenPipe
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted => "the stream closed during the handshake: \
             a wrong key, or an agent that stops or is busy"
            .to_string(),
        _ => error.to_string(),
    }
}

/// Returns true if the login failed because the agent is full.
fn is_full(error: &tokio_postgres::Error) -> bool {
    error
        .as_db_error()
        .is_some_and(|db_error| *db_error.code() == SqlState::TOO_MANY_CONNECTIONS)
}

/// Returns true if the login failed because the agent cannot reach Postgres.
///
/// The agent sends `08001` when it cannot connect to Postgres (a TLS fault included), and
/// `08006` when its connection to Postgres fails during the login.
fn is_unreachable(error: &tokio_postgres::Error) -> bool {
    error.as_db_error().is_some_and(|db_error| {
        *db_error.code() == SqlState::SQLCLIENT_UNABLE_TO_ESTABLISH_SQLCONNECTION
            || *db_error.code() == SqlState::CONNECTION_FAILURE
    })
}

/// Returns true if the login failed because the stream failed.
fn another_agent_can_help(error: &tokio_postgres::Error) -> bool {
    if error.as_db_error().is_some() {
        return false;
    }
    error.is_closed()
        || std::error::Error::source(error).is_some_and(|source| source.is::<std::io::Error>())
}

/// Returns the `tokio-postgres` config for the login through the secure channel.
///
/// The agent does the real login, with its own user and password, so the config has a
/// fixed user, because `tokio-postgres` needs one. The stream is already encrypted, so the
/// config does not ask for TLS.
fn login_config(config: &SessionConfig) -> tokio_postgres::Config {
    let mut login = tokio_postgres::Config::new();
    login.dbname(config.database());
    if let Some(name) = config.application_name() {
        login.application_name(name);
    }
    if let Some(options) = config.options() {
        login.options(&options);
    }
    login.user(DEFAULT_USER);
    login.ssl_mode(SslMode::Disable);
    // Channel binding needs TLS. The agent does the login, so the engine turns it off.
    login.channel_binding(ChannelBinding::Disable);
    login
}

fn timed_out() -> RelayError {
    RelayError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "the agent did not answer in 10 seconds",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The secure channel replaces TLS, and the agent does the real login. So the login asks
    /// for no TLS and no channel binding, and has the fixed user.
    #[test]
    fn the_login_config_asks_for_no_tls_and_has_the_fixed_user() {
        let config = SessionConfig::new("app").unwrap();
        let login = login_config(&config);
        assert_eq!(login.get_ssl_mode(), SslMode::Disable);
        assert_eq!(login.get_channel_binding(), ChannelBinding::Disable);
        assert_eq!(login.get_user(), Some(DEFAULT_USER));
        assert_eq!(login.get_dbname(), Some("app"));
    }
}
