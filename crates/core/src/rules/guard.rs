//! Write guard: decides whether a fetched object may overwrite a stored row.

use crate::Timestamp;

/// The stored row, as far as the guard cares.
pub struct ExistingRow<'a> {
    pub fetched_at: Timestamp,
    pub deleted: bool,
    pub snapshot: &'a serde_json::Value,
}

/// What to do with a fetched object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertDecision {
    Insert,
    Update,
    /// The snapshot is unchanged. The target still rewrites every mapped column from the
    /// op (a mapping change may have added or re-pathed columns), and sets `fetched_at`
    /// and the generation; it leaves the snapshot and changed-at alone. The outcome is
    /// `Unchanged`.
    TouchOnly,
    SkipOlder,
    SkipDeleted,
}

/// First match wins; see the design rules 3 and 4.
pub fn decide_upsert(
    existing: Option<ExistingRow<'_>>,
    fetched_at: Timestamp,
    snapshot: &serde_json::Value,
    revive: bool,
) -> UpsertDecision {
    match existing {
        None => UpsertDecision::Insert,
        Some(row) if row.deleted && !revive => UpsertDecision::SkipDeleted,
        Some(row) if fetched_at <= row.fetched_at => UpsertDecision::SkipOlder,
        Some(row) if row.deleted => UpsertDecision::Update,
        Some(row) if row.snapshot == snapshot => UpsertDecision::TouchOnly,
        Some(_) => UpsertDecision::Update,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::rules::testutil::t;

    fn row(snapshot: &Value, fetched_at: i64, deleted: bool) -> Option<ExistingRow<'_>> {
        Some(ExistingRow {
            fetched_at: t(fetched_at),
            deleted,
            snapshot,
        })
    }

    #[test]
    fn no_row_inserts() {
        assert_eq!(
            decide_upsert(None, t(1), &json!({"a": 1}), false),
            UpsertDecision::Insert
        );
    }

    #[test]
    fn a_deleted_row_is_skipped_without_revive() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 0, true), t(9), &json!({"a": 2}), false),
            UpsertDecision::SkipDeleted
        );
    }

    #[test]
    fn a_tie_is_older() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 5, false), t(5), &json!({"a": 2}), false),
            UpsertDecision::SkipOlder
        );
    }

    #[test]
    fn an_older_fetch_is_skipped_even_when_reviving_a_deleted_row() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 5, true), t(4), &json!({"a": 2}), true),
            UpsertDecision::SkipOlder
        );
    }

    #[test]
    fn a_newer_fetch_revives_a_deleted_row() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 5, true), t(6), &json!({"a": 1}), true),
            UpsertDecision::Update
        );
    }

    #[test]
    fn a_stale_or_tied_identical_fetch_is_older_not_a_touch() {
        let s = json!({"a": 1});
        for fetched_at in [5, 4] {
            assert_eq!(
                decide_upsert(row(&s, 5, false), t(fetched_at), &json!({"a": 1}), false),
                UpsertDecision::SkipOlder
            );
        }
    }

    #[test]
    fn a_deleted_row_is_skipped_as_deleted_even_for_an_older_fetch() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 5, true), t(4), &json!({"a": 2}), false),
            UpsertDecision::SkipDeleted
        );
    }

    #[test]
    fn an_equal_snapshot_only_touches() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 5, false), t(6), &json!({"a": 1}), false),
            UpsertDecision::TouchOnly
        );
    }

    #[test]
    fn a_different_snapshot_updates() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 5, false), t(6), &json!({"a": 2}), false),
            UpsertDecision::Update
        );
    }

    #[test]
    fn key_order_is_not_a_change_but_number_form_is() {
        let a: Value = serde_json::from_str(r#"{"a":1,"b":{"x":1,"y":2}}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"b":{"y":2,"x":1},"a":1}"#).unwrap();
        let c: Value = serde_json::from_str(r#"{"a":1.0,"b":{"x":1,"y":2}}"#).unwrap();
        let row = |s| {
            Some(ExistingRow {
                fetched_at: t(0),
                deleted: false,
                snapshot: s,
            })
        };
        assert_eq!(
            decide_upsert(row(&a), t(1), &b, false),
            UpsertDecision::TouchOnly
        );
        assert_eq!(
            decide_upsert(row(&a), t(1), &c, false),
            UpsertDecision::Update
        );
    }
}
