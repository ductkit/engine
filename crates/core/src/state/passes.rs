//! Backfill and sweep state: the pass in progress per listed type, the last completed
//! pass per type, what the coordinator demanded, and the receiver silence record.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::engine::poller::GapReport;
use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityType, FencingToken, Generation, Scope};
use crate::ports::datastore::{Datastore, StoreKey, StoreOp};
use crate::ports::stripe::EventStream;
use crate::ports::target::RowKey;
use crate::state::keys;
use crate::time::Timestamp;

pub use crate::rules::pass::PassDone;
use crate::rules::pass::PassReason;

/// Stored at `keys::pass(scope, kind)`, `kind` being the listed type, as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PassRecord {
    pub reason: PassReason,
    pub started_at: Timestamp,
    /// The covered types with the generation each was on at the start.
    pub covers: BTreeMap<EntityType, Generation>,
    pub phase: Phase,
    /// The number of the next unit; units saved so far.
    pub unit: u32,
    pub rows: u64,
    pub leftovers: u64,
    /// The listing was restarted after a refused cursor.
    pub restarted: bool,
    /// A parent was handed to the worker in this pass without its child list having
    /// been written, so absence from this pass is no evidence about any child row: the
    /// pass settles no child type's leftovers.
    #[serde(default)]
    pub children_unseen: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Listing {
        cursor: Option<String>,
    },
    /// Settling the rows of the table of `kind` that the pass did not touch, from the
    /// row after `after`.
    Leftovers {
        kind: EntityType,
        after: Option<RowKey>,
    },
    /// Every table's leftovers are settled; the next step completes the pass.
    Done,
}

/// Stored at `keys::demand(scope)` as JSON. Written by the coordinator only.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Demand {
    pub backfill_all: Option<Timestamp>,
    pub backfill: BTreeMap<EntityType, Timestamp>,
    pub sweep: Option<Timestamp>,
}

/// Stored at `keys::RECEIVER_SILENCE` as JSON. Written by the backfiller only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SilenceRecord {
    pub watch_from: Timestamp,
    pub detected_at: Option<Timestamp>,
}

/// Typed access to the pass state. Each value is `serde_json` bytes.
pub struct PassStore<'a> {
    pub store: &'a dyn Datastore,
}

/// Everything `Backfiller::step` chooses from.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PassState {
    pub passes: BTreeMap<EntityType, PassRecord>,
    pub done: BTreeMap<EntityType, PassDone>,
    pub gap: Option<GapReport>,
    pub demand: Demand,
    pub silence: Option<SilenceRecord>,
    /// The streams whose event cursor exists.
    pub cursors: Vec<EventStream>,
}

const STREAMS: [EventStream; 2] = [EventStream::V1, EventStream::V2];

fn bad(what: &str, e: serde_json::Error) -> PortError {
    PortError::new(PortErrorKind::Invalid, format!("bad {what}: {e}"))
}

fn parse<T: serde::de::DeserializeOwned>(
    what: &str,
    bytes: Option<Vec<u8>>,
) -> Result<Option<T>, PortError> {
    bytes
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|e| bad(what, e)))
        .transpose()
}

