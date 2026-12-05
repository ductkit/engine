//! Stage 4b end to end against the Stripe mock: the marked row in the target is the only
//! record of a delete. The backfilling node of `engine_backfill.rs` (lease keeper, v1
//! poller, notification worker, backfiller, SQLite store, the HTTP client behind the
//! throttle, core's in-memory target) on the mock's virtual clock, with a mock that
//! generates nothing of its own, so each test makes exactly the changes it names.

use std::time::Duration;

use chrono::TimeDelta;
use ductkit_core::engine::Did;
use ductkit_core::{
    ApplyBatch, ColumnValue, EntityKey, EntityType, RowOp, RowOutcome, TableRef, Target, Timestamp,
};
use ductkit_stripe_mock::{Action, ChangeKind, NewCustomer, ObjectType, ScheduleEndBehavior};
use serde_json::Value;

mod common;

use common::{
    BEGINNING, Harness, Node, SETTLE_AGE, STEP, Scenario, Truth, platform, quiet_config, row_key,
    row_of,
};

/// The longest a test waits, in simulated time, for the engine to reach a state.
const CATCH_UP: Duration = Duration::from_secs(600);

/// A harness on a quiet mock, with the faulty scenario's engine settings and no storms.
async fn quiet(name: &'static str) -> Harness {
    let scenario = Scenario {
        storms: false,
        ..Scenario::faulty(name)
    };
    let toml = quiet_config(scenario.seed);
    Harness::with_config(scenario, &toml).await
}

fn key(kind: EntityType, id: &str) -> EntityKey {
    EntityKey {
        account: platform(),
        kind,
        id: id.to_string(),
    }
}

fn after(t: Timestamp, d: Duration) -> Timestamp {
    t + TimeDelta::from_std(d).unwrap()
}

/// Steps until `done` holds; fails after `CATCH_UP`.
async fn step_until(h: &mut Harness, node: &mut Node, what: &str, done: impl Fn(&Harness) -> bool) {
    let start = h.ls.now();
    while !done(h) {
        h.step(node).await;
        assert!(
            h.ls.now() < after(start, CATCH_UP),
            "{what}: not within {CATCH_UP:?}"
        );
    }
}

/// Steps until nothing is pending, and at least long enough for every event made so
/// far to settle.
async fn catch_up(h: &mut Harness, node: &mut Node) {
    let least = after(h.ls.now(), SETTLE_AGE + 2 * STEP);
    let start = h.ls.now();
    loop {
        h.step(node).await;
        let stats = h.observe().await;
        if h.ls.now() >= least && stats.pending == 0 {
            return;
        }
        assert!(
            h.ls.now() < after(start, CATCH_UP),
            "still {} pending",
            stats.pending
        );
    }
}

/// Moves the clocks by `d` in half-minute steps, ticking only the keeper.
async fn advance_quietly(h: &mut Harness, node: &mut Node, d: Duration) {
    let end = after(h.ls.now(), d);
    while h.ls.now() < end {
        let left = (end - h.ls.now()).to_std().unwrap();
        h.ls.advance(left.min(Duration::from_secs(30))).await;
        node.keeper.tick(&h.settings.lease).await;
    }
}

fn new_customer(h: &Harness, email: &str) -> String {
    h.ls.mock
        .create_customer(NewCustomer {
            email: Some(email.into()),
            ..NewCustomer::default()
        })
        .expect("customer")
}

/// The customer's live row, then its row marked deleted with the delete confirmed.
async fn sync_then_delete(h: &mut Harness, node: &mut Node, id: &str) -> EntityKey {
    let key = key(EntityType::Customer, id);
    step_until(h, node, "the live row", |h| {
        row_of(&h.target.inner, &key).is_some_and(|r| r.deleted_at.is_none())
    })
    .await;
    h.ls.mock.delete_customer(id).expect("delete");
    step_until(h, node, "the confirmed mark", |h| {
        row_of(&h.target.inner, &key).is_some_and(|r| r.deleted_at.is_some() && r.delete_confirmed)
    })
    .await;
    key
}

#[tokio::test]
async fn a_deleted_customer_is_marked_confirmed_and_stays_deleted() {
    let mut h = quiet("deleted customer").await;
    let mut node = h.backfilling_node("a");
    h.start(&mut node).await;
    // A completed pass, which the sweep below follows.
    h.run_passes(&mut node).await;

    let id = new_customer(&h, "deleted@example.com");
    let key = sync_then_delete(&mut h, &mut node, &id).await;
    catch_up(&mut h, &mut node).await;
    let marked = row_of(&h.target.inner, &key).expect("a row");
    assert!(marked.delete_confirmed);
    assert_eq!(
        marked.snapshot["id"],
        Value::String(id.clone()),
        "the last state"
    );

    // The sweep lists no deleted customer and scans no confirmed row: the row is left
    // exactly as it was.
    let stats = h.sweep(&mut node).await;
    assert_eq!(row_of(&h.target.inner, &key), Some(marked));
    let outcome = h.outcome_from(stats, BEGINNING);
    outcome.comparison.assert_converged();
    assert_eq!(outcome.comparison.expected_deleted, 1);
}

