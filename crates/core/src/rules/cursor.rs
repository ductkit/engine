//! Event cursor advance and in-memory event dedupe.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::Duration;

use chrono::TimeDelta;

use crate::Timestamp;

/// The newest `created` that is at least `settle_age` old; never earlier than `current`.
pub fn advance_cursor(
    current: Option<Timestamp>,
    created: &[Timestamp],
    now: Timestamp,
    settle_age: Duration,
) -> Option<Timestamp> {
    let age = TimeDelta::from_std(settle_age).unwrap_or(TimeDelta::MAX);
    let newest_settled = created
        .iter()
        .copied()
        .filter(|c| now.signed_duration_since(*c) >= age)
        .max();
    current.max(newest_settled)
}

/// Event IDs already acted on, in memory only.
#[derive(Debug, Default)]
pub struct SeenEvents(HashMap<String, Timestamp>);

impl SeenEvents {
    /// Returns true if the event is new.
    pub fn insert(&mut self, event_id: &str, created: Timestamp) -> bool {
        match self.0.entry(event_id.to_owned()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(v) => {
                v.insert(created);
                true
            }
        }
    }

    /// Whether the event was inserted, without inserting it.
    pub fn contains(&self, event_id: &str) -> bool {
        self.0.contains_key(event_id)
    }

    /// Drops entries created before `older_than` (the cursor).
    pub fn prune(&mut self, older_than: Timestamp) {
        self.0.retain(|_, created| *created >= older_than);
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::testutil::t;

    #[test]
    fn the_cursor_stops_at_the_newest_settled_event() {
        let age = Duration::from_secs(10);
        assert_eq!(
            advance_cursor(None, &[t(80), t(89), t(95)], t(100), age),
            Some(t(89))
        );
        assert_eq!(
            advance_cursor(Some(t(85)), &[t(95)], t(100), age),
            Some(t(85))
        ); // nothing settled: stays
        assert_eq!(
            advance_cursor(Some(t(89)), &[t(80)], t(100), age),
            Some(t(89))
        ); // never backwards
        assert_eq!(advance_cursor(None, &[], t(100), age), None);
        assert_eq!(advance_cursor(None, &[t(90)], t(100), age), Some(t(90))); // exactly settle_age old counts
    }

    #[test]
    fn a_duplicate_insert_keeps_the_first_created() {
        let mut s = SeenEvents::default();
        assert!(s.insert("e", t(5)));
        assert!(!s.insert("e", t(9)));
        s.prune(t(6));
        assert!(s.is_empty());
    }

    #[test]
    fn seen_events_dedupe_and_prune() {
        let mut s = SeenEvents::default();
        assert!(!s.contains("evt_1"));
        assert!(s.insert("evt_1", t(1)));
        assert!(s.contains("evt_1"));
        assert!(!s.insert("evt_1", t(1)));
        assert!(s.insert("evt_2", t(5)));
        s.prune(t(3));
        assert_eq!(s.len(), 1);
        assert!(s.insert("evt_1", t(1)));
    }
}
