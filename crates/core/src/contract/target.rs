//! The contract every `Target` driver must pass.
//!
//! The suite talks to the port, and reads row contents back through a `RowInspector`
//! that each driver's tests implement out of band (the port has no row read). It also
//! reads state through `scan_leftovers` (criteria on generation and fetch time, plus
//! the `deleted` flag of a provisional delete; rows with a confirmed delete are left
//! out), uses its own fresh account and row IDs, and never controls the target's clock:
//! deadlines are built from `target.now()`.
//!
//! A stub sets no mapped column, and the suite expects each to read back as null, so a
//! driver's test table must not define defaults on mapped columns.
//!
//! `remove_deleted` works on the whole table, not on the suite's own rows, and the
//! `remove_deleted` block checks exact counts. So the table must hold no deleted rows
//! from an earlier run (one stopped part-way, say) or from the driver's own tests: give
//! each run a fresh table, or empty it first.

use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use chrono::TimeZone;
use serde_json::{Value, json};

use crate::error::PortErrorKind;
use crate::ids::{AccountId, Generation};
use crate::mapping::{ColumnMap, ColumnType, ColumnValue, Mapping};
use crate::ports::target::{
    ApplyBatch, LeftoverRow, LeftoverScan, RemoveDeleted, RowKey, RowOp, RowOutcome, TableRef,
    Target, TargetProblem,
};
use crate::rules::delete::DeleteMark;
use crate::time::Timestamp;

/// A stored row as a driver's own tests see it.
#[derive(Debug, Clone, PartialEq)]
pub struct InspectedRow {
    pub columns: Vec<(String, ColumnValue)>,
    pub snapshot: serde_json::Value,
    pub fetched_at: Timestamp,
    /// `None` when the mapping has no changed-at column.
    pub changed_at: Option<Timestamp>,
    pub generation: Generation,
    pub deleted_at: Option<Timestamp>,
    pub delete_confirmed: bool,
}

/// Reads a row straight from the database, bypassing the port. Test-only.
#[async_trait]
pub trait RowInspector: Send + Sync {
    async fn row(&self, table: &TableRef, key: &RowKey) -> Option<InspectedRow>;
}

/// Runs every contract block. The mapping's table must already exist in the target.
/// The mapping must have a changed-at column, so that changed-at is exercised on
/// inserts, updates and deletes.
pub async fn run<T: Target, I: RowInspector>(target: &T, inspect: &I, mapping: &Mapping) {
    assert!(
        mapping.changed_at_column.is_some(),
        "contract precondition: the mapping must have a changed-at column"
    );
    let cx = Cx::new(target, inspect, mapping).await;
    now_is_non_decreasing(&cx).await;
    upsert_follows_the_write_guard(&cx).await;
    mark_deleted(&cx).await;
    restamp(&cx).await;
    scan(&cx).await;
    deadline(&cx).await;
    idempotence(&cx).await;
    remove_deleted(&cx).await;
    validate(&cx).await;
}

/// A timestamp `s` seconds after a fixed epoch; the suite's own `fetched_at` values.
fn ts(s: i64) -> Timestamp {
    chrono::Utc.timestamp_opt(1_700_000_000 + s, 0).unwrap()
}

/// The state a row is expected to be in, as far as scans can tell.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Row {
    mark: Option<DeleteMark>,
    fetched_at: i64,
    generation: u32,
}

const LIVE: Option<DeleteMark> = None;
const PROVISIONAL: Option<DeleteMark> = Some(DeleteMark::Provisional);
const CONFIRMED: Option<DeleteMark> = Some(DeleteMark::Confirmed);

fn row(mark: Option<DeleteMark>, fetched_at: i64, generation: u32) -> Option<Row> {
    Some(Row {
        mark,
        fetched_at,
        generation,
    })
}

/// The target's clock read just before and just after a write, cut to microseconds.
#[derive(Debug, Clone, Copy)]
struct Window {
    lo: Timestamp,
    hi: Timestamp,
}

/// What changed-at must be (checked only when the mapping has the column).
#[derive(Debug, Clone, Copy)]
enum Changed {
    /// Set by the write: the target's clock at the time of the write.
    In(Window),
    /// Left alone: its value before the write.
    Kept(Option<Timestamp>),
}

/// Full expected contents of a row.
struct Want {
    /// Seconds of the write that set the mapped columns; `None` for a stub, whose
    /// mapped columns are all null.
    at: Option<i64>,
    snapshot: Value,
    fetched_at: i64,
    generation: u32,
    changed_at: Changed,
    deleted_at: Option<i64>,
    delete_confirmed: bool,
}

impl Want {
    /// A row whose mapped columns were written at `at`, not deleted.
    fn new(at: i64, snapshot: Value, fetched_at: i64, generation: u32, changed: Changed) -> Self {
        Want {
            at: Some(at),
            snapshot,
            fetched_at,
            generation,
            changed_at: changed,
            deleted_at: None,
            delete_confirmed: false,
        }
    }

    /// A stub: no mapped column set (each reads back null, the test table having no
    /// defaults), the snapshot JSON `null`, deleted at `deleted_at`.
    fn stub(deleted_at: i64, fetched_at: i64, generation: u32, changed: Changed) -> Self {
        Want {
            at: None,
            snapshot: Value::Null,
            fetched_at,
            generation,
            changed_at: changed,
            deleted_at: Some(deleted_at),
            delete_confirmed: false,
        }
    }