#[tokio::test]
async fn an_entity_deleted_before_its_first_write_gets_a_stub_that_blocks_a_stale_page() {
    let mut h = quiet("stub").await;
    let mut node = h.backfilling_node("a");
    h.start(&mut node).await;

    // Created and deleted before the engine takes a step: its first fetch finds it
    // deleted.
    let id = new_customer(&h, "stub@example.com");
    h.ls.mock.delete_customer(&id).expect("delete");
    let key = key(EntityType::Customer, &id);
    step_until(&mut h, &mut node, "the stub", |h| {
        row_of(&h.target.inner, &key).is_some_and(|r| r.delete_confirmed)
    })
    .await;
    let stub = row_of(&h.target.inner, &key).expect("a row");
    assert_eq!(stub.snapshot, Value::Null, "{stub:?}");
    assert!(stub.deleted_at.is_some(), "{stub:?}");
    assert_eq!(
        stub.columns,
        vec![("stripe_id".to_string(), ColumnValue::Null)],
        "every mapped column null"
    );

    // A page that still lists the customer, applied straight to the target, older and
    // newer than the stub: the confirmed delete skips it either way.
    let live =
        h.ls.mock
            .truth_log()
            .into_iter()
            .rev()
            .find(|u| {
                u.object_type == ObjectType::Customer
                    && u.object_id == id
                    && u.kind != ChangeKind::Deleted
            })
            .expect("a live state")
            .state;
    let table = TableRef::from(&h.settings.mappings[&EntityType::Customer]);
    let second = Duration::from_secs(1);
    for fetched_at in [
        stub.fetched_at - TimeDelta::seconds(1),
        after(stub.fetched_at, second),
    ] {
        let batch = ApplyBatch {
            deadline: after(h.ls.now(), Duration::from_secs(60)),
            ops: vec![RowOp::Upsert {
                table: table.clone(),
                key: row_key(&key),
                columns: vec![("stripe_id".to_string(), ColumnValue::Text(id.clone()))],
                snapshot: live.clone(),
                fetched_at,
                generation: stub.generation,
            }],
        };
        let outcomes = h.target.apply(&batch).await.expect("apply");
        assert_eq!(outcomes, vec![RowOutcome::SkippedDeleted], "{fetched_at}");
    }
    assert_eq!(row_of(&h.target.inner, &key), Some(stub));

    let stats = h.observe().await;
    let outcome = h.outcome_from(stats, BEGINNING);
    outcome.comparison.assert_converged();
    assert_eq!(outcome.comparison.expected_deleted, 1);
}

/// The live subscription items of `sub` in the truth.
fn live_items(h: &Harness, sub: &str) -> Vec<EntityKey> {
    Truth::new(&h.ls.mock)
        .live_keys()
        .into_iter()
        .filter(|k| k.kind == EntityType::SubscriptionItem)
        .filter(|k| {
            h.ls.mock
                .get(ObjectType::SubscriptionItem, &k.id)
                .is_some_and(|u| u.state["subscription"] == sub)
        })
        .collect()
}

