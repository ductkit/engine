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
    /// The Postgres config of the sessions through the relay. The relay or its agent adds
    /// the credentials.
    pub postgres: tokio_postgres::Config,
}

impl Config {
    /// Makes a configuration.
    pub fn new(stripe: ClientConfig, postgres: tokio_postgres::Config) -> Self {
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
