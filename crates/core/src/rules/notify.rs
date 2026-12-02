//! Notification merge and acknowledgement. Every notification store uses
//! these so they agree.

use serde::{Deserialize, Serialize};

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
