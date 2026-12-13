use ductkit_relay_pool::RelayEvent;
use ductkit_stripe_client::ClientEvent;

/// An event of the engine or of one of its parts. The host receives it through the
/// [`Emitter`](ductkit_observer::Emitter) that it gives to [`Engine::new`](crate::Engine::new).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// The engine started.
    Started,
    /// The engine stopped. Neither the engine nor its parts send an event after this one.
    Stopped {
        /// Why the engine stopped.
        reason: StopReason,
    },
    /// An event of the relay pool.
    Relay(RelayEvent),
    /// An event of the Stripe client, with the events of its rate limiter.
    StripeClient(ClientEvent),
}

/// Why the engine stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StopReason {
    /// The cancellation token was cancelled.
    Cancelled,
    /// A fatal error stopped the engine.
    Failed {
        /// The text of the error.
        error: String,
    },
}
