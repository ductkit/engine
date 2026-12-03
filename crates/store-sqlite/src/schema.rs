//! Schema versioning and the v1 migration.

use ductkit_core::error::{PortError, PortErrorKind};
use rusqlite::{Connection, TransactionBehavior};

use crate::error::port_error;

pub const SCHEMA_VERSION: i64 = 1;

const V1: &str = "
CREATE TABLE meta (
    name TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);
CREATE TABLE kv (
    key BLOB PRIMARY KEY,
    value BLOB NOT NULL
) WITHOUT ROWID;
CREATE TABLE leases (
    pipeline TEXT PRIMARY KEY,
    holder TEXT,
    token INTEGER,
    acquired_at INTEGER,
    expires_at INTEGER,
    released INTEGER
);
CREATE TABLE notifications (
    account TEXT,
    kind TEXT,
    id TEXT,
    seq INTEGER,
    first_pending_at INTEGER,
    last_observed_at INTEGER,
    delete_seen INTEGER,
    recheck INTEGER,
    attempts INTEGER,
    deferred_until INTEGER NULL,
    parked TEXT NULL,
    last_error TEXT NULL,
    PRIMARY KEY (account, kind, id)
);
CREATE INDEX notifications_pending ON notifications (parked, first_pending_at, seq);
CREATE TABLE heartbeats (
    receiver TEXT,
    at INTEGER
);
CREATE INDEX heartbeats_at ON heartbeats (at);
";

pub(crate) fn user_version(conn: &Connection) -> Result<i64, PortError> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(port_error)
}

/// Brings the database to `SCHEMA_VERSION`. The version check and the migration run in one
/// write transaction, so concurrent opens serialise and a newer file is refused untouched.
pub(crate) fn migrate(conn: &mut Connection) -> Result<(), PortError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(port_error)?;
    let found = user_version(&tx)?;
    if found > SCHEMA_VERSION {
        return Err(PortError::new(
            PortErrorKind::Other,
            format!(
                "database schema version {found} is newer than this build supports ({SCHEMA_VERSION})"
            ),
        ));
    }
    if found < SCHEMA_VERSION {
        tx.execute_batch(V1).map_err(port_error)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(port_error)?;
    }
    tx.commit().map_err(port_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_creates_the_tables_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        for t in ["meta", "kv", "leases", "notifications", "heartbeats"] {
            let n: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [t],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "{t}");
        }
    }
}
