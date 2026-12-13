use std::time::Duration;

use ductkit_relay_proto::AgentId;

/// An event of a [`RelayPool`](crate::RelayPool). The pool sends each event to the emitter
/// of its [`PoolConfig`](crate::PoolConfig), and waits until the observer has it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RelayEvent {
    /// The pool opened a Postgres session through the relay.
    SessionOpened {
        /// The agent that serves the session.
        agent: AgentId,
    },
    /// A Postgres session through the relay ended.
    SessionClosed {
        /// The agent that served the session.
        agent: AgentId,
        /// The plaintext bytes that the engine sent in the session.
        bytes_sent: u64,
        /// The plaintext bytes that the engine received in the session.
        bytes_received: u64,
        /// The time from the start of the session to its end.
        duration: Duration,
    },
    /// The pool could not open a Postgres session through the relay.
    ConnectFailed {
        /// The text of the error.
        error: String,
    },
}