    /// Provisionally deleted at `deleted_at`.
    fn deleted(mut self, deleted_at: i64) -> Self {
        self.deleted_at = Some(deleted_at);
        self
    }

    /// With a confirmed delete.
    fn confirmed(mut self) -> Self {
        self.delete_confirmed = true;
        self
    }
}

/// Cut to microseconds, the finest precision every supported database keeps.
fn micros(t: Timestamp) -> Timestamp {
    Timestamp::from_timestamp_micros(t.timestamp_micros()).unwrap()
}

struct Cx<'a, T, I> {
    target: &'a T,
    inspect: &'a I,
    mapping: &'a Mapping,
    table: TableRef,
    tag: String,
}

impl<'a, T: Target, I: RowInspector> Cx<'a, T, I> {
    async fn new(target: &'a T, inspect: &'a I, mapping: &'a Mapping) -> Self {
        static RUNS: AtomicU64 = AtomicU64::new(0);
        let nanos = target.now().await.unwrap().timestamp_nanos_opt().unwrap();
        let tag = format!("{nanos}_{}", RUNS.fetch_add(1, Ordering::Relaxed));
        Cx {
            target,
            inspect,
            mapping,
            table: TableRef::from(mapping),
            tag,
        }
    }

    fn account(&self, suffix: &str) -> AccountId {
        AccountId(format!("acct_ct_{}_{suffix}", self.tag))
    }

    /// A fresh row key; `name` keeps the suite's keys apart.
    fn key(&self, name: &str) -> RowKey {
        RowKey {
            account: self.account("a"),
            id: format!("cus_ct_{}_{name}", self.tag),
        }
    }

    async fn apply(&self, ops: Vec<RowOp>) -> Vec<RowOutcome> {
        let deadline = self.target.now().await.unwrap() + chrono::Duration::hours(1);
        let n = ops.len();
        let out = self
            .target
            .apply(&ApplyBatch { deadline, ops })
            .await
            .unwrap();
        assert_eq!(out.len(), n, "Apply: one outcome per op, in order");
        out
    }

    async fn apply_one(&self, op: RowOp) -> RowOutcome {
        self.apply(vec![op]).await[0]
    }

    /// Applies one op, reading the target's clock around it.
    async fn apply_timed(&self, op: RowOp) -> (RowOutcome, Window) {
        let lo = micros(self.target.now().await.unwrap());
        let outcome = self.apply_one(op).await;
        let hi = self.target.now().await.unwrap();
        (outcome, Window { lo, hi })
    }

    /// The stored changed-at, to check later that a write left it alone.
    async fn changed_at(&self, key: &RowKey) -> Changed {
        let row = self.inspect(key).await.expect("the row exists");
        Changed::Kept(row.changed_at)
    }

    async fn apply_past_deadline(&self, ops: Vec<RowOp>) -> Vec<RowOutcome> {
        let deadline = self.target.now().await.unwrap() - chrono::Duration::seconds(1);
        self.target
            .apply(&ApplyBatch { deadline, ops })
            .await
            .unwrap()
    }

    fn upsert(&self, key: &RowKey, at: i64, generation: u32, snapshot: Value) -> RowOp {
        RowOp::Upsert {
            table: self.table.clone(),
            key: key.clone(),
            columns: sample_columns(self.mapping, at, &snapshot),
            snapshot,
            fetched_at: ts(at),
            generation: Generation(generation),
        }
    }

    fn mark_deleted(
        &self,
        key: &RowKey,
        deleted_at: i64,
        fetched_at: i64,
        generation: u32,
        confirmed: bool,
    ) -> RowOp {
        RowOp::MarkDeleted {
            table: self.table.clone(),
            key: key.clone(),
            deleted_at: ts(deleted_at),
            fetched_at: ts(fetched_at),
            generation: Generation(generation),
            confirmed,
        }
    }

    fn restamp(&self, key: &RowKey, fetched_at: i64, generation: u32) -> RowOp {
        RowOp::Restamp {
            table: self.table.clone(),
            key: key.clone(),
            fetched_at: ts(fetched_at),
            generation: Generation(generation),
        }
    }

    /// Every leftover the criteria match, following `next` to the end.
    async fn scan_all(
        &self,
        table: &TableRef,
        below_generation: Option<u32>,
        fetched_before: Option<i64>,
        after: Option<RowKey>,
        limit: u32,
    ) -> Vec<LeftoverRow> {
        let mut rows = Vec::new();
        let mut after = after;
        loop {
            let page = self
                .target
                .scan_leftovers(&LeftoverScan {
                    table: table.clone(),
                    below_generation: below_generation.map(Generation),
                    fetched_before: fetched_before.map(ts),
                    after: after.clone(),
                    limit,
                })
                .await
                .unwrap();
            assert!(
                page.rows.len() <= limit as usize,
                "Scan: at most `limit` rows per page"
            );
            if page.next.is_some() {
                assert_eq!(
                    page.rows.len(),
                    limit as usize,
                    "Scan: `next` is set only after a full page"
                );
            }
            rows.extend(page.rows);
            match page.next {
                Some(next) => after = Some(next),
                None => return rows,
            }
        }
    }

