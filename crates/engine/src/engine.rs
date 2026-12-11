use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::{ConfigProvider, Event, Observer, Relay, StripeApi};

/// The sync engine.
pub struct Engine {
    config: Arc<dyn ConfigProvider>,
    observer: Arc<dyn Observer>,
    relay: Arc<dyn Relay>,
    stripe: Arc<dyn StripeApi>,
}

impl Engine {
    /// Makes an engine from its config provider, observer, relay and Stripe adapter.
    pub fn new(
        config: Arc<dyn ConfigProvider>,
        observer: Arc<dyn Observer>,
        relay: Arc<dyn Relay>,
        stripe: Arc<dyn StripeApi>,
    ) -> Self {
        Self {
            config,
            observer,
            relay,
            stripe,
        }
    }

    /// Runs the engine until `cancel` is cancelled.
    ///
    /// The engine sends [`Event::Started`] to the observer, waits for the cancellation, then
    /// sends [`Event::Stopped`]. It does no other work yet.
    pub async fn start(&self, cancel: CancellationToken) {
        let _ = (&self.config, &self.relay, &self.stripe);
        self.observer.observe(Event::Started).await;
        cancel.cancelled().await;
        self.observer.observe(Event::Stopped).await;
    }
}
