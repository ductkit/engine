//! SQLite implementations of the engine's datastore, lock and notification-store ports.

mod codec;
mod datastore;
mod error;
mod lock;
mod notify;
mod schema;

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ductkit_core::error::{PortError, PortErrorKind};
use ductkit_core::time::Clock;
use rusqlite::Connection;

use crate::error::port_error;
pub use crate::schema::SCHEMA_VERSION;

/// Tunables for a [`SqliteStore`].
#[derive(Debug, Clone)]
pub struct StoreOptions {
    /// How long a statement waits on another connection's lock before failing as busy.
    pub busy_timeout: Duration,
    /// How long receiver heartbeats are kept; each heartbeat deletes those older than
    /// this.
    ///
    /// `longest_silence` sees only the heartbeats still kept. Asked about a `since`
    /// further back than the retention, it can report a longer silence than really
    /// happened (a false silence over the pruned part of the window). That costs at most
    /// an unneeded backfill, so keep the retention above the longest window the engine
    /// asks about.
    pub heartbeat_retention: Duration,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            busy_timeout: Duration::from_secs(5),
            heartbeat_retention: Duration::from_secs(7 * 24 * 60 * 60),
        }
    }
}

/// A SQLite-backed store implementing the datastore, lock and notification-store ports.
///
/// # Operating it
///
/// - **One database file per pipeline.** The fencing bars that reject a stale leader's
///   writes (`Datastore::write` and the notification acks, defers, parks and unparks)
///   are kept per file, not per pipeline, so pipelines sharing a file would fence each
///   other.
/// - **One host, local disk.** File stores run in WAL mode, which needs every process
///   using the file on the same host and the file on a local filesystem, not a network
///   one (NFS, SMB): WAL coordinates through shared memory.
/// - **Two connections per file store.** The Lock (`acquire`, `renew`, `release`) has a
///   connection of its own, so a lease renewal never queues behind a long `pending`
///   look, a large datastore batch or a write waiting out `busy_timeout`; every other
///   port shares the main connection. The in-memory variant has one connection for all
///   ports, since a private `:memory:` database cannot be opened twice.
///
/// Cloning shares both connections.
#[derive(Clone)]
pub struct SqliteStore {
    /// The connection of every port but the Lock.
    conn: Arc<Mutex<Connection>>,
    /// The Lock's connection: its own for a file store, `conn` again in memory.
    lock_conn: Arc<Mutex<Connection>>,
    clock: Arc<dyn Clock>,
    options: StoreOptions,
    /// Fired after every publish through this store, to wake its long-polls.
    wake: Arc<tokio::sync::Notify>,
    /// Test hook: fail `Datastore::write` after this many ops.
    #[cfg(feature = "test-hooks")]
    fail_writes_after: Arc<Mutex<Option<usize>>>,
}

/// Opens a connection to `path` with the busy timeout and `synchronous = FULL`.
fn connect(path: &Path, options: &StoreOptions) -> Result<Connection, PortError> {
    let conn = Connection::open(path).map_err(port_error)?;
    configure(&conn, options)?;
    Ok(conn)
}

/// The settings every connection gets: the busy timeout, and `synchronous = FULL` so a
/// commit is durable once it returns (SQLite's compiled default, made explicit).
fn configure(conn: &Connection, options: &StoreOptions) -> Result<(), PortError> {
    conn.busy_timeout(options.busy_timeout)
        .map_err(port_error)?;
    conn.pragma_update(None, "synchronous", "FULL")
        .map_err(port_error)
}

/// Switches the database to WAL, failing permanently if SQLite keeps another mode.
fn enable_wal(conn: &Connection) -> Result<(), PortError> {
    let mode: String = conn
        .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
        .map_err(port_error)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(PortError::new(
            PortErrorKind::Other,
            format!("sqlite: could not switch to WAL, the journal mode is {mode}"),
        ));
    }
    Ok(())
}

impl SqliteStore {
    /// Opens the store file at `path`, creating it if missing: sets the busy timeout and
    /// `synchronous = FULL`, checks and migrates the schema to `SCHEMA_VERSION`, switches
    /// to WAL, then opens the Lock's own connection (see [`SqliteStore`]).
    ///
    /// `open` is synchronous and can block for up to `busy_timeout` while another
    /// process holds the write lock: call it at startup or from blocking context (for
    /// example `tokio::task::spawn_blocking`), not on an async worker.
    pub fn open(
        path: &Path,
        clock: Arc<dyn Clock>,
        options: StoreOptions,
    ) -> Result<Self, PortError> {
        let mut conn = connect(path, &options)?;
        // Check and migrate atomically first; WAL only for a file we accept.
        schema::migrate(&mut conn)?;
        enable_wal(&conn)?;
        let lock_conn = connect(path, &options)?;
        Ok(Self::new(
            Arc::new(Mutex::new(conn)),
            Arc::new(Mutex::new(lock_conn)),
            clock,
            options,
        ))
    }

