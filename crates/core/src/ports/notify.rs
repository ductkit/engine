//! Notification store port: the durable queue of "entity X may have changed" hints.
//!
//! Webhook ingest and the event pollers publish through `NotificationSink`, unfenced.
//! The engine reads pending records and acknowledges, defers and parks them through
//! `NotificationSource`, fenced by its lease token.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::ids::{EntityKey, FencingToken, Seq};
use crate::rules::notify::PendingRecord;
use crate::time::Timestamp;

/// Where a notification came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    Webhook,
    PollV1,
    PollV2,
    Control,
}

/// A hint that one entity may have changed.
#[derive(Debug, Clone, PartialEq)]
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
    async fn publish(&self, items: &[Notification]) -> Result<(), PortError>;
    /// Records that `receiver` was alive at `at`.
    async fn heartbeat(&self, receiver: &str, at: Timestamp) -> Result<(), PortError>;
}

/// Which pending records to read.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingQuery {
    /// Only records whose `first_pending_at` is at or before this.
    pub first_pending_before: Timestamp,
    /// The time against which `deferred_until` is judged.
    pub now: Timestamp,
    pub limit: u32,
    /// How long to wait for a publish when nothing is due; zero returns at once.
    pub wait: Duration,
}

/// Why a record is being deferred.
#[derive(Debug, Clone, PartialEq)]
pub enum DeferReason {
    /// The attempt failed: counts as an attempt.
    Error(String),
    /// Look again later: not an attempt.
    Recheck,
}

#[derive(Debug, Clone, PartialEq)]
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
#[async_trait]
pub trait NotificationSource: Send + Sync {
    /// The due records (`rules::notify::is_due`), oldest `first_pending_at` first, ties
    /// by lower sequence, at most `limit`. If none are due, waits up to `query.wait` for
    /// a publish and then looks once more.
    async fn pending(&self, query: &PendingQuery) -> Result<Vec<PendingRecord>, PortError>;
    /// Applies `rules::notify::ack` per item. An entity with no record, or a sequence
    /// above the stored one, is not an error.
    async fn ack(&self, token: FencingToken, items: &[(EntityKey, Seq)]) -> Result<(), PortError>;
    /// Sets `deferred_until`; `Error` adds one to `attempts`, `Recheck` sets `recheck`.
    /// A missing entity is `Ok` and does nothing.
    async fn defer(
        &self,
        token: FencingToken,
        key: &EntityKey,
        until: Timestamp,
        reason: DeferReason,
    ) -> Result<(), PortError>;
    /// Sets `parked`. A missing entity is `Ok` and does nothing.
    async fn park(
        &self,
        token: FencingToken,
        key: &EntityKey,
        error: &str,
    ) -> Result<(), PortError>;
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
