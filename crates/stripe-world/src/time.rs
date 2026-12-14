//! Simulated time. World time never reads the real clock.

use std::time::Duration;

use chrono::DateTime;

/// A point in simulated time: milliseconds since the Unix epoch.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct SimTime(pub i64);

impl SimTime {
    /// Unix seconds, rounded down (Stripe `created` values).
    pub fn unix_seconds(self) -> i64 {
        self.0.div_euclid(1000)
    }

    /// This time plus `d`, saturating instead of overflowing.
    pub fn plus(self, d: Duration) -> SimTime {
        let ms = i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
        SimTime(self.0.saturating_add(ms))
    }

    /// This time minus `d`, saturating instead of overflowing.
    pub fn minus(self, d: Duration) -> SimTime {
        let ms = i64::try_from(d.as_millis()).unwrap_or(i64::MAX);
        SimTime(self.0.saturating_sub(ms))
    }

    /// RFC 3339 in UTC with millisecond precision, e.g. `2026-01-01T00:00:00.123Z`.
    pub fn rfc3339_millis(self) -> String {
        DateTime::from_timestamp_millis(self.0)
            .expect("SimTime out of chrono range")
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    }
}

/// The wait from `now` until `t`; none if `t` has passed.
pub(crate) fn until(now: SimTime, t: SimTime) -> Duration {
    Duration::from_millis(u64::try_from(t.0.saturating_sub(now.0)).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    #[test]
    fn until_waits_for_the_future_only() {
        assert_eq!(until(SimTime(10), SimTime(25)), Duration::from_millis(15));
        assert_eq!(until(SimTime(25), SimTime(10)), Duration::ZERO);
        assert_eq!(until(SimTime(10), SimTime(10)), Duration::ZERO);
    }

    #[test]
    fn rfc3339_has_millis() {
        assert_eq!(
            SimTime(1_767_225_600_123).rfc3339_millis(),
            "2026-01-01T00:00:00.123Z"
        );
    }

    #[test]
    fn unix_seconds_floors_and_plus_adds() {
        assert_eq!(SimTime(-1).unix_seconds(), -1);
        assert_eq!(SimTime(1999).unix_seconds(), 1);
        assert_eq!(SimTime(10).plus(Duration::from_millis(5)), SimTime(15));
        assert_eq!(SimTime(10).minus(Duration::from_millis(15)), SimTime(-5));
        assert_eq!(
            SimTime(i64::MIN).minus(Duration::from_secs(1)),
            SimTime(i64::MIN)
        );
        assert_eq!(
            SimTime(i64::MAX).plus(Duration::from_secs(1)),
            SimTime(i64::MAX)
        );
    }
}
