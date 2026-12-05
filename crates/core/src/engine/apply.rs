//! The permit-guarded, batched target write shared by the notification worker and the
//! backfiller (rules 8 and 9): both write through a `Writer`, never at the same time.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::TimeDelta;
use tokio::sync::watch;

use crate::engine::lease_keeper::{LeaseStatus, Permit};
use crate::engine::{CALL_TIMEOUT, bounded};
use crate::error::{ErrorClass, PortError, PortErrorKind};
use crate::ports::target::{ApplyBatch, RowOp, RowOutcome, Target};
use crate::rules::lease::skew_ok;
use crate::settings::Settings;
use crate::time::{Clock, Timestamp};

/// Row ops per target call.
pub const APPLY_BATCH: usize = 100;
/// How often the target's clock is compared with the engine's (rule 8).
pub const SKEW_CHECK_EVERY: Duration = Duration::from_secs(10);

/// Writes row ops to the target under the lease: a fresh permit for the token a unit
/// started with before each target call, and the target's clock checked against the
/// engine's. Holds no state between calls except when the clock was last checked and
/// whether the lease lapsed.
pub struct Writer {
    target: Arc<dyn Target>,
    clock: Arc<dyn Clock>,
    /// The lease keeper's status; `None` keeps the permit a unit started with (for
    /// tests that pass a fixed one).
    lease: Option<watch::Receiver<LeaseStatus>>,
    last_skew_check: Option<Timestamp>,
    /// A permit was refused because the lease no longer gives the token one.
    lease_lapsed: AtomicBool,
}

/// What one `Writer::apply` did.
#[derive(Debug, Clone, PartialEq)]
pub struct Applied {
    /// One slot per op, in the order given; `None` for an op whose batch failed.
    pub outcomes: Vec<Option<RowOutcome>>,
    /// Indexes of the ops whose batch the target refused with a permanent error.
    pub refused: Vec<(usize, PortError)>,
    /// The engine-clock duration of the last target call.
    pub last_apply: Option<Duration>,
}

impl Writer {
    pub fn new(
        target: Arc<dyn Target>,
        clock: Arc<dyn Clock>,
        lease: Option<watch::Receiver<LeaseStatus>>,
    ) -> Self {
        Self {
            target,
            clock,
            lease,
            last_skew_check: None,
            lease_lapsed: AtomicBool::new(false),
        }
    }

    /// The permit for `started`'s token now (stage 3b decision 20): `started` itself
    /// without a lease to read, else the lease's current one. If the lease no longer
    /// gives the token a permit (lost, past its deadline, or held under another token),
    /// an `Unavailable` error and the lapsed flag: the lease is gone, which is not a
    /// store's fence.
    pub fn permit(&self, started: Permit) -> Result<Permit, PortError> {
        let Some(lease) = &self.lease else {
            return Ok(started);
        };
        let current = lease
            .borrow()
            .permit_at(self.clock.now())
            .filter(|permit| permit.token == started.token);
        current.ok_or_else(|| {
            self.lease_lapsed.store(true, Ordering::SeqCst);
            PortError::new(
                PortErrorKind::Unavailable,
                format!(
                    "the lease no longer gives token {} a permit",
                    started.token.0
                ),
            )
        })
    }

    /// Whether a permit was refused because the lease lapsed since the flag was last
    /// taken. Clears the flag.
    pub fn take_lease_lapsed(&mut self) -> bool {
        std::mem::take(self.lease_lapsed.get_mut())
    }

