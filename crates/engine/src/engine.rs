use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::{ConfigProvider, Event, Observer, Relay, SecretStore};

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
        let _ = (&self.config, &self.secrets, &self.relay);
        self.observer.observe(Event::Started).await;
        cancel.cancelled().await;
        self.observer.observe(Event::Stopped).await;
    }
}
