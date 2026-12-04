//! `NotificationSink` and `NotificationSource` over the `notifications`, `heartbeats`
//! and `meta` tables.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::TimeDelta;
use ductkit_core::error::{PortError, PortErrorKind};
use ductkit_core::ids::{AccountId, EntityKey, EntityType, FencingToken, Seq};
use ductkit_core::ports::notify::{
    DeferItem, Notification, NotificationSink, NotificationSource, NotificationStats, ParkItem,
    PendingPage, PendingQuery,
};
use ductkit_core::rules::notify::{
    AckOutcome, Incoming, PendingRecord, ack, apply_defer, apply_park, becomes_due_at, is_due,
    merge,
};
use ductkit_core::time::Timestamp;
use rusqlite::types::Value;
use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params, params_from_iter,
};

use crate::SqliteStore;
use crate::codec::{ts_from_db, ts_to_db, u64_from_db, u64_to_db};
use crate::error::port_error;

const FENCE: &str = "fence_notifications";
const LAST_SEQ: &str = "last_seq";
/// How often a long-poll checks `PRAGMA data_version` for another connection's commit.
const POLL: Duration = Duration::from_millis(50);

const COLS: &str = "account, kind, id, seq, first_pending_at, last_observed_at, \
                    delete_seen, recheck, attempts, deferred_until, parked, last_error";

fn decode(row: &Row<'_>) -> Result<PendingRecord, PortError> {
    let kind: String = row.get(1).map_err(port_error)?;
    let kind = kind
        .parse::<EntityType>()
        .map_err(|e| PortError::new(PortErrorKind::Other, format!("stored {e}")))?;
    let attempts: i64 = row.get(8).map_err(port_error)?;
    let attempts = u32::try_from(attempts).map_err(|_| {
        PortError::new(
            PortErrorKind::Other,
            format!("stored attempts {attempts} is out of range"),
        )
    })?;
    Ok(PendingRecord {
        key: EntityKey {
            account: AccountId(row.get(0).map_err(port_error)?),
            kind,
            id: row.get(2).map_err(port_error)?,
        },
        seq: Seq(u64_from_db(row.get(3).map_err(port_error)?, "sequence")?),
        first_pending_at: ts_from_db(row.get(4).map_err(port_error)?)?,
        last_observed_at: ts_from_db(row.get(5).map_err(port_error)?)?,
        delete_seen: row.get(6).map_err(port_error)?,
        recheck: row.get(7).map_err(port_error)?,
        attempts,
        deferred_until: row
            .get::<_, Option<i64>>(9)
            .map_err(port_error)?
            .map(ts_from_db)
            .transpose()?,
        parked: row.get(10).map_err(port_error)?,
        last_error: row.get(11).map_err(port_error)?,
    })
}

fn read(conn: &Connection, key: &EntityKey) -> Result<Option<PendingRecord>, PortError> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {COLS} FROM notifications WHERE account = ?1 AND kind = ?2 AND id = ?3"
        ))
        .map_err(port_error)?;
    let mut rows = stmt
        .query(params![key.account.0, key.kind.as_str(), key.id])
        .map_err(port_error)?;
    rows.next().map_err(port_error)?.map(decode).transpose()
}

fn write(conn: &Connection, r: &PendingRecord) -> Result<(), PortError> {
    conn.prepare_cached(&format!(
        "INSERT INTO notifications ({COLS}) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
         ON CONFLICT (account, kind, id) DO UPDATE SET \
         seq = excluded.seq, first_pending_at = excluded.first_pending_at, \
         last_observed_at = excluded.last_observed_at, delete_seen = excluded.delete_seen, \
         recheck = excluded.recheck, attempts = excluded.attempts, \
         deferred_until = excluded.deferred_until, parked = excluded.parked, \
         last_error = excluded.last_error"
    ))
    .map_err(port_error)?
    .execute(params![
        r.key.account.0,
        r.key.kind.as_str(),
        r.key.id,
        u64_to_db(r.seq.0, "sequence")?,
        ts_to_db(r.first_pending_at),
        ts_to_db(r.last_observed_at),
        r.delete_seen,
        r.recheck,
        i64::from(r.attempts),
        r.deferred_until.map(ts_to_db),
        r.parked,
        r.last_error,
    ])
    .map_err(port_error)?;
    Ok(())
}