    /// Rule 8, at most every `SKEW_CHECK_EVERY`. `Some(skew)` when it measured.
    ///
    /// Refuses to write (`Unavailable`) while the target's clock is more than half the
    /// lease margin away from the engine's.
    pub async fn check_skew(
        &mut self,
        now: Timestamp,
        settings: &Settings,
    ) -> Result<Option<TimeDelta>, PortError> {
        let every = TimeDelta::from_std(SKEW_CHECK_EVERY).unwrap_or(TimeDelta::MAX);
        if self
            .last_skew_check
            .is_some_and(|at| now.signed_duration_since(at) < every)
        {
            return Ok(None);
        }
        let before = self.clock.now();
        let target_now = bounded(
            &*self.clock,
            CALL_TIMEOUT,
            "target clock read",
            self.target.now(),
        )
        .await?;
        let after = self.clock.now();
        let midpoint = before + (after - before) / 2;
        let skew = target_now - midpoint;
        if !skew_ok(midpoint, target_now, settings.lease.margin) {
            return Err(PortError::new(
                PortErrorKind::Unavailable,
                format!(
                    "target clock differs from the engine's by {} ms, more than half the \
                     lease margin of {:?}",
                    skew.num_milliseconds(),
                    settings.lease.margin
                ),
            ));
        }
        self.last_skew_check = Some(after);
        Ok(Some(skew))
    }

    /// Groups the ops by table in order of first appearance and applies them in batches
    /// of `APPLY_BATCH`, each under a fresh permit's deadline.
    ///
    /// Returns an error, and stops, when a permit is refused, a write reaches the lease
    /// deadline (`Unavailable`: retried with a fresh permit), the target gives the wrong
    /// number of outcomes (`Other`), or a target call fails transiently or is fenced. A
    /// batch the target refuses with any other error is recorded in `refused`, and the
    /// remaining batches still run.
    pub async fn apply(&self, ops: &[&RowOp], started: Permit) -> Result<Applied, PortError> {
        // Op indexes per table, tables in order of first appearance.
        let mut tables: Vec<(&str, Vec<usize>)> = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            let table = op_table(op);
            match tables.iter_mut().find(|(name, _)| *name == table) {
                Some((_, slots)) => slots.push(i),
                None => tables.push((table, vec![i])),
            }
        }
        let mut applied = Applied {
            outcomes: vec![None; ops.len()],
            refused: Vec::new(),
            last_apply: None,
        };
        let batches = tables
            .iter()
            .flat_map(|(_, slots)| slots.chunks(APPLY_BATCH));
        for slots in batches {
            let batch = ApplyBatch {
                deadline: self.permit(started)?.deadline,
                ops: slots.iter().map(|&i| ops[i].clone()).collect(),
            };
            let call_started = self.clock.now();
            let result = bounded(
                &*self.clock,
                CALL_TIMEOUT,
                "target apply",
                self.target.apply(&batch),
            )
            .await;
            applied.last_apply = Some(
                (self.clock.now() - call_started)
                    .to_std()
                    .unwrap_or_default(),
            );
            match result {
                Ok(outcomes) if outcomes.len() == slots.len() => {
                    if outcomes.contains(&RowOutcome::PastDeadline) {
                        // Late, not fenced: the step is retried with a fresh permit.
                        return Err(PortError::new(
                            PortErrorKind::Unavailable,
                            "a target write reached the lease deadline",
                        ));
                    }
                    for (&i, outcome) in slots.iter().zip(outcomes) {
                        applied.outcomes[i] = Some(outcome);
                    }
                }
                Ok(outcomes) => {
                    return Err(PortError::new(
                        PortErrorKind::Other,
                        format!(
                            "the target gave {} outcomes for {} ops",
                            outcomes.len(),
                            slots.len()
                        ),
                    ));
                }
                Err(e) if e.class() == ErrorClass::Transient || e.kind == PortErrorKind::Fenced => {
                    return Err(e);
                }
                Err(e) => applied
                    .refused
                    .extend(slots.iter().map(|&i| (i, e.clone()))),
            }
        }
        Ok(applied)
    }
}

