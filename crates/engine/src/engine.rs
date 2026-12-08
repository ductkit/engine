use std::sync::Arc;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    AgentId, ConfigProvider, ConnectError, Event, Observer, Relay, RelayExt, RelaySession,
    SecretStore,
};

/// The sync engine.
pub struct Engine {
    config: Arc<dyn ConfigProvider>,
    secrets: Arc<dyn SecretStore>,
    observer: Arc<dyn Observer>,
    relay: Arc<dyn Relay>,
}

impl Engine {
    /// Makes an engine from its config provider, secret store, observer and relay.
    pub fn new(
        config: Arc<dyn ConfigProvider>,
        secrets: Arc<dyn SecretStore>,
        observer: Arc<dyn Observer>,
        relay: Arc<dyn Relay>,
    ) -> Self {
        Self {
            config,
            secrets,
            observer,
            relay,
        }
    }

    /// Runs the engine until `cancel` is cancelled.
    ///
    /// The engine sends [`Event::Started`] to the observer, waits for the cancellation, then
    /// sends [`Event::Stopped`]. It does no other work yet.
    pub async fn start(&self, cancel: CancellationToken) {
        let _ = (&self.config, &self.secrets);
        self.observer.observe(Event::Started).await;
        cancel.cancelled().await;
        self.observer.observe(Event::Stopped).await;
    }

    /// Opens a Postgres session through the relay, and returns its client and its agent.
    ///
    /// The engine spawns the connection of the session. It sends
    /// [`Event::RelaySessionOpened`] or [`Event::RelayConnectFailed`] to the observer. When
    /// the connection ends, it sends [`Event::RelaySessionClosed`].
    pub async fn connect_database(
        &self,
        config: &tokio_postgres::Config,
    ) -> Result<(tokio_postgres::Client, AgentId), ConnectError> {
        let session = match self.relay.connect(config).await {
            Ok(session) => session,
            Err(error) => {
                let event = Event::RelayConnectFailed {
                    error: error.to_string(),
                };
                self.observer.observe(event).await;
                return Err(error);
            }
        };
        let start = Instant::now();
        let RelaySession {
            client,
            connection,
            agent,
            stats,
        } = session;
        self.observer
            .observe(Event::RelaySessionOpened {
                agent: agent.clone(),
            })
            .await;

        let observer = self.observer.clone();
        let closed_agent = agent.clone();
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(agent = %closed_agent, %error, "the relay session failed");
            }
            let event = Event::RelaySessionClosed {
                agent: closed_agent,
                bytes_sent: stats.bytes_sent(),
                bytes_received: stats.bytes_received(),
                duration: start.elapsed(),
            };
            observer.observe(event).await;
        });
        Ok((client, agent))
    }
}
