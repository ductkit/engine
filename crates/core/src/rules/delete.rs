//! Delete evidence: what counts as proof that an entity is gone.

use serde::{Deserialize, Serialize};

use crate::Timestamp;

/// What a fetch of the entity returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchOutcome {
    Live,
    DeletedStub,
    NotFound,
}

/// How a deleted row is marked in the target: by rule 4, a confirmed delete is final,
/// and a provisional one is restored by a newer sighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMark {
    Provisional,
    Confirmed,
}

/// The delete marker kept for an entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tombstone {
    Confirmed { at: Timestamp },
    Revocable { at: Timestamp },
}

/// What to do after a fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteDecision {
    /// `revive`: also drop the revocable tombstone.
    WriteLive {
        revive: bool,
    },
    /// Remove or mark the row; store `Tombstone::Confirmed`.
    ConfirmDelete,
    /// Write nothing; fetch again after the recheck delay.
    RecheckLater,
    /// Remove or mark the row; store `Tombstone::Revocable`.
    ProvisionalDelete,
    Ignore,
}

#[derive(Debug, Clone, Copy)]
pub struct DeleteInput {
    pub fetch: FetchOutcome,
    pub fetched_at: Timestamp,
    pub delete_seen: bool,
    pub is_recheck: bool,
    pub tombstone: Option<Tombstone>,
}

