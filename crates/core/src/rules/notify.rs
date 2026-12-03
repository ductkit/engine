//! Notification merge and acknowledgement. Every notification store uses
//! these so they agree.

use serde::{Deserialize, Serialize};

use crate::ports::notify::{DeferItem, DeferReason, ParkItem};
use crate::{EntityKey, Seq, Timestamp};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingRecord {
    pub key: EntityKey,
    pub seq: Seq,
    pub first_pending_at: Timestamp,
    pub last_observed_at: Timestamp,
    pub delete_seen: bool,
    pub recheck: bool,
    pub attempts: u32,
    pub deferred_until: Option<Timestamp>,
    /// The error, when parked.
    pub parked: Option<String>,
    /// The error of the last failed attempt (a deferral with an error, or a park).
    pub last_error: Option<String>,
}

pub struct Incoming<'a> {
    pub key: &'a EntityKey,
    pub observed_at: Timestamp,
    pub delete_seen: bool,
}

/// Folds a notification into the pending record for its key. A new notification
/// unparks the record and clears an error deferral, but keeps a recheck deferral: it
/// must not shorten the provisional-delete delay.
pub fn merge(existing: Option<PendingRecord>, incoming: &Incoming<'_>, seq: Seq) -> PendingRecord {
    match existing {
        None => PendingRecord {
            key: incoming.key.clone(),
            seq,
            first_pending_at: incoming.observed_at,
            last_observed_at: incoming.observed_at,
            delete_seen: incoming.delete_seen,
            recheck: false,
            attempts: 0,
            deferred_until: None,
            parked: None,
            last_error: None,
        },
        Some(r) => PendingRecord {
            seq,
            last_observed_at: r.last_observed_at.max(incoming.observed_at),
            delete_seen: r.delete_seen || incoming.delete_seen,
            deferred_until: if r.recheck { r.deferred_until } else { None },
            parked: None,
            ..r
        },
    }
}

#[derive(Debug, PartialEq)]
pub enum AckOutcome {
    Cleared,
    StillPending(PendingRecord),
}

/// Acknowledges processing up to `acked`; anything newer stays pending.
pub fn ack(existing: PendingRecord, acked: Seq) -> AckOutcome {
    if acked >= existing.seq {
        return AckOutcome::Cleared;
    }
    AckOutcome::StillPending(PendingRecord {
        first_pending_at: existing.last_observed_at,
        attempts: 0,
        deferred_until: None,
        recheck: false,
        last_error: None,
        ..existing
    })
}

/// Whether the record is ready to be worked on.
pub fn is_due(record: &PendingRecord, first_pending_before: Timestamp, now: Timestamp) -> bool {
    record.parked.is_none()
        && record.first_pending_at <= first_pending_before
        && record.deferred_until.is_none_or(|d| d <= now)
}

/// Applies a deferral to the record of its key, unless a newer notification arrived
/// since the engine read the record (the stored `seq` is above `item.seq`): then the
/// record is returned as it is.
pub fn apply_defer(record: PendingRecord, item: &DeferItem) -> PendingRecord {
    if record.seq > item.seq {
        return record;
    }
    match &item.reason {
        DeferReason::Error(error) => PendingRecord {
            deferred_until: Some(item.until),
            attempts: record.attempts.saturating_add(1),
            last_error: Some(error.clone()),
            ..record
        },
        DeferReason::Recheck => PendingRecord {
            deferred_until: Some(item.until),
            recheck: true,
            ..record
        },
    }
}

/// Parks the record of its key, under the same condition as `apply_defer`.
pub fn apply_park(record: PendingRecord, item: &ParkItem) -> PendingRecord {
    if record.seq > item.seq {
        return record;
    }
    PendingRecord {
        parked: Some(item.error.clone()),
        last_error: Some(item.error.clone()),
        ..record
    }
}

