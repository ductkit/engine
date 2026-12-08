//! Projects, token records, and the two host traits of the relay (sections 6.3 and 6.4).

use std::collections::HashMap;
use std::io;

use async_trait::async_trait;
use ductkit_relay_proto::AgentId;

/// The tenant of the relay: one engine instance and its agents.
///
/// The project ID stays in the relay and the host. It never goes on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProjectId(pub String);

/// The relay's record of one token. It holds hashes only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenRecord {
    /// The project of the token.
    pub project: ProjectId,
    /// The SHA-256 hash of the agent auth key.
    pub agent_auth_hash: [u8; 32],
    /// The SHA-256 hash of the engine auth key.
    pub engine_auth_hash: [u8; 32],
}

/// The relay gets its token records from this trait.
#[async_trait]
pub trait TokenStore: Send + Sync + 'static {
    /// Returns the record of the token, or `None` if the token is unknown or removed.
    ///
    /// Return an error if the store cannot answer now, for example when its database is
    /// down. Then the relay refuses a new connection with `unavailable`, and keeps the
    /// connections that are open.
    async fn lookup(&self, token_id: &str) -> io::Result<Option<TokenRecord>>;
}

/// The relay calls this trait each time an agent connects or disconnects.
#[async_trait]
pub trait AgentEvents: Send + Sync + 'static {
    /// The relay calls this before it accepts an agent. If this fails, the relay refuses the agent.
    async fn connected(&self, project: &ProjectId, agent: &AgentId) -> io::Result<()>;
    /// The relay calls this after an accepted agent disconnects.
    async fn disconnected(&self, project: &ProjectId, agent: &AgentId);
}

/// A `TokenStore` with a fixed map from token ID to token record.
#[derive(Debug, Clone, Default)]
pub struct StaticTokens {
    records: HashMap<String, TokenRecord>,
}

impl StaticTokens {
    /// Makes the store from pairs of a token ID and its record.
    ///
    /// If a token ID occurs more than one time, the last record is kept.
    pub fn new(records: impl IntoIterator<Item = (String, TokenRecord)>) -> Self {
        StaticTokens {
            records: records.into_iter().collect(),
        }
    }
}

#[async_trait]
impl TokenStore for StaticTokens {
    async fn lookup(&self, token_id: &str) -> io::Result<Option<TokenRecord>> {
        Ok(self.records.get(token_id).cloned())
    }
}
