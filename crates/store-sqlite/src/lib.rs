//! SQLite implementations of the engine's datastore, lock and notification-store ports.

#[allow(dead_code)] // consumed by the port implementations
mod codec;
mod error;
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
    /// How long receiver heartbeats are kept.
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
    #[allow(dead_code)] // used by the port implementations
    clock: Arc<dyn Clock>,
    #[allow(dead_code)] // used by the port implementations
    options: StoreOptions,
    #[allow(dead_code)] // used by the notification store
    wake: Arc<tokio::sync::Notify>,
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
        // Refuse a newer file before changing anything in it.
        let found = schema::user_version(&conn)?;
        if found > SCHEMA_VERSION {
            return Err(newer_schema(found));
        }
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(port_error)?;
        schema::migrate(&mut conn)?;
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
        }
    }

    /// Runs `f` on the connection in a blocking task. Every port method goes through this.
    #[allow(dead_code)] // used by the port implementations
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

fn newer_schema(found: i64) -> PortError {
    PortError::new(
        PortErrorKind::Other,
        format!(
            "database schema version {found} is newer than this build supports ({SCHEMA_VERSION})"
        ),
    )
}
