//! The contract every `Target` driver must pass.
//!
//! The suite talks to the port, and reads row contents back through a `RowInspector`
//! that each driver's tests implement out of band (the port has no row read). It also
//! reads state through `scan_leftovers` (criteria on generation and fetch time, plus
//! the `deleted` flag), uses its own fresh account and row IDs, and never controls the
//! target's clock: deadlines are built from `target.now()`.

use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use chrono::TimeZone;
use serde_json::{Value, json};

use crate::ids::{AccountId, Generation};
use crate::mapping::{ColumnMap, ColumnType, ColumnValue, Mapping};
use crate::ports::target::{
    ApplyBatch, LeftoverRow, LeftoverScan, RowKey, RowOp, RowOutcome, TableRef, Target,
    TargetProblem,
};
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
}

/// Reads a row straight from the database, bypassing the port. Test-only.
#[async_trait]
pub trait RowInspector: Send + Sync {
    async fn row(&self, table: &TableRef, key: &RowKey) -> Option<InspectedRow>;
}

/// Runs every contract block. Both mappings' tables must already exist in the target.
/// `mapping_soft` must have a changed-at column, so that changed-at is exercised on
/// inserts, updates and soft deletes.
pub async fn run<T: Target, I: RowInspector>(
    target: &T,
    inspect: &I,
    mapping_soft: &Mapping,
    mapping_hard: &Mapping,
) {
    assert!(
        mapping_soft.changed_at_column.is_some(),
        "contract precondition: mapping_soft must have a changed-at column"
    );
    let cx = Cx::new(target, inspect, mapping_soft, mapping_hard).await;
    now_is_non_decreasing(&cx).await;
    upsert_follows_the_write_guard(&cx).await;
    mark_deleted(&cx).await;
    hard_delete(&cx).await;
    restamp(&cx).await;
    scan(&cx).await;
    deadline(&cx).await;
    idempotence(&cx).await;
    validate(&cx).await;
}

/// A timestamp `s` seconds after a fixed epoch; the suite's own `fetched_at` values.
fn ts(s: i64) -> Timestamp {
    chrono::Utc.timestamp_opt(1_700_000_000 + s, 0).unwrap()
}

/// The state a row is expected to be in, as far as scans can tell.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Row {
    deleted: bool,
    fetched_at: i64,
    generation: u32,
}