    async fn find(
        &self,
        table: &TableRef,
        key: &RowKey,
        below_generation: Option<u32>,
        fetched_before: Option<i64>,
    ) -> Option<LeftoverRow> {
        self.scan_all(table, below_generation, fetched_before, None, 50)
            .await
            .into_iter()
            .find(|r| &r.key == key)
    }

    /// The stored row, with timestamps cut to what a database can keep.
    async fn inspect(&self, key: &RowKey) -> Option<InspectedRow> {
        let mut row = self.inspect.row(&self.table, key).await?;
        row.fetched_at = micros(row.fetched_at);
        row.changed_at = row.changed_at.map(micros);
        row.deleted_at = row.deleted_at.map(micros);
        for (_, v) in &mut row.columns {
            if let ColumnValue::Timestamp(t) = v {
                *t = micros(*t);
            }
        }
        Some(row)
    }

    /// Asserts a row's full contents.
    async fn content(&self, msg: &str, key: &RowKey, want: Want) {
        let mapping = self.mapping;
        let columns = match want.at {
            Some(at) => sample_columns(mapping, at, &want.snapshot),
            None => mapping
                .columns
                .iter()
                .map(|c| (c.column.clone(), ColumnValue::Null))
                .collect(),
        };
        let expected = InspectedRow {
            columns,
            snapshot: want.snapshot,
            fetched_at: micros(ts(want.fetched_at)),
            changed_at: None,
            generation: Generation(want.generation),
            deleted_at: want.deleted_at.map(ts),
            delete_confirmed: want.delete_confirmed,
        };
        let Some(mut found) = self.inspect(key).await else {
            panic!("{msg}: the row is present");
        };
        match (mapping.changed_at_column.is_some(), want.changed_at) {
            (false, _) => assert_eq!(
                found.changed_at, None,
                "{msg}: no changed-at without the column"
            ),
            (true, Changed::In(w)) => {
                let c = found.changed_at.expect("a mapped changed-at is read back");
                assert!(
                    w.lo <= c && c <= w.hi,
                    "{msg}: changed_at {c} is the target's clock at the write, within [{}, {}]",
                    w.lo,
                    w.hi
                );
            }
            (true, Changed::Kept(before)) => assert_eq!(
                found.changed_at, before,
                "{msg}: changed_at keeps its previous value"
            ),
        }
        found.changed_at = None;
        assert_eq!(found, expected, "{msg}");
    }

    /// Applies `op`, expects `outcome`, and expects the row to be byte-for-byte as before.
    async fn untouched(&self, msg: &str, key: &RowKey, op: RowOp, outcome: RowOutcome) {
        let before = self.inspect(key).await;
        assert_eq!(self.apply_one(op).await, outcome, "{msg}");
        assert_eq!(self.inspect(key).await, before, "{msg}: row unchanged");
    }

    /// Asserts a row's state using scans, which leave out a row with a confirmed delete;
    /// such a row's state is read through the inspector.
    async fn check(&self, msg: &str, key: &RowKey, expect: Option<Row>) {
        let table = &self.table;
        let present = self.find(table, key, Some(u32::MAX), None).await;
        let Some(want) = expect else {
            assert_eq!(present, None, "{msg}: the row is absent");
            assert_eq!(
                self.inspect(key).await,
                None,
                "{msg}: the inspector finds no row"
            );
            return;
        };
        if want.mark == CONFIRMED {
            assert_eq!(
                present, None,
                "{msg}: a scan leaves out a row with a confirmed delete"
            );
            let Some(found) = self.inspect(key).await else {
                panic!("{msg}: the row is present");
            };
            assert!(
                found.deleted_at.is_some() && found.delete_confirmed,
                "{msg}: the delete is confirmed"
            );
            assert_eq!(
                (found.fetched_at, found.generation),
                (micros(ts(want.fetched_at)), Generation(want.generation)),
                "{msg}: fetched_at and generation"
            );
            return;
        }
        let Some(found) = present else {
            panic!("{msg}: the row is present");
        };
        assert_eq!(
            found.deleted,
            want.mark == PROVISIONAL,
            "{msg}: deleted flag"
        );
        let f = want.fetched_at;
        assert!(
            self.find(table, key, None, Some(f + 1)).await.is_some()
                && self.find(table, key, None, Some(f)).await.is_none(),
            "{msg}: fetched_at is {f}"
        );
        let g = want.generation;
        assert!(
            self.find(table, key, Some(g + 1), None).await.is_some()
                && self.find(table, key, Some(g), None).await.is_none(),
            "{msg}: generation is {g}"
        );
    }
}

/// One value per mapped column, by column type. The values depend on the write time and
/// the snapshot, so a write that must leave columns alone is visible.
fn sample_columns(mapping: &Mapping, at: i64, snapshot: &Value) -> Vec<(String, ColumnValue)> {
    mapping
        .columns
        .iter()
        .map(|c| {
            let v = match c.ty {
                ColumnType::Text => ColumnValue::Text(format!("contract {at} {snapshot}")),
                ColumnType::BigInt => ColumnValue::BigInt(at),
                ColumnType::Double => ColumnValue::Double(at as f64 + 0.5),
                ColumnType::Boolean => ColumnValue::Boolean(at % 2 == 0),
                ColumnType::Timestamp => ColumnValue::Timestamp(ts(at)),
                ColumnType::Json => ColumnValue::Json(json!({"at": at})),
            };
            (c.column.clone(), v)
        })
        .collect()
}

