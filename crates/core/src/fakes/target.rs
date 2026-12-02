//! In-memory `Target` for tests.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::{FakeClock, Faults};
use crate::contract::target::{InspectedRow, RowInspector};
use crate::error::{PortError, PortErrorKind};
use crate::ids::{AccountId, Generation};
use crate::mapping::{ColumnValue, Mapping};
use crate::ports::target::{
    ApplyBatch, LeftoverPage, LeftoverRow, LeftoverScan, RowKey, RowOp, RowOutcome, TableRef,
    TableReport, Target, TargetProblem,
};
use crate::rules::guard::{ExistingRow, UpsertDecision, decide_upsert};
use crate::time::{Clock, Timestamp};

/// One stored row.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryRow {
    pub columns: Vec<(String, ColumnValue)>,
    pub snapshot: serde_json::Value,
    pub fetched_at: Timestamp,
    pub changed_at: Timestamp,
    pub generation: Generation,
    pub deleted_at: Option<Timestamp>,
}

type Rows = BTreeMap<(AccountId, String), MemoryRow>;

#[derive(Default)]
struct Table {
    /// Column names the table was created with.
    columns: HashSet<String>,
    rows: Rows,
}

/// A `Target` that keeps its tables in memory. Clones share state.
#[derive(Clone)]
pub struct MemoryTarget {
    clock: FakeClock,
    faults: Faults,
    tables: Arc<Mutex<HashMap<String, Table>>>,
}

impl MemoryTarget {
    /// `now()` and deadlines use `clock`.
    pub fn new(clock: FakeClock) -> Self {
        Self {
            clock,
            faults: Faults::default(),
            tables: Arc::default(),
        }
    }

    /// Creates the table with every column the mapping names.
    pub fn create_table(&self, mapping: &Mapping) {
        let table = Table {
            columns: named_columns(mapping).into_iter().collect(),
            rows: Rows::new(),
        };
        self.tables
            .lock()
            .unwrap()
            .insert(mapping.table.clone(), table);
    }

    pub fn row(&self, table: &str, key: &RowKey) -> Option<MemoryRow> {
        let tables = self.tables.lock().unwrap();
        tables.get(table)?.rows.get(&slot(key)).cloned()
    }

    pub fn faults(&self) -> &Faults {
        &self.faults
    }
}

/// Every column a mapping names: the reserved ones, then the mapped ones.
fn named_columns(m: &Mapping) -> Vec<String> {
    let t = TableRef::from(m);
    [
        Some(t.account_column),
        Some(t.id_column),
        Some(t.fetched_at_column),
        t.changed_at_column,
        Some(t.generation_column),
        Some(t.snapshot_column),
        t.deleted_at_column,
    ]
    .into_iter()
    .flatten()
    .chain(m.columns.iter().map(|c| c.column.clone()))
    .collect()
}

#[async_trait]
impl RowInspector for MemoryTarget {
    async fn row(&self, table: &TableRef, key: &RowKey) -> Option<InspectedRow> {
        let r = MemoryTarget::row(self, &table.table, key)?;
        Some(InspectedRow {
            columns: r.columns,
            snapshot: r.snapshot,
            fetched_at: r.fetched_at,
            changed_at: table.changed_at_column.as_ref().map(|_| r.changed_at),
            generation: r.generation,
            deleted_at: r.deleted_at,
        })
    }
}

fn no_table(table: &str) -> PortError {
    PortError::new(PortErrorKind::Invalid, format!("no such table: {table}"))
}

fn slot(key: &RowKey) -> (AccountId, String) {
    (key.account.clone(), key.id.clone())
}

#[async_trait]
impl Target for MemoryTarget {
    async fn validate(&self, mappings: &[Mapping]) -> Result<Vec<TableReport>, PortError> {
        self.faults.check().await?;
        let tables = self.tables.lock().unwrap();
        Ok(mappings
            .iter()
            .map(|m| {
                let problems = match tables.get(&m.table) {
                    None => vec![TargetProblem::MissingTable],
                    Some(table) => named_columns(m)
                        .into_iter()
                        .filter(|c| !table.columns.contains(c))
                        .map(|column| TargetProblem::MissingColumn { column })
                        .collect(),
                };
                TableReport {
                    table: m.table.clone(),
                    problems,
                }
            })
            .collect())
    }

