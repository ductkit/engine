use std::sync::Arc;

use ductkit_observer::{Emitter, Observer};
use ductkit_supervisor::{Escalation, Supervisor, SupervisorConfig};
use tokio_util::sync::CancellationToken;

use crate::{ConfigProvider, Event, Relay, StopReason, StripeApi};

/// The sync engine.
pub struct Engine {
    config: Arc<dyn ConfigProvider>,
    observer: Arc<dyn Observer<Event>>,
    relay: Arc<dyn Relay>,
    stripe: Arc<dyn StripeApi>,
}

impl Engine {
    /// Makes an engine from its config provider, the observer of its events, its relay and its
    /// Stripe adapter.
    ///
    /// The engine makes the queue of its events in [`Engine::start`]. The host does not make
    /// an emitter, and does not drain the queue.
    pub fn new(
        config: Arc<dyn ConfigProvider>,
        observer: Arc<dyn Observer<Event>>,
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

    /// Runs the engine until `cancel` is cancelled, or until a failure escalates to the
    /// root. When it returns, the observer has each event. It consumes the engine.
    ///
    /// The engine makes the queue of its events, and sends [`Event::Started`]. Then it runs
    /// the root of its supervision tree (`"engine"`) until the cancel. The root has no
    /// children yet. Then the engine sends [`Event::Stopped`], and waits until the observer
    /// has each event, with no time limit. The reason of `Stopped` is
    /// [`StopReason::Cancelled`] for `Ok(())`, and [`StopReason::Failed`] with the text of
    /// the [`Escalation`] for an error.
    ///
    /// A token that is already cancelled still gives `Started` and `Stopped`. If the host
    /// drops the future, the observer does not get `Stopped`, and the engine does not drain
    /// the queue.
    pub async fn start(self, cancel: CancellationToken) -> Result<(), Escalation> {
        let _ = (&self.config, &self.relay, &self.stripe);
        let (events, drain) = Emitter::new(self.observer.clone());
        events.send_and_wait(Event::Started).await;

        #[expect(
            clippy::disallowed_methods,
            reason = "the engine makes the root of the supervision tree"
        )]
        let root = Supervisor::root(
            "engine",
            SupervisorConfig::default(),
            events.map(Event::Supervisor),
        );
        let result = root.run(cancel).await;

        let reason = match &result {
            Ok(()) => StopReason::Cancelled,
            Err(error) => StopReason::Failed {
                error: error.to_string(),
            },
        };
        events.send_and_wait(Event::Stopped { reason }).await;
        drop(events);
        drain.wait().await;
        result
    }
}
