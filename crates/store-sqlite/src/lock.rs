//! `Lock` over the `leases` table.

use std::time::Duration;

use async_trait::async_trait;
use ductkit_core::error::{PortError, PortErrorKind};
use ductkit_core::ids::{FencingToken, PipelineId};
use ductkit_core::ports::lock::{Lease, Lock};
use ductkit_core::time::Timestamp;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::SqliteStore;
use crate::codec::{ts_from_db, ts_to_db, u64_from_db, u64_to_db};
use crate::error::port_error;

/// `now + ttl`, or `Invalid` if the ttl or the sum is out of range.
fn expiry(now: Timestamp, ttl: Duration) -> Result<Timestamp, PortError> {
    let invalid = || PortError::new(PortErrorKind::Invalid, "lease ttl is out of range");
    let ttl = chrono::Duration::from_std(ttl).map_err(|_| invalid())?;
    now.checked_add_signed(ttl).ok_or_else(invalid)
}

fn fenced() -> PortError {
    PortError::new(PortErrorKind::Fenced, "the lease is no longer held")
}

/// The stored lease row of a pipeline.
struct Row {
    holder: String,
    token: u64,
    acquired_at: Timestamp,
    expires_at: Timestamp,
    released: bool,
}

fn read_row(
    tx: &rusqlite::Transaction<'_>,
    pipeline: &PipelineId,
) -> Result<Option<Row>, PortError> {
    let raw = tx
        .query_row(
            "SELECT holder, token, acquired_at, expires_at, released FROM leases WHERE pipeline = ?1",
            params![pipeline.0],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()
        .map_err(port_error)?;
    raw.map(|(holder, token, acquired, expires, released)| {
        Ok(Row {
            holder,
            token: u64_from_db(token, "lease token")?,
            acquired_at: ts_from_db(acquired)?,
            expires_at: ts_from_db(expires)?,
            released: released != 0,
        })
    })
    .transpose()
}

#[async_trait]
impl Lock for SqliteStore {
    async fn acquire(
        &self,
        pipeline: &PipelineId,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<Lease>, PortError> {
        let pipeline = pipeline.clone();
        let holder = holder.to_string();
        let clock = self.clock.clone();
        self.with_lock_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(port_error)?;
            let now = clock.now();
            let expires_at = expiry(now, ttl)?;
            let (token, clean) = match read_row(&tx, &pipeline)? {
                Some(r) if !r.released && r.expires_at > now => return Ok(None),
                Some(r) => (r.token + 1, r.released),
                None => (1, true),
            };
            tx.execute(
                "INSERT OR REPLACE INTO leases (pipeline, holder, token, acquired_at, expires_at, released)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                params![
                    pipeline.0,
                    holder,
                    u64_to_db(token, "lease token")?,
                    ts_to_db(now),
                    ts_to_db(expires_at)
                ],
            )
            .map_err(port_error)?;
            tx.commit().map_err(port_error)?;
            Ok(Some(Lease {
                pipeline,
                holder,
                token: FencingToken(token),
                acquired_at: now,
                expires_at,
                previous_released_cleanly: clean,
            }))
        })
        .await
    }

    async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<Lease, PortError> {
        let lease = lease.clone();
        let clock = self.clock.clone();
        self.with_lock_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(port_error)?;
            let now = clock.now();
            let expires_at = expiry(now, ttl)?;
            let row = match read_row(&tx, &lease.pipeline)? {
                Some(r) if r.token == lease.token.0 && !r.released && r.expires_at > now => r,
                _ => return Err(fenced()),
            };
            tx.execute(
                "UPDATE leases SET expires_at = ?2 WHERE pipeline = ?1",
                params![lease.pipeline.0, ts_to_db(expires_at)],
            )
            .map_err(port_error)?;
            tx.commit().map_err(port_error)?;
            Ok(Lease {
                pipeline: lease.pipeline,
                holder: row.holder,
                token: lease.token,
                acquired_at: row.acquired_at,
                expires_at,
                previous_released_cleanly: lease.previous_released_cleanly,
            })
        })
        .await
    }

    async fn release(&self, lease: &Lease) -> Result<(), PortError> {
        let lease = lease.clone();
        let clock = self.clock.clone();
        self.with_lock_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(port_error)?;
            let now = clock.now();
            // Only a lease released while still unexpired counts as a clean handover.
            if let Some(r) = read_row(&tx, &lease.pipeline)?
                && r.token == lease.token.0
                && r.expires_at > now
            {
                tx.execute(
                    "UPDATE leases SET released = 1 WHERE pipeline = ?1",
                    params![lease.pipeline.0],
                )
                .map_err(port_error)?;
            }
            tx.commit().map_err(port_error)?;
            Ok(())
        })
        .await
    }
}
