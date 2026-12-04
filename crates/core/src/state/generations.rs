//! Applied mappings: the mapping each type was last written under, and the generation
//! its rows are stamped with. A mapping change that needs a refetch bumps it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::engine::FIRST_GENERATION;
use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityType, FencingToken, Generation};
use crate::mapping::{Mapping, MappingChange, classify_change};
use crate::ports::datastore::{Datastore, StoreKey, StoreOp};
use crate::state::keys;

/// Stored at `keys::applied_mapping(kind)` as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppliedMapping {
    pub mapping: Mapping,
    pub generation: Generation,
    /// The type is no longer in the settings.
    #[serde(default)]
    pub removed: bool,
}

/// What to store for a type given what is stored and the mapping in force. `None`: no
/// change.
pub fn reconcile(
    stored: Option<&AppliedMapping>,
    current: Option<&Mapping>,
) -> Option<AppliedMapping> {
    let applied = |mapping: &Mapping, generation| AppliedMapping {
        mapping: mapping.clone(),
        generation,
        removed: false,
    };
    match (stored, current) {
        (None, Some(current)) => Some(applied(current, FIRST_GENERATION)),
        (None, None) => None,
        (Some(stored), None) if stored.removed => None,
        (Some(stored), None) => Some(AppliedMapping {
            removed: true,
            ..stored.clone()
        }),
        (Some(stored), Some(current)) if stored.removed => {
            Some(applied(current, next(stored.generation)))
        }
        (Some(stored), Some(current)) => match classify_change(&stored.mapping, current) {
            MappingChange::None => None,
            MappingChange::ColumnsRemovedOnly => Some(applied(current, stored.generation)),
            MappingChange::NewGeneration => Some(applied(current, next(stored.generation))),
        },
    }
}

fn next(generation: Generation) -> Generation {
    Generation(generation.0.saturating_add(1))
}

/// Typed access to the applied mappings. Each value is `serde_json` bytes.
pub struct GenerationStore<'a> {
    pub store: &'a dyn Datastore,
}

fn bad(kind: EntityType, e: serde_json::Error) -> PortError {
    PortError::new(
        PortErrorKind::Invalid,
        format!("bad applied mapping for {}: {e}", kind.as_str()),
    )
}

impl GenerationStore<'_> {
    /// One datastore call for every `EntityType`.
    pub async fn load(&self) -> Result<BTreeMap<EntityType, AppliedMapping>, PortError> {
        let kinds = EntityType::all();
        let keys: Vec<StoreKey> = kinds.iter().map(|k| keys::applied_mapping(*k)).collect();
        let got = self.store.get(&keys).await?;
        if got.len() != kinds.len() {
            return Err(PortError::new(
                PortErrorKind::Invalid,
                format!(
                    "the store gave {} values for {} keys",
                    got.len(),
                    kinds.len()
                ),
            ));
        }
        kinds
            .iter()
            .zip(got)
            .filter_map(|(kind, bytes)| bytes.map(|bytes| (*kind, bytes)))
            .map(|(kind, bytes)| {
                let applied = serde_json::from_slice(&bytes).map_err(|e| bad(kind, e))?;
                Ok((kind, applied))
            })
            .collect()
    }

    /// One fenced write.
    pub async fn save(
        &self,
        token: FencingToken,
        changes: &[(EntityType, AppliedMapping)],
    ) -> Result<(), PortError> {
        let ops = changes
            .iter()
            .map(|(kind, applied)| {
                Ok(StoreOp::Put {
                    key: keys::applied_mapping(*kind),
                    value: serde_json::to_vec(applied).map_err(|e| bad(*kind, e))?,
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
    use crate::fakes::settings::with_mappings;
    use crate::mapping::{ColumnMap, ColumnType};

    use EntityType::{Customer, Invoice};

    fn mapping() -> Mapping {
        with_mappings(&[Customer]).mappings[&Customer].clone()
    }

    fn applied(mapping: Mapping, generation: u32, removed: bool) -> AppliedMapping {
        AppliedMapping {
            mapping,
            generation: Generation(generation),
            removed,
        }
    }

    fn with_column_added() -> Mapping {
        let mut m = mapping();
        m.columns.push(ColumnMap {
            path: "email".into(),
            column: "email".into(),
            ty: ColumnType::Text,
        });
        m
    }

    #[test]
    fn reconcile_a_new_type_starts_on_the_first_generation() {
        assert_eq!(
            reconcile(None, Some(&mapping())),
            Some(applied(mapping(), 1, false))
        );
    }

    #[test]
    fn reconcile_a_type_never_mapped_or_already_removed_stays_so() {
        assert_eq!(reconcile(None, None), None);
        assert_eq!(reconcile(Some(&applied(mapping(), 3, true)), None), None);
    }

    #[test]
    fn reconcile_a_type_no_longer_mapped_is_marked_removed() {
        assert_eq!(
            reconcile(Some(&applied(mapping(), 3, false)), None),
            Some(applied(mapping(), 3, true))
        );
    }

    #[test]
    fn reconcile_a_removed_type_mapped_again_takes_the_next_generation() {
        assert_eq!(
            reconcile(Some(&applied(mapping(), 3, true)), Some(&mapping())),
            Some(applied(mapping(), 4, false))
        );
    }

    #[test]
    fn reconcile_an_unchanged_mapping_changes_nothing() {
        assert_eq!(
            reconcile(Some(&applied(mapping(), 3, false)), Some(&mapping())),
            None
        );
    }

    #[test]
    fn reconcile_an_added_column_takes_the_next_generation() {
        assert_eq!(
            reconcile(
                Some(&applied(mapping(), 3, false)),
                Some(&with_column_added())
            ),
            Some(applied(with_column_added(), 4, false))
        );
    }

    #[test]
    fn reconcile_a_removed_column_keeps_the_generation() {
        assert_eq!(
            reconcile(
                Some(&applied(with_column_added(), 3, false)),
                Some(&mapping())
            ),
            Some(applied(mapping(), 3, false))
        );
    }

    #[test]
    fn reconcile_a_renamed_table_takes_the_next_generation() {
        let mut renamed = mapping();
        renamed.table = "clients".into();
        assert_eq!(
            reconcile(Some(&applied(mapping(), 3, false)), Some(&renamed)),
            Some(applied(renamed, 4, false))
        );
    }

    #[tokio::test]
    async fn the_store_round_trips_and_reads_in_one_call() {
        let ds = MemoryDatastore::new();
        let store = GenerationStore { store: &ds };
        assert!(store.load().await.unwrap().is_empty());

        let changes = [
            (Customer, applied(mapping(), 2, false)),
            (Invoice, applied(with_column_added(), 1, true)),
        ];
        store.save(FencingToken(2), &changes).await.unwrap();
        let calls = ds.faults().calls();
        let loaded = store.load().await.unwrap();
        assert_eq!(ds.faults().calls() - calls, 1, "one datastore call");
        assert_eq!(loaded, BTreeMap::from(changes.clone()));
        assert_eq!(
            store
                .save(FencingToken(1), &changes)
                .await
                .unwrap_err()
                .kind,
            PortErrorKind::Fenced
        );
    }

    #[test]
    fn a_record_without_removed_is_not_removed() {
        let mut json = serde_json::to_value(applied(mapping(), 2, false)).unwrap();
        json.as_object_mut().unwrap().remove("removed");
        assert_eq!(
            serde_json::from_value::<AppliedMapping>(json).unwrap(),
            applied(mapping(), 2, false)
        );
    }
}
