//! Encodings between engine values and SQLite INTEGER columns.

use ductkit_core::error::{PortError, PortErrorKind};
use ductkit_core::time::Timestamp;

/// Microseconds since the Unix epoch.
#[allow(dead_code)] // used by the notification store
pub(crate) fn ts_to_db(t: Timestamp) -> i64 {
    t.timestamp_micros()
}

#[allow(dead_code)] // used by the notification store
pub(crate) fn ts_from_db(micros: i64) -> Result<Timestamp, PortError> {
    Timestamp::from_timestamp_micros(micros).ok_or_else(|| {
        PortError::new(
            PortErrorKind::Other,
            format!("stored timestamp {micros} is out of range"),
        )
    })
}

pub(crate) fn u64_to_db(v: u64, what: &str) -> Result<i64, PortError> {
    i64::try_from(v).map_err(|_| {
        PortError::new(
            PortErrorKind::Other,
            format!("{what} {v} is beyond the storable maximum {}", i64::MAX),
        )
    })
}

pub(crate) fn u64_from_db(v: i64, what: &str) -> Result<u64, PortError> {
    u64::try_from(v).map_err(|_| {
        PortError::new(
            PortErrorKind::Other,
            format!("stored {what} {v} is negative"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_round_trip_with_microseconds() {
        let t = Timestamp::from_timestamp_micros(1_700_000_000_123_456).unwrap();
        assert_eq!(ts_from_db(ts_to_db(t)).unwrap(), t);
    }

    #[test]
    fn u64_beyond_i64_is_other_and_names_the_field() {
        let e = u64_to_db(u64::MAX, "seq").unwrap_err();
        assert_eq!(e.kind, PortErrorKind::Other);
        assert!(e.message.contains("seq"));
    }

    #[test]
    fn a_negative_stored_u64_is_other() {
        let e = u64_from_db(-1, "token").unwrap_err();
        assert_eq!(e.kind, PortErrorKind::Other);
        assert!(e.message.contains("token"));
    }

    #[test]
    fn u64_round_trips() {
        assert_eq!(u64_from_db(u64_to_db(7, "x").unwrap(), "x").unwrap(), 7);
    }
}