fn row(deleted: bool, fetched_at: i64, generation: u32) -> Option<Row> {
    Some(Row {
        deleted,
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
    /// Seconds of the write that set the mapped columns.
    at: i64,
    snapshot: Value,
    fetched_at: i64,
    generation: u32,
    changed_at: Changed,
    deleted_at: Option<i64>,
}

impl Want {
    /// A row whose mapped columns were written at `at`, not deleted.
    fn new(at: i64, snapshot: Value, fetched_at: i64, generation: u32, changed: Changed) -> Self {
        Want {
            at,
            snapshot,
            fetched_at,
            generation,
            changed_at: changed,
            deleted_at: None,
        }
    }

    fn deleted(mut self, deleted_at: i64) -> Self {
        self.deleted_at = Some(deleted_at);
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
    soft: &'a Mapping,
    hard: &'a Mapping,
    soft_table: TableRef,
    hard_table: TableRef,
    tag: String,
}

impl<'a, T: Target, I: RowInspector> Cx<'a, T, I> {
    async fn new(target: &'a T, inspect: &'a I, soft: &'a Mapping, hard: &'a Mapping) -> Self {
        static RUNS: AtomicU64 = AtomicU64::new(0);
        let nanos = target.now().await.unwrap().timestamp_nanos_opt().unwrap();
        let tag = format!("{nanos}_{}", RUNS.fetch_add(1, Ordering::Relaxed));
        Cx {
            target,
            inspect,
            soft,
            hard,
            soft_table: TableRef::from(soft),
            hard_table: TableRef::from(hard),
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
    async fn changed_at(&self, soft: bool, key: &RowKey) -> Changed {
        let row = self.inspect(soft, key).await.expect("the row exists");
        Changed::Kept(row.changed_at)
    }

    async fn apply_past_deadline(&self, ops: Vec<RowOp>) -> Vec<RowOutcome> {
        let deadline = self.target.now().await.unwrap() - chrono::Duration::seconds(1);
        self.target
            .apply(&ApplyBatch { deadline, ops })
            .await
            .unwrap()
    }

    fn upsert(
        &self,
        soft: bool,
        key: &RowKey,
        at: i64,
        generation: u32,
        snapshot: Value,
        revive: bool,
    ) -> RowOp {
        let (mapping, table) = self.side(soft);
        RowOp::Upsert {
            table: table.clone(),
            key: key.clone(),
            columns: sample_columns(mapping, at, &snapshot),
            snapshot,
            fetched_at: ts(at),
            generation: Generation(generation),
            revive,
        }
    }

    fn mark_deleted(
        &self,
        key: &RowKey,
        deleted_at: i64,
        fetched_at: i64,
        generation: u32,
    ) -> RowOp {
        RowOp::MarkDeleted {
            table: self.soft_table.clone(),
            key: key.clone(),
            deleted_at: ts(deleted_at),
            fetched_at: ts(fetched_at),
            generation: Generation(generation),
        }
    }

    fn restamp(&self, soft: bool, key: &RowKey, fetched_at: i64, generation: u32) -> RowOp {
        RowOp::Restamp {
            table: self.side(soft).1.clone(),
            key: key.clone(),
            fetched_at: ts(fetched_at),
            generation: Generation(generation),
        }
    }

    fn hard_delete(&self, key: &RowKey) -> RowOp {
        RowOp::HardDelete {
            table: self.hard_table.clone(),
            key: key.clone(),
        }
    }

    fn side(&self, soft: bool) -> (&Mapping, &TableRef) {
        if soft {
            (self.soft, &self.soft_table)
        } else {
            (self.hard, &self.hard_table)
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
    async fn inspect(&self, soft: bool, key: &RowKey) -> Option<InspectedRow> {
        let mut row = self.inspect.row(self.side(soft).1, key).await?;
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
    async fn content(&self, msg: &str, soft: bool, key: &RowKey, want: Want) {
        let (mapping, _) = self.side(soft);
        let expected = InspectedRow {
            columns: sample_columns(mapping, want.at, &want.snapshot),
            snapshot: want.snapshot,
            fetched_at: micros(ts(want.fetched_at)),
            changed_at: None,
            generation: Generation(want.generation),
            deleted_at: want.deleted_at.map(ts),
        };
        let Some(mut found) = self.inspect(soft, key).await else {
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
    async fn untouched(&self, msg: &str, soft: bool, key: &RowKey, op: RowOp, outcome: RowOutcome) {
        let before = self.inspect(soft, key).await;
        assert_eq!(self.apply_one(op).await, outcome, "{msg}");
        assert_eq!(
            self.inspect(soft, key).await,
            before,
            "{msg}: row unchanged"
        );
    }

    /// Asserts a row's state using scans only.
    async fn check(&self, msg: &str, soft: bool, key: &RowKey, expect: Option<Row>) {
        let table = self.side(soft).1;
        let present = self.find(table, key, Some(u32::MAX), None).await;
        let Some(want) = expect else {
            assert_eq!(present, None, "{msg}: the row is absent");
            assert_eq!(
                self.inspect(soft, key).await,
                None,
                "{msg}: the inspector finds no row"
            );
            return;
        };
        let Some(found) = present else {
            panic!("{msg}: the row is present");
        };
        assert_eq!(found.deleted, want.deleted, "{msg}: deleted flag");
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
    for soft in [true, false] {
        let k = cx.key(if soft { "up_soft" } else { "up_hard" });
        let first = json!({"a": 1, "b": 2});
        let (outcome, written) = cx
            .apply_timed(cx.upsert(soft, &k, 10, 1, first.clone(), false))
            .await;
        assert_eq!(outcome, Inserted, "Upsert: no row inserts");
        cx.check("Upsert insert", soft, &k, row(false, 10, 1)).await;
        cx.content(
            "Upsert insert sets columns, snapshot, fetched_at, generation and changed_at",
            soft,
            &k,
            Want::new(10, first.clone(), 10, 1, Changed::In(written)),
        )
        .await;
        cx.untouched(
            "Upsert: a tie is older",
            soft,
            &k,
            cx.upsert(soft, &k, 10, 2, json!({"a": 9}), false),
            SkippedOlder,
        )
        .await;
        cx.untouched(
            "Upsert: an older fetch is skipped",
            soft,
            &k,
            cx.upsert(soft, &k, 5, 2, json!({"a": 9}), false),
            SkippedOlder,
        )
        .await;
        // Equal to `first` with key order aside; its mapped column values differ from
        // the stored ones (they depend on the write time), as after a mapping change.
        let reordered = json!({"b": 2, "a": 1});
        let (mapping, _) = cx.side(soft);
        assert_ne!(
            sample_columns(mapping, 21, &reordered),
            sample_columns(mapping, 10, &first),
            "contract precondition: each mapping has at least one mapped column"
        );
        let before = cx.changed_at(soft, &k).await;
        assert_eq!(
            cx.apply_one(cx.upsert(soft, &k, 21, 2, reordered.clone(), false))
                .await,
            Unchanged,
            "Upsert: an equal snapshot (key order aside) is Unchanged"
        );
        cx.check(
            "Upsert touch sets fetched_at and generation",
            soft,
            &k,
            row(false, 21, 2),
        )
        .await;
        // `Want` compares snapshots as JSON values, so `reordered` matches the stored
        // `first`; the columns are the ones the touching op carried.
        cx.content(
            "Upsert touch rewrites the mapped columns but leaves snapshot and changed_at alone",
            soft,
            &k,
            Want::new(21, reordered, 21, 2, before),
        )
        .await;
        let second = json!({"a": 2});
        let (outcome, written) = cx
            .apply_timed(cx.upsert(soft, &k, 30, 3, second.clone(), false))
            .await;
        assert_eq!(outcome, Updated, "Upsert: a different snapshot updates");
        cx.check("Upsert update", soft, &k, row(false, 30, 3)).await;
        cx.content(
            "Upsert update sets every column, the snapshot and changed_at",
            soft,
            &k,
            Want::new(30, second, 30, 3, Changed::In(written)),
        )
        .await;
    }

    // Deleted rows (soft-delete tables only).
    let k = cx.key("up_deleted");
    let snap = json!({"a": 1});
    cx.apply_one(cx.upsert(true, &k, 10, 1, snap.clone(), false))
        .await;
    assert_eq!(
        cx.apply_one(cx.mark_deleted(&k, 100, 40, 3)).await,
        Deleted,
        "Upsert setup: mark deleted"
    );
    cx.untouched(
        "Upsert: a deleted row is skipped without revive",
        true,
        &k,
        cx.upsert(true, &k, 50, 4, json!({"a": 2}), false),
        SkippedDeleted,
    )
    .await;
    cx.check("Upsert skipped-deleted", true, &k, row(true, 40, 3))
        .await;
    cx.untouched(
        "Upsert: revive does not beat an older fetch",
        true,
        &k,
        cx.upsert(true, &k, 35, 4, json!({"a": 2}), true),
        SkippedOlder,
    )
    .await;
    let (outcome, written) = cx
        .apply_timed(cx.upsert(true, &k, 60, 4, snap.clone(), true))
        .await;
    assert_eq!(
        outcome, Updated,
        "Upsert: a newer fetch with revive updates a deleted row"
    );
    cx.check(
        "Upsert revive clears deleted-at",
        true,
        &k,
        row(false, 60, 4),
    )
    .await;
    cx.content(
        "Upsert revive rewrites the row and clears deleted_at",
        true,
        &k,
        Want::new(60, snap, 60, 4, Changed::In(written)),
    )
    .await;
}

async fn mark_deleted<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    use RowOutcome::*;
    let missing = cx.key("md_missing");
    assert_eq!(
        cx.apply_one(cx.mark_deleted(&missing, 100, 50, 1)).await,
        NotFound,
        "MarkDeleted: no row is NotFound"
    );
    cx.check("MarkDeleted inserts nothing", true, &missing, None)
        .await;

    let snap = json!({"a": 1});
    let k = cx.key("md_older");
    cx.apply_one(cx.upsert(true, &k, 10, 1, snap.clone(), false))
        .await;
    let (outcome, written) = cx.apply_timed(cx.mark_deleted(&k, 100, 5, 2)).await;
    assert_eq!(
        outcome, Deleted,
        "MarkDeleted: applies whatever the row's fetched_at"
    );
    cx.check(
        "MarkDeleted keeps the later fetched_at",
        true,
        &k,
        row(true, 10, 2),
    )
    .await;
    cx.content(
        "MarkDeleted sets deleted_at, generation, and changed_at from the target's clock",
        true,
        &k,
        Want::new(10, snap.clone(), 10, 2, Changed::In(written)).deleted(100),
    )
    .await;
    let before = cx.changed_at(true, &k).await;
    assert_eq!(
        cx.apply_one(cx.mark_deleted(&k, 110, 20, 3)).await,
        Unchanged,
        "MarkDeleted: an already deleted row is Unchanged"
    );
    cx.check(
        "MarkDeleted restamps a deleted row",
        true,
        &k,
        row(true, 20, 3),
    )
    .await;
    cx.content(
        "MarkDeleted on a deleted row only restamps",
        true,
        &k,
        Want::new(10, snap.clone(), 20, 3, before).deleted(100),
    )
    .await;
    assert_eq!(
        cx.apply_one(cx.mark_deleted(&k, 120, 15, 4)).await,
        Unchanged,
        "MarkDeleted: an already deleted row with an older fetch is Unchanged"
    );
    cx.check(
        "MarkDeleted with an older fetch does not move fetched_at back",
        true,
        &k,
        row(true, 20, 4),
    )
    .await;
    cx.content(
        "MarkDeleted with an older fetch on a deleted row sets the generation only",
        true,
        &k,
        Want::new(10, snap.clone(), 20, 4, before).deleted(100),
    )
    .await;

    let k = cx.key("md_newer");
    cx.apply_one(cx.upsert(true, &k, 10, 1, snap.clone(), false))
        .await;
    let (_, written) = cx.apply_timed(cx.mark_deleted(&k, 100, 30, 2)).await;
    cx.check(
        "MarkDeleted takes the later fetched_at",
        true,
        &k,
        row(true, 30, 2),
    )
    .await;
    cx.content(
        "MarkDeleted with a later fetched_at",
        true,
        &k,
        Want::new(10, snap, 30, 2, Changed::In(written)).deleted(100),
    )
    .await;
}

async fn hard_delete<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    use RowOutcome::*;
    let k = cx.key("hd");
    assert_eq!(
        cx.apply_one(cx.hard_delete(&k)).await,
        NotFound,
        "HardDelete: no row is NotFound"
    );
    cx.apply_one(cx.upsert(false, &k, 10, 1, json!({"a": 1}), false))
        .await;
    assert_eq!(
        cx.apply_one(cx.hard_delete(&k)).await,
        Deleted,
        "HardDelete: a row is Deleted"
    );
    cx.check("HardDelete removes the row", false, &k, None)
        .await;
    assert_eq!(
        cx.apply_one(cx.hard_delete(&k)).await,
        NotFound,
        "HardDelete: a second delete is NotFound"
    );
}

async fn restamp<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    use RowOutcome::*;
    let k = cx.key("rs");
    let snap = json!({"a": 1});
    assert_eq!(
        cx.apply_one(cx.restamp(false, &k, 20, 2)).await,
        NotFound,
        "Restamp: no row is NotFound"
    );
    cx.check("Restamp inserts nothing", false, &k, None).await;
    cx.apply_one(cx.upsert(false, &k, 10, 1, snap.clone(), false))
        .await;
    let before = cx.changed_at(false, &k).await;
    assert_eq!(
        cx.apply_one(cx.restamp(false, &k, 20, 2)).await,
        Unchanged,
        "Restamp: a row is Unchanged"
    );
    cx.check(
        "Restamp sets fetched_at and generation",
        false,
        &k,
        row(false, 20, 2),
    )
    .await;
    cx.content(
        "Restamp leaves columns, snapshot and changed_at alone",
        false,
        &k,
        Want::new(10, snap.clone(), 20, 2, before),
    )
    .await;
    cx.apply_one(cx.restamp(false, &k, 15, 3)).await;
    cx.check(
        "Restamp moves fetched_at only forwards",
        false,
        &k,
        row(false, 20, 3),
    )
    .await;
    cx.content(
        "Restamp backwards still sets generation only",
        false,
        &k,
        Want::new(10, snap.clone(), 20, 3, before),
    )
    .await;

    // A soft-deleted row: restamping keeps it deleted.
    let k = cx.key("rs_deleted");
    cx.apply_one(cx.upsert(true, &k, 10, 1, snap.clone(), false))
        .await;
    cx.apply_one(cx.mark_deleted(&k, 100, 10, 2)).await;
    let before = cx.changed_at(true, &k).await;
    assert_eq!(
        cx.apply_one(cx.restamp(true, &k, 20, 3)).await,
        Unchanged,
        "Restamp: a soft-deleted row is Unchanged"
    );
    cx.check(
        "Restamp on a soft-deleted row sets fetched_at and generation, keeps it deleted",
        true,
        &k,
        row(true, 20, 3),
    )
    .await;
    cx.content(
        "Restamp on a soft-deleted row keeps deleted_at",
        true,
        &k,
        Want::new(10, snap.clone(), 20, 3, before).deleted(100),
    )
    .await;
    cx.apply_one(cx.restamp(true, &k, 15, 4)).await;
    cx.check(
        "Restamp on a soft-deleted row moves fetched_at only forwards",
        true,
        &k,
        row(true, 20, 4),
    )
    .await;
    cx.content(
        "Restamp backwards on a soft-deleted row sets the generation only",
        true,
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
    ];
    for (k, generation, at) in &rows {
        cx.apply_one(cx.upsert(true, k, *at, *generation, json!({"s": 1}), false))
            .await;
    }
    cx.apply_one(cx.mark_deleted(&rows[4].0, 200, 10, 1)).await;

    let t = &cx.soft_table;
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
        "Scan: either criterion matches, in (account, id) order, with the deleted flag"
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
            cx.upsert(true, &missing, 10, 1, json!({"a": 1}), false),
            cx.mark_deleted(&missing, 100, 10, 1),
            cx.restamp(true, &missing, 10, 1),
            cx.hard_delete(&missing),
        ])
        .await;
    assert_eq!(
        out,
        vec![PastDeadline; 4],
        "Deadline: every op is PastDeadline, even on a missing row"
    );
    cx.check("Deadline: nothing is inserted", true, &missing, None)
        .await;

    let k = cx.key("dl_existing");
    cx.apply_one(cx.upsert(true, &k, 10, 1, json!({"a": 1}), false))
        .await;
    let before = cx.inspect(true, &k).await;
    let out = cx
        .apply_past_deadline(vec![
            cx.upsert(true, &k, 20, 2, json!({"a": 2}), false),
            cx.restamp(true, &k, 30, 3),
            cx.mark_deleted(&k, 100, 40, 4),
        ])
        .await;
    assert_eq!(
        out,
        vec![PastDeadline; 3],
        "Deadline: existing rows are refused too"
    );
    cx.check("Deadline: nothing changes", true, &k, row(false, 10, 1))
        .await;
    assert_eq!(
        cx.inspect(true, &k).await,
        before,
        "Deadline: a refused op leaves the row as it was"
    );
    let h = cx.key("dl_hard");
    cx.apply_one(cx.upsert(false, &h, 10, 1, json!({"a": 1}), false))
        .await;
    let before = cx.inspect(false, &h).await;
    let out = cx.apply_past_deadline(vec![cx.hard_delete(&h)]).await;
    assert_eq!(
        out,
        vec![PastDeadline],
        "Deadline: a hard delete is refused"
    );
    cx.check("Deadline: the row survives", false, &h, row(false, 10, 1))
        .await;
    assert_eq!(
        cx.inspect(false, &h).await,
        before,
        "Deadline: a refused hard delete leaves the row as it was"
    );
}

async fn idempotence<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    use RowOutcome::*;
    let (s1, s2, s3, s4, h1, h2) = (
        cx.key("id_s1"),
        cx.key("id_s2"),
        cx.key("id_s3"),
        cx.key("id_s4"),
        cx.key("id_h1"),
        cx.key("id_h2"),
    );
    cx.apply_one(cx.upsert(true, &s2, 10, 1, json!({"a": 1}), false))
        .await;
    cx.apply_one(cx.upsert(true, &s3, 10, 1, json!({"a": 1}), false))
        .await;
    cx.apply_one(cx.upsert(false, &h2, 10, 1, json!({"a": 1}), false))
        .await;
    let ops = vec![
        cx.upsert(true, &s1, 10, 1, json!({"a": 1}), false),
        cx.upsert(true, &s1, 20, 2, json!({"a": 2}), false),
        cx.mark_deleted(&s2, 100, 20, 2),
        cx.restamp(true, &s3, 30, 3),
        cx.upsert(false, &h1, 10, 1, json!({"a": 1}), false),
        cx.hard_delete(&h2),
        // An upsert and then the delete of the same row, in one batch.
        cx.upsert(true, &s4, 10, 1, json!({"a": 1}), false),
        cx.mark_deleted(&s4, 100, 20, 2),
    ];
    let rows = || async {
        vec![
            cx.inspect(true, &s1).await,
            cx.inspect(true, &s2).await,
            cx.inspect(true, &s3).await,
            cx.inspect(true, &s4).await,
            cx.inspect(false, &h1).await,
            cx.inspect(false, &h2).await,
        ]
    };
    let check_all = || async {
        cx.check("Idempotence s1", true, &s1, row(false, 20, 2))
            .await;
        cx.check("Idempotence s2", true, &s2, row(true, 20, 2))
            .await;
        cx.check("Idempotence s3", true, &s3, row(false, 30, 3))
            .await;
        cx.check("Idempotence s4", true, &s4, row(true, 20, 2))
            .await;
        cx.check("Idempotence h1", false, &h1, row(false, 10, 1))
            .await;
        cx.check("Idempotence h2", false, &h2, None).await;
    };
    assert_eq!(
        cx.apply(ops.clone()).await,
        vec![
            Inserted, Updated, Deleted, Unchanged, Inserted, Deleted, Inserted, Deleted
        ],
        "Idempotence setup: the first application"
    );
    check_all().await;
    let first = rows().await;
    let again = cx.apply(ops).await;
    for outcome in &again {
        assert!(
            matches!(
                outcome,
                SkippedOlder | Unchanged | NotFound | SkippedDeleted
            ),
            "Idempotence: a repeated batch gives only SkippedOlder, Unchanged, NotFound or SkippedDeleted, got {outcome:?}"
        );
    }
    assert_eq!(
        again[6], SkippedDeleted,
        "Idempotence: an upsert replayed onto a row the same batch soft-deleted is SkippedDeleted"
    );
    check_all().await;
    assert_eq!(
        rows().await,
        first,
        "Idempotence: row contents are identical after the second application"
    );
}

async fn validate<T: Target, I: RowInspector>(cx: &Cx<'_, T, I>) {
    let reports = cx
        .target
        .validate(&[cx.soft.clone(), cx.hard.clone()])
        .await
        .unwrap();
    assert_eq!(reports.len(), 2, "Validate: one report per mapping");
    for (report, mapping) in reports.iter().zip([cx.soft, cx.hard]) {
        assert_eq!(
            report.table, mapping.table,
            "Validate: report names its table"
        );
        assert_eq!(
            report.problems,
            vec![],
            "Validate: a valid table reports no problems"
        );
    }

    let mut no_table = cx.hard.clone();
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

    let mut extra = cx.hard.clone();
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

    let mut reserved = cx.hard.clone();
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
