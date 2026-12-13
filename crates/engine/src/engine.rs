use std::sync::Arc;

use ductkit_observer::Emitter;
use tokio_util::sync::CancellationToken;

use crate::{ConfigProvider, Event, Relay, StopReason, StripeApi};

/// The sync engine.
pub struct Engine {
    config: Arc<dyn ConfigProvider>,
    events: Emitter<Event>,
    relay: Arc<dyn Relay>,
    stripe: Arc<dyn StripeApi>,
}

impl Engine {
    /// Makes an engine from its config provider, the emitter of its events, its relay and its
    /// Stripe adapter.
    ///
    /// The host makes the emitter with `Emitter::new`, and keeps the `Drain` for its
    /// shutdown.
    pub fn new(
        config: Arc<dyn ConfigProvider>,
        events: Emitter<Event>,
        relay: Arc<dyn Relay>,
        stripe: Arc<dyn StripeApi>,
    ) -> Self {
        Self {
            config,
            events,
            relay,
            stripe,
        }
    }

    /// Runs the engine until `cancel` is cancelled.
    ///
    /// The engine sends [`Event::Started`], waits for the cancellation, then sends
    /// [`Event::Stopped`] with [`StopReason::Cancelled`]. It sends each event with
    /// `Emitter::send_and_wait`, so when it returns, the observer has both events. It does no
    /// other work yet.
    pub async fn start(&self, cancel: CancellationToken) {
        let _ = (&self.config, &self.relay, &self.stripe);
        self.events.send_and_wait(Event::Started).await;
        cancel.cancelled().await;
        self.events
            .send_and_wait(Event::Stopped {
                reason: StopReason::Cancelled,
            })
            .await;
    }
}
