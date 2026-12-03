//! SQLite implementations of the engine's datastore, lock and notification-store ports.

mod codec;
mod datastore;
mod error;
mod lock;
mod notify;
mod schema;

use std::path::Path;
use std::sync::{Arc, Mutex};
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

/// A SQLite-backed store. Cloning shares the connection.
#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    clock: Arc<dyn Clock>,
    options: StoreOptions,
    /// Fired after every publish through this store, to wake its long-polls.
    wake: Arc<tokio::sync::Notify>,
    /// Test hook: fail `Datastore::write` after this many ops.
    fail_writes_after: Arc<Mutex<Option<usize>>>,
}

impl SqliteStore {
    /// Creates the file if missing, sets WAL and the busy timeout, migrates to `SCHEMA_VERSION`.
    pub fn open(
        path: &Path,
        clock: Arc<dyn Clock>,
        options: StoreOptions,
    ) -> Result<Self, PortError> {
        let mut conn = Connection::open(path).map_err(port_error)?;
        conn.busy_timeout(options.busy_timeout)
            .map_err(port_error)?;
        // Check and migrate atomically first; WAL only for a file we accept.
        schema::migrate(&mut conn)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(port_error)?;
        Ok(Self::new(conn, clock, options))
    }

    /// The ephemeral variant: a private in-memory database (no WAL).
    pub fn open_in_memory(clock: Arc<dyn Clock>, options: StoreOptions) -> Result<Self, PortError> {
        let mut conn = Connection::open_in_memory().map_err(port_error)?;
        conn.busy_timeout(options.busy_timeout)
            .map_err(port_error)?;
        schema::migrate(&mut conn)?;
        Ok(Self::new(conn, clock, options))
    }

    fn new(conn: Connection, clock: Arc<dyn Clock>, options: StoreOptions) -> Self {
        Self {
            conn: Arc::new(Mutex::new(conn)),
            clock,
            options,
            wake: Arc::new(tokio::sync::Notify::new()),
            fail_writes_after: Arc::new(Mutex::new(None)),
        }
    }

    /// Fault hook for tests: once set, `Datastore::write` applies `n` ops inside its
    /// transaction, then rolls back and fails with `Other`.
    #[doc(hidden)]
    pub fn fail_writes_after(&self, n: Option<usize>) {
        *self.fail_writes_after.lock().unwrap() = n;
    }

    pub(crate) fn fail_writes_after_value(&self) -> Option<usize> {
        *self.fail_writes_after.lock().unwrap()
    }

    /// Runs `f` on the connection in a blocking task. Every port method goes through this.
    pub(crate) async fn with_conn<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, PortError> + Send + 'static,
    ) -> Result<T, PortError> {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|_| PortError::new(PortErrorKind::Other, "sqlite connection poisoned"))?;
            f(&mut guard)
        })
        .await
        .map_err(|e| PortError::new(PortErrorKind::Other, format!("store task failed: {e}")))?
    }
}
