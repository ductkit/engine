//! The relay handle for an engine in the process of the relay (section 6.5).

use async_trait::async_trait;
use ductkit_engine::{AgentId, ChannelKey, Duplex, Relay, RelayError};
use ductkit_relay::{OpenError, ProjectId, RelayServer};
use tokio::sync::watch;

/// A `Relay` for an engine in the process of the `RelayServer`.
///
/// It gives the agents of one project, and opens streams to them directly on the server.
pub struct LocalRelay {
    server: RelayServer,
    project: ProjectId,
    key: ChannelKey,
}

impl LocalRelay {
    /// Makes the handle for the agents of `project`. The engine uses `key` for the secure channel.
    pub fn new(server: &RelayServer, project: ProjectId, key: ChannelKey) -> Self {
        LocalRelay {
            server: server.clone(),
            project,
            key,
        }
    }
}

#[async_trait]
impl Relay for LocalRelay {
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>> {
        self.server.agents(&self.project)
    }

    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError> {
        match self.server.open(&self.project, agent).await {
            Ok(stream) => Ok(stream),
            Err(OpenError::NotConnected) => Err(RelayError::NotConnected(agent.clone())),
            Err(OpenError::Io(error)) => Err(RelayError::Io(error)),
        }
    }

    fn channel_key(&self) -> ChannelKey {
        self.key.clone()
    }
}