async fn now_is_non_decreasing<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    let mut last = cx.target.now().await.unwrap();
    for _ in 0..5 {
        let now = cx.target.now().await.unwrap();
        assert!(now >= last, "Now: non-decreasing across calls");
        last = now;
    }
}

async fn upsert_follows_the_write_guard<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    use RowOutcome::*;
    let k = cx.key("up");
    let first = json!({"a": 1, "b": 2});
    let (outcome, written) = cx.apply_timed(cx.upsert(&k, 10, 1, first.clone())).await;
    assert_eq!(outcome, Inserted, "Upsert: no row inserts");
    cx.check("Upsert insert", &k, row(LIVE, 10, 1)).await;
    cx.content(
        "Upsert insert sets columns, snapshot, fetched_at, generation and changed_at",
        &k,
        Want::new(10, first.clone(), 10, 1, Changed::In(written)),
    )
    .await;
    cx.untouched(
        "Upsert: a tie is older",
        &k,
        cx.upsert(&k, 10, 2, json!({"a": 9})),
        SkippedOlder,
    )
    .await;
    cx.untouched(
        "Upsert: an older fetch is skipped",
        &k,
        cx.upsert(&k, 5, 2, json!({"a": 9})),
        SkippedOlder,
    )
    .await;
    // Equal to `first` with key order aside; its mapped column values differ from
    // the stored ones (they depend on the write time), as after a mapping change.
    let reordered = json!({"b": 2, "a": 1});
    assert_ne!(
        sample_columns(cx.mapping, 21, &reordered),
        sample_columns(cx.mapping, 10, &first),
        "contract precondition: each mapping has at least one mapped column"
    );
    let before = cx.changed_at(&k).await;
    assert_eq!(
        cx.apply_one(cx.upsert(&k, 21, 2, reordered.clone())).await,
        Unchanged,
        "Upsert: an equal snapshot (key order aside) is Unchanged"
    );
    cx.check(
        "Upsert touch sets fetched_at and generation",
        &k,
        row(LIVE, 21, 2),
    )
    .await;
    // `Want` compares snapshots as JSON values, so `reordered` matches the stored
    // `first`; the columns are the ones the touching op carried.
    cx.content(
        "Upsert touch rewrites the mapped columns but leaves snapshot and changed_at alone",
        &k,
        Want::new(21, reordered, 21, 2, before),
    )
    .await;
    let second = json!({"a": 2});
    let (outcome, written) = cx.apply_timed(cx.upsert(&k, 30, 3, second.clone())).await;
    assert_eq!(outcome, Updated, "Upsert: a different snapshot updates");
    cx.check("Upsert update", &k, row(LIVE, 30, 3)).await;
    cx.content(
        "Upsert update sets every column, the snapshot and changed_at",
        &k,
        Want::new(30, second, 30, 3, Changed::In(written)),
    )
    .await;

    // A confirmed delete is final.
    let k = cx.key("up_confirmed");
    assert_eq!(
        cx.apply_one(cx.mark_deleted(&k, 100, 40, 3, true)).await,
        Deleted,
        "Upsert setup: a confirmed stub"
    );
    cx.untouched(
        "Upsert: a confirmed stub is skipped as deleted",
        &k,
        cx.upsert(&k, 50, 4, json!({"a": 2})),
        SkippedDeleted,
    )
    .await;
    cx.check("Upsert skipped-deleted", &k, row(CONFIRMED, 40, 3))
        .await;

    // A provisional delete is restored by a newer sighting only (rule 3).
    let snap = json!({"a": 1});
    let k = cx.key("up_provisional");
    cx.apply_one(cx.upsert(&k, 10, 1, snap.clone())).await;
    assert_eq!(
        cx.apply_one(cx.mark_deleted(&k, 100, 40, 3, false)).await,
        Deleted,
        "Upsert setup: a provisional mark"
    );
    cx.untouched(
        "Upsert: a provisional delete is not restored by a sighting as old as its evidence",
        &k,
        cx.upsert(&k, 40, 4, json!({"a": 2})),
        SkippedOlder,
    )
    .await;
    cx.untouched(
        "Upsert: a provisional delete is not restored by an older sighting",
        &k,
        cx.upsert(&k, 35, 4, json!({"a": 2})),
        SkippedOlder,
    )
    .await;
    // The same snapshot as before the delete: a restore is an update all the same.
    let (outcome, written) = cx.apply_timed(cx.upsert(&k, 60, 4, snap.clone())).await;
    assert_eq!(
        outcome, Updated,
        "Upsert: a newer sighting restores a provisional delete"
    );
    cx.check("Upsert restore clears the mark", &k, row(LIVE, 60, 4))
        .await;
    cx.content(
        "Upsert restore rewrites the row and clears deleted_at and delete_confirmed",
        &k,
        Want::new(60, snap.clone(), 60, 4, Changed::In(written)),
    )
    .await;

    // A provisional stub is restored the same way.
    let k = cx.key("up_provisional_stub");
    cx.apply_one(cx.mark_deleted(&k, 100, 40, 3, false)).await;
    cx.untouched(
        "Upsert: a provisional stub is not restored by a sighting as old as its evidence",
        &k,
        cx.upsert(&k, 40, 4, snap.clone()),
        SkippedOlder,
    )
    .await;
    let (outcome, written) = cx.apply_timed(cx.upsert(&k, 60, 4, snap.clone())).await;
    assert_eq!(
        outcome, Updated,
        "Upsert: a newer sighting restores a provisional stub"
    );
    cx.content(
        "Upsert restore of a stub writes every column",
        &k,
        Want::new(60, snap, 60, 4, Changed::In(written)),
    )
    .await;
}