fn delete(conn: &Connection, key: &EntityKey) -> Result<(), PortError> {
    conn.prepare_cached("DELETE FROM notifications WHERE account = ?1 AND kind = ?2 AND id = ?3")
        .map_err(port_error)?
        .execute(params![key.account.0, key.kind.as_str(), key.id])
        .map_err(port_error)?;
    Ok(())
}

fn meta(conn: &Connection, name: &str) -> Result<Option<i64>, PortError> {
    conn.query_row("SELECT value FROM meta WHERE name = ?1", [name], |r| {
        r.get(0)
    })
    .optional()
    .map_err(port_error)
}

fn set_meta(conn: &Connection, name: &str, value: i64) -> Result<(), PortError> {
    conn.execute(
        "INSERT INTO meta (name, value) VALUES (?1, ?2) \
         ON CONFLICT(name) DO UPDATE SET value = excluded.value",
        params![name, value],
    )
    .map_err(port_error)?;
    Ok(())
}

/// Opens a write transaction and fences it exactly like `Datastore::write`: a token
/// below the bar fails with `Fenced`; otherwise the token becomes the bar.
fn fenced_tx(conn: &mut Connection, token: FencingToken) -> Result<Transaction<'_>, PortError> {
    let token = u64_to_db(token.0, "fencing token")?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(port_error)?;
    if let Some(bar) = meta(&tx, FENCE)? {
        let bar = u64_from_db(bar, "fence")?;
        if (token as u64) < bar {
            return Err(PortError::new(
                PortErrorKind::Fenced,
                format!("token {token} is below the highest accepted {bar}"),
            ));
        }
    }
    set_meta(&tx, FENCE, token)?;
    Ok(tx)
}

/// Replaces the record of `key`, if there is one, with `f` of it.
fn update(
    tx: &Transaction<'_>,
    key: &EntityKey,
    f: impl FnOnce(PendingRecord) -> PendingRecord,
) -> Result<(), PortError> {
    match read(tx, key)? {
        Some(r) => write(tx, &f(r)),
        None => Ok(()),
    }
}

/// `" AND kind NOT IN (...) AND account NOT IN (...)"` for the query's exclusions, with
/// its arguments appended to `args`.
fn exclusions(query: &PendingQuery, args: &mut Vec<Value>) -> String {
    let mut sql = String::new();
    let mut not_in = |column: &str, values: Vec<String>| {
        if values.is_empty() {
            return;
        }
        let marks = vec!["?"; values.len()].join(", ");
        sql.push_str(&format!(" AND {column} NOT IN ({marks})"));
        args.extend(values.into_iter().map(Value::from));
    };
    not_in(
        "kind",
        query
            .exclude_kinds
            .iter()
            .map(|k| k.as_str().to_owned())
            .collect(),
    );
    not_in(
        "account",
        query.exclude_accounts.iter().map(|a| a.0.clone()).collect(),
    );
    sql
}

/// `now - first_pending_before` in whole microseconds, rounded down.
fn offset_micros(query: &PendingQuery) -> Result<i64, PortError> {
    let d = query.now - query.first_pending_before;
    let mut us = d.num_microseconds().ok_or_else(|| {
        PortError::new(
            PortErrorKind::Other,
            "query bounds are too far apart to compare",
        )
    })?;
    if TimeDelta::microseconds(us) > d {
        us -= 1;
    }
    Ok(us)
}

