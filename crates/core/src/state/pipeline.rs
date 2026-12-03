//! The pipeline's persisted state: pause, and the open error records.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityType, FencingToken};
use crate::ports::datastore::{Datastore, StoreKey, StoreOp};
use crate::state::keys;
use crate::time::Timestamp;

/// Stored at `keys::PIPELINE_STATE` as one JSON value.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PipelineState {
    pub paused: Option<Paused>,
    /// Open error conditions by ID.
    pub errors: BTreeMap<String, ErrorRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Paused {
    pub reason: String,
    pub at: Timestamp,
}

/// Stored externally tagged in snake_case: `"pipeline"`, `"notice"`,
/// `{"type": "customer"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorScope {
    Pipeline,
    Type(EntityType),
    Notice,
}

/// An open error condition. The message carries identifiers and counts, never entity data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorRecord {
    pub id: String,
    pub scope: ErrorScope,
    pub component: String,
    pub kind: String,
    pub first_seen: Timestamp,
    pub last_seen: Timestamp,
    pub count: u64,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Standby,
    Running,
    Paused,
    Halted,
}

impl PipelineState {
    /// Adds the record, or bumps `count`, `last_seen` and `message`. True if it is new.
    pub fn raise(
        &mut self,
        id: &str,
        scope: ErrorScope,
        component: &str,
        kind: &str,
        message: &str,
        now: Timestamp,
    ) -> bool {
        if let Some(rec) = self.errors.get_mut(id) {
            rec.count += 1;
            rec.last_seen = now;
            rec.message = message.to_owned();
            return false;
        }
        self.errors.insert(
            id.to_owned(),
            ErrorRecord {
                id: id.to_owned(),
                scope,
                component: component.to_owned(),
                kind: kind.to_owned(),
                first_seen: now,
                last_seen: now,
                count: 1,
                message: message.to_owned(),
            },
        );
        true
    }

    /// Removes one record, or all with `None`. Returns what was removed.
    pub fn clear(&mut self, id: Option<&str>) -> Vec<ErrorRecord> {
        match id {
            Some(id) => self.errors.remove(id).into_iter().collect(),
            None => std::mem::take(&mut self.errors).into_values().collect(),
        }
    }

    pub fn halted_types(&self) -> BTreeSet<EntityType> {
        self.errors
            .values()
            .filter_map(|r| match r.scope {
                ErrorScope::Type(t) => Some(t),
                _ => None,
            })
            .collect()
    }

    /// For a lease holder: `Halted` beats `Paused` beats `Running`. Never `Standby`.
    pub fn run_state(&self, halt_pipeline_on_type_error: bool) -> RunState {
        let halted = self.errors.values().any(|r| match r.scope {
            ErrorScope::Pipeline => true,
            ErrorScope::Type(_) => halt_pipeline_on_type_error,
            ErrorScope::Notice => false,
        });
        if halted {
            RunState::Halted
        } else if self.paused.is_some() {
            RunState::Paused
        } else {
            RunState::Running
        }
    }
}

/// Typed access to the pipeline state. The value is `serde_json` bytes.
pub struct PipelineStore<'a> {
    pub store: &'a dyn Datastore,
}

fn bad(e: serde_json::Error) -> PortError {
    PortError::new(PortErrorKind::Invalid, format!("bad pipeline state: {e}"))
}