impl PassStore<'_> {
    /// Everything `Backfiller::step` chooses from, in one datastore call: the pass and
    /// done records of every `EntityType` in `scope`, the gap report, the demand, the
    /// silence record, and whether each stream's event cursor exists.
    pub async fn load(&self, scope: &Scope) -> Result<PassState, PortError> {
        let kinds = EntityType::all();
        let mut keys: Vec<StoreKey> = Vec::new();
        for kind in kinds {
            keys.push(keys::pass(scope, *kind));
            keys.push(keys::pass_done(scope, *kind));
        }
        keys.push(keys::gap_report(scope));
        keys.push(keys::demand(scope));
        keys.push(StoreKey(keys::RECEIVER_SILENCE.to_string()));
        for stream in STREAMS {
            keys.push(keys::event_cursor(scope, stream));
        }
        let got = self.store.get(&keys).await?;
        if got.len() != keys.len() {
            return Err(PortError::new(
                PortErrorKind::Invalid,
                format!(
                    "the store gave {} values for {} keys",
                    got.len(),
                    keys.len()
                ),
            ));
        }
        let mut values = got.into_iter();
        let mut next = || values.next().expect("length checked");
        let mut state = PassState::default();
        for kind in kinds {
            let what = |what: &str| format!("{what} record for {}", kind.as_str());
            if let Some(pass) = parse(&what("pass"), next())? {
                state.passes.insert(*kind, pass);
            }
            if let Some(done) = parse(&what("done"), next())? {
                state.done.insert(*kind, done);
            }
        }
        state.gap = parse("gap report", next())?;
        state.demand = parse("demand record", next())?.unwrap_or_default();
        state.silence = parse("silence record", next())?;
        for stream in STREAMS {
            if next().is_some() {
                state.cursors.push(stream);
            }
        }
        Ok(state)
    }

    /// Puts `record` as the pass of the listed type `kind`, in one fenced write.
    pub async fn put_pass(
        &self,
        token: FencingToken,
        scope: &Scope,
        kind: EntityType,
        record: &PassRecord,
    ) -> Result<(), PortError> {
        let op = put(keys::pass(scope, kind), "pass record", record)?;
        self.store.write(token, &[op]).await
    }

    /// The demand record of `scope`; the default when there is none.
    pub async fn demand(&self, scope: &Scope) -> Result<Demand, PortError> {
        let mut got = self.store.get(&[keys::demand(scope)]).await?;
        let bytes = got.pop().ok_or_else(|| {
            PortError::new(
                PortErrorKind::Invalid,
                "the store gave no value for one key",
            )
        })?;
        Ok(parse("demand record", bytes)?.unwrap_or_default())
    }

    /// Puts `demand` as the demand record of `scope`, in one fenced write.
    pub async fn put_demand(
        &self,
        token: FencingToken,
        scope: &Scope,
        demand: &Demand,
    ) -> Result<(), PortError> {
        let op = put(keys::demand(scope), "demand record", demand)?;
        self.store.write(token, &[op]).await
    }

    /// Puts `record` as the receiver silence record, in one fenced write.
    pub async fn put_silence(
        &self,
        token: FencingToken,
        record: &SilenceRecord,
    ) -> Result<(), PortError> {
        let op = put(
            StoreKey(keys::RECEIVER_SILENCE.to_string()),
            "silence record",
            record,
        )?;
        self.store.write(token, &[op]).await
    }

    /// Deletes the pass records of `kinds`, in one fenced write.
    pub async fn delete_passes(
        &self,
        token: FencingToken,
        scope: &Scope,
        kinds: &[EntityType],
    ) -> Result<(), PortError> {
        let ops: Vec<StoreOp> = kinds
            .iter()
            .map(|kind| StoreOp::Delete {
                key: keys::pass(scope, *kind),
            })
            .collect();
        self.store.write(token, &ops).await
    }

    /// Puts `done` and deletes the pass of the listed type `kind`, in one fenced write.
    pub async fn complete(
        &self,
        token: FencingToken,
        scope: &Scope,
        kind: EntityType,
        done: &[(EntityType, PassDone)],
    ) -> Result<(), PortError> {
        let mut ops = done
            .iter()
            .map(|(covered, done)| put(keys::pass_done(scope, *covered), "done record", done))
            .collect::<Result<Vec<_>, PortError>>()?;
        ops.push(StoreOp::Delete {
            key: keys::pass(scope, kind),
        });
        self.store.write(token, &ops).await
    }
}