/// One look at the store: the due records and `next_due_at` under `query`.
fn page(conn: &Connection, query: &PendingQuery) -> Result<PendingPage, PortError> {
    let (before, now) = (query.first_pending_before, query.now);
    let mut args: Vec<Value> = vec![ts_to_db(before).into(), ts_to_db(now).into()];
    let excluded = exclusions(query, &mut args);

    let mut records = Vec::new();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {COLS} FROM notifications WHERE parked IS NULL \
             AND first_pending_at <= ? AND (deferred_until IS NULL OR deferred_until <= ?)\
             {excluded} ORDER BY first_pending_at, seq"
        ))
        .map_err(port_error)?;
    let mut rows = stmt
        .query(params_from_iter(args.iter()))
        .map_err(port_error)?;
    while records.len() < query.limit as usize {
        let Some(row) = rows.next().map_err(port_error)? else {
            break;
        };
        let r = decode(row)?;
        if !query.exclude_keys.contains(&r.key) && is_due(&r, before, now) {
            records.push(r);
        }
    }
    drop(rows);

    // Ordered by the due time computed with the offset rounded down to whole
    // microseconds: each row's SQL key is at most its true due time and less than a
    // microsecond below it. So once a row's key reaches the best true due time found,
    // no later row can beat it.
    let offset = offset_micros(query)?;
    let floored_now = before + TimeDelta::microseconds(offset);
    args.push(offset.into());
    args.push(offset.into());
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {COLS} FROM notifications WHERE parked IS NULL \
             AND NOT (first_pending_at <= ? AND (deferred_until IS NULL OR deferred_until <= ?))\
             {excluded} ORDER BY CASE WHEN deferred_until IS NULL THEN first_pending_at + ? \
             ELSE max(first_pending_at + ?, deferred_until) END, seq"
        ))
        .map_err(port_error)?;
    let mut rows = stmt
        .query(params_from_iter(args.iter()))
        .map_err(port_error)?;
    let mut next_due_at: Option<Timestamp> = None;
    while let Some(row) = rows.next().map_err(port_error)? {
        let r = decode(row)?;
        if query.exclude_keys.contains(&r.key) {
            continue;
        }
        let sort_key = becomes_due_at(&r, before, floored_now);
        if let (Some(best), Some(sort_key)) = (next_due_at, sort_key)
            && sort_key >= best
        {
            break;
        }
        if let Some(due) = becomes_due_at(&r, before, now) {
            next_due_at = Some(next_due_at.map_or(due, |best| best.min(due)));
        }
    }
    Ok(PendingPage {
        records,
        next_due_at,
    })
}

/// Changes whenever another connection commits to the database.
fn data_version(conn: &Connection) -> Result<i64, PortError> {
    conn.query_row("PRAGMA data_version", [], |r| r.get(0))
        .map_err(port_error)
}

/// What a long-poll watches: `data_version` and the last assigned sequence.
#[derive(Clone, Copy)]
struct Marks {
    version: i64,
    last_seq: Option<i64>,
}

impl SqliteStore {
    /// A look at the store, with the marks read just before it, so a publish that
    /// commits after them shows as a change.
    async fn look(&self, query: &Arc<PendingQuery>) -> Result<(PendingPage, Marks), PortError> {
        let query = Arc::clone(query);
        self.with_conn(move |conn| {
            let marks = Marks {
                version: data_version(conn)?,
                last_seq: meta(conn, LAST_SEQ)?,
            };
            Ok((page(conn, &query)?, marks))
        })
        .await
    }

    /// The marks now, reading `last_seq` only when `data_version` moved: any commit by
    /// another connection (a heartbeat, a lease renewal) moves it, a publish also moves
    /// `last_seq`.
    async fn marks(&self, seen: Marks) -> Result<Marks, PortError> {
        self.with_conn(move |conn| {
            let version = data_version(conn)?;
            if version == seen.version {
                return Ok(seen);
            }
            Ok(Marks {
                version,
                last_seq: meta(conn, LAST_SEQ)?,
            })
        })
        .await
    }
}