async fn mark_deleted<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    use RowOutcome::*;
    // A missing row gets a stub, for a confirmed and a provisional delete alike.
    for (name, confirmed) in [("md_stub_confirmed", true), ("md_stub_provisional", false)] {
        let k = cx.key(name);
        let (outcome, written) = cx
            .apply_timed(cx.mark_deleted(&k, 100, 50, 1, confirmed))
            .await;
        assert_eq!(
            outcome, Deleted,
            "MarkDeleted: no row inserts a stub (confirmed: {confirmed})"
        );
        let (mark, want) = if confirmed {
            (
                CONFIRMED,
                Want::stub(100, 50, 1, Changed::In(written)).confirmed(),
            )
        } else {
            (PROVISIONAL, Want::stub(100, 50, 1, Changed::In(written)))
        };
        cx.check("MarkDeleted stub", &k, row(mark, 50, 1)).await;
        cx.content(
            "MarkDeleted stub: key, reserved columns, snapshot null, mapped columns unset (null)",
            &k,
            want,
        )
        .await;
    }

    let snap = json!({"a": 1});
    let k = cx.key("md_older");
    cx.apply_one(cx.upsert(&k, 10, 1, snap.clone())).await;
    let (outcome, written) = cx.apply_timed(cx.mark_deleted(&k, 100, 5, 2, false)).await;
    assert_eq!(
        outcome, Deleted,
        "MarkDeleted: applies whatever the row's fetched_at"
    );
    cx.check(
        "MarkDeleted keeps the later fetched_at",
        &k,
        row(PROVISIONAL, 10, 2),
    )
    .await;
    cx.content(
        "MarkDeleted sets deleted_at, generation, and changed_at from the target's clock",
        &k,
        Want::new(10, snap.clone(), 10, 2, Changed::In(written)).deleted(100),
    )
    .await;
    let before = cx.changed_at(&k).await;
    assert_eq!(
        cx.apply_one(cx.mark_deleted(&k, 110, 20, 3, false)).await,
        Unchanged,
        "MarkDeleted: a provisional mark on a provisionally deleted row is Unchanged"
    );
    cx.check(
        "MarkDeleted restamps a deleted row",
        &k,
        row(PROVISIONAL, 20, 3),
    )
    .await;
    cx.content(
        "MarkDeleted on a deleted row only restamps",
        &k,
        Want::new(10, snap.clone(), 20, 3, before).deleted(100),
    )
    .await;
    assert_eq!(
        cx.apply_one(cx.mark_deleted(&k, 120, 15, 4, false)).await,
        Unchanged,
        "MarkDeleted: an already deleted row with an older fetch is Unchanged"
    );
    cx.check(
        "MarkDeleted with an older fetch does not move fetched_at back",
        &k,
        row(PROVISIONAL, 20, 4),
    )
    .await;
    cx.content(
        "MarkDeleted with an older fetch on a deleted row sets the generation only",
        &k,
        Want::new(10, snap.clone(), 20, 4, before).deleted(100),
    )
    .await;
    // Provisional, then confirmed: the confirm moves changed-at and keeps deleted_at.
    let (outcome, written) = cx.apply_timed(cx.mark_deleted(&k, 130, 25, 5, true)).await;
    assert_eq!(
        outcome, Deleted,
        "MarkDeleted: a confirmed mark confirms a provisional delete"
    );
    cx.check("MarkDeleted confirms", &k, row(CONFIRMED, 25, 5))
        .await;
    cx.content(
        "MarkDeleted confirm sets the marker and changed_at, keeps deleted_at",
        &k,
        Want::new(10, snap.clone(), 25, 5, Changed::In(written))
            .deleted(100)
            .confirmed(),
    )
    .await;
    // Confirmed, then provisional: nothing is undone.
    let before = cx.changed_at(&k).await;
    assert_eq!(
        cx.apply_one(cx.mark_deleted(&k, 140, 30, 6, false)).await,
        Unchanged,
        "MarkDeleted: a provisional mark on a confirmed delete is Unchanged"
    );
    cx.content(
        "MarkDeleted provisional after confirmed keeps the confirmed delete",
        &k,
        Want::new(10, snap.clone(), 30, 6, before)
            .deleted(100)
            .confirmed(),
    )
    .await;
    assert_eq!(
        cx.apply_one(cx.mark_deleted(&k, 150, 10, 7, true)).await,
        Unchanged,
        "MarkDeleted: a confirmed mark on a confirmed delete is Unchanged"
    );
    cx.content(
        "MarkDeleted with an older fetch on a confirmed delete sets the generation only",
        &k,
        Want::new(10, snap.clone(), 30, 7, before)
            .deleted(100)
            .confirmed(),
    )
    .await;

    let k = cx.key("md_newer");
    cx.apply_one(cx.upsert(&k, 10, 1, snap.clone())).await;
    let (outcome, written) = cx.apply_timed(cx.mark_deleted(&k, 100, 30, 2, true)).await;
    assert_eq!(
        outcome, Deleted,
        "MarkDeleted: a confirmed mark on a live row marks it"
    );
    cx.check(
        "MarkDeleted takes the later fetched_at",
        &k,
        row(CONFIRMED, 30, 2),
    )
    .await;
    cx.content(
        "MarkDeleted with a later fetched_at",
        &k,
        Want::new(10, snap, 30, 2, Changed::In(written))
            .deleted(100)
            .confirmed(),
    )
    .await;
}