    async fn apply(&self, batch: &ApplyBatch) -> Result<Vec<RowOutcome>, PortError> {
        self.faults.check().await?;
        let mut tables = self.tables.lock().unwrap();
        let now = self.clock.now();
        let past_deadline = now >= batch.deadline;
        batch
            .ops
            .iter()
            .map(|op| {
                let (table, key) = op_target(op);
                let rows = &mut tables
                    .get_mut(&table.table)
                    .ok_or_else(|| no_table(&table.table))?
                    .rows;
                Ok(if past_deadline {
                    RowOutcome::PastDeadline
                } else {
                    apply_op(rows, key, op, micros(now))
                })
            })
            .collect()
    }

    async fn scan_leftovers(&self, scan: &LeftoverScan) -> Result<LeftoverPage, PortError> {
        self.faults.check().await?;
        let tables = self.tables.lock().unwrap();
        let table = tables
            .get(&scan.table.table)
            .ok_or_else(|| no_table(&scan.table.table))?;
        let limit = scan.limit as usize;
        let mut rows: Vec<LeftoverRow> = table
            .rows
            .iter()
            .filter(|(k, _)| scan.after.as_ref().is_none_or(|a| **k > slot(a)))
            .filter(|(_, r)| {
                scan.below_generation.is_some_and(|g| r.generation < g)
                    || scan.fetched_before.is_some_and(|f| r.fetched_at < f)
            })
            .take(limit + 1)
            .map(|((account, id), r)| LeftoverRow {
                key: RowKey {
                    account: account.clone(),
                    id: id.clone(),
                },
                deleted: r.deleted_at.is_some(),
            })
            .collect();
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = if more {
            rows.last().map(|r| r.key.clone()).or(scan.after.clone())
        } else {
            None
        };
        Ok(LeftoverPage { rows, next })
    }

    async fn now(&self) -> Result<Timestamp, PortError> {
        self.faults.check().await?;
        Ok(self.clock.now())
    }
}

fn op_target(op: &RowOp) -> (&TableRef, &RowKey) {
    match op {
        RowOp::Upsert { table, key, .. }
        | RowOp::MarkDeleted { table, key, .. }
        | RowOp::HardDelete { table, key }
        | RowOp::Restamp { table, key, .. } => (table, key),
    }
}

/// Cut to microseconds, the precision timestamps cross the `Target` port at.
fn micros(t: Timestamp) -> Timestamp {
    Timestamp::from_timestamp_micros(t.timestamp_micros()).expect("in range")
}

