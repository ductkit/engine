//! Planning the row operations for one fetched entity (pure).

use std::collections::BTreeMap;

use super::{FIRST_GENERATION, Fetch, FetchedRow};
use crate::ids::{EntityKey, EntityType, Generation};
use crate::mapping::{Mapping, ProjectError, project_row};
use crate::ports::target::{RowKey, RowOp, TableRef};
use crate::rules::delete::{DeleteDecision, DeleteInput, FetchOutcome, decide_delete};
use crate::rules::notify::PendingRecord;
use crate::settings::Settings;
use crate::time::Timestamp;

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Ops in order: the entity's own op first, then its children.
    Write { ops: Vec<(EntityKey, RowOp)> },
    /// Write nothing; look again after `schedule.delete_recheck_after`.
    Recheck,
}

/// Decides what to write for `record` given what was fetched (rule 4). The entity's
/// type, and each child's, must have a mapping: the caller filters unmapped types
/// first.
///
/// The plan reads no delete state: whether a write restores a deleted row, is skipped
/// for a confirmed delete, or leaves a mark as it is, is the target's decision inside
/// the write (rule 3).
pub fn plan(
    record: &PendingRecord,
    fetch: &Fetch,
    settings: &Settings,
    generations: &BTreeMap<EntityType, Generation>,
) -> Result<Step, ProjectError> {
    let (outcome, fetched_at) = match fetch {
        Fetch::Live { row, .. } => (FetchOutcome::Live, row.fetched_at),
        Fetch::DeletedStub { fetched_at } => (FetchOutcome::DeletedStub, *fetched_at),
        Fetch::NotFound { fetched_at } => (FetchOutcome::NotFound, *fetched_at),
    };
    let decision = decide_delete(&DeleteInput {
        fetch: outcome,
        delete_seen: record.delete_seen,
        is_recheck: record.recheck,
    });
    match decision {
        // A live answer with nothing that holds it back is written as a sighting: with
        // no delete event and no recheck, rule 4 decides the same for it.
        DeleteDecision::WriteLive => {
            let Fetch::Live { row, children } = fetch else {
                unreachable!("only a live fetch is written live");
            };
            let ops = plan_sighting(row, children, settings, generations)?;
            Ok(Step::Write { ops })
        }
        DeleteDecision::ConfirmDelete | DeleteDecision::ProvisionalDelete => {
            let key = &record.key;
            let op = delete_op(
                key,
                fetched_at,
                fetched_at,
                decision == DeleteDecision::ConfirmDelete,
                settings,
                generation_of(generations, key.kind),
            );
            Ok(Step::Write {
                ops: vec![(key.clone(), op)],
            })
        }
        DeleteDecision::RecheckLater => Ok(Step::Recheck),
    }
}

/// The row ops for a live sighting no notification asked for (a list page row, or a
/// leftover retrieved live), and for a live fetch rule 4 writes: an upsert of `row`,
/// then one of each of `children`, in order. The target decides, row by row, whether
/// an upsert restores a deleted row or is skipped (rule 3). The entity's type, and
/// each child's, must have a mapping.
pub fn plan_sighting(
    row: &FetchedRow,
    children: &[FetchedRow],
    settings: &Settings,
    generations: &BTreeMap<EntityType, Generation>,
) -> Result<Vec<(EntityKey, RowOp)>, ProjectError> {
    std::iter::once(row)
        .chain(children)
        .map(|row| upsert(row, settings, generation_of(generations, row.key.kind)))
        .collect()
}

fn generation_of(generations: &BTreeMap<EntityType, Generation>, kind: EntityType) -> Generation {
    generations.get(&kind).copied().unwrap_or(FIRST_GENERATION)
}

fn mapping_of(settings: &Settings, kind: EntityType) -> &Mapping {
    settings
        .mappings
        .get(&kind)
        .expect("plan is only called for types with a mapping")
}

fn row_key(key: &EntityKey) -> RowKey {
    RowKey {
        account: key.account.clone(),
        id: key.id.clone(),
    }
}

