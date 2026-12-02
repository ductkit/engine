//! Target port: the engine's view of the user's database.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::ids::{AccountId, Generation};
use crate::mapping::{ColumnType, ColumnValue, DeleteMode, Mapping};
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
    /// One page of rows that an older generation or fetch left behind.
    async fn scan_leftovers(&self, scan: &LeftoverScan) -> Result<LeftoverPage, PortError>;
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
    pub deleted_at_column: Option<String>,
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
            deleted_at_column: match &m.delete {
                DeleteMode::Hard => None,
                DeleteMode::Soft { deleted_at_column } => Some(deleted_at_column.clone()),
            },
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
    /// Write a fetched object, as `rules::guard::decide_upsert` decides. Insert and
    /// Update write every column and set changed-at from the target's clock. On an
    /// equal snapshot (`TouchOnly`, outcome `Unchanged`)
    /// the target still writes every mapped column from `columns`, plus `fetched_at` and
    /// the generation, and leaves the snapshot and changed-at alone.
    Upsert {
        table: TableRef,
        key: RowKey,
        columns: Vec<(String, ColumnValue)>,
        snapshot: serde_json::Value,
        fetched_at: Timestamp,
        generation: Generation,
        revive: bool,
    },
    /// Soft-delete a row whatever its `fetched_at`. A live row gets `deleted_at`, the
    /// generation and changed-at (the target's clock) and gives `Deleted`; an already
    /// deleted row keeps `deleted_at` and changed-at and gives `Unchanged`. Either way
    /// `fetched_at` only moves forwards.
    MarkDeleted {
        table: TableRef,
        key: RowKey,
        deleted_at: Timestamp,
        fetched_at: Timestamp,
        generation: Generation,
    },
    HardDelete {
        table: TableRef,
        key: RowKey,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeftoverRow {
    pub key: RowKey,
    pub deleted: bool,
}

/// A page of leftovers in (account, id) order. `next` is the key to pass as `after` when more remain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeftoverPage {
    pub rows: Vec<LeftoverRow>,
    pub next: Option<RowKey>,
}
