//! Notification store port: the durable queue of "entity X may have changed" hints.
//!
//! Webhook ingest and the event pollers publish through `NotificationSink`, unfenced.
//! The engine reads pending records and acknowledges, defers and parks them through
//! `NotificationSource`, fenced by its lease token.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::ids::{AccountId, EntityKey, EntityType, FencingToken, Seq};
use crate::rules::notify::PendingRecord;
use crate::time::Timestamp;

/// Where a notification came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    Webhook,
    PollV1,
    PollV2,
    Control,
    /// The engine's own confirming refetch (rule 10).
    Confirm,
    /// A row a pass could not settle itself.
    Leftover,
}

/// A hint that one entity may have changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub key: EntityKey,
    pub source: Source,
    pub observed_at: Timestamp,
    pub delete_seen: bool,
}

/// The side webhook ingest and the event pollers use. Not fenced.
#[async_trait]
pub trait NotificationSink: Send + Sync {
    /// Gives each item a sequence strictly greater than any assigned before, in batch
    /// order, and folds it into the one record of its entity with `rules::notify::merge`.
    /// Returns the sequences assigned, one per item in batch order.
    async fn publish(&self, items: &[Notification]) -> Result<Vec<Seq>, PortError>;
    /// Records that `receiver` was alive at `at`.
    async fn heartbeat(&self, receiver: &str, at: Timestamp) -> Result<(), PortError>;
}

/// Which pending records to read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingQuery {
    /// Only records whose `first_pending_at` is at or before this.
    pub first_pending_before: Timestamp,
    /// The time against which `deferred_until` is judged.
    pub now: Timestamp,
    pub limit: u32,
    /// How long to wait for a publish when nothing is due; zero returns at once.
    pub wait: Duration,
    /// Records of these entity types are never returned and do not count for
    /// `next_due_at`.
    pub exclude_kinds: Vec<EntityType>,
    /// Likewise for records of these accounts.
    pub exclude_accounts: Vec<AccountId>,
    /// Likewise for these entities.
    pub exclude_keys: Vec<EntityKey>,
}

impl PendingQuery {
    /// Whether the query leaves `key` out.
    pub fn excludes(&self, key: &EntityKey) -> bool {
        self.exclude_kinds.contains(&key.kind)
            || self.exclude_accounts.contains(&key.account)
            || self.exclude_keys.contains(key)
    }
}

/// What `pending` found.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingPage {
    /// The due records, as `NotificationSource::pending` orders and limits them.
    pub records: Vec<PendingRecord>,
    /// The earliest time at which some record that is not due now, not parked and not
    /// excluded becomes due under this query (`rules::notify::becomes_due_at`); `None`
    /// if there is no such record.
    pub next_due_at: Option<Timestamp>,
}

/// Why a record is being deferred.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DeferReason {
    /// The attempt failed: counts as an attempt.
    Error(String),
    /// Look again later: not an attempt.
    Recheck,
}

/// Defer one record, unless a newer notification arrived since the engine read it.
#[derive(Debug, Clone, PartialEq)]
pub struct DeferItem {
    pub key: EntityKey,
    /// The sequence the engine started from.
    pub seq: Seq,
    pub until: Timestamp,
    pub reason: DeferReason,
}

/// Park one record, unless a newer notification arrived since the engine read it.
#[derive(Debug, Clone, PartialEq)]
pub struct ParkItem {
    pub key: EntityKey,
    /// The sequence the engine started from.
    pub seq: Seq,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotificationStats {
    /// Unparked records.
    pub pending: u64,
    /// The earliest `first_pending_at` among them.
    pub oldest_pending_at: Option<Timestamp>,
    pub parked: u64,
}

/// The side the engine uses.
///
/// Fenced exactly like `Datastore::write`: the store remembers the highest token any of
/// `ack`, `defer`, `park` and `unpark` has presented; a lower token fails with `Fenced`
/// and changes nothing, even for an empty batch.
///
/// One store instance serves one pipeline: the fence bar is per instance, so two
/// pipelines sharing an instance would fence each other.
#[async_trait]
pub trait NotificationSource: Send + Sync {
    /// The due records (`rules::notify::is_due`) the query does not exclude, oldest
    /// `first_pending_at` first, ties by lower sequence, at most `limit`, and the
    /// page's `next_due_at`. If none are due, waits up to `query.wait` for a publish and
    /// then looks once more.
    ///
    /// The long-poll wakes only on a publish, never because a record came of age or its
    /// deferral ran out: the engine sleeps on its own clock until `next_due_at`.
    /// Virtual-clock tests pass `wait = 0`.
    async fn pending(&self, query: &PendingQuery) -> Result<PendingPage, PortError>;
    /// Applies `rules::notify::ack` per item. An entity with no record, or a sequence
    /// above the stored one, is not an error.
    async fn ack(&self, token: FencingToken, items: &[(EntityKey, Seq)]) -> Result<(), PortError>;
    /// Applies `rules::notify::apply_defer` per item: an item applies only if a record
    /// exists and its stored sequence is at most `item.seq`; otherwise it does nothing
    /// (a newer notification wins). `Error` sets `deferred_until`, adds one to
    /// `attempts` and sets `last_error`; `Recheck` sets `deferred_until` and `recheck`.
    async fn defer(&self, token: FencingToken, items: &[DeferItem]) -> Result<(), PortError>;
    /// Applies `rules::notify::apply_park` per item, under the same condition as
    /// `defer`: sets `parked` and `last_error`.
    async fn park(&self, token: FencingToken, items: &[ParkItem]) -> Result<(), PortError>;
    /// Clears `parked` and zeroes `attempts`; `None` is every parked record. Returns how
    /// many records changed.
    async fn unpark(
        &self,
        token: FencingToken,
        keys: Option<&[EntityKey]>,
    ) -> Result<u64, PortError>;
    async fn stats(&self) -> Result<NotificationStats, PortError>;
    /// The longest gap between consecutive receiver heartbeats in `since..=now`,
    /// counting `since` and `now` as the ends. Any receiver's heartbeat counts.
    async fn longest_silence(
        &self,
        since: Timestamp,
        now: Timestamp,
    ) -> Result<Duration, PortError>;
}

#[allow(dead_code)]
fn _object_safe(_: &dyn NotificationSink, _: &dyn NotificationSource) {}
