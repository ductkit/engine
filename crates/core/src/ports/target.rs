//! Target port: the engine's view of the user's database.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::ids::{AccountId, Generation};
use crate::mapping::{ColumnType, ColumnValue, Mapping};
use crate::time::Timestamp;

/// The user's database. Operations are logical, not SQL, so document stores fit.
///
/// Timestamps cross this port at microsecond precision: a driver may truncate finer
/// values (on write and when comparing), so two values that differ only below a
/// microsecond tie.
///
/// Where an op sets changed-at (an upsert giving `Inserted` or `Updated`, a
/// `MarkDeleted` giving `Deleted`), its value is the target's clock at the time of the
/// write (the clock `now` reads), not the op's `fetched_at` or `deleted_at`. Every other
/// outcome leaves changed-at alone.
#[async_trait]
pub trait Target: Send + Sync {
    /// Read-only check of each mapping's table and columns, one report per mapping.
    async fn validate(&self, mappings: &[Mapping]) -> Result<Vec<TableReport>, PortError>;
    /// Apply the ops in order; one outcome per op.
    async fn apply(&self, batch: &ApplyBatch) -> Result<Vec<RowOutcome>, PortError>;
    /// One page of rows that an older generation or fetch left behind, leaving out rows
    /// with a confirmed delete.
    async fn scan_leftovers(&self, scan: &LeftoverScan) -> Result<LeftoverPage, PortError>;
    /// Removes at most `limit` rows of `table` whose `deleted_at` is set and before
    /// `deleted_before`, and returns how many it removed. The condition is checked on each
    /// row atomically with its removal, so a row restored, or not deleted, at that moment
    /// stays. The condition must be part of the removing statement itself, not only of a
    /// statement that chose the candidates. The removal need not be atomic across rows: a
    /// call that fails may have removed some qualifying rows, and a repeat counts only
    /// those left. The removing statement checks `deadline` against the target's clock
    /// when it starts: a statement that starts at or after the deadline removes nothing
    /// and fails with `PortErrorKind::Unavailable`.
    ///
    /// The only operation that removes a row; a delete marks a row and never removes it.
    async fn remove_deleted(&self, batch: &RemoveDeleted) -> Result<u32, PortError>;
    /// The database's clock.
    async fn now(&self) -> Result<Timestamp, PortError>;
}

#[allow(dead_code)]
fn _object_safe(_: &dyn Target) {}

/// What `validate` found for one table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableReport {
    pub table: String,
    pub problems: Vec<TargetProblem>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TargetProblem {
    MissingTable,
    MissingColumn {
        column: String,
    },
    IncompatibleColumn {
        column: String,
        expected: ColumnType,
        found: String,
    },
    KeyNotUnique,
    /// A mapped column, or the snapshot column, refuses nulls: a delete of an entity
    /// never written inserts a stub whose snapshot is JSON `null` and which sets no
    /// mapped column, so each mapped column must accept being left unset (null).
    NotNullable {
        column: String,
    },
}

/// The reserved columns of one table, taken from its mapping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableRef {
    pub table: String,
    pub account_column: String,
    pub id_column: String,
    pub fetched_at_column: String,
    pub changed_at_column: Option<String>,
    pub generation_column: String,
    pub snapshot_column: String,
    pub deleted_at_column: String,
    pub delete_confirmed_column: String,
}

impl From<&Mapping> for TableRef {
    fn from(m: &Mapping) -> Self {
        TableRef {
            table: m.table.clone(),
            account_column: m.account_column.clone(),
            id_column: m.id_column.clone(),
            fetched_at_column: m.fetched_at_column.clone(),
            changed_at_column: m.changed_at_column.clone(),
            generation_column: m.generation_column.clone(),
            snapshot_column: m.snapshot_column.clone(),
            deleted_at_column: m.deleted_at_column.clone(),
            delete_confirmed_column: m.delete_confirmed_column.clone(),
        }
    }
}

/// The key of one row.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RowKey {
    pub account: AccountId,
    pub id: String,
}

/// Row operations to apply together, refused once the target's clock reaches `deadline`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyBatch {
    pub deadline: Timestamp,
    pub ops: Vec<RowOp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RowOp {
    /// Write a fetched object, as `rules::guard::decide_upsert` decides from the row it
    /// finds, in one atomic write. Insert and Update write every column, clear
    /// `deleted_at`, set `delete_confirmed` false, and set changed-at from the target's
    /// clock; an Update of a provisionally deleted row is how it is restored. On an
    /// equal snapshot (`TouchOnly`, outcome `Unchanged`) the target still writes every
    /// mapped column from `columns`, plus `fetched_at` and the generation, and leaves
    /// the snapshot and changed-at alone. A confirmed delete gives `SkippedDeleted`.
    Upsert {
        table: TableRef,
        key: RowKey,
        columns: Vec<(String, ColumnValue)>,
        snapshot: serde_json::Value,
        fetched_at: Timestamp,
        generation: Generation,
    },
    /// Mark a row deleted whatever its `fetched_at`, as `rules::guard::decide_mark`
    /// decides from the row it finds, in one atomic write. With no row a stub is
    /// inserted: the key, `deleted_at` and `fetched_at` from the op, the generation,
    /// `delete_confirmed` from `confirmed`, changed-at where mapped, and the snapshot
    /// JSON `null`. The op names no mapped column and the stub sets none: each is what
    /// the table gives an unset column, null unless the user's table defines a default
    /// (absent in a document store, which reads back as null). A live row gets
    /// `deleted_at` and `delete_confirmed`; a provisionally deleted row and a confirmed
    /// mark get `delete_confirmed` set, `deleted_at` kept.
    /// Those three give `Deleted` and set changed-at (the target's clock); any other
    /// mark on a deleted row keeps `deleted_at`, the marker and changed-at and gives
    /// `Unchanged`. In every case `fetched_at` only moves forwards and the generation is
    /// set.
    MarkDeleted {
        table: TableRef,
        key: RowKey,
        deleted_at: Timestamp,
        fetched_at: Timestamp,
        generation: Generation,
        confirmed: bool,
    },
    Restamp {
        table: TableRef,
        key: RowKey,
        fetched_at: Timestamp,
        generation: Generation,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowOutcome {
    Inserted,
    Updated,
    Unchanged,
    Deleted,
    SkippedOlder,
    SkippedDeleted,
    NotFound,
    PastDeadline,
}

/// Rows with a generation below `below_generation` or a fetch before `fetched_before`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeftoverScan {
    pub table: TableRef,
    pub below_generation: Option<Generation>,
    pub fetched_before: Option<Timestamp>,
    pub after: Option<RowKey>,
    pub limit: u32,
}

/// Rows of `table` deleted before `deleted_before`, at most `limit` of them, to remove;
/// refused once the target's clock reaches `deadline`. Confirmed and provisional deletes
/// alike, stubs included.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoveDeleted {
    pub deadline: Timestamp,
    pub table: TableRef,
    pub deleted_before: Timestamp,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeftoverRow {
    pub key: RowKey,
    /// Provisionally deleted: a scan leaves out rows with a confirmed delete.
    pub deleted: bool,
}

/// A page of leftovers in (account, id) order. `next` is the key to pass as `after` when
/// more remain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeftoverPage {
    pub rows: Vec<LeftoverRow>,
    pub next: Option<RowKey>,
}
