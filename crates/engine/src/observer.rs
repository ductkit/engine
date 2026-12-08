use std::time::Duration;

use ductkit_relay_proto::AgentId;

/// An event for an [`Observer`]. The engine sends `Started` and `Stopped` to its observer.
/// A `RelayPool` sends the relay events to the observer of its `PoolConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// The engine started.
    Started,
    /// The engine stopped, because its cancellation token was cancelled.
    Stopped,
    /// A pool opened a Postgres session through the relay.
    RelaySessionOpened {
        /// The agent that serves the session.
        agent: AgentId,
    },
    /// A Postgres session through the relay ended.
    RelaySessionClosed {
        /// The agent that served the session.
        agent: AgentId,
        /// The plaintext bytes that the engine sent in the session.
        bytes_sent: u64,
        /// The plaintext bytes that the engine received in the session.
        bytes_received: u64,
        /// The time from the start of the session to its end.
        duration: Duration,
    },
    /// A pool could not open a Postgres session through the relay.
    RelayConnectFailed {
        /// The text of the error.
        error: String,
    },
}

/// Receives the events of the engine and of a `RelayPool`. Use it for logging, the audit
/// trail and billing.
#[async_trait::async_trait]
pub trait Observer: Send + Sync + 'static {
    /// Receives one event. The sender waits for this function to return.
    async fn observe(&self, event: Event);
}