async fn restamp<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    use RowOutcome::*;
    let k = cx.key("rs");
    let snap = json!({"a": 1});
    assert_eq!(
        cx.apply_one(cx.restamp(&k, 20, 2)).await,
        NotFound,
        "Restamp: no row is NotFound"
    );
    cx.check("Restamp inserts nothing", &k, None).await;
    cx.apply_one(cx.upsert(&k, 10, 1, snap.clone())).await;
    let before = cx.changed_at(&k).await;
    assert_eq!(
        cx.apply_one(cx.restamp(&k, 20, 2)).await,
        Unchanged,
        "Restamp: a row is Unchanged"
    );
    cx.check(
        "Restamp sets fetched_at and generation",
        &k,
        row(LIVE, 20, 2),
    )
    .await;
    cx.content(
        "Restamp leaves columns, snapshot and changed_at alone",
        &k,
        Want::new(10, snap.clone(), 20, 2, before),
    )
    .await;
    cx.apply_one(cx.restamp(&k, 15, 3)).await;
    cx.check(
        "Restamp moves fetched_at only forwards",
        &k,
        row(LIVE, 20, 3),
    )
    .await;
    cx.content(
        "Restamp backwards still sets generation only",
        &k,
        Want::new(10, snap.clone(), 20, 3, before),
    )
    .await;

    // A deleted row: restamping keeps it deleted.
    let k = cx.key("rs_deleted");
    cx.apply_one(cx.upsert(&k, 10, 1, snap.clone())).await;
    cx.apply_one(cx.mark_deleted(&k, 100, 10, 2, false)).await;
    let before = cx.changed_at(&k).await;
    assert_eq!(
        cx.apply_one(cx.restamp(&k, 20, 3)).await,
        Unchanged,
        "Restamp: a deleted row is Unchanged"
    );
    cx.check(
        "Restamp on a deleted row sets fetched_at and generation, keeps it deleted",
        &k,
        row(PROVISIONAL, 20, 3),
    )
    .await;
    cx.content(
        "Restamp on a deleted row keeps deleted_at",
        &k,
        Want::new(10, snap.clone(), 20, 3, before).deleted(100),
    )
    .await;
    cx.apply_one(cx.restamp(&k, 15, 4)).await;
    cx.check(
        "Restamp on a deleted row moves fetched_at only forwards",
        &k,
        row(PROVISIONAL, 20, 4),
    )
    .await;
    cx.content(
        "Restamp backwards on a deleted row sets the generation only",
        &k,
        Want::new(10, snap, 20, 4, before).deleted(100),
    )
    .await;
}

async fn scan<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    let (a, b) = (cx.account("a"), cx.account("b"));
    let prefix = format!("cus_ct_{}_scan_", cx.tag);
    let key = |account: &AccountId, id: &str| RowKey {
        account: account.clone(),
        id: format!("{prefix}{id}"),
    };
    // (key, generation, fetched_at)
    let rows = [
        (key(&a, "1"), 1, 100),
        (key(&a, "2"), 5, 100),
        (key(&a, "3"), 5, 10),
        (key(&b, "1"), 5, 100),
        (key(&b, "2"), 1, 10),
        (key(&a, "4"), 1, 10),
    ];
    for (k, generation, at) in &rows {
        cx.apply_one(cx.upsert(k, *at, *generation, json!({"s": 1})))
            .await;
    }
    // Row 4 is provisionally deleted; row 5, which matches both criteria, has a
    // confirmed delete and is never returned.
    cx.apply_one(cx.mark_deleted(&rows[4].0, 200, 10, 1, false))
        .await;
    cx.apply_one(cx.mark_deleted(&rows[5].0, 200, 10, 1, true))
        .await;

    let t = &cx.table;
    let mine = |found: Vec<LeftoverRow>| -> Vec<(RowKey, bool)> {
        found
            .into_iter()
            .filter(|r| (r.key.account == a || r.key.account == b) && r.key.id.starts_with(&prefix))
            .map(|r| (r.key, r.deleted))
            .collect()
    };
    let want = |idx: &[usize]| -> Vec<(RowKey, bool)> {
        idx.iter().map(|&i| (rows[i].0.clone(), i == 4)).collect()
    };

    assert_eq!(
        mine(cx.scan_all(t, Some(3), None, None, 50).await),
        want(&[0, 4]),
        "Scan: generation below the given one"
    );
    assert_eq!(
        mine(cx.scan_all(t, None, Some(50), None, 50).await),
        want(&[2, 4]),
        "Scan: fetched_at before the given time"
    );
    assert_eq!(
        mine(cx.scan_all(t, Some(3), Some(50), None, 50).await),
        want(&[0, 2, 4]),
        "Scan: either criterion matches, in (account, id) order, with the deleted flag of a \
         provisional delete, leaving out a confirmed delete"
    );
    assert!(
        cx.scan_all(t, None, None, None, 50).await.is_empty(),
        "Scan: with no criteria nothing matches"
    );
    assert_eq!(
        mine(cx.scan_all(t, Some(3), Some(50), None, 2).await),
        want(&[0, 2, 4]),
        "Scan: paging with limit 2 loses and repeats nothing"
    );
    assert_eq!(
        mine(
            cx.scan_all(t, Some(3), None, Some(rows[0].0.clone()), 50)
                .await
        ),
        want(&[4]),
        "Scan: starts after the given key"
    );
}

