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
    /// Write the entity as fetched; the target decides whether it restores a row with
    /// a provisional delete or is skipped for a confirmed one.
    WriteLive,
    /// Mark the row with a confirmed delete.
    ConfirmDelete,
    /// Write nothing; fetch again after the recheck delay.
    RecheckLater,
    /// Mark the row with a provisional delete.
    ProvisionalDelete,
}

#[derive(Debug, Clone, Copy)]
pub struct DeleteInput {
    pub fetch: FetchOutcome,
    pub delete_seen: bool,
    pub is_recheck: bool,
}

/// First match wins; see the design rule 4. What the target already holds for the
/// entity is the target's to weigh, inside the write.
pub fn decide_delete(input: &DeleteInput) -> DeleteDecision {
    use DeleteDecision::*;
    use FetchOutcome::*;
    match input.fetch {
        DeletedStub => ConfirmDelete,
        NotFound if input.delete_seen => ConfirmDelete,
        // A delete event but a live answer: Stripe may not have caught up yet.
        Live if input.delete_seen && !input.is_recheck => RecheckLater,
        Live => WriteLive,
        NotFound if input.is_recheck => ProvisionalDelete,
        NotFound => RecheckLater,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_decision_for_each_fetch_event_and_recheck() {
        use DeleteDecision::*;
        use FetchOutcome::*;
        // Every (fetch, delete_seen, is_recheck), with its decision.
        let table = [
            (DeletedStub, false, false, ConfirmDelete),
            (DeletedStub, false, true, ConfirmDelete),
            (DeletedStub, true, false, ConfirmDelete),
            (DeletedStub, true, true, ConfirmDelete),
            (NotFound, true, false, ConfirmDelete),
            (NotFound, true, true, ConfirmDelete),
            (Live, true, false, RecheckLater),
            (Live, true, true, WriteLive),
            (Live, false, false, WriteLive),
            (Live, false, true, WriteLive),
            (NotFound, false, true, ProvisionalDelete),
            (NotFound, false, false, RecheckLater),
        ];
        for (fetch, delete_seen, is_recheck, expected) in table {
            let input = DeleteInput {
                fetch,
                delete_seen,
                is_recheck,
            };
            assert_eq!(decide_delete(&input), expected, "{input:?}");
        }
    }
}
