//! Planning the row operations for one fetched entity (pure).

use std::collections::{BTreeMap, HashMap};

use super::{FIRST_GENERATION, Fetch, FetchedRow};
use crate::ids::{EntityKey, EntityType, Generation};
use crate::mapping::{DeleteMode, Mapping, ProjectError, project_row};
use crate::ports::target::{RowKey, RowOp, TableRef};
use crate::rules::delete::{DeleteDecision, DeleteInput, FetchOutcome, Tombstone, decide_delete};
use crate::rules::notify::PendingRecord;
use crate::settings::Settings;
use crate::time::Timestamp;

/// What to do with the entity's tombstone once the ops are written.
#[derive(Debug, Clone, PartialEq)]
pub enum TombstoneChange {
    Keep,
    Put(Tombstone),
    Revoke,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Ops in order: the entity's own op first, then its children.
    Write {
        ops: Vec<(EntityKey, RowOp)>,
        tombstone: TombstoneChange,
    },
    /// Write nothing; look again after `schedule.delete_recheck_after`.
    Recheck,
    /// Nothing to do; acknowledge.
    Skip,
}

/// Decides what to write for `record` given what was fetched. The entity's type, and
/// each child's, must have a mapping: the caller filters unmapped types first.
///
/// `child_tombstones` holds the tombstones of the fetched children. A child is a live
/// sighting under rule 4 like its parent: one with a confirmed tombstone, or a
/// revocable one no older than its read, is left out; one whose revocable tombstone
/// is older is written with `revive` set, and the caller drops that tombstone once
/// the write is done.
pub fn plan(
    record: &PendingRecord,
    tombstone: Option<Tombstone>,
    fetch: &Fetch,
    settings: &Settings,
    generations: &BTreeMap<EntityType, Generation>,
    child_tombstones: &HashMap<EntityKey, Tombstone>,
) -> Result<Step, ProjectError> {
    let (outcome, fetched_at) = match fetch {
        Fetch::Live { row, .. } => (FetchOutcome::Live, row.fetched_at),
        Fetch::DeletedStub { fetched_at } => (FetchOutcome::DeletedStub, *fetched_at),
        Fetch::NotFound { fetched_at } => (FetchOutcome::NotFound, *fetched_at),
    };
    let decision = decide_delete(&DeleteInput {
        fetch: outcome,
        fetched_at,
        delete_seen: record.delete_seen,
        is_recheck: record.recheck,
        tombstone,
    });
    match decision {
        // A live answer with nothing that holds it back is written as a sighting: with
        // no delete event and no recheck, rule 4 decides the same for it.
        DeleteDecision::WriteLive { .. } => {
            let Fetch::Live { row, children } = fetch else {
                unreachable!("only a live fetch is written live");
            };
            plan_sighting(
                row,
                children,
                tombstone,
                child_tombstones,
                settings,
                generations,
            )
        }
        DeleteDecision::ConfirmDelete | DeleteDecision::ProvisionalDelete => {
            let key = &record.key;
            let op = delete_op(
                key,
                fetched_at,
                settings,
                generation_of(generations, key.kind),
            );
            let tombstone = if decision == DeleteDecision::ConfirmDelete {
                Tombstone::Confirmed { at: fetched_at }
            } else {
                Tombstone::Revocable { at: fetched_at }
            };
            Ok(Step::Write {
                ops: vec![(key.clone(), op)],
                tombstone: TombstoneChange::Put(tombstone),
            })
        }
        DeleteDecision::RecheckLater => Ok(Step::Recheck),
        DeleteDecision::Ignore => Ok(Step::Skip),
    }
}

/// The row ops for a live sighting no notification asked for (a list page row, or a
/// leftover retrieved live): rule 4 with no delete event and no recheck. `Write` with
/// `TombstoneChange::Keep` or `Revoke`, or `Skip`.
///
/// `tombstone` is `row`'s; `child_tombstones` holds those of `children`, each of which
/// is a sighting too: one with a confirmed tombstone, or a revocable one no older than
/// its read, is left out; one whose revocable tombstone is older is written with
/// `revive` set, and the caller drops that tombstone once the write is done. The
/// entity's type, and each child's, must have a mapping.
pub fn plan_sighting(
    row: &FetchedRow,
    children: &[FetchedRow],
    tombstone: Option<Tombstone>,
    child_tombstones: &HashMap<EntityKey, Tombstone>,
    settings: &Settings,
    generations: &BTreeMap<EntityType, Generation>,
) -> Result<Step, ProjectError> {
    let Some(revive) = sighted(row, tombstone) else {
        return Ok(Step::Skip);
    };
    let mut ops = vec![upsert(
        row,
        revive,
        settings,
        generation_of(generations, row.key.kind),
    )?];
    for child in children {
        let Some(revive) = sighted(child, child_tombstones.get(&child.key).copied()) else {
            continue;
        };
        ops.push(upsert(
            child,
            revive,
            settings,
            generation_of(generations, child.key.kind),
        )?);
    }
    let tombstone = if revive {
        TombstoneChange::Revoke
    } else {
        TombstoneChange::Keep
    };
    Ok(Step::Write { ops, tombstone })
}

