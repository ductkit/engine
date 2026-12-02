//! Datastore port: the engine's own key-value state. Every write is fenced by a token.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::ids::FencingToken;

/// A "/"-separated key. The derived order is byte order.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StoreKey(pub String);

/// One change inside a `write`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StoreOp {
    Put { key: StoreKey, value: Vec<u8> },
    Delete { key: StoreKey },
}

/// The engine's key-value state.
///
/// The store remembers the highest token it has accepted. A `write` with a lower token
/// fails with `Fenced` and changes nothing, even with no ops. Reads need no token.
///
/// One store instance serves one pipeline: the fence bar is per instance, so two
/// pipelines sharing an instance would fence each other.
#[async_trait]
pub trait Datastore: Send + Sync {
    /// One entry per key, in the order of `keys`; `None` for a missing key.
    async fn get(&self, keys: &[StoreKey]) -> Result<Vec<Option<Vec<u8>>>, PortError>;
    /// Entries whose key starts with `prefix`, in key order, strictly after `after`,
    /// at most `limit`.
    async fn scan(
        &self,
        prefix: &StoreKey,
        after: Option<&StoreKey>,
        limit: u32,
    ) -> Result<Vec<(StoreKey, Vec<u8>)>, PortError>;
    /// Applies all ops or none.
    async fn write(&self, token: FencingToken, ops: &[StoreOp]) -> Result<(), PortError>;
}

#[allow(dead_code)]
fn _object_safe(_: &dyn Datastore) {}
