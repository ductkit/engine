//! Write guard: decides whether a fetched object may overwrite a stored row.

use crate::Timestamp;
use crate::rules::delete::DeleteMark;

/// The stored row, as far as the guard cares.
pub struct ExistingRow<'a> {
    pub fetched_at: Timestamp,
    /// `None` for a live row.
    pub deleted: Option<DeleteMark>,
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

/// First match wins; see the design rules 3 and 4. A confirmed delete is final; a
/// provisional one is restored by a sighting newer than the row (rule 3), since its
/// mark moved the row's `fetched_at` up to the evidence's. An `Insert` or `Update`
/// clears `deleted_at` and sets `delete_confirmed` false.
pub fn decide_upsert(
    existing: Option<ExistingRow<'_>>,
    fetched_at: Timestamp,
    snapshot: &serde_json::Value,
) -> UpsertDecision {
    match existing {
        None => UpsertDecision::Insert,
        Some(row) if row.deleted == Some(DeleteMark::Confirmed) => UpsertDecision::SkipDeleted,
        Some(row) if fetched_at <= row.fetched_at => UpsertDecision::SkipOlder,
        Some(row) if row.deleted == Some(DeleteMark::Provisional) => UpsertDecision::Update,
        Some(row) if row.snapshot == snapshot => UpsertDecision::TouchOnly,
        Some(_) => UpsertDecision::Update,
    }
}

/// What a delete mark does to the row it finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkDecision {
    /// No row: insert a stub, its key and reserved columns with every mapped column
    /// null and the snapshot JSON `null`. Outcome `Deleted`.
    InsertStub,
    /// A live row: set `deleted_at` and the marker. Outcome `Deleted`.
    Mark,
    /// A provisionally deleted row and a confirmed mark: set the marker, keep
    /// `deleted_at`. Outcome `Deleted`.
    Confirm,
    /// Anything else: leave `deleted_at` and the marker alone. Outcome `Unchanged`.
    Touch,
}

/// `existing`: `None` for no row, `Some(mark)` for a row and its mark. Whatever the
/// decision, the row's `fetched_at` only moves forwards and the generation is set.
pub fn decide_mark(existing: Option<Option<DeleteMark>>, confirmed: bool) -> MarkDecision {
    match existing {
        None => MarkDecision::InsertStub,
        Some(None) => MarkDecision::Mark,
        Some(Some(DeleteMark::Provisional)) if confirmed => MarkDecision::Confirm,
        Some(Some(_)) => MarkDecision::Touch,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::rules::testutil::t;

    fn row(
        snapshot: &Value,
        fetched_at: i64,
        deleted: Option<DeleteMark>,
    ) -> Option<ExistingRow<'_>> {
        Some(ExistingRow {
            fetched_at: t(fetched_at),
            deleted,
            snapshot,
        })
    }

    #[test]
    fn no_row_inserts() {
        assert_eq!(
            decide_upsert(None, t(1), &json!({"a": 1})),
            UpsertDecision::Insert
        );
    }

    #[test]
    fn a_confirmed_delete_blocks_every_sighting() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(
                row(&s, 0, Some(DeleteMark::Confirmed)),
                t(9),
                &json!({"a": 2})
            ),
            UpsertDecision::SkipDeleted
        );
    }

    #[test]
    fn a_provisional_delete_is_restored_only_by_a_newer_sighting() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 5, Some(DeleteMark::Provisional)), t(5), &s),
            UpsertDecision::SkipOlder
        );
        assert_eq!(
            decide_upsert(row(&s, 5, Some(DeleteMark::Provisional)), t(6), &s),
            UpsertDecision::Update
        );
    }

    #[test]
    fn a_mark_decides_by_the_row_it_finds() {
        use MarkDecision::*;
        for (existing, confirmed, want) in [
            (None, true, InsertStub),
            (None, false, InsertStub),
            (Some(None), true, Mark),
            (Some(None), false, Mark),
            (Some(Some(DeleteMark::Provisional)), true, Confirm),
            (Some(Some(DeleteMark::Provisional)), false, Touch),
            (Some(Some(DeleteMark::Confirmed)), true, Touch),
            (Some(Some(DeleteMark::Confirmed)), false, Touch),
        ] {
            assert_eq!(
                decide_mark(existing, confirmed),
                want,
                "{existing:?} {confirmed}"
            );
        }
    }

    #[test]
    fn a_tie_is_older() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 5, None), t(5), &json!({"a": 2})),
            UpsertDecision::SkipOlder
        );
    }

    #[test]
    fn a_confirmed_delete_is_skipped_as_deleted_even_for_an_older_fetch() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(
                row(&s, 5, Some(DeleteMark::Confirmed)),
                t(4),
                &json!({"a": 2})
            ),
            UpsertDecision::SkipDeleted
        );
    }

    #[test]
    fn an_older_sighting_does_not_restore_a_provisional_delete() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(
                row(&s, 5, Some(DeleteMark::Provisional)),
                t(4),
                &json!({"a": 2})
            ),
            UpsertDecision::SkipOlder
        );
    }

    #[test]
    fn a_stale_or_tied_identical_fetch_is_older_not_a_touch() {
        let s = json!({"a": 1});
        for fetched_at in [5, 4] {
            assert_eq!(
                decide_upsert(row(&s, 5, None), t(fetched_at), &json!({"a": 1})),
                UpsertDecision::SkipOlder
            );
        }
    }

    #[test]
    fn an_equal_snapshot_only_touches() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 5, None), t(6), &json!({"a": 1})),
            UpsertDecision::TouchOnly
        );
    }

    #[test]
    fn a_different_snapshot_updates() {
        let s = json!({"a": 1});
        assert_eq!(
            decide_upsert(row(&s, 5, None), t(6), &json!({"a": 2})),
            UpsertDecision::Update
        );
    }

    #[test]
    fn key_order_is_not_a_change_but_number_form_is() {
        let a: Value = serde_json::from_str(r#"{"a":1,"b":{"x":1,"y":2}}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"b":{"y":2,"x":1},"a":1}"#).unwrap();
        let c: Value = serde_json::from_str(r#"{"a":1.0,"b":{"x":1,"y":2}}"#).unwrap();
        assert_eq!(
            decide_upsert(row(&a, 0, None), t(1), &b),
            UpsertDecision::TouchOnly
        );
        assert_eq!(
            decide_upsert(row(&a, 0, None), t(1), &c),
            UpsertDecision::Update
        );
    }
}