#[async_trait]
impl NotificationSink for SqliteStore {
    async fn publish(&self, items: &[Notification]) -> Result<Vec<Seq>, PortError> {
        let items = items.to_vec();
        let seqs = self
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(port_error)?;
                let mut last = u64_from_db(meta(&tx, LAST_SEQ)?.unwrap_or(0), "last sequence")?;
                let mut seqs = Vec::with_capacity(items.len());
                for item in &items {
                    last += 1;
                    seqs.push(Seq(last));
                    let record = merge(
                        read(&tx, &item.key)?,
                        &Incoming {
                            key: &item.key,
                            observed_at: item.observed_at,
                            delete_seen: item.delete_seen,
                        },
                        Seq(last),
                    );
                    write(&tx, &record)?;
                }
                set_meta(&tx, LAST_SEQ, u64_to_db(last, "sequence")?)?;
                tx.commit().map_err(port_error)?;
                Ok(seqs)
            })
            .await?;
        self.wake.notify_waiters();
        Ok(seqs)
    }

    async fn heartbeat(&self, receiver: &str, at: Timestamp) -> Result<(), PortError> {
        let receiver = receiver.to_owned();
        // Pruned against the earlier of the beat and the store's clock, so a beat stamped
        // far in the future cannot delete the real ones.
        let prune_from = ts_to_db(at.min(self.clock.now()));
        let at = ts_to_db(at);
        let retention =
            i64::try_from(self.options.heartbeat_retention.as_micros()).unwrap_or(i64::MAX);
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(port_error)?;
            tx.execute(
                "INSERT INTO heartbeats (receiver, at) VALUES (?1, ?2)",
                params![receiver, at],
            )
            .map_err(port_error)?;
            tx.execute(
                "DELETE FROM heartbeats WHERE at < ?1",
                [prune_from.saturating_sub(retention)],
            )
            .map_err(port_error)?;
            tx.commit().map_err(port_error)
        })
        .await
    }
}