impl PipelineStore<'_> {
    /// `Default` when the key is missing.
    pub async fn load(&self) -> Result<PipelineState, PortError> {
        let got = self
            .store
            .get(&[StoreKey(keys::PIPELINE_STATE.to_owned())])
            .await?;
        match got.into_iter().next().flatten() {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(bad),
            None => Ok(PipelineState::default()),
        }
    }

    pub async fn save(&self, token: FencingToken, state: &PipelineState) -> Result<(), PortError> {
        let op = StoreOp::Put {
            key: StoreKey(keys::PIPELINE_STATE.to_owned()),
            value: serde_json::to_vec(state).map_err(bad)?,
        };
        self.store.write(token, &[op]).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::datastore::MemoryDatastore;
    use crate::rules::testutil::t;

    fn raise(s: &mut PipelineState, id: &str, scope: ErrorScope, at: i64) -> bool {
        s.raise(id, scope, "worker", "bad_thing", "it broke", t(at))
    }

    #[test]
    fn the_error_scope_is_stored_in_snake_case() {
        let stored = [
            (ErrorScope::Pipeline, serde_json::json!("pipeline")),
            (ErrorScope::Notice, serde_json::json!("notice")),
            (
                ErrorScope::Type(EntityType::Customer),
                serde_json::json!({ "type": "customer" }),
            ),
        ];
        for (scope, json) in stored {
            assert_eq!(serde_json::to_value(scope).unwrap(), json);
            assert_eq!(serde_json::from_value::<ErrorScope>(json).unwrap(), scope);
        }
    }

    #[test]
    fn raising_twice_counts_and_keeps_first_seen() {
        let mut s = PipelineState::default();
        assert!(raise(&mut s, "e1", ErrorScope::Pipeline, 1));
        assert!(!s.raise(
            "e1",
            ErrorScope::Pipeline,
            "worker",
            "bad_thing",
            "again",
            t(5)
        ));
        let r = &s.errors["e1"];
        assert_eq!((r.count, r.first_seen, r.last_seen), (2, t(1), t(5)));
        assert_eq!(r.message, "again");
        assert_eq!(r.id, "e1");
    }

    #[test]
    fn a_type_error_halts_only_its_type() {
        let mut s = PipelineState::default();
        raise(&mut s, "e1", ErrorScope::Type(EntityType::Customer), 1);
        assert_eq!(s.run_state(false), RunState::Running);
        assert_eq!(s.halted_types(), BTreeSet::from([EntityType::Customer]));
        assert_eq!(s.run_state(true), RunState::Halted);
    }

    #[test]
    fn halted_beats_paused() {
        let mut s = PipelineState {
            paused: Some(Paused {
                reason: "ops".into(),
                at: t(1),
            }),
            ..Default::default()
        };
        assert_eq!(s.run_state(false), RunState::Paused);
        raise(&mut s, "e1", ErrorScope::Pipeline, 2);
        assert_eq!(s.run_state(false), RunState::Halted);
    }

    #[test]
    fn a_notice_halts_nothing() {
        let mut s = PipelineState::default();
        raise(&mut s, "n1", ErrorScope::Notice, 1);
        assert_eq!(s.run_state(true), RunState::Running);
        assert!(s.halted_types().is_empty());
    }

    #[test]
    fn clearing_one_or_all() {
        let mut s = PipelineState::default();
        raise(&mut s, "a", ErrorScope::Pipeline, 1);
        raise(&mut s, "b", ErrorScope::Notice, 1);
        raise(&mut s, "c", ErrorScope::Notice, 1);
        assert_eq!(s.clear(Some("a")).len(), 1);
        assert!(s.clear(Some("zzz")).is_empty());
        assert_eq!(s.errors.len(), 2);
        assert_eq!(s.clear(None).len(), 2);
        assert!(s.errors.is_empty());
    }

    #[tokio::test]
    async fn state_round_trips_and_is_fenced() {
        let ds = MemoryDatastore::new();
        let store = PipelineStore { store: &ds };
        assert_eq!(store.load().await.unwrap(), PipelineState::default());
        let mut s = PipelineState::default();
        raise(&mut s, "e1", ErrorScope::Type(EntityType::Price), 1);
        s.paused = Some(Paused {
            reason: "x".into(),
            at: t(2),
        });
        store.save(FencingToken(2), &s).await.unwrap();
        assert_eq!(store.load().await.unwrap(), s);
        assert_eq!(
            store.save(FencingToken(1), &s).await.unwrap_err().kind,
            PortErrorKind::Fenced
        );
    }
}
