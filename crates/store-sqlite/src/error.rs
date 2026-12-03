//! Mapping from SQLite errors to port errors.

use ductkit_core::error::{PortError, PortErrorKind};
use rusqlite::ErrorCode;

/// Busy, locked and I/O errors are transient (`Unavailable`); everything else
/// (corruption, constraints, schema, decoding) is permanent (`Other`).
pub(crate) fn port_error(e: rusqlite::Error) -> PortError {
    let kind = match &e {
        rusqlite::Error::SqliteFailure(f, _)
            if matches!(
                f.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked | ErrorCode::SystemIoFailure
            ) =>
        {
            PortErrorKind::Unavailable
        }
        _ => PortErrorKind::Other,
    };
    PortError::new(kind, format!("sqlite: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::ffi;

    fn mapped(code: i32) -> PortErrorKind {
        port_error(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None)).kind
    }

    #[test]
    fn busy_and_locked_are_unavailable() {
        assert_eq!(mapped(ffi::SQLITE_BUSY), PortErrorKind::Unavailable);
        assert_eq!(mapped(ffi::SQLITE_LOCKED), PortErrorKind::Unavailable);
    }

    #[test]
    fn io_errors_are_unavailable() {
        assert_eq!(mapped(ffi::SQLITE_IOERR), PortErrorKind::Unavailable);
    }

    #[test]
    fn constraint_and_corrupt_are_other() {
        assert_eq!(mapped(ffi::SQLITE_CONSTRAINT), PortErrorKind::Other);
        assert_eq!(mapped(ffi::SQLITE_CORRUPT), PortErrorKind::Other);
    }
}
