//! The relay handle for an engine in the process of the relay (section 6.5).

#[cfg(feature = "direct-access")]
use std::sync::Arc;

use async_trait::async_trait;
#[cfg(feature = "direct-access")]
use ductkit_agent::{Agent, AgentConfig, PostgresConfig, Rules};
use ductkit_relay::{OpenError, ProjectId, RelayServer};
#[cfg(feature = "direct-access")]
use ductkit_relay::{StaticTokens, TokenRecord};
use ductkit_relay_proto::{AgentId, ChannelKey, Duplex, Relay, RelayError};
#[cfg(feature = "direct-access")]
use ductkit_relay_proto::{Token, memory};
use tokio::sync::watch;
#[cfg(feature = "direct-access")]
use tokio::task::JoinSet;

/// A `Relay` for an engine in the process of the `RelayServer`.
///
/// It gives the agents of one project, and opens streams to them directly on the server.
pub struct LocalRelay {
    /// The tasks of the direct access mode. Dropping the relay stops them.
    #[cfg(feature = "direct-access")]
    tasks: JoinSet<()>,
    server: RelayServer,
    project: ProjectId,
    key: ChannelKey,
}

#[cfg(feature = "direct-access")]
impl LocalRelay {
    /// The direct access mode (section 6.5 of the relay design): starts a private relay
    /// server and one agent in this process, on the in-memory transport.
    ///
    /// Returns when the agent is in the list of agents. Each new value on the watch channel
    /// stops the agent and starts a new one with the new settings, so the open sessions
    /// fail. If the sender is dropped, the agent keeps the last settings. Dropping the
    /// relay stops the server and the agent.
    ///
    /// It needs the feature `direct-access`.
    pub async fn in_memory(mut config: watch::Receiver<(PostgresConfig, Rules)>) -> Self {
        let project = ProjectId("local".into());
        let token = Token::generate();
        let record = TokenRecord {
            project: project.clone(),
            agent_auth_hash: token.agent_auth_key().hash(),
            engine_auth_hash: token.engine_auth_key().hash(),
        };
        let tokens = StaticTokens::new([(token.id().to_string(), record)]);
        let server = RelayServer::new(Arc::new(tokens));
        let mut relay = Self::new(&server, project.clone(), token.channel_key());
        let mut agents = server.agents(&project);
        let (transport, listener) = memory::pair();
        #[expect(
            clippy::disallowed_methods,
            reason = "not in the supervision tree yet (docs/2026-12-14-supervisor-design.md, section 2)"
        )]
        relay
            .tasks
            .spawn(async move { server.serve(listener).await });
        #[expect(
            clippy::disallowed_methods,
            reason = "not in the supervision tree yet (docs/2026-12-14-supervisor-design.md, section 2)"
        )]
        relay.tasks.spawn(async move {
            loop {
                let (postgres, rules) = config.borrow_and_update().clone();
                let agent = Agent::new(
                    AgentConfig {
                        token: token.clone(),
                        connections: 1,
                        postgres,
                        rules,
                    },
                    transport.clone(),
                );
                let running = agent.start();
                tokio::pin!(running);
                tokio::select! {
                    _ = &mut running => break,
                    changed = config.changed() => {
                        if changed.is_err() {
                            running.await;
                            break;
                        }
                    }
                }
            }
        });
        agents
            .wait_for(|ids| !ids.is_empty())
            .await
            .expect("relay owns the server");
        relay
    }
}

impl LocalRelay {
    /// Makes the handle for the agents of `project`. The engine uses `key` for the secure channel.
    pub fn new(server: &RelayServer, project: ProjectId, key: ChannelKey) -> Self {
        LocalRelay {
            #[cfg(feature = "direct-access")]
            tasks: JoinSet::new(),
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
