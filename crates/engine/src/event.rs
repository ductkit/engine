use ductkit_relay_pool::RelayEvent;
use ductkit_stripe_client::ClientEvent;
use ductkit_supervisor::SupervisorEvent;

/// An event of the engine or of one of its parts. The host receives it through the
/// [`Observer`](ductkit_observer::Observer) that it gives to
/// [`Engine::new`](crate::Engine::new).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// The engine started.
    Started,
    /// The engine stopped. Neither the engine nor its parts send an event after this one,
    /// with one exception: if the root aborts `stack` after its shutdown time limit, the
    /// pool, the client or the limiter can send an event after `Stopped`
    /// (`docs/2026-12-14-supervisor-design.md`, section 9.3).
    Stopped {
        /// Why the engine stopped.
        reason: StopReason,
    },
    /// An event of the relay: from the relay pool, or from the health child of the relay
    /// (`AgentsLost`, `AgentsBack`).
    Relay(RelayEvent),
    /// An event of the Stripe client, with the events of its rate limiter.
    StripeClient(ClientEvent),
    /// An event of the supervision tree of the engine.
    Supervisor(SupervisorEvent),
}

/// Why the engine stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StopReason {
    /// The cancellation token was cancelled.
    Cancelled,
    /// A failure escalated to the root of the supervision tree, and stopped the engine.
    Failed {
        /// The text of the [`Escalation`](ductkit_supervisor::Escalation).
        error: String,
    },
}
