use std::sync::Arc;

use ductkit_observer::{Emitter, Observer};
use ductkit_supervisor::{Escalation, Supervisor, SupervisorConfig};
use tokio_util::sync::CancellationToken;

use crate::health::relay_health;
use crate::stack::{Deps, Resources, WorkFn, stack};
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
    /// the root of its supervision tree (`"engine"`) until the cancel. The root has two
    /// children:
    ///
    /// - `relay-health` sends one
    ///   [`RelayEvent::AgentsLost`](crate::RelayEvent::AgentsLost) when the list of the agents
    ///   becomes empty, or is empty at the start, and one
    ///   [`RelayEvent::AgentsBack`](crate::RelayEvent::AgentsBack) when an agent comes back.
    /// - `stack` makes a new relay pool and a new Stripe client at each start, from the
    ///   [`Config`](crate::Config) channel. It runs the supervisor `work` (no children yet),
    ///   then closes the pool and the client. A Stripe config that is not valid stops the
    ///   engine.
    ///
    /// Then the engine sends [`Event::Stopped`], and waits until the observer
    /// has each event, with no time limit. The reason of `Stopped` is
    /// [`StopReason::Cancelled`] for `Ok(())`, and [`StopReason::Failed`] with the text of
    /// the [`Escalation`] for an error.
    ///
    /// A token that is already cancelled still gives `Started` and `Stopped`. If the host
    /// drops the future, the observer does not get `Stopped`, and the engine does not drain
    /// the queue.
    pub async fn start(self, cancel: CancellationToken) -> Result<(), Escalation> {
        self.run(cancel, Arc::new(|_: &Resources| Vec::new())).await
    }

    /// Runs the engine as `start` does, with `work` as the children of the `work` supervisor.
    pub(crate) async fn run(
        self,
        cancel: CancellationToken,
        work: WorkFn,
    ) -> Result<(), Escalation> {
        let (events, drain) = Emitter::new(self.observer.clone());
        events.send_and_wait(Event::Started).await;
        let deps = Deps {
            relay: self.relay.clone(),
            stripe: self.stripe.clone(),
            config: self.config.subscribe().await,
            events: events.clone(),
            work,
        };

        #[expect(
            clippy::disallowed_methods,
            reason = "the engine makes the root of the supervision tree"
        )]
        let root = Supervisor::root(
            "engine",
            SupervisorConfig::default(),
            events.map(Event::Supervisor),
        )
        .child(relay_health(self.relay.clone(), events.map(Event::Relay)))
        .child(stack(deps));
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