/// First match wins; see the design rule 4.
pub fn decide_delete(input: &DeleteInput) -> DeleteDecision {
    use DeleteDecision::*;
    use FetchOutcome::*;
    match (input.tombstone, input.fetch) {
        (Some(Tombstone::Confirmed { .. }), _) => Ignore,
        (_, DeletedStub) => ConfirmDelete,
        (_, NotFound) if input.delete_seen => ConfirmDelete,
        (Some(Tombstone::Revocable { at }), Live) if input.fetched_at > at => {
            WriteLive { revive: true }
        }
        (Some(Tombstone::Revocable { .. }), Live | NotFound) => Ignore,
        // A delete event but a live answer: Stripe may not have caught up yet.
        (None, Live) if input.delete_seen && !input.is_recheck => RecheckLater,
        (None, Live) => WriteLive { revive: false },
        (None, NotFound) if input.is_recheck => ProvisionalDelete,
        (None, NotFound) => RecheckLater,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::testutil::t;

    fn input(fetch: FetchOutcome, tombstone: Option<Tombstone>) -> DeleteInput {
        DeleteInput {
            fetch,
            fetched_at: t(9),
            delete_seen: false,
            is_recheck: false,
            tombstone,
        }
    }

    fn confirmed() -> Option<Tombstone> {
        Some(Tombstone::Confirmed { at: t(5) })
    }

    fn revocable() -> Option<Tombstone> {
        Some(Tombstone::Revocable { at: t(5) })
    }

    #[test]
    fn a_confirmed_tombstone_blocks_a_live_fetch() {
        assert_eq!(
            decide_delete(&input(FetchOutcome::Live, confirmed())),
            DeleteDecision::Ignore
        );
    }

    #[test]
    fn a_confirmed_tombstone_blocks_a_stub() {
        assert_eq!(
            decide_delete(&input(FetchOutcome::DeletedStub, confirmed())),
            DeleteDecision::Ignore
        );
    }

    #[test]
    fn a_confirmed_tombstone_blocks_a_not_found_even_with_a_delete_event() {
        let i = DeleteInput {
            delete_seen: true,
            ..input(FetchOutcome::NotFound, confirmed())
        };
        assert_eq!(decide_delete(&i), DeleteDecision::Ignore);
    }

    #[test]
    fn a_stub_confirms_the_delete() {
        for tombstone in [None, revocable()] {
            assert_eq!(
                decide_delete(&input(FetchOutcome::DeletedStub, tombstone)),
                DeleteDecision::ConfirmDelete
            );
        }
    }

    #[test]
    fn not_found_with_a_delete_event_confirms_the_delete() {
        for tombstone in [None, revocable()] {
            let i = DeleteInput {
                delete_seen: true,
                ..input(FetchOutcome::NotFound, tombstone)
            };
            assert_eq!(decide_delete(&i), DeleteDecision::ConfirmDelete);
        }
    }

    #[test]
    fn a_newer_live_fetch_revives_a_revocable_tombstone() {
        assert_eq!(
            decide_delete(&input(FetchOutcome::Live, revocable())),
            DeleteDecision::WriteLive { revive: true }
        );
    }

    #[test]
    fn a_live_fetch_not_newer_than_a_revocable_tombstone_is_ignored() {
        let i = DeleteInput {
            fetched_at: t(5),
            ..input(FetchOutcome::Live, revocable())
        };
        assert_eq!(decide_delete(&i), DeleteDecision::Ignore);
    }

    #[test]
    fn a_not_found_after_a_revocable_tombstone_is_ignored() {
        let i = DeleteInput {
            is_recheck: true,
            ..input(FetchOutcome::NotFound, revocable())
        };
        assert_eq!(decide_delete(&i), DeleteDecision::Ignore);
    }

    #[test]
    fn a_live_fetch_with_no_tombstone_writes_live() {
        assert_eq!(
            decide_delete(&input(FetchOutcome::Live, None)),
            DeleteDecision::WriteLive { revive: false }
        );
    }

    #[test]
    fn a_live_fetch_after_a_delete_event_is_rechecked() {
        let i = DeleteInput {
            delete_seen: true,
            ..input(FetchOutcome::Live, None)
        };
        assert_eq!(decide_delete(&i), DeleteDecision::RecheckLater);
    }

    #[test]
    fn a_live_recheck_after_a_delete_event_writes_live() {
        let i = DeleteInput {
            delete_seen: true,
            is_recheck: true,
            ..input(FetchOutcome::Live, None)
        };
        assert_eq!(
            decide_delete(&i),
            DeleteDecision::WriteLive { revive: false }
        );
    }

    #[test]
    fn a_not_found_recheck_is_a_provisional_delete() {
        let i = DeleteInput {
            is_recheck: true,
            ..input(FetchOutcome::NotFound, None)
        };
        assert_eq!(decide_delete(&i), DeleteDecision::ProvisionalDelete);
    }

    #[test]
    fn a_bare_not_found_is_rechecked_first() {
        assert_eq!(
            decide_delete(&input(FetchOutcome::NotFound, None)),
            DeleteDecision::RecheckLater
        );
    }

    #[test]
    fn a_stale_live_answer_cannot_undo_a_stub_delete_but_can_undo_a_provisional_one() {
        let confirmed = DeleteInput {
            fetch: FetchOutcome::Live,
            fetched_at: t(9),
            delete_seen: false,
            is_recheck: false,
            tombstone: Some(Tombstone::Confirmed { at: t(5) }),
        };
        assert_eq!(decide_delete(&confirmed), DeleteDecision::Ignore);
        let revocable = DeleteInput {
            tombstone: Some(Tombstone::Revocable { at: t(5) }),
            ..confirmed
        };
        assert_eq!(
            decide_delete(&revocable),
            DeleteDecision::WriteLive { revive: true }
        );
        assert_eq!(
            decide_delete(&DeleteInput {
                fetched_at: t(5),
                ..revocable
            }),
            DeleteDecision::Ignore
        );
    }

    #[test]
    fn a_stub_upgrades_a_revocable_tombstone() {
        let i = DeleteInput {
            fetch: FetchOutcome::DeletedStub,
            fetched_at: t(9),
            delete_seen: false,
            is_recheck: false,
            tombstone: Some(Tombstone::Revocable { at: t(5) }),
        };
        assert_eq!(decide_delete(&i), DeleteDecision::ConfirmDelete);
    }
}
