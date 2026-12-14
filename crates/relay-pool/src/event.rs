use std::time::Duration;

use ductkit_relay_proto::AgentId;

/// An event of the relay.
///
/// A [`RelayPool`](crate::RelayPool) sends `SessionOpened`, `SessionClosed` and
/// `ConnectFailed` to the emitter of its [`PoolConfig`](crate::PoolConfig), and waits until
/// the observer has each one. The pool does not send `AgentsLost` and `AgentsBack`. The
/// health child of the relay in the engine sends them, with `send`
/// (`docs/2026-12-14-supervisor-design.md`, section 7.1). Nothing sends them yet.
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
    /// The list of the connected agents became empty, or was empty at the start. The engine
    /// waits for an agent with no limit. The host decides what to do, for example to tell the
    /// customer after some time.
    AgentsLost,
    /// An agent connected again after `AgentsLost`.
    AgentsBack {
        /// The number of the connected agents.
        agents: usize,
    },
}
