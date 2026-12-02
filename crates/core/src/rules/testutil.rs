//! Shared helpers for the rule tests.

use chrono::TimeZone;

use crate::Timestamp;

/// A timestamp `seconds` after a fixed epoch.
pub fn t(seconds: i64) -> Timestamp {
    chrono::Utc
        .timestamp_opt(1_700_000_000 + seconds, 0)
        .unwrap()
}