fn upsert(
    row: &FetchedRow,
    settings: &Settings,
    generation: Generation,
) -> Result<(EntityKey, RowOp), ProjectError> {
    let mapping = mapping_of(settings, row.key.kind);
    let op = RowOp::Upsert {
        table: TableRef::from(mapping),
        key: row_key(&row.key),
        columns: project_row(mapping, &row.object)?,
        snapshot: row.object.clone(),
        fetched_at: row.fetched_at,
        generation,
    };
    Ok((row.key.clone(), op))
}

/// The op that marks `key`'s row deleted at `deleted_at`, on evidence fetched at
/// `fetched_at`, `confirmed` or provisionally (rule 4). The worker and a listed type's
/// leftovers pass the fetch time for both; a child type's leftovers pass the time of
/// their page for `deleted_at` and the pass's start for `fetched_at`.
pub(crate) fn delete_op(
    key: &EntityKey,
    deleted_at: Timestamp,
    fetched_at: Timestamp,
    confirmed: bool,
    settings: &Settings,
    generation: Generation,
) -> RowOp {
    let table = TableRef::from(mapping_of(settings, key.kind));
    RowOp::MarkDeleted {
        table,
        key: row_key(key),
        deleted_at,
        fetched_at,
        generation,
        confirmed,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::fakes::settings::with_mappings;
    use crate::ids::{AccountId, Seq};
    use crate::rules::testutil::{key, t};

    fn record(delete_seen: bool, recheck: bool) -> PendingRecord {
        PendingRecord {
            key: key("cus_1"),
            seq: Seq(1),
            first_pending_at: t(0),
            last_observed_at: t(0),
            delete_seen,
            recheck,
            attempts: 0,
            deferred_until: None,
            parked: None,
            last_error: None,
        }
    }

    fn live(id: &str) -> Fetch {
        Fetch::Live {
            row: FetchedRow {
                key: key(id),
                object: json!({"id": id}),
                fetched_at: t(10),
            },
            children: vec![],
        }
    }

    fn settings() -> Settings {
        with_mappings(&[EntityType::Customer])
    }

    fn run(rec: &PendingRecord, fetch: &Fetch) -> Result<Step, ProjectError> {
        plan(rec, fetch, &settings(), &BTreeMap::new())
    }

    fn delete_step(confirmed: bool) -> Step {
        let s = settings();
        let op = delete_op(&key("cus_1"), t(10), t(10), confirmed, &s, FIRST_GENERATION);
        Step::Write {
            ops: vec![(key("cus_1"), op)],
        }
    }

    #[test]
    fn a_live_entity_is_upserted() {
        let step = run(&record(false, false), &live("cus_1")).unwrap();
        let Step::Write { ops } = step else {
            panic!("write")
        };
        assert_eq!(ops.len(), 1);
        let RowOp::Upsert {
            key: rk,
            columns,
            snapshot,
            fetched_at,
            generation,
            ..
        } = &ops[0].1
        else {
            panic!("upsert")
        };
        assert_eq!(rk.id, "cus_1");
        assert_eq!(columns.len(), 1);
        assert_eq!(*snapshot, json!({"id": "cus_1"}));
        assert_eq!(*fetched_at, t(10));
        assert_eq!(*generation, FIRST_GENERATION);
    }

    #[test]
    fn a_stub_confirms_the_delete() {
        let fetch = Fetch::DeletedStub { fetched_at: t(10) };
        assert_eq!(
            run(&record(false, false), &fetch).unwrap(),
            delete_step(true)
        );
    }

    #[test]
    fn the_delete_op_marks_the_row() {
        let fetch = Fetch::DeletedStub { fetched_at: t(10) };
        let Step::Write { mut ops } = run(&record(false, false), &fetch).unwrap() else {
            panic!("write")
        };
        assert!(matches!(
            ops.remove(0).1,
            RowOp::MarkDeleted {
                deleted_at,
                fetched_at,
                generation,
                confirmed: true,
                ..
            } if deleted_at == t(10) && fetched_at == t(10) && generation == FIRST_GENERATION
        ));
    }

    #[test]
    fn a_missing_entity_with_a_delete_event_confirms_the_delete() {
        let fetch = Fetch::NotFound { fetched_at: t(10) };
        assert_eq!(
            run(&record(true, false), &fetch).unwrap(),
            delete_step(true)
        );
    }

    #[test]
    fn a_missing_entity_on_recheck_is_deleted_provisionally() {
        let fetch = Fetch::NotFound { fetched_at: t(10) };
        assert_eq!(
            run(&record(false, true), &fetch).unwrap(),
            delete_step(false)
        );
    }

    #[test]
    fn a_missing_entity_is_looked_at_again_later() {
        let fetch = Fetch::NotFound { fetched_at: t(10) };
        assert_eq!(run(&record(false, false), &fetch).unwrap(), Step::Recheck);
        // A delete event with a live answer waits too.
        assert_eq!(
            run(&record(true, false), &live("cus_1")).unwrap(),
            Step::Recheck
        );
    }

    #[test]
    fn children_follow_their_parent_in_order() {
        let mut s = with_mappings(&[EntityType::Subscription, EntityType::SubscriptionItem]);
        s.mappings
            .get_mut(&EntityType::SubscriptionItem)
            .unwrap()
            .table = "items".into();
        let sub = EntityKey {
            account: AccountId("acct_test".into()),
            kind: EntityType::Subscription,
            id: "sub_1".into(),
        };
        let item = |id: &str, at| FetchedRow {
            key: EntityKey {
                kind: EntityType::SubscriptionItem,
                id: id.into(),
                ..sub.clone()
            },
            object: json!({"id": id}),
            fetched_at: t(at),
        };
        let fetch = Fetch::Live {
            row: FetchedRow {
                key: sub.clone(),
                object: json!({"id": "sub_1"}),
                fetched_at: t(10),
            },
            children: vec![item("si_1", 11), item("si_2", 12)],
        };
        let rec = PendingRecord {
            key: sub,
            ..record(false, false)
        };
        let generations = BTreeMap::from([(EntityType::SubscriptionItem, Generation(3))]);
        let Step::Write { ops } = plan(&rec, &fetch, &s, &generations).unwrap() else {
            panic!("write")
        };
        let ids: Vec<_> = ops.iter().map(|(k, _)| k.id.as_str()).collect();
        assert_eq!(ids, ["sub_1", "si_1", "si_2"]);
        let RowOp::Upsert {
            table,
            generation,
            fetched_at,
            ..
        } = &ops[1].1
        else {
            panic!("upsert")
        };
        assert_eq!(table.table, "items");
        assert_eq!(*generation, Generation(3));
        assert_eq!(*fetched_at, t(11));
        let RowOp::Upsert { generation, .. } = &ops[0].1 else {
            panic!("upsert")
        };
        assert_eq!(*generation, FIRST_GENERATION);
    }

    #[test]
    fn a_sighting_upserts_the_row_and_every_child() {
        let s = with_mappings(&[EntityType::Subscription, EntityType::SubscriptionItem]);
        let row = |kind, id: &str| FetchedRow {
            key: EntityKey {
                account: AccountId("acct_test".into()),
                kind,
                id: id.into(),
            },
            object: json!({"id": id}),
            fetched_at: t(10),
        };
        let sub = row(EntityType::Subscription, "sub_1");
        let children = ["si_1", "si_2"]
            .map(|id| row(EntityType::SubscriptionItem, id))
            .to_vec();
        let ops = plan_sighting(&sub, &children, &s, &BTreeMap::new()).unwrap();
        let ids: Vec<_> = ops.iter().map(|(k, _)| k.id.as_str()).collect();
        assert_eq!(ids, ["sub_1", "si_1", "si_2"]);
        assert!(ops.iter().all(|(_, op)| matches!(op, RowOp::Upsert { .. })));
    }

    #[test]
    fn a_value_that_does_not_fit_its_column_is_a_project_error() {
        let fetch = Fetch::Live {
            row: FetchedRow {
                key: key("cus_1"),
                object: json!({"id": 5}),
                fetched_at: t(10),
            },
            children: vec![],
        };
        let err = run(&record(false, false), &fetch).unwrap_err();
        assert_eq!(err.column, "stripe_id");
    }
}