    /// The ephemeral variant: a private in-memory database (no WAL), with one connection
    /// shared by every port including the Lock.
    pub fn open_in_memory(clock: Arc<dyn Clock>, options: StoreOptions) -> Result<Self, PortError> {
        let mut conn = Connection::open_in_memory().map_err(port_error)?;
        configure(&conn, &options)?;
        schema::migrate(&mut conn)?;
        let conn = Arc::new(Mutex::new(conn));
        Ok(Self::new(Arc::clone(&conn), conn, clock, options))
    }

    fn new(
        conn: Arc<Mutex<Connection>>,
        lock_conn: Arc<Mutex<Connection>>,
        clock: Arc<dyn Clock>,
        options: StoreOptions,
    ) -> Self {
        Self {
            conn,
            lock_conn,
            clock,
            options,
            wake: Arc::new(tokio::sync::Notify::new()),
            #[cfg(feature = "test-hooks")]
            fail_writes_after: Arc::new(Mutex::new(None)),
        }
    }

    /// Fault hook for tests: once set, `Datastore::write` applies `n` ops inside its
    /// transaction, then rolls back and fails with `Other`.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn fail_writes_after(&self, n: Option<usize>) {
        *self.fail_writes_after.lock().unwrap() = n;
    }

    /// Test hook: holds the main connection (the one every port but the Lock uses) for
    /// `d` from another thread, as a long `pending` look or a write waiting on another
    /// process would. Returns once the connection is held.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn hold_connection(&self, d: Duration) -> std::thread::JoinHandle<()> {
        let conn = Arc::clone(&self.conn);
        let (held, is_held) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _guard = conn.lock().unwrap_or_else(PoisonError::into_inner);
            held.send(()).unwrap();
            std::thread::sleep(d);
        });
        is_held.recv().unwrap();
        handle
    }

    /// Test hook: opens a write transaction on the main connection and panics inside it.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub async fn panic_in_transaction(&self) -> Result<(), PortError> {
        self.with_conn(|conn| {
            let _tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(port_error)?;
            panic!("injected panic inside a transaction");
        })
        .await
    }

    /// The `fail_writes_after` hook's setting; always `None` without the `test-hooks`
    /// feature.
    pub(crate) fn fail_writes_after_value(&self) -> Option<usize> {
        #[cfg(feature = "test-hooks")]
        {
            *self
                .fail_writes_after
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        }
        #[cfg(not(feature = "test-hooks"))]
        {
            None
        }
    }

    /// Test hook: `PRAGMA name` on each distinct connection of the store, the main one
    /// first.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn connection_pragma(&self, name: &str) -> Result<Vec<i64>, PortError> {
        let mut conns = vec![&self.conn];
        if !Arc::ptr_eq(&self.conn, &self.lock_conn) {
            conns.push(&self.lock_conn);
        }
        conns
            .into_iter()
            .map(|c| {
                c.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
                    .map_err(port_error)
            })
            .collect()
    }

    /// Runs `f` on the main connection in a blocking task. Every port method but the
    /// Lock's goes through this.
    pub(crate) async fn with_conn<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, PortError> + Send + 'static,
    ) -> Result<T, PortError> {
        run(Arc::clone(&self.conn), f).await
    }

    /// Runs `f` on the Lock's connection in a blocking task. `acquire`, `renew` and
    /// `release` go through this.
    pub(crate) async fn with_lock_conn<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, PortError> + Send + 'static,
    ) -> Result<T, PortError> {
        run(Arc::clone(&self.lock_conn), f).await
    }
}

async fn run<T: Send + 'static>(
    conn: Arc<Mutex<Connection>>,
    f: impl FnOnce(&mut Connection) -> Result<T, PortError> + Send + 'static,
) -> Result<T, PortError> {
    tokio::task::spawn_blocking(move || {
        // A panic inside `f` poisons the mutex, but unwinding has already dropped (and so
        // rolled back) any transaction it had open: the connection is fine to reuse.
        let mut guard = conn.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut guard)
    })
    .await
    .map_err(|e| PortError::new(PortErrorKind::Other, format!("store task failed: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_journal_mode_other_than_wal_is_refused() {
        // An in-memory database cannot use WAL; SQLite reports `memory` instead.
        let conn = Connection::open_in_memory().unwrap();
        let err = enable_wal(&conn).unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Other);
        assert!(err.message.contains("memory"), "{}", err.message);
    }
}