/// When the record becomes due under a query with these bounds: the later of
/// `first_pending_at + (now - first_pending_before)` and `deferred_until` (when set).
/// `None` for a parked record, which never becomes due.
pub fn becomes_due_at(
    record: &PendingRecord,
    first_pending_before: Timestamp,
    now: Timestamp,
) -> Option<Timestamp> {
    if record.parked.is_some() {
        return None;
    }
    let of_age = record
        .first_pending_at
        .checked_add_signed(now - first_pending_before)
        .unwrap_or(Timestamp::MAX_UTC);
    Some(record.deferred_until.map_or(of_age, |d| d.max(of_age)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::testutil::{key, t};

    #[test]
    fn a_second_notification_during_processing_forces_another_pass() {
        let k = key("cus_1");
        let r1 = merge(
            None,
            &Incoming {
                key: &k,
                observed_at: t(1),
                delete_seen: false,
            },
            Seq(7),
        );
        let r2 = merge(
            Some(r1.clone()),
            &Incoming {
                key: &k,
                observed_at: t(2),
                delete_seen: true,
            },
            Seq(9),
        );
        assert_eq!(
            (
                r2.seq,
                r2.first_pending_at,
                r2.last_observed_at,
                r2.delete_seen
            ),
            (Seq(9), t(1), t(2), true)
        );
        let AckOutcome::StillPending(r3) = ack(r2.clone(), Seq(7)) else {
            panic!("must stay pending")
        };
        assert_eq!(
            (r3.seq, r3.first_pending_at, r3.attempts, r3.delete_seen),
            (Seq(9), t(2), 0, true)
        );
        assert!(matches!(ack(r2, Seq(9)), AckOutcome::Cleared));
        assert!(matches!(ack(r1, Seq(99)), AckOutcome::Cleared));
    }

    #[test]
    fn an_out_of_order_observation_does_not_move_time_back() {
        let k = key("cus_1");
        let r = merge(
            Some(merge(
                None,
                &Incoming {
                    key: &k,
                    observed_at: t(5),
                    delete_seen: false,
                },
                Seq(1),
            )),
            &Incoming {
                key: &k,
                observed_at: t(3),
                delete_seen: false,
            },
            Seq(2),
        );
        assert_eq!(r.last_observed_at, t(5));
    }

    #[test]
    fn a_new_notification_unparks_and_undefers() {
        let k = key("cus_1");
        let mut r = merge(
            None,
            &Incoming {
                key: &k,
                observed_at: t(1),
                delete_seen: false,
            },
            Seq(1),
        );
        r.parked = Some("boom".into());
        r.deferred_until = Some(t(50));
        r.attempts = 4;
        assert!(!is_due(&r, t(10), t(10)));
        let r = merge(
            Some(r),
            &Incoming {
                key: &k,
                observed_at: t(2),
                delete_seen: false,
            },
            Seq(2),
        );
        assert_eq!(
            (r.parked.clone(), r.deferred_until, r.attempts),
            (None, None, 4)
        );
        assert!(is_due(&r, t(1), t(10)));
        assert!(!is_due(&r, t(0), t(10)));
    }

    fn incoming(k: &EntityKey, observed_at: i64) -> Incoming<'_> {
        Incoming {
            key: k,
            observed_at: t(observed_at),
            delete_seen: false,
        }
    }

    #[test]
    fn a_new_notification_keeps_the_recheck_delay() {
        let k = key("cus_1");
        let mut r = merge(None, &incoming(&k, 1), Seq(1));
        r.recheck = true;
        r.deferred_until = Some(t(50));
        let r = merge(Some(r), &incoming(&k, 2), Seq(2));
        assert_eq!(
            (r.deferred_until, r.recheck, r.seq),
            (Some(t(50)), true, Seq(2))
        );
        assert!(!is_due(&r, t(10), t(49)));
        assert!(is_due(&r, t(10), t(50)));
    }

    #[test]
    fn a_new_notification_clears_an_error_deferral() {
        let k = key("cus_1");
        let mut r = merge(None, &incoming(&k, 1), Seq(1));
        r.deferred_until = Some(t(50));
        r.attempts = 2;
        let r = merge(Some(r), &incoming(&k, 2), Seq(2));
        assert_eq!((r.deferred_until, r.recheck), (None, false));
    }

    fn pending(k: &EntityKey, seq: u64) -> PendingRecord {
        merge(None, &incoming(k, 1), Seq(seq))
    }

    fn defer_item(k: &EntityKey, seq: u64, until: i64, reason: DeferReason) -> DeferItem {
        DeferItem {
            key: k.clone(),
            seq: Seq(seq),
            until: t(until),
            reason,
        }
    }

    #[test]
    fn a_deferral_with_an_error_counts_an_attempt_and_records_the_error() {
        let k = key("cus_1");
        let r = apply_defer(
            pending(&k, 5),
            &defer_item(&k, 5, 50, DeferReason::Error("boom".into())),
        );
        assert_eq!(
            (
                r.deferred_until,
                r.attempts,
                r.last_error.as_deref(),
                r.recheck
            ),
            (Some(t(50)), 1, Some("boom"), false)
        );
    }

    #[test]
    fn a_recheck_deferral_is_not_an_attempt() {
        let k = key("cus_1");
        let mut r = pending(&k, 5);
        r.last_error = Some("old".into());
        let r = apply_defer(r, &defer_item(&k, 9, 50, DeferReason::Recheck));
        assert_eq!(
            (
                r.deferred_until,
                r.attempts,
                r.recheck,
                r.last_error.as_deref()
            ),
            (Some(t(50)), 0, true, Some("old"))
        );
    }

    #[test]
    fn a_deferral_from_an_older_sequence_does_nothing() {
        let k = key("cus_1");
        let r = pending(&k, 5);
        for reason in [DeferReason::Error("boom".into()), DeferReason::Recheck] {
            assert_eq!(apply_defer(r.clone(), &defer_item(&k, 4, 50, reason)), r);
        }
    }

    #[test]
    fn a_park_records_the_error_unless_a_newer_notification_arrived() {
        let k = key("cus_1");
        let item = |seq| ParkItem {
            key: k.clone(),
            seq: Seq(seq),
            error: "boom".into(),
        };
        let r = pending(&k, 5);
        assert_eq!(apply_park(r.clone(), &item(4)), r);
        for seq in [5, 6] {
            let parked = apply_park(r.clone(), &item(seq));
            assert_eq!(
                (parked.parked.as_deref(), parked.last_error.as_deref()),
                (Some("boom"), Some("boom"))
            );
        }
    }

    #[test]
    fn a_record_becomes_due_when_old_enough_and_no_longer_deferred() {
        let k = key("cus_1");
        let mut r = merge(None, &incoming(&k, 100), Seq(1));
        // A refetch wait of 30 seconds: due at 130.
        assert_eq!(becomes_due_at(&r, t(70), t(100)), Some(t(130)));
        r.deferred_until = Some(t(120));
        assert_eq!(becomes_due_at(&r, t(70), t(100)), Some(t(130)));
        r.deferred_until = Some(t(150));
        assert_eq!(becomes_due_at(&r, t(70), t(100)), Some(t(150)));
        r.parked = Some("boom".into());
        assert_eq!(becomes_due_at(&r, t(70), t(100)), None);
    }

    #[test]
    fn becomes_due_at_does_not_overflow() {
        let k = key("cus_1");
        let mut r = merge(None, &incoming(&k, 1), Seq(1));
        r.first_pending_at = Timestamp::MAX_UTC - chrono::TimeDelta::seconds(1);
        let day = t(86_400);
        assert_eq!(becomes_due_at(&r, t(0), day), Some(Timestamp::MAX_UTC));
    }

    #[test]
    fn last_error_starts_empty_survives_a_merge_and_is_reset_by_a_partial_ack() {
        let k = key("cus_1");
        let r = merge(None, &incoming(&k, 1), Seq(1));
        assert_eq!(r.last_error, None);
        let mut r = r;
        r.last_error = Some("boom".into());
        r.recheck = true;
        r.deferred_until = Some(t(50));
        r.attempts = 3;
        let r = merge(Some(r), &incoming(&k, 2), Seq(2));
        assert_eq!(r.last_error.as_deref(), Some("boom"));
        let AckOutcome::StillPending(r) = ack(r, Seq(1)) else {
            panic!("must stay pending")
        };
        assert_eq!(
            (r.last_error, r.recheck, r.deferred_until, r.attempts),
            (None, false, None, 0)
        );
    }
}
