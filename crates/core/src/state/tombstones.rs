//! Delete markers kept in the datastore.

use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityKey, FencingToken};
use crate::ports::datastore::{Datastore, StoreOp};
use crate::rules::delete::Tombstone;
use crate::state::keys;

/// Typed access to tombstones. Values are `serde_json` bytes.
pub struct Tombstones<'a> {
    pub store: &'a dyn Datastore,
}

fn bad(e: serde_json::Error) -> PortError {
    PortError::new(PortErrorKind::Invalid, format!("bad tombstone: {e}"))
}

impl Tombstones<'_> {
    /// One datastore call; one entry per key, in order.
    pub async fn get(&self, entities: &[EntityKey]) -> Result<Vec<Option<Tombstone>>, PortError> {
        let store_keys: Vec<_> = entities.iter().map(keys::tombstone).collect();
        self.store
            .get(&store_keys)
            .await?
            .into_iter()
            .map(|bytes| {
                bytes
                    .map(|b| serde_json::from_slice(&b).map_err(bad))
                    .transpose()
            })
            .collect()
    }

    pub async fn put(
        &self,
        token: FencingToken,
        items: &[(EntityKey, Tombstone)],
    ) -> Result<(), PortError> {
        let ops = items
            .iter()
            .map(|(entity, tomb)| {
                Ok(StoreOp::Put {
                    key: keys::tombstone(entity),
                    value: serde_json::to_vec(tomb).map_err(bad)?,
                })
            })
            .collect::<Result<Vec<_>, PortError>>()?;
        self.store.write(token, &ops).await
    }

    pub async fn revoke(
        &self,
        token: FencingToken,
        entities: &[EntityKey],
    ) -> Result<(), PortError> {
        let ops: Vec<_> = entities
            .iter()
            .map(|e| StoreOp::Delete {
                key: keys::tombstone(e),
            })
            .collect();
        self.store.write(token, &ops).await
    }

    /// Puts (`Some`) and deletes (`None`) in one fenced datastore write.
    pub async fn set(
        &self,
        token: FencingToken,
        changes: &[(EntityKey, Option<Tombstone>)],
    ) -> Result<(), PortError> {
        let ops = changes
            .iter()
            .map(|(entity, change)| {
                let key = keys::tombstone(entity);
                Ok(match change {
                    Some(tomb) => StoreOp::Put {
                        key,
                        value: serde_json::to_vec(tomb).map_err(bad)?,
                    },
                    None => StoreOp::Delete { key },
                })
            })
            .collect::<Result<Vec<_>, PortError>>()?;
        self.store.write(token, &ops).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::datastore::MemoryDatastore;
    use crate::rules::testutil::{key, t};

    #[tokio::test]
    async fn tombstones_round_trip_and_revoke() {
        let s = MemoryDatastore::new();
        let tombs = Tombstones { store: &s };
        let (a, b, c) = (key("cus_a"), key("cus_b"), key("cus_c"));
        tombs
            .put(
                FencingToken(1),
                &[
                    (a.clone(), Tombstone::Confirmed { at: t(1) }),
                    (b.clone(), Tombstone::Revocable { at: t(2) }),
                ],
            )
            .await
            .unwrap();
        assert_eq!(
            tombs.get(&[a.clone(), b.clone(), c]).await.unwrap(),
            vec![
                Some(Tombstone::Confirmed { at: t(1) }),
                Some(Tombstone::Revocable { at: t(2) }),
                None
            ]
        );
        tombs
            .revoke(FencingToken(1), std::slice::from_ref(&b))
            .await
            .unwrap();
        assert_eq!(tombs.get(&[b]).await.unwrap(), vec![None]);
        assert_eq!(
            tombs
                .put(FencingToken(0), &[(a, Tombstone::Confirmed { at: t(9) })])
                .await
                .unwrap_err()
                .kind,
            PortErrorKind::Fenced
        );
    }

    #[tokio::test]
    async fn set_puts_and_deletes_in_one_fenced_write() {
        let s = MemoryDatastore::new();
        let tombs = Tombstones { store: &s };
        let (a, b) = (key("cus_a"), key("cus_b"));
        tombs
            .put(
                FencingToken(1),
                &[(a.clone(), Tombstone::Revocable { at: t(1) })],
            )
            .await
            .unwrap();
        let calls = s.faults().calls();
        tombs
            .set(
                FencingToken(1),
                &[
                    (a.clone(), None),
                    (b.clone(), Some(Tombstone::Confirmed { at: t(2) })),
                ],
            )
            .await
            .unwrap();
        assert_eq!(s.faults().calls(), calls + 1);
        assert_eq!(
            tombs.get(&[a.clone(), b]).await.unwrap(),
            vec![None, Some(Tombstone::Confirmed { at: t(2) })]
        );
        assert_eq!(
            tombs
                .set(FencingToken(0), &[(a, None)])
                .await
                .unwrap_err()
                .kind,
            PortErrorKind::Fenced
        );
    }
}
