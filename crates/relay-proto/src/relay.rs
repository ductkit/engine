//! The relay host trait (section 4 of `docs/2026-12-07-relay-design.md`).

use async_trait::async_trait;
use tokio::sync::watch;

use crate::{AgentId, ChannelKey, Duplex};

/// An error from a [`Relay`].
#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    /// The agent is not connected.
    #[error("agent {0:?} is not connected")]
    NotConnected(AgentId),
    /// An I/O error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The host implements this trait. It gives the engine its agents.
#[async_trait]
pub trait Relay: Send + Sync + 'static {
    /// Returns a receiver that holds the agents that are connected now.
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>>;

    /// Opens one new byte stream to an agent. The stream is not encrypted yet.
    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError>;

    /// Returns the current key of the secure channel.
    fn channel_key(&self) -> ChannelKey;
}
