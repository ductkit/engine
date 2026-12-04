//! Receiver silence (design 9.2, D10): with webhooks the only event source, a receiver
//! that stays quiet for longer than the threshold may have missed events, so every
//! listed type is backfilled. The check reads the heartbeat history at most once per
//! `SILENCE_CHECK_EVERY` and stores the time of the last detection.

use std::time::Duration;

use chrono::TimeDelta;

use crate::state::passes::SilenceRecord;
use crate::time::Timestamp;

/// How often the heartbeat history is read.
pub const SILENCE_CHECK_EVERY: Duration = Duration::from_secs(60);

/// The record to store after a check at `now`, given the stored one and the longest
/// silence in `since(..)..=now`. `None`: no change.
pub fn after_check(
    stored: Option<&SilenceRecord>,
    now: Timestamp,
    longest: Duration,
    threshold: Duration,
) -> Option<SilenceRecord> {
    match stored {
        None => Some(SilenceRecord {
            watch_from: now,
            detected_at: None,
        }),
        Some(stored) if longest > threshold => Some(SilenceRecord {
            watch_from: stored.watch_from,
            detected_at: Some(now),
        }),
        Some(_) => None,
    }
}

/// Where the check's window starts: the later of the last detection (or `watch_from`)
/// and `now - 2 * threshold`.
pub fn since(stored: &SilenceRecord, now: Timestamp, threshold: Duration) -> Timestamp {
    let from = stored.detected_at.unwrap_or(stored.watch_from);
    let reach = TimeDelta::from_std(threshold.saturating_mul(2)).unwrap_or(TimeDelta::MAX);
    let earliest = now.checked_sub_signed(reach).unwrap_or(Timestamp::MIN_UTC);
    from.max(earliest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::testutil::t;

    const HOUR: u64 = 3600;
    const THRESHOLD: Duration = Duration::from_secs(60 * HOUR);

    fn watching(detected_at: Option<Timestamp>) -> SilenceRecord {
        SilenceRecord {
            watch_from: t(0),
            detected_at,
        }
    }

    #[test]
    fn a_silence_past_the_threshold_is_detected() {
        let stored = watching(None);
        let longest = THRESHOLD + Duration::from_secs(1);
        assert_eq!(
            after_check(Some(&stored), t(500), longest, THRESHOLD),
            Some(SilenceRecord {
                watch_from: t(0),
                detected_at: Some(t(500)),
            })
        );
    }

    #[test]
    fn a_shorter_silence_changes_nothing() {
        let stored = watching(Some(t(100)));
        assert_eq!(
            after_check(Some(&stored), t(500), THRESHOLD, THRESHOLD),
            None
        );
    }

    #[test]
    fn no_record_yet_starts_watching() {
        assert_eq!(
            after_check(None, t(500), Duration::ZERO, THRESHOLD),
            Some(SilenceRecord {
                watch_from: t(500),
                detected_at: None,
            })
        );
    }

    #[test]
    fn the_window_starts_at_the_last_detection() {
        let stored = watching(Some(t(100)));
        let now = t(100 + 10 * HOUR as i64);
        assert_eq!(since(&stored, now, THRESHOLD), t(100));
    }

    #[test]
    fn the_window_is_at_most_two_thresholds_long() {
        let stored = watching(Some(t(100)));
        let now = t(1000 * HOUR as i64);
        assert_eq!(since(&stored, now, THRESHOLD), t(880 * HOUR as i64));
    }
}
