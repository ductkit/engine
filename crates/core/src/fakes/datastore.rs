//! In-memory `Datastore` for tests.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::Faults;
use crate::error::{PortError, PortErrorKind};
use crate::ids::FencingToken;
use crate::ports::datastore::{Datastore, StoreKey, StoreOp};

#[derive(Default)]
struct State {
    rows: BTreeMap<StoreKey, Vec<u8>>,
    /// The highest token any write has presented.
    highest: Option<FencingToken>,
}

/// A `Datastore` that keeps its rows in memory. Clones share state.
#[derive(Clone, Default)]
pub struct MemoryDatastore {
    faults: Faults,
    state: Arc<Mutex<State>>,
}

impl MemoryDatastore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn faults(&self) -> &Faults {
        &self.faults
    }
}

#[async_trait]
impl Datastore for MemoryDatastore {
    async fn get(&self, keys: &[StoreKey]) -> Result<Vec<Option<Vec<u8>>>, PortError> {
        self.faults.check().await?;
        let state = self.state.lock().unwrap();
        Ok(keys.iter().map(|k| state.rows.get(k).cloned()).collect())
    }

    async fn scan(
        &self,
        prefix: &StoreKey,
        after: Option<&StoreKey>,
        limit: u32,
    ) -> Result<Vec<(StoreKey, Vec<u8>)>, PortError> {
        self.faults.check().await?;
        let state = self.state.lock().unwrap();
        let start = match after {
            Some(a) if a >= prefix => Bound::Excluded(a),
            _ => Bound::Included(prefix),
        };
        Ok(state
            .rows
            .range::<StoreKey, _>((start, Bound::Unbounded))
            .take_while(|(k, _)| k.0.starts_with(&prefix.0))
            .take(limit as usize)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }

    async fn write(&self, token: FencingToken, ops: &[StoreOp]) -> Result<(), PortError> {
        self.faults.check().await?;
        let mut state = self.state.lock().unwrap();
        if state.highest.is_some_and(|h| token < h) {
            return Err(PortError::new(
                PortErrorKind::Fenced,
                format!("token {} is below the highest accepted", token.0),
            ));
        }
        state.highest = Some(token);
        for op in ops {
            match op {
                StoreOp::Put { key, value } => {
                    state.rows.insert(key.clone(), value.clone());
                }
                StoreOp::Delete { key } => {
                    state.rows.remove(key);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::contract;
    use crate::error::PortErrorKind;
    use crate::fakes::datastore::MemoryDatastore;
    use crate::ids::FencingToken;
    use crate::ports::datastore::{Datastore, StoreKey, StoreOp};

    fn put(key: &str, value: &[u8]) -> StoreOp {
        StoreOp::Put {
            key: StoreKey(key.into()),
            value: value.to_vec(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn memory_datastore_passes_the_contract() {
        contract::datastore::run(&MemoryDatastore::new(), FencingToken(1)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_contract_runs_against_a_used_store() {
        let s = MemoryDatastore::new();
        s.write(FencingToken(7), &[put("old", b"x")]).await.unwrap();
        contract::datastore::run(&s, FencingToken(8)).await;
        contract::datastore::run(&s, FencingToken(100)).await;
    }

    #[tokio::test]
    async fn a_stale_token_cannot_write_even_an_empty_batch() {
        let s = MemoryDatastore::new();
        s.write(FencingToken(5), &[put("a", b"1")]).await.unwrap();
        for ops in [vec![], vec![put("a", b"2")]] {
            assert_eq!(
                s.write(FencingToken(4), &ops).await.unwrap_err().kind,
                PortErrorKind::Fenced
            );
        }
        assert_eq!(
            s.get(&[StoreKey("a".into())]).await.unwrap(),
            vec![Some(b"1".to_vec())]
        );
        s.write(FencingToken(5), &[put("a", b"3")]).await.unwrap();
    }
}
