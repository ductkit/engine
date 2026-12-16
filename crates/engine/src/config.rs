use ductkit_relay_pool::SessionConfig;
use ductkit_stripe_client::ClientConfig;
use tokio::sync::watch;

/// The configuration of the engine.
///
/// The engine follows each change. The relay pool uses `postgres` for its new sessions, and
/// closes its idle sessions with an old value. The Stripe client applies a new `stripe` if it
/// is valid, and keeps the old one if not (`ClientEvent::ConfigRejected`). A `stripe` that is
/// not valid at a start of the child `stack`, also at a restart, stops the engine.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Config {
    /// The configuration of the Stripe client.
    pub stripe: ClientConfig,
    /// The Postgres settings of the sessions through the relay: the database, the
    /// application name and the run-time parameters. The agent adds the host, the port, the
    /// user, the password and the TLS settings, and its rules decide which run-time
    /// parameters the engine can set.
    pub postgres: SessionConfig,
}

impl Config {
    /// Makes a configuration.
    pub fn new(stripe: ClientConfig, postgres: SessionConfig) -> Self {
        Config { stripe, postgres }
    }
}

/// Gives the engine its configuration.
#[async_trait::async_trait]
pub trait ConfigProvider: Send + Sync + 'static {
    /// Returns a receiver that holds the current configuration.
    ///
    /// The provider sends a new value on the channel each time the configuration changes.
    async fn subscribe(&self) -> watch::Receiver<Config>;
}