/// Rule 4 for a live read of `row` with no delete event: `Some(revive)` to write it,
/// `None` to leave it out.
fn sighted(row: &FetchedRow, tombstone: Option<Tombstone>) -> Option<bool> {
    let decision = decide_delete(&DeleteInput {
        fetch: FetchOutcome::Live,
        fetched_at: row.fetched_at,
        delete_seen: false,
        is_recheck: false,
        tombstone,
    });
    match decision {
        DeleteDecision::WriteLive { revive } => Some(revive),
        _ => None,
    }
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
    revive: bool,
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
        revive,
    };
    Ok((row.key.clone(), op))
}

/// The op that removes `key`'s row under its table's delete mode.
pub(crate) fn delete_op(
    key: &EntityKey,
    fetched_at: Timestamp,
    settings: &Settings,
    generation: Generation,
) -> RowOp {
    let mapping = mapping_of(settings, key.kind);
    let table = TableRef::from(mapping);
    match mapping.delete {
        DeleteMode::Hard => RowOp::HardDelete {
            table,
            key: row_key(key),
        },
        DeleteMode::Soft { .. } => RowOp::MarkDeleted {
            table,
            key: row_key(key),
            deleted_at: fetched_at,
            fetched_at,
            generation,
        },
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

    fn settings(soft: bool) -> Settings {
        let mut s = with_mappings(&[EntityType::Customer]);
        if soft {
            s.mappings.get_mut(&EntityType::Customer).unwrap().delete = DeleteMode::Soft {
                deleted_at_column: "deleted_at".into(),
            };
        }
        s
    }

    fn run(
        rec: &PendingRecord,
        tomb: Option<Tombstone>,
        fetch: &Fetch,
        soft: bool,
    ) -> Result<Step, ProjectError> {
        plan(
            rec,
            tomb,
            fetch,
            &settings(soft),
            &BTreeMap::new(),
            &HashMap::new(),
        )
    }

    fn delete_step(soft: bool, tombstone: Tombstone) -> Step {
        let s = settings(soft);
        let op = delete_op(&key("cus_1"), t(10), &s, FIRST_GENERATION);
        Step::Write {
            ops: vec![(key("cus_1"), op)],
            tombstone: TombstoneChange::Put(tombstone),
        }
    }

    #[test]
    fn a_live_entity_is_upserted() {
        let step = run(&record(false, false), None, &live("cus_1"), false).unwrap();
        let Step::Write { ops, tombstone } = step else {
            panic!("write")
        };
        assert_eq!(tombstone, TombstoneChange::Keep);
        assert_eq!(ops.len(), 1);
        let RowOp::Upsert {
            key: rk,
            columns,
            snapshot,
            fetched_at,
            generation,
            revive,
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
        assert!(!revive);
    }

    #[test]
    fn a_stub_confirms_the_delete_in_both_modes() {
        for soft in [false, true] {
            let fetch = Fetch::DeletedStub { fetched_at: t(10) };
            assert_eq!(
                run(&record(false, false), None, &fetch, soft).unwrap(),
                delete_step(soft, Tombstone::Confirmed { at: t(10) })
            );
        }
    }

    #[test]
    fn the_delete_op_matches_the_delete_mode() {
        let fetch = Fetch::DeletedStub { fetched_at: t(10) };
        let hard = run(&record(false, false), None, &fetch, false).unwrap();
        let soft = run(&record(false, false), None, &fetch, true).unwrap();
        let op = |s: Step| match s {
            Step::Write { mut ops, .. } => ops.remove(0).1,
            _ => panic!("write"),
        };
        assert!(matches!(op(hard), RowOp::HardDelete { .. }));
        assert!(matches!(
            op(soft),
            RowOp::MarkDeleted {
                deleted_at,
                fetched_at,
                generation,
                ..
            } if deleted_at == t(10) && fetched_at == t(10) && generation == FIRST_GENERATION
        ));
    }

    #[test]
    fn a_missing_entity_with_a_delete_event_confirms_the_delete() {
        let fetch = Fetch::NotFound { fetched_at: t(10) };
        for soft in [false, true] {
            assert_eq!(
                run(&record(true, false), None, &fetch, soft).unwrap(),
                delete_step(soft, Tombstone::Confirmed { at: t(10) })
            );
        }
    }

    #[test]
    fn a_missing_entity_on_recheck_is_deleted_provisionally() {
        let fetch = Fetch::NotFound { fetched_at: t(10) };
        for soft in [false, true] {
            assert_eq!(
                run(&record(false, true), None, &fetch, soft).unwrap(),
                delete_step(soft, Tombstone::Revocable { at: t(10) })
            );
        }
    }

    #[test]
    fn a_missing_entity_is_looked_at_again_later() {
        let fetch = Fetch::NotFound { fetched_at: t(10) };
        for soft in [false, true] {
            assert_eq!(
                run(&record(false, false), None, &fetch, soft).unwrap(),
                Step::Recheck
            );
        }
        // A delete event with a live answer waits too.
        assert_eq!(
            run(&record(true, false), None, &live("cus_1"), false).unwrap(),
            Step::Recheck
        );
    }

    #[test]
    fn a_confirmed_tombstone_skips_whatever_was_fetched() {
        let tomb = Some(Tombstone::Confirmed { at: t(1) });
        let fetches = [
            live("cus_1"),
            Fetch::DeletedStub { fetched_at: t(10) },
            Fetch::NotFound { fetched_at: t(10) },
        ];
        for fetch in &fetches {
            for soft in [false, true] {
                assert_eq!(
                    run(&record(true, false), tomb, fetch, soft).unwrap(),
                    Step::Skip
                );
            }
        }
    }

    #[test]
    fn a_revived_entity_drops_its_tombstone() {
        let tomb = Some(Tombstone::Revocable { at: t(5) });
        let step = run(&record(false, false), tomb, &live("cus_1"), false).unwrap();
        let Step::Write { ops, tombstone } = step else {
            panic!("write")
        };
        assert_eq!(tombstone, TombstoneChange::Revoke);
        assert!(matches!(ops[0].1, RowOp::Upsert { revive: true, .. }));
    }

    #[test]
    fn a_revocable_tombstone_newer_than_the_fetch_skips() {
        let tomb = Some(Tombstone::Revocable { at: t(20) });
        assert_eq!(
            run(&record(false, false), tomb, &live("cus_1"), false).unwrap(),
            Step::Skip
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
        let Step::Write { ops, tombstone } =
            plan(&rec, None, &fetch, &s, &generations, &HashMap::new()).unwrap()
        else {
            panic!("write")
        };
        assert_eq!(tombstone, TombstoneChange::Keep);
        let ids: Vec<_> = ops.iter().map(|(k, _)| k.id.as_str()).collect();
        assert_eq!(ids, ["sub_1", "si_1", "si_2"]);
        let RowOp::Upsert {
            table,
            generation,
            fetched_at,
            revive,
            ..
        } = &ops[1].1
        else {
            panic!("upsert")
        };
        assert_eq!(table.table, "items");
        assert_eq!(*generation, Generation(3));
        assert_eq!(*fetched_at, t(11));
        assert!(!revive);
        let RowOp::Upsert { generation, .. } = &ops[0].1 else {
            panic!("upsert")
        };
        assert_eq!(*generation, FIRST_GENERATION);
    }

    fn sighting(tombstone: Option<Tombstone>) -> Step {
        let Fetch::Live { row, children } = live("cus_1") else {
            unreachable!()
        };
        plan_sighting(
            &row,
            &children,
            tombstone,
            &HashMap::new(),
            &settings(false),
            &BTreeMap::new(),
        )
        .unwrap()
    }

    #[test]
    fn a_sighting_with_a_confirmed_tombstone_is_skipped() {
        assert_eq!(
            sighting(Some(Tombstone::Confirmed { at: t(1) })),
            Step::Skip
        );
    }

    #[test]
    fn a_sighting_newer_than_a_revocable_tombstone_revives() {
        let Step::Write { ops, tombstone } = sighting(Some(Tombstone::Revocable { at: t(5) }))
        else {
            panic!("write")
        };
        assert_eq!(tombstone, TombstoneChange::Revoke);
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0].1, RowOp::Upsert { revive: true, .. }));

        let Step::Write { ops, tombstone } = sighting(None) else {
            panic!("write")
        };
        assert_eq!(tombstone, TombstoneChange::Keep);
        assert!(matches!(ops[0].1, RowOp::Upsert { revive: false, .. }));
    }

    #[test]
    fn a_sighting_no_newer_than_a_revocable_tombstone_is_skipped() {
        // The row was read at t(10).
        for at in [10, 20] {
            assert_eq!(
                sighting(Some(Tombstone::Revocable { at: t(at) })),
                Step::Skip
            );
        }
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
        let err = run(&record(false, false), None, &fetch, false).unwrap_err();
        assert_eq!(err.column, "stripe_id");
    }
}
