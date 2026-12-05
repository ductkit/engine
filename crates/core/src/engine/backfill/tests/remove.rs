use chrono::TimeDelta;

use super::*;
use crate::ids::PipelineId;
use crate::ports::lock::Lease;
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
    assert!(bf.state().is_none(), "the pass state is not loaded yet");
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

/// `report`'s removal errors, as (type, kind).
fn removal_errors(report: &PassReport) -> Vec<(EntityType, PortErrorKind)> {
    report
        .removal_errors
        .iter()
        .map(|(k, e)| (*k, e.kind))
        .collect()
}

#[tokio::test]
async fn a_halted_type_is_left_alone_and_a_permanent_error_is_reported_not_a_type_error() {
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
    assert_eq!(
        removal_errors(&report),
        [(Customer, PortErrorKind::Invalid)]
    );
    assert!(report.type_errors.is_empty(), "not a type error");
    assert_eq!(report.removed_from, [Subscription]);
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
async fn a_fenced_call_fails_the_step() {
    let w = world(&[Customer, Product], Some(S(30 * DAY))).await;
    let rows = [key(Customer, "cus_1"), key(Product, "prod_1")];
    deleted_at(&w, &rows, before(w.now(), S(31 * DAY))).await;
    let fenced = PortError::new(PortErrorKind::Fenced, "a newer token has written");
    w.seen.lock().unwrap().fail_remove = Some(fenced.clone());
    let mut bf = w.backfiller();

    let error = w.step(&mut bf).await.expect_err("the step fails");
    assert_eq!(error, fenced, "the call's error, not a notice");
    assert!(!bf.take_lease_lapsed());
    assert!(removes(&w).is_empty(), "the other type is not asked");
    assert!(rows.iter().all(|k| w.row(k).is_some()));

    // The removal is still due: the next step, under a new holding, makes it.
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 2));
    assert!(report.removal_errors.is_empty());
}

#[tokio::test]
async fn a_failing_call_is_tried_again_an_hour_later_and_passes_go_on_meanwhile() {
    // The customer type has never had a pass; the product's is done.
    let w = World::build(&[Customer, Product], true, |s| {
        s.schedule.remove_deleted_rows_after = Some(S(30 * DAY));
    })
    .await;
    w.put(keys::pass_done(&Scope::Platform, Product), &done_at(500))
        .await;
    w.customers(1);
    let old = key(Customer, "cus_old");
    deleted_at(&w, std::slice::from_ref(&old), before(w.now(), S(31 * DAY))).await;
    // More than one batch of products, so their table gives a full batch.
    let products: Vec<EntityKey> = (0..=REMOVE_DELETED_LIMIT)
        .map(|i| key(Product, &format!("prod_{i:04}")))
        .collect();
    deleted_at(&w, &products, before(w.now(), S(31 * DAY))).await;
    // The first removal call, the customer's, fails after the skew check succeeded.
    w.seen.lock().unwrap().fail_remove = Some(unavailable());
    let mut bf = w.backfiller();

    let first = w.now();
    let report = w.step(&mut bf).await.expect("the step does not fail");
    assert_eq!(report.did, Did::Removed);
    assert_eq!(
        removal_errors(&report),
        [(Customer, PortErrorKind::Unavailable)]
    );
    assert!(report.type_errors.is_empty());
    assert_eq!(
        report.removed_from,
        [Product],
        "the other type is still tried"
    );
    assert_eq!(report.rows_removed, REMOVE_DELETED_LIMIT as usize);
    assert!(w.row(&old).is_some());

    // A failed call makes the next removal due an hour on, even after a full batch:
    // the pass runs meanwhile.
    w.clock.advance(S(1));
    let reports = w.run(&mut bf, 20).await;
    assert!(reports.iter().all(|r| r.did != Did::Removed), "{reports:?}");
    assert_eq!(reports[0].did, Did::Started);
    assert!(
        w.state().await.done.contains_key(&Customer),
        "the pass completed"
    );
    assert!(w.row(&cus(0)).is_some());
    assert_eq!(
        removes(&w),
        [("product".into(), before(first, S(30 * DAY)))]
    );

    w.advance_to(first + TimeDelta::seconds(3599));
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Idle);
    w.clock.advance(S(1));
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 2));
    assert!(report.removal_errors.is_empty());
    assert_eq!(report.removed_from, [Customer, Product]);
    assert!(w.row(&old).is_none(), "tried again an hour later");
    assert!(products.iter().all(|k| w.row(k).is_none()));
}

/// A lease held under `token` from `at` until `deadline`, as the keeper publishes it.
fn held(token: u64, at: Timestamp, deadline: Timestamp) -> LeaseStatus {
    LeaseStatus::Held {
        lease: Lease {
            pipeline: PipelineId("p".into()),
            holder: "a".into(),
            token: FencingToken(token),
            acquired_at: at,
            expires_at: deadline + S(5),
            previous_released_cleanly: true,
        },
        writable_from: at,
        deadline,
    }
}

#[tokio::test]
async fn a_lapsed_lease_fails_the_step_before_any_removal_call() {
    let w = world(&[Customer, Product], Some(S(30 * DAY))).await;
    let rows = [key(Customer, "cus_1"), key(Product, "prod_1")];
    deleted_at(&w, &rows, before(w.now(), S(31 * DAY))).await;
    // The lease has moved on to another token: no permit for the step's.
    let (lease, rx) = watch::channel(held(2, w.now(), w.now() + S(25)));
    let mut bf = w.backfiller_with_lease(rx);

    let error = w.step(&mut bf).await.expect_err("the step fails");
    assert_eq!(error.kind, PortErrorKind::Unavailable);
    assert!(bf.take_lease_lapsed(), "the lease lapsed; no store refused");
    assert!(removes(&w).is_empty(), "no removal call without a permit");
    assert!(rows.iter().all(|k| w.row(k).is_some()));

    // The removal is still due: once the lease gives the token a permit again, the
    // next step makes it, under that permit's deadline.
    let deadline = w.now() + S(25);
    lease.send_replace(held(1, w.now(), deadline));
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 2));
    assert!(!bf.take_lease_lapsed());
    let seen = w.seen.lock().unwrap();
    assert_eq!(seen.removes.len(), 2);
    assert!(seen.removes.iter().all(|r| r.deadline == deadline));
}

#[tokio::test]
async fn a_target_clock_past_half_the_margin_fails_the_step_before_any_removal_call() {
    let w = world(&[Customer], Some(S(30 * DAY))).await;
    assert_eq!(w.settings.lease.margin, S(5));
    let old = key(Customer, "cus_old");
    deleted_at(&w, std::slice::from_ref(&old), before(w.now(), S(31 * DAY))).await;
    w.seen.lock().unwrap().clock_ahead = S(3);
    let mut bf = w.backfiller();

    let error = w.step(&mut bf).await.expect_err("the step fails");
    assert_eq!(error.kind, PortErrorKind::Unavailable);
    assert!(
        error
            .message
            .starts_with("target clock differs from the engine's by"),
        "{error}"
    );
    assert!(!bf.take_lease_lapsed());
    assert!(
        removes(&w).is_empty(),
        "no removal call while the clock is off"
    );
    assert!(w.row(&old).is_some());

    // Two seconds is within half the margin: the removal, still due, is made.
    w.seen.lock().unwrap().clock_ahead = S(2);
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 1));
    assert_eq!(report.skew, Some(TimeDelta::seconds(2)));
    assert!(w.row(&old).is_none());
}
