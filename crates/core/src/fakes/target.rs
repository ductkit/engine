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
    ApplyBatch, LeftoverPage, LeftoverRow, LeftoverScan, RemoveDeleted, RowKey, RowOp, RowOutcome,
    TableRef, TableReport, Target, TargetProblem,
};
use crate::rules::delete::DeleteMark;
use crate::rules::guard::{ExistingRow, MarkDecision, UpsertDecision, decide_mark, decide_upsert};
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
    pub delete_confirmed: bool,
}

impl MemoryRow {
    /// The row's delete mark, `None` when live.
    fn mark(&self) -> Option<DeleteMark> {
        self.deleted_at.map(|_| {
            if self.delete_confirmed {
                DeleteMark::Confirmed
            } else {
                DeleteMark::Provisional
            }
        })
    }
}

type Rows = BTreeMap<(AccountId, String), MemoryRow>;

#[derive(Default)]
struct Table {
    /// Column names the table was created with.
    columns: HashSet<String>,
    /// The mapped columns, in mapping order: the table's own knowledge of its columns,
    /// used to read a stub's unset columns back as null.
    mapped: Vec<String>,
    /// Columns created refusing nulls.
    not_null: HashSet<String>,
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
        self.create_table_not_null(mapping, &[]);
    }

    /// Creates the table with every column the mapping names, the ones in `not_null`
    /// refusing nulls (which `validate` reports for a mapped or snapshot column).
    pub fn create_table_not_null(&self, mapping: &Mapping, not_null: &[&str]) {
        let table = Table {
            columns: named_columns(mapping).into_iter().collect(),
            mapped: mapping.columns.iter().map(|c| c.column.clone()).collect(),
            not_null: not_null.iter().map(|c| c.to_string()).collect(),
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
        Some(t.deleted_at_column),
        Some(t.delete_confirmed_column),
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
            delete_confirmed: r.delete_confirmed,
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
                    Some(table) => {
                        let missing = named_columns(m)
                            .into_iter()
                            .filter(|c| !table.columns.contains(c))
                            .map(|column| TargetProblem::MissingColumn { column });
                        let nullable = std::iter::once(&m.snapshot_column)
                            .chain(m.columns.iter().map(|c| &c.column))
                            .filter(|c| table.not_null.contains(*c))
                            .map(|c| TargetProblem::NotNullable { column: c.clone() });
                        missing.chain(nullable).collect()
                    }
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
                let table = tables
                    .get_mut(&table.table)
                    .ok_or_else(|| no_table(&table.table))?;
                Ok(if past_deadline {
                    RowOutcome::PastDeadline
                } else {
                    apply_op(table, key, op, micros(now))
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
            .filter(|(_, r)| r.mark() != Some(DeleteMark::Confirmed))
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

    async fn remove_deleted(&self, batch: &RemoveDeleted) -> Result<u32, PortError> {
        self.faults.check().await?;
        let mut tables = self.tables.lock().unwrap();
        let table = tables
            .get_mut(&batch.table.table)
            .ok_or_else(|| no_table(&batch.table.table))?;
        if self.clock.now() >= batch.deadline {
            return Err(PortError::new(
                PortErrorKind::Unavailable,
                "a removal reached the lease deadline",
            ));
        }
        let before = micros(batch.deleted_before);
        let expired: Vec<(AccountId, String)> = table
            .rows
            .iter()
            .filter(|(_, r)| r.deleted_at.is_some_and(|at| at < before))
            .take(batch.limit as usize)
            .map(|(slot, _)| slot.clone())
            .collect();
        for slot in &expired {
            table.rows.remove(slot);
        }
        Ok(expired.len() as u32)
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
        | RowOp::Restamp { table, key, .. } => (table, key),
    }
}

/// Cut to microseconds, the precision timestamps cross the `Target` port at.
fn micros(t: Timestamp) -> Timestamp {
    Timestamp::from_timestamp_micros(t.timestamp_micros()).expect("in range")
}

/// Applies one op. `now` is the target's clock at the write, already cut to microseconds.
fn apply_op(table: &mut Table, key: &RowKey, op: &RowOp, now: Timestamp) -> RowOutcome {
    let slot = slot(key);
    let rows = &mut table.rows;
    match op {
        RowOp::Upsert {
            columns,
            snapshot,
            fetched_at,
            generation,
            ..
        } => {
            let fetched_at = micros(*fetched_at);
            let decision = decide_upsert(
                rows.get(&slot).map(|r| ExistingRow {
                    fetched_at: r.fetched_at,
                    deleted: r.mark(),
                    snapshot: &r.snapshot,
                }),
                fetched_at,
                snapshot,
            );
            let fresh = || MemoryRow {
                columns: columns.clone(),
                snapshot: snapshot.clone(),
                fetched_at,
                changed_at: now,
                generation: *generation,
                deleted_at: None,
                delete_confirmed: false,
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
            confirmed,
            ..
        } => {
            let (deleted_at, fetched_at) = (micros(*deleted_at), micros(*fetched_at));
            let decision = decide_mark(rows.get(&slot).map(MemoryRow::mark), *confirmed);
            if decision == MarkDecision::InsertStub {
                // The op sets no mapped column. This table defines no defaults, so its
                // unset columns read back as null, as in a database.
                let unset = table.mapped.iter().map(|c| (c.clone(), ColumnValue::Null));
                let stub = MemoryRow {
                    columns: unset.collect(),
                    snapshot: serde_json::Value::Null,
                    fetched_at,
                    changed_at: now,
                    generation: *generation,
                    deleted_at: Some(deleted_at),
                    delete_confirmed: *confirmed,
                };
                rows.insert(slot, stub);
                return RowOutcome::Deleted;
            }
            let row = rows.get_mut(&slot).expect("decided on an existing row");
            row.fetched_at = row.fetched_at.max(fetched_at);
            row.generation = *generation;
            match decision {
                MarkDecision::Mark => {
                    row.deleted_at = Some(deleted_at);
                    row.delete_confirmed = *confirmed;
                    row.changed_at = now;
                    RowOutcome::Deleted
                }
                MarkDecision::Confirm => {
                    row.delete_confirmed = true;
                    row.changed_at = now;
                    RowOutcome::Deleted
                }
                MarkDecision::Touch => RowOutcome::Unchanged,
                MarkDecision::InsertStub => unreachable!("a stub is inserted above"),
            }
        }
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
    use crate::mapping::{ColumnMap, ColumnType, Mapping};
    use crate::ports::target::{ApplyBatch, RowKey, RowOp, RowOutcome, TableRef, Target};
    use crate::rules::testutil::t;

    fn customers_mapping() -> Mapping {
        Mapping {
            table: "customers".into(),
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
            deleted_at_column: "deleted_at".into(),
            delete_confirmed_column: "delete_confirmed".into(),
        }
    }

    fn row_key(id: &str) -> RowKey {
        RowKey {
            account: AccountId("acct_test".into()),
            id: id.into(),
        }
    }

    fn upsert(id: &str, fetched_at: Timestamp, snapshot: Value) -> RowOp {
        RowOp::Upsert {
            table: TableRef::from(&customers_mapping()),
            key: row_key(id),
            columns: vec![("email".into(), ColumnValue::Text("a@b.c".into()))],
            snapshot,
            fetched_at,
            generation: Generation(1),
        }
    }

    #[tokio::test]
    async fn memory_target_passes_the_contract() {
        let target = MemoryTarget::new(FakeClock::new(t(1_000)));
        let mapping = customers_mapping();
        target.create_table(&mapping);
        crate::contract::target::run(&target, &target, &mapping).await;
    }

    #[tokio::test]
    async fn a_confirm_moves_changed_at_and_keeps_deleted_at() {
        // The contract cannot see this on a clock that stands still.
        let clock = FakeClock::new(t(100));
        let target = MemoryTarget::new(clock.clone());
        target.create_table(&customers_mapping());
        let mark = |deleted_at: i64, confirmed: bool| {
            let batch = ApplyBatch {
                deadline: t(10_000),
                ops: vec![RowOp::MarkDeleted {
                    table: TableRef::from(&customers_mapping()),
                    key: row_key("cus_1"),
                    deleted_at: t(deleted_at),
                    fetched_at: t(deleted_at),
                    generation: Generation(1),
                    confirmed,
                }],
            };
            let target = target.clone();
            async move { target.apply(&batch).await.unwrap()[0] }
        };
        let row = || target.row("customers", &row_key("cus_1")).unwrap();

        assert_eq!(mark(5, false).await, RowOutcome::Deleted);
        assert_eq!((row().changed_at, row().delete_confirmed), (t(100), false));
        clock.advance(std::time::Duration::from_secs(10));
        assert_eq!(mark(6, true).await, RowOutcome::Deleted);
        assert_eq!(
            (row().changed_at, row().deleted_at, row().delete_confirmed),
            (t(110), Some(t(5)), true)
        );
        clock.advance(std::time::Duration::from_secs(10));
        assert_eq!(mark(7, true).await, RowOutcome::Unchanged);
        assert_eq!(row().changed_at, t(110));
    }

    #[tokio::test]
    async fn a_mapped_column_that_refuses_nulls_is_reported() {
        let target = MemoryTarget::new(FakeClock::new(t(1_000)));
        let mapping = customers_mapping();
        // A reserved column other than the snapshot may refuse nulls.
        target.create_table_not_null(&mapping, &["email", "generation"]);
        let reports = target.validate(&[mapping]).await.unwrap();
        assert_eq!(
            reports[0].problems,
            vec![TargetProblem::NotNullable {
                column: "email".into()
            }]
        );
    }

    #[tokio::test]
    async fn a_write_at_the_deadline_is_refused() {
        let clock = FakeClock::new(t(100));
        let target = MemoryTarget::new(clock.clone());
        target.create_table(&customers_mapping());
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
        target.create_table(&customers_mapping());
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
        target.create_table(&customers_mapping());
        let table = TableRef::from(&customers_mapping());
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
        };
        let row = || target.row("customers", &row_key("cus_1")).unwrap();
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
            confirmed: true,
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
