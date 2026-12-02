//! Lease timing: when the holder of a lease may write.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};

use crate::Timestamp;

fn delta(d: Duration) -> TimeDelta {
    TimeDelta::from_std(d).unwrap_or(TimeDelta::MAX)
}

/// The last moment (exclusive) the holder may write: `expires_at - margin`.
pub fn write_deadline(expires_at: Timestamp, margin: Duration) -> Timestamp {
    expires_at
        .checked_sub_signed(delta(margin))
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// Whether the holder may still work: `now < write_deadline`.
pub fn may_work(now: Timestamp, expires_at: Timestamp, margin: Duration) -> bool {
    now < write_deadline(expires_at, margin)
}

/// When a new holder may first write. After an unclean release the previous
/// holder may still be writing, so wait out the margin.
pub fn first_write_not_before(
    acquired_at: Timestamp,
    margin: Duration,
    previous_released_cleanly: bool,
) -> Timestamp {
    if previous_released_cleanly {
        acquired_at
    } else {
        acquired_at
            .checked_add_signed(delta(margin))
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
    }
}

/// Whether two clocks agree to within half the margin.
pub fn skew_ok(engine_now: Timestamp, target_now: Timestamp, margin: Duration) -> bool {
    engine_now.signed_duration_since(target_now).abs() <= delta(margin) / 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::testutil::t;

    #[test]
    fn lease_deadline_and_standoff() {
        let m = Duration::from_secs(5);
        assert_eq!(write_deadline(t(30), m), t(25));
        assert!(may_work(t(24), t(30), m));
        assert!(!may_work(t(25), t(30), m));
        assert_eq!(first_write_not_before(t(100), m, false), t(105));
        assert_eq!(first_write_not_before(t(100), m, true), t(100));
    }

    #[test]
    fn skew_is_allowed_up_to_half_the_margin_either_way() {
        let m = Duration::from_secs(4);
        assert!(skew_ok(t(100), t(102), m));
        assert!(skew_ok(t(102), t(100), m));
        assert!(!skew_ok(t(100), t(103), m));
        assert!(!skew_ok(t(103), t(100), m));
    }
}