fn put<T: Serialize>(key: StoreKey, what: &str, value: &T) -> Result<StoreOp, PortError> {
    Ok(StoreOp::Put {
        key,
        value: serde_json::to_vec(value).map_err(|e| bad(what, e))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::datastore::MemoryDatastore;
    use crate::ids::{AccountId, FencingToken};
    use crate::ports::datastore::StoreOp;
    use crate::rules::testutil::t;
    use serde_json::json;

    use EntityType::{Customer, Invoice};

    fn pass_record(phase: Phase) -> PassRecord {
        PassRecord {
            reason: PassReason::Generation,
            started_at: t(5),
            covers: BTreeMap::from([(Invoice, Generation(2))]),
            phase,
            unit: 3,
            rows: 40,
            leftovers: 1,
            restarted: false,
            children_unseen: false,
        }
    }

    fn done() -> PassDone {
        PassDone {
            generation: Generation(2),
            reason: PassReason::Sweep,
            started_at: t(1),
            completed_at: t(2),
            rows: 10,
            leftovers: 0,
            children_unseen: false,
        }
    }

    fn demand() -> Demand {
        Demand {
            backfill_all: Some(t(3)),
            backfill: BTreeMap::from([(Customer, t(4))]),
            sweep: None,
        }
    }

    fn silence() -> SilenceRecord {
        SilenceRecord {
            watch_from: t(6),
            detected_at: None,
        }
    }

    fn gap() -> GapReport {
        GapReport {
            detected_at: t(8),
            last_polled_at: t(7),
            streams: vec![EventStream::V1],
        }
    }

    fn round_trip<T>(value: T)
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let bytes = serde_json::to_vec(&value).unwrap();
        assert_eq!(serde_json::from_slice::<T>(&bytes).unwrap(), value);
    }

    #[test]
    fn records_round_trip() {
        round_trip(pass_record(Phase::Listing {
            cursor: Some("cus_9".into()),
        }));
        round_trip(pass_record(Phase::Leftovers {
            kind: Invoice,
            after: Some(RowKey {
                account: AccountId("acct_1".into()),
                id: "in_1".into(),
            }),
        }));
        round_trip(pass_record(Phase::Done));
        round_trip(done());
        round_trip(demand());
        round_trip(Demand::default());
        round_trip(silence());
        assert_eq!(
            serde_json::to_value(Phase::Listing { cursor: None }).unwrap(),
            json!({"listing": {"cursor": null}})
        );
        assert_eq!(
            serde_json::to_value(PassReason::Silence).unwrap(),
            json!("silence")
        );
    }

    fn put<T: Serialize>(key: StoreKey, value: &T) -> StoreOp {
        StoreOp::Put {
            key,
            value: serde_json::to_vec(value).unwrap(),
        }
    }

    #[tokio::test]
    async fn load_reads_everything_in_one_call() {
        let ds = MemoryDatastore::new();
        let store = PassStore { store: &ds };
        let scope = Scope::Platform;
        assert_eq!(store.load(&scope).await.unwrap(), PassState::default());

        let pass = pass_record(Phase::Listing { cursor: None });
        let ops = [
            put(keys::pass(&scope, Customer), &pass),
            put(keys::pass_done(&scope, Invoice), &done()),
            put(keys::gap_report(&scope), &gap()),
            put(keys::demand(&scope), &demand()),
            put(StoreKey(keys::RECEIVER_SILENCE.into()), &silence()),
            put(
                keys::event_cursor(&scope, EventStream::V2),
                &json!({"created": null}),
            ),
            // Another scope's records are not read.
            put(
                keys::pass(&Scope::Connected(AccountId("acct_1".into())), Invoice),
                &pass,
            ),
        ];
        ds.write(FencingToken(1), &ops).await.unwrap();

        let calls = ds.faults().calls();
        let state = store.load(&scope).await.unwrap();
        assert_eq!(ds.faults().calls() - calls, 1, "one datastore call");
        assert_eq!(
            state,
            PassState {
                passes: BTreeMap::from([(Customer, pass)]),
                done: BTreeMap::from([(Invoice, done())]),
                gap: Some(gap()),
                demand: demand(),
                silence: Some(silence()),
                cursors: vec![EventStream::V2],
            }
        );
    }

    #[tokio::test]
    async fn writes_are_fenced_and_complete_replaces_the_pass_with_done_records() {
        let ds = MemoryDatastore::new();
        let store = PassStore { store: &ds };
        let scope = Scope::Platform;
        let pass = pass_record(Phase::Listing { cursor: None });
        store
            .put_pass(FencingToken(2), &scope, Invoice, &pass)
            .await
            .unwrap();
        store
            .put_pass(FencingToken(2), &scope, Customer, &pass)
            .await
            .unwrap();
        assert_eq!(
            store
                .put_pass(FencingToken(1), &scope, Invoice, &pass)
                .await
                .unwrap_err()
                .kind,
            PortErrorKind::Fenced
        );

        let line_items = PassDone {
            reason: PassReason::Generation,
            ..done()
        };
        store
            .complete(
                FencingToken(2),
                &scope,
                Invoice,
                &[
                    (Invoice, done()),
                    (EntityType::InvoiceLineItem, line_items.clone()),
                ],
            )
            .await
            .unwrap();
        store
            .delete_passes(FencingToken(2), &scope, &[Customer])
            .await
            .unwrap();
        let state = store.load(&scope).await.unwrap();
        assert!(state.passes.is_empty());
        assert_eq!(
            state.done,
            BTreeMap::from([(Invoice, done()), (EntityType::InvoiceLineItem, line_items)])
        );
    }

    #[tokio::test]
    async fn the_demand_is_read_and_written_alone() {
        let ds = MemoryDatastore::new();
        let store = PassStore { store: &ds };
        let scope = Scope::Platform;
        assert_eq!(store.demand(&scope).await.unwrap(), Demand::default());
        store
            .put_demand(FencingToken(2), &scope, &demand())
            .await
            .unwrap();
        assert_eq!(store.demand(&scope).await.unwrap(), demand());
        assert_eq!(store.load(&scope).await.unwrap().demand, demand());
        let err = store
            .put_demand(FencingToken(1), &scope, &Demand::default())
            .await
            .unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Fenced);
    }

    #[tokio::test]
    async fn load_reads_a_gap_report_written_before_stage_4() {
        // Stage 3b stored one stream per report, under `stream`.
        let old = json!({
            "detected_at": t(8),
            "last_polled_at": t(7),
            "stream": "V1",
        });
        let report: GapReport = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(report, gap());
        let none: GapReport = serde_json::from_value(json!({
            "detected_at": t(8),
            "last_polled_at": t(7),
        }))
        .unwrap();
        assert!(none.streams.is_empty());

        let ds = MemoryDatastore::new();
        ds.write(
            FencingToken(1),
            &[put(keys::gap_report(&Scope::Platform), &old)],
        )
        .await
        .unwrap();
        let state = PassStore { store: &ds }
            .load(&Scope::Platform)
            .await
            .unwrap();
        assert_eq!(state.gap, Some(gap()));
    }

    #[tokio::test]
    async fn load_refuses_a_record_it_cannot_read() {
        let ds = MemoryDatastore::new();
        ds.write(
            FencingToken(1),
            &[StoreOp::Put {
                key: keys::demand(&Scope::Platform),
                value: b"nope".to_vec(),
            }],
        )
        .await
        .unwrap();
        let err = PassStore { store: &ds }
            .load(&Scope::Platform)
            .await
            .unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Invalid);
    }
}