/// The table `op` writes to.
pub(crate) fn op_table(op: &RowOp) -> &str {
    match op {
        RowOp::Upsert { table, .. }
        | RowOp::MarkDeleted { table, .. }
        | RowOp::Restamp { table, .. } => &table.table,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::engine::lease_keeper::{LeaseStatus, Permit};
    use crate::error::{PortError, PortErrorKind};
    use crate::fakes::settings::with_mappings;
    use crate::fakes::{FakeClock, MemoryTarget};
    use crate::ids::{AccountId, EntityType, FencingToken, PipelineId};
    use crate::mapping::{Mapping, project_row};
    use crate::ports::lock::Lease;
    use crate::ports::target::{
        ApplyBatch, LeftoverPage, LeftoverScan, RemoveDeleted, RowKey, RowOp, RowOutcome, TableRef,
        TableReport, Target,
    };
    use crate::rules::testutil::t;
    use crate::settings::Settings;
    use crate::time::{Clock, Timestamp};

    const S: fn(u64) -> Duration = Duration::from_secs;

    /// A `MemoryTarget` that records, for each batch, its tables and deadline.
    struct Recording {
        inner: MemoryTarget,
        batches: Mutex<Vec<(Vec<String>, Timestamp)>>,
    }

    #[async_trait]
    impl Target for Recording {
        async fn validate(&self, mappings: &[Mapping]) -> Result<Vec<TableReport>, PortError> {
            self.inner.validate(mappings).await
        }

        async fn apply(&self, batch: &ApplyBatch) -> Result<Vec<RowOutcome>, PortError> {
            let tables = batch
                .ops
                .iter()
                .map(|op| op_table(op).to_string())
                .collect();
            self.batches.lock().unwrap().push((tables, batch.deadline));
            self.inner.apply(batch).await
        }

        async fn scan_leftovers(&self, scan: &LeftoverScan) -> Result<LeftoverPage, PortError> {
            self.inner.scan_leftovers(scan).await
        }

        async fn remove_deleted(&self, batch: &RemoveDeleted) -> Result<u32, PortError> {
            self.inner.remove_deleted(batch).await
        }

        async fn now(&self) -> Result<Timestamp, PortError> {
            self.inner.now().await
        }
    }

    struct World {
        clock: FakeClock,
        settings: Settings,
        target: Arc<Recording>,
    }

    impl World {
        /// Customer and product mappings; a table for each kind in `tables`.
        fn new(tables: &[EntityType]) -> Self {
            let clock = FakeClock::new(t(1000));
            let settings = with_mappings(&[EntityType::Customer, EntityType::Product]);
            let inner = MemoryTarget::new(clock.clone());
            for kind in tables {
                inner.create_table(&settings.mappings[kind]);
            }
            Self {
                clock,
                settings,
                target: Arc::new(Recording {
                    inner,
                    batches: Mutex::new(Vec::new()),
                }),
            }
        }

        fn writer(&self, lease: Option<watch::Receiver<LeaseStatus>>) -> Writer {
            Writer::new(self.target.clone(), Arc::new(self.clock.clone()), lease)
        }

        fn upsert(&self, kind: EntityType, id: &str) -> RowOp {
            let mapping = &self.settings.mappings[&kind];
            let object = json!({ "id": id });
            RowOp::Upsert {
                table: TableRef::from(mapping),
                key: RowKey {
                    account: AccountId("acct_test".into()),
                    id: id.into(),
                },
                columns: project_row(mapping, &object).unwrap(),
                snapshot: object,
                fetched_at: self.clock.now(),
                generation: crate::engine::FIRST_GENERATION,
            }
        }

        fn batches(&self) -> Vec<(Vec<String>, Timestamp)> {
            self.target.batches.lock().unwrap().clone()
        }
    }

    fn permit(deadline: Timestamp) -> Permit {
        Permit {
            token: FencingToken(1),
            deadline,
        }
    }

    /// A lease held under `token` with `deadline`, as the keeper publishes it.
    fn held(token: u64, at: Timestamp, deadline: Timestamp) -> LeaseStatus {
        LeaseStatus::Held {
            lease: Lease {
                pipeline: PipelineId("p".into()),
                holder: "a".into(),
                token: FencingToken(token),
                acquired_at: at,
                expires_at: deadline + S(5),
                previous_released_cleanly: true,
            },
            writable_from: at,
            deadline,
        }
    }

    #[tokio::test]
    async fn ops_are_batched_per_table_under_a_fresh_permit() {
        let w = World::new(&[EntityType::Customer, EntityType::Product]);
        // Every third op is a product; the rest are customers.
        let ops: Vec<RowOp> = (0..250)
            .map(|i| {
                let kind = if i % 3 == 0 {
                    EntityType::Product
                } else {
                    EntityType::Customer
                };
                w.upsert(kind, &format!("x_{i}"))
            })
            .collect();
        // Every fifth op is written beforehand, so its outcome is `SkippedOlder` (a read
        // no newer than the row's).
        let early: Vec<&RowOp> = ops.iter().step_by(5).collect();
        let writer = w.writer(None);
        writer.apply(&early, permit(t(1_000_000))).await.unwrap();
        w.target.batches.lock().unwrap().clear();

        // The lease has moved the deadline on since the unit started.
        let (_lease, rx) = watch::channel(held(1, t(1000), t(5000)));
        let writer = w.writer(Some(rx));
        let all: Vec<&RowOp> = ops.iter().collect();
        let applied = writer.apply(&all, permit(t(2000))).await.unwrap();

        let batches = w.batches();
        let sizes: Vec<(&str, usize)> = batches
            .iter()
            .map(|(tables, _)| (tables[0].as_str(), tables.len()))
            .collect();
        // Tables in order of first appearance: op 0 is a product.
        assert_eq!(
            sizes,
            [("product", 84), ("customer", 100), ("customer", 66)]
        );
        for (tables, deadline) in &batches {
            assert!(tables.iter().all(|table| *table == tables[0]));
            assert_eq!(*deadline, t(5000));
        }
        assert!(applied.refused.is_empty());
        assert!(applied.last_apply.is_some());
        let expected: Vec<Option<RowOutcome>> = (0..250)
            .map(|i| {
                Some(if i % 5 == 0 {
                    RowOutcome::SkippedOlder
                } else {
                    RowOutcome::Inserted
                })
            })
            .collect();
        assert_eq!(applied.outcomes, expected);
    }

    #[tokio::test]
    async fn a_permanent_refusal_marks_its_batch_and_the_rest_still_runs() {
        // No product table.
        let w = World::new(&[EntityType::Customer]);
        let ops = [
            w.upsert(EntityType::Product, "prod_1"),
            w.upsert(EntityType::Customer, "cus_1"),
            w.upsert(EntityType::Product, "prod_2"),
            w.upsert(EntityType::Customer, "cus_2"),
        ];
        let all: Vec<&RowOp> = ops.iter().collect();
        let applied = w
            .writer(None)
            .apply(&all, permit(t(1_000_000)))
            .await
            .unwrap();
        assert_eq!(
            applied.outcomes,
            [
                None,
                Some(RowOutcome::Inserted),
                None,
                Some(RowOutcome::Inserted)
            ]
        );
        let refused: Vec<usize> = applied.refused.iter().map(|(i, _)| *i).collect();
        assert_eq!(refused, [0, 2]);
        assert!(
            applied
                .refused
                .iter()
                .all(|(_, e)| e.kind == PortErrorKind::Invalid)
        );
        assert_eq!(w.batches().len(), 2);
    }

    #[tokio::test]
    async fn a_write_past_the_deadline_is_unavailable() {
        let w = World::new(&[EntityType::Customer]);
        let op = w.upsert(EntityType::Customer, "cus_1");
        let err = w
            .writer(None)
            .apply(&[&op], permit(w.clock.now()))
            .await
            .unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Unavailable);
        assert_eq!(err.message, "a target write reached the lease deadline");
    }

    #[tokio::test]
    async fn a_lapsed_lease_gives_no_permit() {
        let w = World::new(&[EntityType::Customer]);
        let (lease, rx) = watch::channel(held(1, t(1000), t(5000)));
        let mut writer = w.writer(Some(rx));
        let started = permit(t(5000));
        assert_eq!(writer.permit(started), Ok(started));
        assert!(!writer.take_lease_lapsed());

        lease.send_replace(held(2, t(1000), t(5000)));
        let err = writer.permit(started).unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Unavailable);
        let op = w.upsert(EntityType::Customer, "cus_1");
        assert!(writer.apply(&[&op], started).await.is_err());
        assert!(w.batches().is_empty(), "no write was tried");
        assert!(writer.take_lease_lapsed());
        assert!(!writer.take_lease_lapsed(), "taking clears the flag");
    }
}