async fn deadline<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    use RowOutcome::*;
    let missing = cx.key("dl_missing");
    let out = cx
        .apply_past_deadline(vec![
            cx.upsert(&missing, 10, 1, json!({"a": 1})),
            cx.mark_deleted(&missing, 100, 10, 1, true),
            cx.mark_deleted(&missing, 100, 10, 1, false),
            cx.restamp(&missing, 10, 1),
        ])
        .await;
    assert_eq!(
        out,
        vec![PastDeadline; 4],
        "Deadline: every op is PastDeadline, even on a missing row"
    );
    cx.check("Deadline: nothing is inserted", &missing, None)
        .await;

    let k = cx.key("dl_existing");
    cx.apply_one(cx.upsert(&k, 10, 1, json!({"a": 1}))).await;
    let before = cx.inspect(&k).await;
    let out = cx
        .apply_past_deadline(vec![
            cx.upsert(&k, 20, 2, json!({"a": 2})),
            cx.restamp(&k, 30, 3),
            cx.mark_deleted(&k, 100, 40, 4, true),
        ])
        .await;
    assert_eq!(
        out,
        vec![PastDeadline; 3],
        "Deadline: existing rows are refused too"
    );
    cx.check("Deadline: nothing changes", &k, row(LIVE, 10, 1))
        .await;
    assert_eq!(
        cx.inspect(&k).await,
        before,
        "Deadline: a refused op leaves the row as it was"
    );
}

async fn idempotence<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    use RowOutcome::*;
    let [s1, s2, s3, s4, s5, s6, s7, s8] =
        ["s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8"].map(|s| cx.key(&format!("id_{s}")));
    for k in [&s2, &s3, &s7, &s8] {
        cx.apply_one(cx.upsert(k, 10, 1, json!({"a": 1}))).await;
    }
    for k in [&s7, &s8] {
        cx.apply_one(cx.mark_deleted(k, 100, 15, 1, false)).await;
    }
    let ops = vec![
        cx.upsert(&s1, 10, 1, json!({"a": 1})),
        cx.upsert(&s1, 20, 2, json!({"a": 2})),
        // Mark a live row.
        cx.mark_deleted(&s2, 100, 20, 2, false),
        cx.restamp(&s3, 30, 3),
        // An upsert and then the confirmed delete of the same row, in one batch.
        cx.upsert(&s4, 10, 1, json!({"a": 1})),
        cx.mark_deleted(&s4, 100, 20, 2, true),
        // A stub, confirmed and provisional.
        cx.mark_deleted(&s5, 100, 20, 2, true),
        cx.mark_deleted(&s6, 100, 20, 2, false),
        // Confirm a provisional delete.
        cx.mark_deleted(&s7, 110, 20, 2, true),
        // Restore a provisional delete.
        cx.upsert(&s8, 20, 2, json!({"a": 1})),
    ];
    let keys = [&s1, &s2, &s3, &s4, &s5, &s6, &s7, &s8];
    let rows = || async {
        let mut rows = Vec::new();
        for k in keys {
            rows.push(cx.inspect(k).await);
        }
        rows
    };
    let check_all = || async {
        cx.check("Idempotence s1", &s1, row(LIVE, 20, 2)).await;
        cx.check("Idempotence s2", &s2, row(PROVISIONAL, 20, 2))
            .await;
        cx.check("Idempotence s3", &s3, row(LIVE, 30, 3)).await;
        cx.check("Idempotence s4", &s4, row(CONFIRMED, 20, 2)).await;
        cx.check("Idempotence s5", &s5, row(CONFIRMED, 20, 2)).await;
        cx.check("Idempotence s6", &s6, row(PROVISIONAL, 20, 2))
            .await;
        cx.check("Idempotence s7", &s7, row(CONFIRMED, 20, 2)).await;
        cx.check("Idempotence s8", &s8, row(LIVE, 20, 2)).await;
    };
    assert_eq!(
        cx.apply(ops.clone()).await,
        vec![
            Inserted, Updated, Deleted, Unchanged, Inserted, Deleted, Deleted, Deleted, Deleted,
            Updated
        ],
        "Idempotence setup: the first application"
    );
    check_all().await;
    let first = rows().await;
    let again = cx.apply(ops).await;
    for outcome in &again {
        assert!(
            matches!(outcome, SkippedOlder | Unchanged | SkippedDeleted),
            "Idempotence: a repeated batch gives only SkippedOlder, Unchanged or SkippedDeleted, got {outcome:?}"
        );
    }
    assert_eq!(
        again[4], SkippedDeleted,
        "Idempotence: an upsert replayed onto a row the same batch deleted is SkippedDeleted"
    );
    assert_eq!(
        again[6..],
        [Unchanged, Unchanged, Unchanged, SkippedOlder],
        "Idempotence: a repeated stub, confirm or restore"
    );
    check_all().await;
    assert_eq!(
        rows().await,
        first,
        "Idempotence: row contents, changed-at included, are identical after the second application"
    );
}