/// Applies one op. `now` is the target's clock at the write, already cut to microseconds.
fn apply_op(rows: &mut Rows, key: &RowKey, op: &RowOp, now: Timestamp) -> RowOutcome {
    let slot = slot(key);
    match op {
        RowOp::Upsert {
            columns,
            snapshot,
            fetched_at,
            generation,
            revive,
            ..
        } => {
            let fetched_at = micros(*fetched_at);
            let decision = decide_upsert(
                rows.get(&slot).map(|r| ExistingRow {
                    fetched_at: r.fetched_at,
                    deleted: r.deleted_at.is_some(),
                    snapshot: &r.snapshot,
                }),
                fetched_at,
                snapshot,
                *revive,
            );
            let fresh = || MemoryRow {
                columns: columns.clone(),
                snapshot: snapshot.clone(),
                fetched_at,
                changed_at: now,
                generation: *generation,
                deleted_at: None,
            };
            match decision {
                UpsertDecision::Insert => {
                    rows.insert(slot, fresh());
                    RowOutcome::Inserted
                }
                UpsertDecision::Update => {
                    rows.insert(slot, fresh());
                    RowOutcome::Updated
                }
                UpsertDecision::TouchOnly => {
                    let row = rows.get_mut(&slot).expect("decided on an existing row");
                    row.columns = columns.clone();
                    row.fetched_at = fetched_at;
                    row.generation = *generation;
                    RowOutcome::Unchanged
                }
                UpsertDecision::SkipOlder => RowOutcome::SkippedOlder,
                UpsertDecision::SkipDeleted => RowOutcome::SkippedDeleted,
            }
        }
        RowOp::MarkDeleted {
            deleted_at,
            fetched_at,
            generation,
            ..
        } => match rows.get_mut(&slot) {
            None => RowOutcome::NotFound,
            Some(row) => {
                let already_deleted = row.deleted_at.is_some();
                row.fetched_at = row.fetched_at.max(micros(*fetched_at));
                row.generation = *generation;
                if already_deleted {
                    RowOutcome::Unchanged
                } else {
                    row.deleted_at = Some(micros(*deleted_at));
                    row.changed_at = now;
                    RowOutcome::Deleted
                }
            }
        },
        RowOp::HardDelete { .. } => match rows.remove(&slot) {
            Some(_) => RowOutcome::Deleted,
            None => RowOutcome::NotFound,
        },
        RowOp::Restamp {
            fetched_at,
            generation,
            ..
        } => match rows.get_mut(&slot) {
            None => RowOutcome::NotFound,
            Some(row) => {
                row.fetched_at = row.fetched_at.max(micros(*fetched_at));
                row.generation = *generation;
                RowOutcome::Unchanged
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::error::{ErrorClass, PortError, PortErrorKind};
    use crate::ids::{AccountId, ApiVersion, Generation};
    use crate::mapping::{ColumnMap, ColumnType, DeleteMode, Mapping};
    use crate::ports::target::{ApplyBatch, RowKey, RowOp, RowOutcome, TableRef, Target};
    use crate::rules::testutil::t;

    fn mapping(table: &str, delete: DeleteMode) -> Mapping {
        Mapping {
            table: table.into(),
            api_version: ApiVersion("2026-11-18.endive".into()),
            columns: vec![
                ColumnMap {
                    path: "email".into(),
                    column: "email".into(),
                    ty: ColumnType::Text,
                },
                ColumnMap {
                    path: "created".into(),
                    column: "created".into(),
                    ty: ColumnType::Timestamp,
                },
            ],
            account_column: "account".into(),
            id_column: "id".into(),
            fetched_at_column: "fetched_at".into(),
            changed_at_column: Some("changed_at".into()),
            generation_column: "generation".into(),
            snapshot_column: "snapshot".into(),
            delete,
        }
    }

    fn soft_mapping() -> Mapping {
        mapping(
            "customers_soft",
            DeleteMode::Soft {
                deleted_at_column: "deleted_at".into(),
            },
        )
    }

    fn hard_mapping() -> Mapping {
        mapping("customers", DeleteMode::Hard)
    }

    fn row_key(id: &str) -> RowKey {
        RowKey {
            account: AccountId("acct_test".into()),
            id: id.into(),
        }
    }

    fn upsert(id: &str, fetched_at: Timestamp, snapshot: Value) -> RowOp {
        RowOp::Upsert {
            table: TableRef::from(&hard_mapping()),
            key: row_key(id),
            columns: vec![("email".into(), ColumnValue::Text("a@b.c".into()))],
            snapshot,
            fetched_at,
            generation: Generation(1),
            revive: false,
        }
    }

    #[tokio::test]
    async fn memory_target_passes_the_contract() {
        let target = MemoryTarget::new(FakeClock::new(t(1_000)));
        let (soft, hard) = (soft_mapping(), hard_mapping());
        target.create_table(&soft);
        target.create_table(&hard);
        crate::contract::target::run(&target, &target, &soft, &hard).await;
    }

    #[tokio::test]
    async fn a_write_at_the_deadline_is_refused() {
        let clock = FakeClock::new(t(100));
        let target = MemoryTarget::new(clock.clone());
        target.create_table(&hard_mapping());
        let batch = ApplyBatch {
            deadline: t(100),
            ops: vec![upsert("cus_1", t(99), json!({"id": "cus_1"}))],
        };
        assert_eq!(
            target.apply(&batch).await.unwrap(),
            vec![RowOutcome::PastDeadline]
        );
        assert!(target.row("customers", &row_key("cus_1")).is_none());
    }

    #[tokio::test]
    async fn changed_at_moves_only_when_the_snapshot_changes() {
        let clock = FakeClock::new(t(100));
        let target = MemoryTarget::new(clock.clone());
        target.create_table(&hard_mapping());
        let apply = |fetched_at: Timestamp, snapshot: Value| {
            let batch = ApplyBatch {
                deadline: t(10_000),
                ops: vec![upsert("cus_1", fetched_at, snapshot)],
            };
            let target = target.clone();
            async move { target.apply(&batch).await.unwrap()[0] }
        };
        let row = || target.row("customers", &row_key("cus_1")).unwrap();
        let tick = || clock.advance(std::time::Duration::from_secs(10));

        // changed-at is the target's clock at the write, not the op's fetched_at.
        assert_eq!(apply(t(1), json!({"a": 1})).await, RowOutcome::Inserted);
        assert_eq!((row().changed_at, row().fetched_at), (t(100), t(1)));

        tick();
        assert_eq!(apply(t(2), json!({"a": 1})).await, RowOutcome::Unchanged);
        assert_eq!((row().changed_at, row().fetched_at), (t(100), t(2)));

        tick();
        assert_eq!(apply(t(3), json!({"a": 2})).await, RowOutcome::Updated);
        assert_eq!((row().changed_at, row().fetched_at), (t(120), t(3)));
        assert_eq!(row().snapshot, json!({"a": 2}));
        assert_eq!(
            row().columns,
            vec![("email".to_string(), ColumnValue::Text("a@b.c".into()))]
        );
    }

    #[tokio::test]
    async fn timestamps_are_kept_and_compared_at_microsecond_precision() {
        let clock = FakeClock::new(t(100) + chrono::Duration::nanoseconds(700));
        let target = MemoryTarget::new(clock);
        target.create_table(&soft_mapping());
        let table = TableRef::from(&soft_mapping());
        let apply = |op: RowOp| {
            let batch = ApplyBatch {
                deadline: t(10_000),
                ops: vec![op],
            };
            let target = target.clone();
            async move { target.apply(&batch).await.unwrap()[0] }
        };
        let upsert = |fetched_at: Timestamp, snapshot: Value| RowOp::Upsert {
            table: table.clone(),
            key: row_key("cus_1"),
            columns: vec![],
            snapshot,
            fetched_at,
            generation: Generation(1),
            revive: false,
        };
        let row = || target.row("customers_soft", &row_key("cus_1")).unwrap();
        let base = t(1) + chrono::Duration::microseconds(5);

        assert_eq!(
            apply(upsert(
                base + chrono::Duration::nanoseconds(300),
                json!({"a": 1})
            ))
            .await,
            RowOutcome::Inserted
        );
        assert_eq!(row().fetched_at, base, "fetched_at is cut to microseconds");
        assert_eq!(
            row().changed_at,
            t(100),
            "changed-at is cut to microseconds"
        );

        assert_eq!(
            apply(upsert(
                base + chrono::Duration::nanoseconds(900),
                json!({"a": 2})
            ))
            .await,
            RowOutcome::SkippedOlder,
            "a fetch newer only below a microsecond ties, and a tie is older"
        );
        assert_eq!(row().snapshot, json!({"a": 1}));

        let deleted_at = t(50) + chrono::Duration::nanoseconds(999);
        let delete = RowOp::MarkDeleted {
            table: table.clone(),
            key: row_key("cus_1"),
            deleted_at,
            fetched_at: base,
            generation: Generation(2),
        };
        assert_eq!(apply(delete).await, RowOutcome::Deleted);
        assert_eq!(
            row().deleted_at,
            Some(t(50)),
            "deleted_at is cut to microseconds"
        );
    }

    #[tokio::test]
    async fn injected_faults_surface_as_port_errors() {
        let target = MemoryTarget::new(FakeClock::new(t(0)));
        target
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::Unavailable, "down"));
        assert_eq!(
            target.now().await.unwrap_err().class(),
            ErrorClass::Transient
        );
        assert!(target.now().await.is_ok());
    }
}
