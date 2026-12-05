use chrono::TimeDelta;

use super::*;
use crate::ports::target::TableRef;

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;

/// `kinds` mapped, every one done at `t(500)` (so a step has no pass to start), deleted
/// rows removed after `after`.
async fn world(kinds: &[EntityType], after: Option<Duration>) -> World {
    let w = World::build(kinds, true, |s| {
        s.schedule.remove_deleted_rows_after = after;
    })
    .await;
    for &kind in kinds {
        let done = PassDone {
            generation: Generation(1),
            reason: PassReason::Generation,
            started_at: t(500),
            completed_at: t(501),
            rows: 0,
            leftovers: 0,
            children_unseen: false,
        };
        w.put(keys::pass_done(&Scope::Platform, kind), &done).await;
    }
    w
}

/// Marks each of `keys` deleted (confirmed) at `at`, in one batch.
async fn deleted_at(w: &World, keys: &[EntityKey], at: Timestamp) {
    let ops = keys
        .iter()
        .map(|key| RowOp::MarkDeleted {
            table: TableRef::from(&w.settings.mappings[&key.kind]),
            key: RowKey {
                account: key.account.clone(),
                id: key.id.clone(),
            },
            deleted_at: at,
            fetched_at: at,
            generation: Generation(1),
            confirmed: true,
        })
        .collect();
    let batch = ApplyBatch {
        deadline: t(1_000_000_000),
        ops,
    };
    w.target.apply(&batch).await.unwrap();
}

/// `at - d`.
fn before(at: Timestamp, d: Duration) -> Timestamp {
    at - TimeDelta::from_std(d).unwrap()
}

/// The `remove_deleted` calls made so far: (table, cut-off).
fn removes(w: &World) -> Vec<(String, Timestamp)> {
    w.seen
        .lock()
        .unwrap()
        .removes
        .iter()
        .map(|r| (r.table.table.clone(), r.deleted_before))
        .collect()
}

#[tokio::test]
async fn nothing_is_removed_while_the_setting_is_off() {
    let w = world(&[Customer], None).await;
    let old = key(Customer, "cus_old");
    deleted_at(
        &w,
        std::slice::from_ref(&old),
        before(w.now(), S(365 * DAY)),
    )
    .await;
    let mut bf = w.backfiller();
    for _ in 0..3 {
        let report = w.step(&mut bf).await.unwrap();
        assert_eq!(report.did, Did::Idle);
        assert_eq!(report.rows_removed, 0);
        w.clock.advance(S(2 * HOUR));
    }
    assert!(removes(&w).is_empty());
    assert!(w.row(&old).is_some(), "the row stays");
}

#[tokio::test]
async fn expired_rows_are_removed_once_an_hour() {
    let w = world(&[Customer, Product], Some(S(30 * DAY))).await;
    let (old, recent) = (key(Customer, "cus_old"), key(Customer, "cus_recent"));
    deleted_at(&w, std::slice::from_ref(&old), before(w.now(), S(31 * DAY))).await;
    deleted_at(
        &w,
        std::slice::from_ref(&recent),
        before(w.now(), S(29 * DAY)),
    )
    .await;
    let mut bf = w.backfiller();

    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.kind), (Did::Removed, None));
    assert_eq!(report.rows_removed, 1);
    assert!(report.type_errors.is_empty());
    assert!(w.row(&old).is_none(), "deleted 31 days ago: removed");
    assert!(w.row(&recent).is_some(), "deleted 29 days ago: kept");
    // One call per mapped type, in `EntityType` order, under the step's permit.
    let cut_off = before(w.now(), S(30 * DAY));
    assert_eq!(
        removes(&w),
        [("customer".into(), cut_off), ("product".into(), cut_off)]
    );
    for batch in &w.seen.lock().unwrap().removes {
        assert_eq!(batch.limit, REMOVE_DELETED_LIMIT);
        assert_eq!(batch.deadline, World::permit().deadline);
    }

    // Not due again within the hour.
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Idle);
    w.clock.advance(S(HOUR - 1));
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Idle);
    assert_eq!(removes(&w).len(), 2);

    // An hour on: one more call per type.
    w.clock.advance(S(1));
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 0));
    assert_eq!(removes(&w).len(), 4);
    assert_eq!(removes(&w)[2].1, before(w.now(), S(30 * DAY)));
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Idle);
}

#[tokio::test]
async fn a_full_batch_is_followed_at_once_by_another() {
    let w = world(&[Customer], Some(S(30 * DAY))).await;
    let n = REMOVE_DELETED_LIMIT as usize + 1;
    let keys: Vec<EntityKey> = (0..n).map(cus).collect();
    deleted_at(&w, &keys, before(w.now(), S(31 * DAY))).await;
    let mut bf = w.backfiller();

    let report = w.step(&mut bf).await.unwrap();
    assert_eq!(
        (report.did, report.rows_removed),
        (Did::Removed, REMOVE_DELETED_LIMIT as usize)
    );
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 1));
    assert!(keys.iter().all(|k| w.row(k).is_none()), "all removed");
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Idle);
    assert_eq!(removes(&w).len(), 2);
}

#[tokio::test]
async fn a_halted_type_is_left_alone_and_a_permanent_error_is_a_type_error() {
    let mut w = world(&[Customer, Product, Subscription], Some(S(30 * DAY))).await;
    let rows = [
        key(Customer, "cus_1"),
        key(Product, "prod_1"),
        key(Subscription, "sub_1"),
    ];
    deleted_at(&w, &rows, before(w.now(), S(31 * DAY))).await;
    w.halted.insert(Product);
    w.seen.lock().unwrap().refuse = Some("customer".into());
    let mut bf = w.backfiller();

    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 1));
    let errors: Vec<(EntityType, PortErrorKind)> = report
        .type_errors
        .iter()
        .map(|(k, e)| (*k, e.kind))
        .collect();
    assert_eq!(errors, [(Customer, PortErrorKind::Invalid)]);
    assert_eq!(
        removes(&w).into_iter().map(|(t, _)| t).collect::<Vec<_>>(),
        ["subscription"],
        "the halted type is not asked"
    );
    assert!(w.row(&rows[0]).is_some(), "refused: kept");
    assert!(w.row(&rows[1]).is_some(), "halted: kept");
    assert!(w.row(&rows[2]).is_none(), "the other types go on");
}

#[tokio::test]
async fn a_transient_error_fails_the_step_and_the_removal_is_tried_again() {
    let w = world(&[Customer], Some(S(30 * DAY))).await;
    let old = key(Customer, "cus_old");
    deleted_at(&w, std::slice::from_ref(&old), before(w.now(), S(31 * DAY))).await;
    // The removal call itself fails, after the skew check succeeded.
    w.seen.lock().unwrap().fail_remove = Some(unavailable());
    let mut bf = w.backfiller();

    assert_eq!(
        w.step(&mut bf).await.unwrap_err().kind,
        PortErrorKind::Unavailable
    );
    assert!(
        w.seen.lock().unwrap().fail_remove.is_none(),
        "the removal was tried"
    );
    assert!(w.row(&old).is_some());
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 1));
    assert!(w.row(&old).is_none());
}