/// `remove_deleted` works on the whole table, not on the suite's own keys, so its rows
/// are deleted before every other block's (whose `deleted_at` is `ts(100)` or later),
/// and the block removes every deleted row it made, leaving nothing for a later run on
/// the same table to count.
async fn remove_deleted<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    let snap = json!({"a": 1});
    let [confirmed, provisional, stub, live, stub2] =
        ["confirmed", "provisional", "stub", "live", "stub2"].map(|s| cx.key(&format!("rm_{s}")));
    for k in [&confirmed, &provisional, &live] {
        cx.apply_one(cx.upsert(k, 5, 1, snap.clone())).await;
    }
    cx.apply(vec![
        cx.mark_deleted(&confirmed, 10, 10, 2, true),
        cx.mark_deleted(&provisional, 20, 20, 2, false),
        cx.mark_deleted(&stub, 30, 30, 2, false),
    ])
    .await;
    let remove = |deleted_before: i64, limit: u32, deadline: Timestamp| RemoveDeleted {
        deadline,
        table: cx.table.clone(),
        deleted_before: ts(deleted_before),
        limit,
    };
    let later = cx.target.now().await.unwrap() + chrono::Duration::hours(1);
    let keys = [&confirmed, &provisional, &stub, &live];
    let present = || async {
        let mut present = Vec::new();
        for k in keys {
            present.push(cx.inspect(k).await.is_some());
        }
        present
    };

    let past = cx.target.now().await.unwrap() - chrono::Duration::seconds(1);
    let err = cx
        .target
        .remove_deleted(&remove(25, 1000, past))
        .await
        .expect_err("RemoveDeleted: refused past the deadline");
    assert_eq!(
        err.kind,
        PortErrorKind::Unavailable,
        "RemoveDeleted: past the deadline is Unavailable"
    );
    assert_eq!(
        present().await,
        [true; 4],
        "RemoveDeleted: past the deadline nothing is removed"
    );

    assert_eq!(
        cx.target
            .remove_deleted(&remove(25, 1000, later))
            .await
            .unwrap(),
        2,
        "RemoveDeleted: returns how many rows it removed"
    );
    assert_eq!(
        present().await,
        [false, false, true, true],
        "RemoveDeleted: removes the rows, confirmed or provisional, deleted before the \
         cut-off, and keeps a row deleted after it and a live row"
    );
    cx.check("RemoveDeleted: the removed row is gone", &provisional, None)
        .await;
    assert_eq!(
        cx.target
            .remove_deleted(&remove(25, 1000, later))
            .await
            .unwrap(),
        0,
        "RemoveDeleted: a repeat removes nothing"
    );

    // Two stubs before the next cut-off: a limit of one removes one of them.
    cx.apply_one(cx.mark_deleted(&stub2, 32, 32, 2, true)).await;
    assert_eq!(
        cx.target
            .remove_deleted(&remove(35, 1, later))
            .await
            .unwrap(),
        1,
        "RemoveDeleted: at most `limit` rows"
    );
    let left = [cx.inspect(&stub).await, cx.inspect(&stub2).await]
        .iter()
        .filter(|r| r.is_some())
        .count();
    assert_eq!(left, 1, "RemoveDeleted: exactly one of two rows is removed");
    assert_eq!(
        cx.target
            .remove_deleted(&remove(35, 1000, later))
            .await
            .unwrap(),
        1,
        "RemoveDeleted: the next call removes the rest"
    );
    cx.check("RemoveDeleted: a live row stays", &live, row(LIVE, 5, 1))
        .await;
}

/// `NotNullable` (a mapped or snapshot column that refuses nulls, which a stub needs)
/// is not checked here: the suite cannot create tables, so each driver's own tests check
/// it on a table they create.
async fn validate<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    let reports = cx
        .target
        .validate(std::slice::from_ref(cx.mapping))
        .await
        .unwrap();
    assert_eq!(reports.len(), 1, "Validate: one report per mapping");
    assert_eq!(
        reports[0].table, cx.mapping.table,
        "Validate: report names its table"
    );
    assert_eq!(
        reports[0].problems,
        vec![],
        "Validate: a valid table reports no problems"
    );

    let mut no_table = cx.mapping.clone();
    no_table.table = format!("ductkit_contract_missing_{}", cx.tag);
    let report = &cx.target.validate(&[no_table.clone()]).await.unwrap()[0];
    assert_eq!(
        report.table, no_table.table,
        "Validate: report names its table"
    );
    assert_eq!(
        report.problems,
        vec![TargetProblem::MissingTable],
        "Validate: a missing table"
    );

    let mut extra = cx.mapping.clone();
    extra.columns.push(ColumnMap {
        path: "id".into(),
        column: "ductkit_contract_missing_column".into(),
        ty: ColumnType::Text,
    });
    let report = &cx.target.validate(&[extra]).await.unwrap()[0];
    assert_eq!(
        report.problems,
        vec![TargetProblem::MissingColumn {
            column: "ductkit_contract_missing_column".into()
        }],
        "Validate: a missing mapped column"
    );

    let mut reserved = cx.mapping.clone();
    reserved.generation_column = "ductkit_contract_missing_generation".into();
    let report = &cx.target.validate(&[reserved]).await.unwrap()[0];
    assert_eq!(
        report.problems,
        vec![TargetProblem::MissingColumn {
            column: "ductkit_contract_missing_generation".into()
        }],
        "Validate: a missing reserved column"
    );
}
