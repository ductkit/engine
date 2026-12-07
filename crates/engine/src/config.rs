use tokio::sync::watch;

/// The configuration of the engine. It has no fields yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Config {}

/// Gives the engine its configuration.
#[async_trait::async_trait]
pub trait ConfigProvider: Send + Sync + 'static {
    /// Returns a receiver that holds the current configuration.
    ///
    /// The provider sends a new value on the channel each time the configuration changes.
    async fn subscribe(&self) -> watch::Receiver<Config>;
}