#[async_trait]
impl NotificationSource for SqliteStore {
    async fn pending(&self, query: &PendingQuery) -> Result<PendingPage, PortError> {
        // Register for wake-ups before looking, so a publish in between is not missed.
        let mut woken = std::pin::pin!(self.wake.notified());
        woken.as_mut().enable();
        let query = Arc::new(query.clone());
        let (page, mut marks) = self.look(&query).await?;
        if !page.records.is_empty() || query.wait.is_zero() {
            return Ok(page);
        }
        // The wait only bounds a long-poll, so it uses the runtime's clock, the one
        // `timeout` sleeps on (a paused test clock then ends it without spinning). A
        // publish through this store fires `wake`; one from another connection or process
        // moves `last_seq`, checked every `POLL` once `data_version` shows another
        // connection committed. Either ends the wait with one more look, as does the
        // deadline: the port looks once more after the wait, and a change that is not a
        // publish (another connection unparking a record) may have made one due meanwhile.
        let deadline = tokio::time::Instant::now() + query.wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            if tokio::time::timeout(left.min(POLL), woken.as_mut())
                .await
                .is_err()
            {
                let now = self.marks(marks).await?;
                let published = now.last_seq != marks.last_seq;
                marks = now;
                if !published {
                    continue;
                }
            }
            break;
        }
        Ok(self.look(&query).await?.0)
    }

    async fn ack(&self, token: FencingToken, items: &[(EntityKey, Seq)]) -> Result<(), PortError> {
        let items = items.to_vec();
        self.with_conn(move |conn| {
            let tx = fenced_tx(conn, token)?;
            for (key, acked) in &items {
                let Some(record) = read(&tx, key)? else {
                    continue;
                };
                match ack(record, *acked) {
                    AckOutcome::Cleared => delete(&tx, key)?,
                    AckOutcome::StillPending(left) => write(&tx, &left)?,
                }
            }
            tx.commit().map_err(port_error)
        })
        .await
    }

    async fn defer(&self, token: FencingToken, items: &[DeferItem]) -> Result<(), PortError> {
        let items = items.to_vec();
        self.with_conn(move |conn| {
            let tx = fenced_tx(conn, token)?;
            for item in &items {
                update(&tx, &item.key, |r| apply_defer(r, item))?;
            }
            tx.commit().map_err(port_error)
        })
        .await
    }

    async fn park(&self, token: FencingToken, items: &[ParkItem]) -> Result<(), PortError> {
        let items = items.to_vec();
        self.with_conn(move |conn| {
            let tx = fenced_tx(conn, token)?;
            for item in &items {
                update(&tx, &item.key, |r| apply_park(r, item))?;
            }
            tx.commit().map_err(port_error)
        })
        .await
    }

    async fn unpark(
        &self,
        token: FencingToken,
        keys: Option<&[EntityKey]>,
    ) -> Result<u64, PortError> {
        let keys = keys.map(<[EntityKey]>::to_vec);
        self.with_conn(move |conn| {
            let tx = fenced_tx(conn, token)?;
            const SET: &str =
                "UPDATE notifications SET parked = NULL, attempts = 0 WHERE parked IS NOT NULL";
            let changed = match keys {
                None => tx.execute(SET, []).map_err(port_error)?,
                Some(keys) => {
                    let mut stmt = tx
                        .prepare(&format!("{SET} AND account = ?1 AND kind = ?2 AND id = ?3"))
                        .map_err(port_error)?;
                    let mut changed = 0;
                    // A repeated key finds its record already unparked and adds nothing.
                    for k in &keys {
                        changed += stmt
                            .execute(params![k.account.0, k.kind.as_str(), k.id])
                            .map_err(port_error)?;
                    }
                    changed
                }
            };
            tx.commit().map_err(port_error)?;
            Ok(changed as u64)
        })
        .await
    }

    async fn stats(&self) -> Result<NotificationStats, PortError> {
        self.with_conn(|conn| {
            let (pending, oldest, parked): (i64, Option<i64>, i64) = conn
                .query_row(
                    "SELECT count(*) FILTER (WHERE parked IS NULL), \
                     min(first_pending_at) FILTER (WHERE parked IS NULL), \
                     count(*) FILTER (WHERE parked IS NOT NULL) FROM notifications",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(port_error)?;
            Ok(NotificationStats {
                pending: u64_from_db(pending, "count")?,
                oldest_pending_at: oldest.map(ts_from_db).transpose()?,
                parked: u64_from_db(parked, "count")?,
            })
        })
        .await
    }

    async fn longest_silence(
        &self,
        since: Timestamp,
        now: Timestamp,
    ) -> Result<Duration, PortError> {
        let beats = self
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT at FROM heartbeats WHERE at BETWEEN ?1 AND ?2 ORDER BY at",
                    )
                    .map_err(port_error)?;
                let rows = stmt
                    .query_map([ts_to_db(since), ts_to_db(now)], |r| r.get::<_, i64>(0))
                    .map_err(port_error)?;
                let mut beats = Vec::new();
                for at in rows {
                    beats.push(ts_from_db(at.map_err(port_error)?)?);
                }
                Ok(beats)
            })
            .await?;
        // The SQL bounds are rounded down to microseconds; the exact window is kept here.
        let beats = beats.into_iter().filter(|at| (since..=now).contains(at));
        let points = std::iter::once(since)
            .chain(beats)
            .chain(std::iter::once(now));
        let mut longest = Duration::ZERO;
        let mut previous = since;
        for at in points {
            longest = longest.max((at - previous).to_std().unwrap_or_default());
            previous = at;
        }
        Ok(longest)
    }
}