/// The mock deletes a subscription item, with no event of its own, only when a schedule
/// moves its subscription to the next phase; and it never lists a deleted item again. So
/// the first half removes items that way, and the second half stands in for "listed
/// again" with a live item whose row a sweep marked provisionally (the mark is written
/// straight to the target): the next sweep lists it.
#[tokio::test]
async fn a_subscription_item_removed_and_seen_again_is_restored() {
    let mut h = quiet("item restored").await;
    // The clocks move a day at a time below, with one keeper tick each.
    h.settings.lease.duration = Duration::from_secs(3 * 86_400);
    // No sweep until the test asks for one.
    h.settings.schedule.sweep_interval = None;
    assert!(
        h.settings.validate().is_empty(),
        "{:?}",
        h.settings.validate()
    );
    let mut node = h.backfilling_node("a");
    h.start(&mut node).await;
    h.run_passes(&mut node).await;

    h.ls.mock
        .run_action(Action::ScheduleSubscription {
            customer: None,
            end_behavior: Some(ScheduleEndBehavior::Release),
        })
        .expect("a scheduled subscription");
    let schedule =
        h.ls.mock
            .truth_log()
            .into_iter()
            .find(|u| u.object_type == ObjectType::SubscriptionSchedule)
            .expect("a schedule")
            .state;
    let sub = schedule["subscription"]
        .as_str()
        .expect("its subscription")
        .to_string();
    let first_phase_end = schedule["phases"][0]["end_date"].as_i64().expect("an end");
    let first_phase_end = Timestamp::from_timestamp(first_phase_end, 0).unwrap();
    assert!(
        first_phase_end < after(h.ls.now(), Duration::from_secs(100 * 86_400)),
        "the first phase ends at {first_phase_end}; pick a seed with a shorter one"
    );
    let old = live_items(&h, &sub);
    assert!(!old.is_empty());
    catch_up(&mut h, &mut node).await;
    for item in &old {
        assert!(row_of(&h.target.inner, item).is_some(), "{item:?}: no row");
    }

    // A day at a time past the end of the first phase: its items are deleted and the
    // next phase's created, with no event for any item.
    let end = after(first_phase_end, Duration::from_secs(3600));
    while h.ls.now() < end {
        let left = (end - h.ls.now()).to_std().unwrap();
        h.ls.advance(left.min(Duration::from_secs(86_400))).await;
        node.keeper.tick(&h.settings.lease).await;
        catch_up(&mut h, &mut node).await;
    }
    let truth = Truth::new(&h.ls.mock);
    for item in &old {
        assert!(
            truth.deleted_at_version(item).is_some(),
            "{item:?}: not removed"
        );
        let row = row_of(&h.target.inner, item).expect("a row");
        assert!(row.deleted_at.is_none(), "{item:?}: marked with no sweep");
    }
    let stats = h.observe().await;
    let before = h.outcome_from(stats, BEGINNING).comparison;
    before.assert_holds();
    assert_eq!(
        before.removed_children,
        old.len(),
        "the removed items' rows"
    );

    // The sweep marks the removed items' rows provisionally.
    h.settings.schedule.sweep_interval = Some(Duration::from_secs(86_400));
    let stats = h.sweep(&mut node).await;
    for item in &old {
        let row = row_of(&h.target.inner, item).expect("a row");
        assert!(row.deleted_at.is_some(), "{item:?}: not marked");
        assert!(!row.delete_confirmed, "{item:?}: confirmed");
        assert!(!row.snapshot.is_null(), "{item:?}: the last state kept");
    }
    h.outcome_from(stats, BEGINNING)
        .comparison
        .assert_converged();

    // A live item's row marked provisionally, as a sweep that did not see it marks it.
    let new = live_items(&h, &sub);
    let item = new.first().expect("the next phase's items");
    assert!(!old.contains(item));
    let row = row_of(&h.target.inner, item).expect("a row");
    assert!(row.deleted_at.is_none());
    let now = h.ls.now();
    let mark = ApplyBatch {
        deadline: after(now, Duration::from_secs(60)),
        ops: vec![RowOp::MarkDeleted {
            table: TableRef::from(&h.settings.mappings[&EntityType::SubscriptionItem]),
            key: row_key(item),
            deleted_at: now,
            fetched_at: now,
            generation: row.generation,
            confirmed: false,
        }],
    };
    let outcomes = h.target.apply(&mark).await.expect("apply");
    assert_eq!(outcomes, vec![RowOutcome::Deleted]);

    // The next sweep lists it: restored.
    let stats = h.sweep(&mut node).await;
    let row = row_of(&h.target.inner, item).expect("a row");
    assert!(row.deleted_at.is_none(), "{item:?}: still marked");
    assert!(!row.delete_confirmed);
    let latest =
        h.ls.mock
            .get(ObjectType::SubscriptionItem, &item.id)
            .expect("live");
    assert_eq!(row.snapshot, latest.state);
    h.outcome_from(stats, BEGINNING)
        .comparison
        .assert_converged();
}

#[tokio::test]
async fn deleted_rows_are_removed_after_the_period_and_not_before() {
    let mut h = quiet("removal").await;
    h.settings.schedule.remove_deleted_rows_after = Some(Duration::from_secs(2 * 3600));
    assert!(
        h.settings.validate().is_empty(),
        "{:?}",
        h.settings.validate()
    );
    let mut node = h.backfilling_node("a");
    h.start(&mut node).await;
    h.run_passes(&mut node).await;

    let id = new_customer(&h, "removed@example.com");
    let key = sync_then_delete(&mut h, &mut node, &id).await;
    catch_up(&mut h, &mut node).await;
    let marked = row_of(&h.target.inner, &key).expect("a row");

    // An hour on, the removal runs and keeps the row.
    advance_quietly(&mut h, &mut node, Duration::from_secs(3600)).await;
    let report = h.pass_unit(&mut node).await.expect("a unit");
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 0));
    assert_eq!(row_of(&h.target.inner, &key), Some(marked));
    let stats = h.observe().await;
    let outcome = h.outcome_from(stats, BEGINNING);
    outcome.comparison.assert_converged();
    assert_eq!(outcome.comparison.expected_deleted, 1);

    // Two hours later the row has been deleted for longer than the period: removed.
    advance_quietly(&mut h, &mut node, Duration::from_secs(2 * 3600)).await;
    let report = h.pass_unit(&mut node).await.expect("a unit");
    assert_eq!((report.did, report.rows_removed), (Did::Removed, 1));
    assert_eq!(row_of(&h.target.inner, &key), None);
    let stats = h.observe().await;
    let outcome = h.outcome_from(stats, BEGINNING);
    outcome.comparison.assert_converged();
    assert_eq!(outcome.comparison.expected_deleted, 1);
}
