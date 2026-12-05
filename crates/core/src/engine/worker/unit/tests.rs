use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::*;
use crate::engine::lease_keeper::{LeaseKeeper, LeaseStatus, Permit};
use crate::engine::observers::Observers;
use crate::engine::worker::FIRST_GENERATION;
use crate::engine::worker::plan::delete_op;
use crate::error::{PortError, PortErrorKind};
use crate::fakes::settings::with_mappings;
use crate::fakes::target::MemoryRow;
use crate::fakes::{
    FakeClock, FakeStripe, Faults, MemoryDatastore, MemoryLock, MemoryNotifications, MemoryTarget,
    RecordingObserver,
};
use crate::ids::{
    AccountId, EntityKey, EntityType, FencingToken, Generation, PipelineId, Scope, Seq,
};
use crate::mapping::Mapping;
use crate::ports::datastore::{Datastore, StoreKey};
use crate::ports::lock::Lease;
use crate::ports::notify::{
    DeferItem, Notification, NotificationSink, NotificationSource, NotificationStats, ParkItem,
    PendingPage, PendingQuery, Source,
};
use crate::ports::observer::{Delivery, EventKind};
use crate::ports::stripe::Retrieved;
use crate::ports::target::{
    ApplyBatch, LeftoverPage, LeftoverScan, RowKey, RowOutcome, TableReport, Target,
};
use crate::rules::notify::PendingRecord;
use crate::rules::testutil::t;
use crate::settings::Settings;
use crate::time::{Clock, Timestamp};

const S: fn(u64) -> Duration = Duration::from_secs;

fn platform() -> AccountId {
    AccountId("acct_test".into())
}

fn key(kind: EntityType, id: &str) -> EntityKey {
    EntityKey {
        account: platform(),
        kind,
        id: id.into(),
    }
}

fn cus(id: &str) -> EntityKey {
    key(EntityType::Customer, id)
}

fn unavailable() -> PortError {
    PortError::new(PortErrorKind::Unavailable, "down")
}

/// The worker's target: a shared `MemoryTarget` with a gate of its own on `apply`
/// only, so a test can stall or fail one worker's writes and nothing else.
struct GatedTarget {
    inner: MemoryTarget,
    apply: Faults,
}

#[async_trait]
impl Target for GatedTarget {
    async fn validate(&self, mappings: &[Mapping]) -> Result<Vec<TableReport>, PortError> {
        self.inner.validate(mappings).await
    }

    async fn apply(&self, batch: &ApplyBatch) -> Result<Vec<RowOutcome>, PortError> {
        self.apply.check().await?;
        self.inner.apply(batch).await
    }

    async fn scan_leftovers(&self, scan: &LeftoverScan) -> Result<LeftoverPage, PortError> {
        self.inner.scan_leftovers(scan).await
    }

    async fn now(&self) -> Result<Timestamp, PortError> {
        self.inner.now().await
    }
}

/// The worker's notification source: a shared `MemoryNotifications` whose `ack` can be
/// failed on its own.
struct GatedAcks {
    inner: MemoryNotifications,
    acks: Faults,
}

#[async_trait]
impl NotificationSource for GatedAcks {
    async fn pending(&self, query: &PendingQuery) -> Result<PendingPage, PortError> {
        self.inner.pending(query).await
    }

    async fn ack(&self, token: FencingToken, items: &[(EntityKey, Seq)]) -> Result<(), PortError> {
        self.acks.check().await?;
        self.inner.ack(token, items).await
    }

    async fn defer(&self, token: FencingToken, items: &[DeferItem]) -> Result<(), PortError> {
        self.inner.defer(token, items).await
    }

    async fn park(&self, token: FencingToken, items: &[ParkItem]) -> Result<(), PortError> {
        self.inner.park(token, items).await
    }

    async fn unpark(
        &self,
        token: FencingToken,
        keys: Option<&[EntityKey]>,
    ) -> Result<u64, PortError> {
        self.inner.unpark(token, keys).await
    }

    async fn stats(&self) -> Result<NotificationStats, PortError> {
        self.inner.stats().await
    }

    async fn longest_silence(
        &self,
        since: Timestamp,
        now: Timestamp,
    ) -> Result<Duration, PortError> {
        self.inner.longest_silence(since, now).await
    }
}

/// A notification sink over a shared `MemoryNotifications` whose `publish` can be
/// failed on its own.
struct GatedSink {
    inner: MemoryNotifications,
    publish: Faults,
}

#[async_trait]
impl NotificationSink for GatedSink {
    async fn publish(&self, notes: &[Notification]) -> Result<Vec<Seq>, PortError> {
        self.publish.check().await?;
        self.inner.publish(notes).await
    }

    async fn heartbeat(&self, receiver: &str, at: Timestamp) -> Result<(), PortError> {
        self.inner.heartbeat(receiver, at).await
    }
}

struct World {
    clock: FakeClock,
    stripe: FakeStripe,
    notes: MemoryNotifications,
    store: MemoryDatastore,
    target: MemoryTarget,
    /// Gates the `apply` of workers made by `worker`.
    apply: Faults,
    /// Gates the `ack` of every worker.
    acks: Faults,
    observer: RecordingObserver,
    settings: Settings,
    halted: BTreeSet<EntityType>,
    generations: BTreeMap<EntityType, Generation>,
}

impl World {
    fn new(kinds: &[EntityType]) -> Self {
        Self::with(kinds, |_| {})
    }

    fn customers() -> Self {
        Self::new(&[EntityType::Customer])
    }

    /// Settings from `with_mappings(kinds)` with a 2 s refetch wait, changed by `edit`;
    /// a table for every mapping.
    fn with(kinds: &[EntityType], edit: impl FnOnce(&mut Settings)) -> Self {
        let clock = FakeClock::new(t(1000));
        let mut settings = with_mappings(kinds);
        settings.schedule.refetch_wait = S(2);
        edit(&mut settings);
        let target = MemoryTarget::new(clock.clone());
        for mapping in settings.mappings.values() {
            target.create_table(mapping);
        }
        Self {
            stripe: FakeStripe::new(platform()),
            notes: MemoryNotifications::new(),
            store: MemoryDatastore::new(),
            target,
            apply: Faults::default(),
            acks: Faults::default(),
            observer: RecordingObserver::new(),
            settings,
            halted: BTreeSet::new(),
            generations: BTreeMap::new(),
            clock,
        }
    }

    fn worker(&self) -> Worker {
        Worker::new(self.deps())
    }

    /// The deps of a worker made by `worker`.
    fn deps(&self) -> WorkerDeps {
        self.deps_on(Arc::new(GatedTarget {
            inner: self.target.clone(),
            apply: self.apply.clone(),
        }))
    }

    fn worker_on(&self, target: Arc<dyn Target>) -> Worker {
        Worker::new(self.deps_on(target))
    }

    fn deps_on(&self, target: Arc<dyn Target>) -> WorkerDeps {
        let clock: Arc<dyn Clock> = Arc::new(self.clock.clone());
        WorkerDeps {
            stripe: Arc::new(self.stripe.clone()),
            source: Arc::new(GatedAcks {
                inner: self.notes.clone(),
                acks: self.acks.clone(),
            }),
            sink: Arc::new(self.notes.clone()),
            store: Arc::new(self.store.clone()),
            target,
            observers: Observers::new(
                PipelineId("p".into()),
                clock.clone(),
                vec![(Delivery::Required, Arc::new(self.observer.clone()))],
            ),
            clock,
            platform: platform(),
            lease: None,
            stop: None,
            units: None,
        }
    }

    fn ctx(&self) -> WorkContext<'_> {
        WorkContext {
            settings: &self.settings,
            halted: &self.halted,
            generations: &self.generations,
            wait: Duration::ZERO,
        }
    }

    fn permit(&self) -> Permit {
        Permit {
            token: FencingToken(1),
            deadline: t(1_000_000),
        }
    }

    /// A worker that reads its permit from `lease` before each target call.
    fn worker_with_lease(&self, lease: watch::Receiver<LeaseStatus>) -> Worker {
        // The lease is given at construction: the worker's `Writer` takes it then.
        Worker::new(WorkerDeps {
            lease: Some(lease),
            ..self.deps()
        })
    }

    /// A worker whose confirming refetches go to `sink`.
    fn worker_with_sink(&self, sink: Arc<dyn NotificationSink>) -> Worker {
        let mut worker = self.worker();
        worker.deps.sink = sink;
        worker
    }

    async fn run(&self, worker: &mut Worker) -> Result<WorkReport, PortError> {
        worker
            .work_once(Some(self.permit()), &self.ctx())
            .await
            .map(|report| report.expect("a permit was given"))
    }

    /// Runs one unit of `worker` in a task, under `permit` and this world's settings.
    fn spawn_unit(
        &self,
        mut worker: Worker,
        permit: Permit,
    ) -> tokio::task::JoinHandle<Result<Option<WorkReport>, PortError>> {
        let settings = self.settings.clone();
        tokio::spawn(async move {
            let (halted, generations) = (BTreeSet::new(), BTreeMap::new());
            let ctx = WorkContext {
                settings: &settings,
                halted: &halted,
                generations: &generations,
                wait: Duration::ZERO,
            };
            worker.work_once(Some(permit), &ctx).await
        })
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    fn advance(&self, d: Duration) {
        self.clock.advance(d);
    }

    fn put(&self, kind: EntityType, object: Value) {
        self.stripe.put(&Scope::Platform, kind, object);
    }

    /// Publishes a notification for `key` observed `age` ago.
    async fn publish(&self, key: &EntityKey, age: Duration, delete_seen: bool) {
        self.notes
            .publish(&[Notification {
                key: key.clone(),
                source: Source::Webhook,
                observed_at: self.now() - age,
                delete_seen,
            }])
            .await
            .unwrap();
    }

    /// Publishes a notification for `key` that is due now.
    async fn notify(&self, key: &EntityKey) {
        self.publish(key, S(2), false).await;
    }

    fn row(&self, key: &EntityKey) -> Option<MemoryRow> {
        self.target.row(
            key.kind.as_str(),
            &RowKey {
                account: key.account.clone(),
                id: key.id.clone(),
            },
        )
    }

    /// Every unparked record, due or not.
    async fn records(&self) -> Vec<PendingRecord> {
        let end = t(1_000_000_000);
        self.notes
            .pending(&PendingQuery {
                first_pending_before: end,
                now: end,
                limit: 1000,
                wait: Duration::ZERO,
                exclude_kinds: vec![],
                exclude_accounts: vec![],
                exclude_keys: vec![],
            })
            .await
            .unwrap()
            .records
    }

    async fn record(&self, key: &EntityKey) -> PendingRecord {
        self.records()
            .await
            .into_iter()
            .find(|r| r.key == *key)
            .expect("the record is pending")
    }

    async fn stats(&self) -> NotificationStats {
        self.notes.stats().await.unwrap()
    }

    /// Marks `key`'s row deleted in the target, as read at `at`.
    async fn mark(&self, key: &EntityKey, at: Timestamp, confirmed: bool) {
        let op = delete_op(key, at, confirmed, &self.settings, FIRST_GENERATION);
        self.target
            .apply(&ApplyBatch {
                deadline: t(1_000_000),
                ops: vec![op],
            })
            .await
            .unwrap();
    }

    /// IDs of the events observed so far that end in `#{tag}`.
    fn event_ids(&self, tag: &str) -> Vec<String> {
        let suffix = format!("#{tag}");
        self.observer
            .events()
            .into_iter()
            .map(|e| e.id)
            .filter(|id| id.ends_with(&suffix))
            .collect()
    }

    fn written(&self) -> Vec<(EntityKey, RowOutcome)> {
        self.observer
            .events()
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::EntityWritten { key, outcome, .. } => Some((key, outcome)),
                _ => None,
            })
            .collect()
    }
}

/// Lets spawned tasks run until `done` holds; panics if it never does.
async fn until(done: impl Fn() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the condition never held");
}

async fn settle() {
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}

// The path.

#[tokio::test]
async fn a_notified_entity_is_fetched_written_and_acked() {
    let w = World::customers();
    let object = json!({"id": "cus_1", "email": "a@b.c"});
    w.put(EntityType::Customer, object.clone());
    w.notify(&cus("cus_1")).await;

    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!((report.read, report.rows_written, report.acked), (1, 1, 1));
    let row = w.row(&cus("cus_1")).unwrap();
    assert_eq!(row.snapshot, object);
    assert_eq!(row.fetched_at, t(1000));
    assert_eq!(row.generation, FIRST_GENERATION);
    assert_eq!(w.stats().await.pending, 0);
    assert_eq!(
        w.event_ids("fetched"),
        ["acct_test/customer/cus_1#n1#fetched"]
    );
    assert_eq!(w.written(), [(cus("cus_1"), RowOutcome::Inserted)]);
    assert_eq!(report.skew, Some(chrono::TimeDelta::zero()));
    assert!(report.last_apply.is_some());
}

#[tokio::test]
async fn no_permit_does_nothing() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    assert_eq!(w.worker().work_once(None, &w.ctx()).await, Ok(None));
    assert_eq!(w.stats().await.pending, 1);
    assert!(w.stripe.requests().is_empty());
}

#[tokio::test]
async fn the_refetch_wait_holds_a_young_notification() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.publish(&cus("cus_1"), Duration::ZERO, false).await;
    let mut worker = w.worker();

    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.read, 0);
    assert_eq!(report.next_due_at, Some(w.now() + S(2)));
    w.advance(Duration::from_millis(1999));
    assert_eq!(w.run(&mut worker).await.unwrap().read, 0);
    assert!(w.stripe.requests().is_empty());

    w.advance(Duration::from_millis(1));
    assert_eq!(w.run(&mut worker).await.unwrap().acked, 1);
    assert!(w.row(&cus("cus_1")).is_some());
}

#[tokio::test]
async fn subscription_items_are_written_with_their_subscription() {
    let w = World::new(&[EntityType::Subscription, EntityType::SubscriptionItem]);
    w.put(
        EntityType::Subscription,
        json!({"id": "sub_1", "items": {"data": [
            {"id": "si_1", "subscription": "sub_1"},
            {"id": "si_2", "subscription": "sub_1"},
        ], "has_more": false}}),
    );
    let sub = key(EntityType::Subscription, "sub_1");
    w.notify(&sub).await;

    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!((report.rows_written, report.acked), (3, 1));
    let sub_row = w.row(&sub).unwrap();
    for id in ["si_1", "si_2"] {
        let item = w.row(&key(EntityType::SubscriptionItem, id)).unwrap();
        assert_eq!(item.snapshot["subscription"], "sub_1");
        assert_eq!(item.fetched_at, sub_row.fetched_at);
    }
    assert_eq!(
        w.event_ids("written"),
        [
            "acct_test/subscription/sub_1#n1#written",
            "acct_test/subscription_item/si_1#n1#written",
            "acct_test/subscription_item/si_2#n1#written",
        ]
    );
}

#[tokio::test]
async fn a_halted_child_type_does_not_pin_its_parent() {
    let mut w = World::new(&[EntityType::Subscription, EntityType::SubscriptionItem]);
    w.halted.insert(EntityType::SubscriptionItem);
    // A truncated list would need a `list` call if the items were fetched.
    w.put(
        EntityType::Subscription,
        json!({"id": "sub_1", "items": {"data": [
            {"id": "si_1", "subscription": "sub_1"},
        ], "has_more": true}}),
    );
    w.put(
        EntityType::SubscriptionItem,
        json!({"id": "si_1", "subscription": "sub_1"}),
    );
    let sub = key(EntityType::Subscription, "sub_1");
    w.notify(&sub).await;

    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!((report.rows_written, report.acked), (1, 1));
    assert!(report.type_errors.is_empty());
    assert!(w.row(&sub).is_some());
    assert!(w.row(&key(EntityType::SubscriptionItem, "si_1")).is_none());
    assert_eq!(w.stripe.requests(), ["retrieve subscription sub_1"]);
    assert_eq!(
        w.event_ids("written"),
        ["acct_test/subscription/sub_1#n1#written"]
    );
    assert_eq!(w.stats().await.pending, 0);
}

#[tokio::test]
async fn a_record_of_an_unmapped_type_is_acked_unfetched() {
    let w = World::customers();
    w.notify(&key(EntityType::Product, "prod_1")).await;
    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!((report.read, report.acked), (1, 1));
    assert!(w.stripe.requests().is_empty());
    assert_eq!(w.stats().await.pending, 0);
}

#[tokio::test]
async fn a_type_fetched_through_its_parent_is_parked() {
    let w = World::new(&[EntityType::Invoice, EntityType::InvoiceLineItem]);
    let line = key(EntityType::InvoiceLineItem, "il_1");
    w.notify(&line).await;
    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!(report.parked, 1);
    assert!(w.stripe.requests().is_empty());
    w.notes.unpark(FencingToken(1), None).await.unwrap();
    assert_eq!(
        w.record(&line).await.last_error.as_deref(),
        Some("fetched through its parent")
    );
    assert_eq!(
        w.event_ids("parked"),
        ["acct_test/invoice_line_item/il_1#n1#parked"]
    );
}

#[tokio::test]
async fn a_halted_type_is_left_pending() {
    let mut w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.halted.insert(EntityType::Customer);
    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!(report.read, 0);
    assert_eq!(report.next_due_at, None);
    assert_eq!(w.stats().await.pending, 1);
    assert!(w.stripe.requests().is_empty());
}

#[tokio::test]
async fn fetches_respect_worker_concurrency() {
    let mut w = World::customers();
    w.settings.limits.worker_concurrency = 4;
    for i in 0..20 {
        let id = format!("cus_{i:02}");
        w.put(EntityType::Customer, json!({ "id": id }));
        w.notify(&cus(&id)).await;
    }
    w.stripe.faults().hold();
    let task = w.spawn_unit(w.worker(), w.permit());
    until(|| w.stripe.faults().calls() == 4).await;
    settle().await;
    assert_eq!(w.stripe.faults().calls(), 4);
    w.stripe.faults().release();
    let report = task.await.unwrap().unwrap().unwrap();
    assert_eq!((report.read, report.acked), (20, 20));
    assert_eq!(w.stripe.faults().calls(), 20);
}

// Deletes.

#[tokio::test]
async fn a_deleted_stub_confirms_the_delete_on_the_row() {
    let w = World::customers();
    let mut worker = w.worker();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.run(&mut worker).await.unwrap();

    w.advance(S(1));
    w.stripe
        .delete(&Scope::Platform, EntityType::Customer, "cus_1", true);
    w.notify(&cus("cus_1")).await;
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.acked, 1);
    let row = w.row(&cus("cus_1")).expect("a delete keeps the row");
    assert_eq!(row.deleted_at, Some(t(1001)));
    assert!(row.delete_confirmed);
    assert_eq!(w.stats().await.pending, 0);
    assert_eq!(
        w.written().last(),
        Some(&(cus("cus_1"), RowOutcome::Deleted))
    );
}

/// Writes cus_1, then makes Stripe answer "not found" for it and runs a unit, which
/// rechecks. Returns the worker.
async fn bare_not_found(w: &World) -> Worker {
    let mut worker = w.worker();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.run(&mut worker).await.unwrap();

    w.stripe
        .delete(&Scope::Platform, EntityType::Customer, "cus_1", false);
    w.notify(&cus("cus_1")).await;
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!((report.rechecks, report.acked), (1, 0));
    assert_eq!(
        w.row(&cus("cus_1")).unwrap().deleted_at,
        None,
        "nothing is marked yet"
    );
    let due = w.now() + S(60);
    assert_eq!(w.record(&cus("cus_1")).await.deferred_until, Some(due));
    assert_eq!(report.next_due_at, Some(due));
    assert_eq!(
        w.event_ids("recheck"),
        ["acct_test/customer/cus_1#n2#recheck"]
    );
    worker
}

#[tokio::test]
async fn a_bare_not_found_is_rechecked_before_anything_is_marked() {
    let w = World::customers();
    let mut worker = bare_not_found(&w).await;

    w.advance(S(59));
    assert_eq!(w.run(&mut worker).await.unwrap().read, 0);
    w.advance(S(1));
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.acked, 1);
    let row = w.row(&cus("cus_1")).unwrap();
    assert_eq!(row.deleted_at, Some(w.now()));
    assert!(!row.delete_confirmed, "a not found is a provisional delete");
    assert_eq!(w.stats().await.pending, 0);
}

#[tokio::test]
async fn a_live_fetch_revives_a_provisional_delete() {
    let w = World::customers();
    let mut worker = bare_not_found(&w).await;
    w.advance(S(60));
    w.run(&mut worker).await.unwrap();
    assert!(w.row(&cus("cus_1")).unwrap().deleted_at.is_some());

    w.advance(S(1));
    w.put(EntityType::Customer, json!({"id": "cus_1", "back": true}));
    w.notify(&cus("cus_1")).await;
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.acked, 1);
    let row = w.row(&cus("cus_1")).unwrap();
    assert_eq!(row.snapshot["back"], true);
    assert_eq!(row.deleted_at, None);
}

#[tokio::test]
async fn a_delete_event_with_a_live_fetch_is_rechecked() {
    let w = World::customers();
    let mut worker = w.worker();
    w.stripe.script_retrieve(
        "cus_1",
        vec![Retrieved::Live(json!({"id": "cus_1", "version": 1}))],
    );
    w.put(EntityType::Customer, json!({"id": "cus_1", "version": 2}));
    w.publish(&cus("cus_1"), S(2), true).await;

    let report = w.run(&mut worker).await.unwrap();
    assert_eq!((report.rechecks, report.rows_written), (1, 0));
    assert!(w.row(&cus("cus_1")).is_none());

    w.advance(S(60));
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.acked, 1);
    assert_eq!(w.row(&cus("cus_1")).unwrap().snapshot["version"], 2);
}

// Failures.

#[tokio::test]
async fn a_transient_fetch_error_defers_with_backoff() {
    let mut w = World::customers();
    w.settings.thresholds.max_entity_attempts = 3;
    let mut worker = w.worker();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;

    w.stripe.faults().fail_next(1, unavailable());
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.deferred, 1);
    assert_eq!(report.next_due_at, Some(w.now() + S(5)));
    let record = w.record(&cus("cus_1")).await;
    assert_eq!(record.attempts, 1);
    assert_eq!(record.last_error.as_deref(), Some("Unavailable: down"));

    w.advance(S(4));
    assert_eq!(w.run(&mut worker).await.unwrap().read, 0);
    w.advance(S(1));
    w.stripe.faults().fail_next(1, unavailable());
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!((report.read, report.deferred), (1, 1));
    assert_eq!(report.next_due_at, Some(w.now() + S(10)));

    w.advance(S(10));
    w.stripe.faults().fail_next(1, unavailable());
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!((report.read, report.parked), (1, 1));
    assert_eq!(w.stats().await.parked, 1);
    assert_eq!(
        w.event_ids("deferred1"),
        ["acct_test/customer/cus_1#n1#deferred1"]
    );
    assert_eq!(w.event_ids("deferred2").len(), 1);
    assert_eq!(w.event_ids("parked").len(), 1);
    assert!(w.row(&cus("cus_1")).is_none());
}

#[tokio::test]
async fn a_projection_error_parks_one_entity_and_the_rest_are_written() {
    let w = World::customers();
    w.stripe
        .script_retrieve("cus_bad", vec![Retrieved::Live(json!({"id": 5}))]);
    w.put(EntityType::Customer, json!({"id": "cus_ok"}));
    w.notify(&cus("cus_bad")).await;
    w.notify(&cus("cus_ok")).await;

    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!((report.parked, report.acked), (1, 1));
    assert!(w.row(&cus("cus_ok")).is_some());
    assert!(w.row(&cus("cus_bad")).is_none());
    w.notes.unpark(FencingToken(1), None).await.unwrap();
    assert_eq!(
        w.record(&cus("cus_bad")).await.last_error.as_deref(),
        Some("column stripe_id: id is number, expected Text")
    );
}

#[tokio::test]
async fn not_permitted_is_a_type_error_and_the_record_stays() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    let denied = PortError::new(PortErrorKind::NotPermitted, "no");
    w.stripe.faults().fail_next(1, denied.clone());

    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!(report.type_errors, [(EntityType::Customer, denied)]);
    assert_eq!((report.acked, report.deferred, report.parked), (0, 0, 0));
    let record = w.record(&cus("cus_1")).await;
    assert_eq!((record.seq, record.attempts), (Seq(1), 0));
    assert_eq!(record.deferred_until, None);
}

#[tokio::test]
async fn a_permanent_target_error_is_a_type_error() {
    let w = World::new(&[EntityType::Customer, EntityType::Product]);
    let target = MemoryTarget::new(w.clock.clone());
    target.create_table(&w.settings.mappings[&EntityType::Customer]);
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.put(EntityType::Product, json!({"id": "prod_1"}));
    w.notify(&cus("cus_1")).await;
    w.notify(&key(EntityType::Product, "prod_1")).await;

    let report = w
        .run(&mut w.worker_on(Arc::new(target.clone())))
        .await
        .unwrap();
    assert_eq!(report.type_errors.len(), 1);
    assert_eq!(report.type_errors[0].0, EntityType::Product);
    assert_eq!(report.acked, 1);
    assert!(
        target
            .row(
                "customer",
                &RowKey {
                    account: platform(),
                    id: "cus_1".into()
                }
            )
            .is_some()
    );
    let left = w.records().await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].key, key(EntityType::Product, "prod_1"));
    assert_eq!(left[0].attempts, 0);
}

#[tokio::test]
async fn unauthorized_ends_the_unit() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.stripe
        .faults()
        .fail_next(1, PortError::new(PortErrorKind::Unauthorized, "bad key"));
    let err = w.run(&mut w.worker()).await.unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Unauthorized);
    assert_eq!(w.record(&cus("cus_1")).await.attempts, 0);
    assert!(w.observer.events().is_empty());
}

// Order of effects.

#[tokio::test]
async fn a_failed_apply_acks_nothing() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.apply.fail_next(1, unavailable());
    let err = w.run(&mut w.worker()).await.unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Unavailable);
    assert!(w.row(&cus("cus_1")).is_none());
    let record = w.record(&cus("cus_1")).await;
    assert_eq!((record.seq, record.attempts), (Seq(1), 0));
    assert!(w.observer.events().is_empty());
}

#[tokio::test]
async fn a_failing_required_observer_acks_nothing() {
    let w = World::customers();
    let mut worker = w.worker();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.observer.faults().fail_next(1, unavailable());

    let err = w.run(&mut worker).await.unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Unavailable);
    assert!(w.row(&cus("cus_1")).is_some());
    assert_eq!(w.record(&cus("cus_1")).await.seq, Seq(1));
    assert!(w.observer.events().is_empty());

    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.acked, 1);
    let ids: Vec<String> = w.observer.events().into_iter().map(|e| e.id).collect();
    assert_eq!(
        ids,
        [
            "acct_test/customer/cus_1#n1#fetched",
            "acct_test/customer/cus_1#n1#written"
        ]
    );
    assert_eq!(w.stats().await.pending, 0);
}

#[tokio::test]
async fn a_repeat_after_a_crash_sends_the_same_event_ids() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.acks.fail_next(1, unavailable());
    assert!(w.run(&mut w.worker()).await.is_err());
    assert_eq!(w.stats().await.pending, 1);

    w.advance(S(1));
    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!(report.acked, 1);
    let written = w.event_ids("written");
    assert_eq!(written.len(), 2);
    assert_eq!(written[0], written[1]);
    assert_eq!(
        w.written(),
        [
            (cus("cus_1"), RowOutcome::Inserted),
            (cus("cus_1"), RowOutcome::Unchanged)
        ]
    );
    assert_eq!(w.stats().await.pending, 0);
}

#[tokio::test]
async fn a_newer_notification_during_processing_keeps_the_entity_pending() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.stripe.faults().hold();
    let task = w.spawn_unit(w.worker(), w.permit());
    until(|| w.stripe.faults().calls() == 1).await;
    w.notify(&cus("cus_1")).await;
    w.stripe.faults().release();
    assert_eq!(task.await.unwrap().unwrap().unwrap().acked, 1);

    let record = w.record(&cus("cus_1")).await;
    assert_eq!(record.seq, Seq(2));
    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!((report.read, report.acked), (1, 1));
    assert_eq!(w.stats().await.pending, 0);
}

#[tokio::test]
async fn a_past_deadline_write_is_retried_not_fenced() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    let mut worker = w.worker();
    let late = Permit {
        token: FencingToken(1),
        deadline: w.now(),
    };
    let err = worker.work_once(Some(late), &w.ctx()).await.unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Unavailable, "{err}");
    assert!(w.row(&cus("cus_1")).is_none());
    let record = w.record(&cus("cus_1")).await;
    assert_eq!((record.seq, record.attempts), (Seq(1), 0));
    assert!(w.observer.events().is_empty());

    // The step is retried under a permit with time left, by the same worker.
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.acked, 1);
    assert!(w.row(&cus("cus_1")).is_some());
    assert!(!worker.take_lease_lapsed(), "late, not lapsed");
}

#[tokio::test]
async fn a_unit_waits_for_the_gate() {
    let w = World::customers();
    let units = Arc::new(tokio::sync::Mutex::new(()));
    let gate = units.clone().lock_owned().await;
    let mut worker = w.worker();
    worker.deps.units = Some(units);

    // A read that finds nothing does not wait for the gate.
    assert_eq!(w.run(&mut worker).await.unwrap().read, 0);

    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    let task = w.spawn_unit(worker, w.permit());
    settle().await;
    assert!(!task.is_finished());
    assert!(w.stripe.requests().is_empty(), "nothing fetched");
    assert!(w.row(&cus("cus_1")).is_none());

    drop(gate);
    let report = task.await.unwrap().unwrap().unwrap();
    assert_eq!((report.read, report.acked), (1, 1));
    assert!(w.row(&cus("cus_1")).is_some());
}

/// A lease held under `token` with `deadline`, as the keeper publishes it.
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
async fn a_unit_that_outlasts_its_first_permit_writes_under_the_renewed_lease() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    let (lease, rx) = watch::channel(held(1, w.now(), w.now() + S(25)));
    let permit = rx.borrow().permit_at(w.now()).unwrap();
    let worker = w.worker_with_lease(rx);
    w.stripe.faults().hold();
    let task = w.spawn_unit(worker, permit);
    until(|| w.stripe.faults().calls() == 1).await;

    // The fetch outlasts the first permit; meanwhile the keeper renews.
    w.advance(S(40));
    lease.send_replace(held(1, w.now() - S(40), w.now() + S(25)));
    w.stripe.faults().release();
    let report = task.await.unwrap().unwrap().unwrap();
    assert_eq!(report.acked, 1);
    assert!(w.row(&cus("cus_1")).is_some());
}

#[tokio::test]
async fn a_unit_whose_token_is_gone_ends_as_lapsed_not_fenced() {
    for later in [LeaseStatus::Standby, held(2, t(1000), t(2000))] {
        let w = World::customers();
        w.put(EntityType::Customer, json!({"id": "cus_1"}));
        w.notify(&cus("cus_1")).await;
        let (lease, rx) = watch::channel(held(1, w.now(), w.now() + S(25)));
        let permit = rx.borrow().permit_at(w.now()).unwrap();
        let mut worker = w.worker_with_lease(rx);
        w.stripe.faults().hold();
        let settings = w.settings.clone();
        let task = tokio::spawn(async move {
            let (halted, generations) = (BTreeSet::new(), BTreeMap::new());
            let ctx = WorkContext {
                settings: &settings,
                halted: &halted,
                generations: &generations,
                wait: Duration::ZERO,
            };
            let result = worker.work_once(Some(permit), &ctx).await;
            (result, worker.take_lease_lapsed())
        });
        until(|| w.stripe.faults().calls() == 1).await;
        lease.send_replace(later.clone());
        w.stripe.faults().release();
        let (result, lapsed) = task.await.unwrap();
        let err = result.unwrap_err();
        // The lease is gone; no store refused the token.
        assert_eq!(err.kind, PortErrorKind::Unavailable, "{later:?}");
        assert!(lapsed, "{later:?}");
        assert!(w.row(&cus("cus_1")).is_none());
        assert_eq!(w.apply.calls(), 0, "no write was tried");
        assert_eq!(w.stats().await.pending, 1);
    }
}

#[tokio::test]
async fn a_fenced_ack_ends_the_unit() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    // A newer holder has acknowledged under a higher token.
    w.notes.ack(FencingToken(5), &[]).await.unwrap();
    let err = w.run(&mut w.worker()).await.unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Fenced);
    assert_eq!(w.stats().await.pending, 1);
}

#[tokio::test]
async fn clock_skew_past_half_the_margin_stops_the_unit() {
    let w = World::customers();
    assert_eq!(w.settings.lease.margin, S(5));
    let ahead = MemoryTarget::new(FakeClock::new(w.now() + S(3)));
    ahead.create_table(&w.settings.mappings[&EntityType::Customer]);
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;

    let err = w
        .run(&mut w.worker_on(Arc::new(ahead.clone())))
        .await
        .unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Unavailable);
    assert!(
        err.message
            .starts_with("target clock differs from the engine's by"),
        "{err}"
    );
    let row_key = RowKey {
        account: platform(),
        id: "cus_1".into(),
    };
    assert!(ahead.row("customer", &row_key).is_none());
    assert_eq!(w.stats().await.pending, 1);

    // Two seconds is within half the margin.
    let near = MemoryTarget::new(FakeClock::new(w.now() + S(2)));
    near.create_table(&w.settings.mappings[&EntityType::Customer]);
    let report = w.run(&mut w.worker_on(Arc::new(near))).await.unwrap();
    assert_eq!(report.skew, Some(chrono::TimeDelta::seconds(2)));
}

#[tokio::test]
async fn the_skew_is_checked_again_after_a_while() {
    let w = World::customers();
    let mut worker = w.worker();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    assert!(w.run(&mut worker).await.unwrap().skew.is_some());

    w.advance(S(9));
    w.notify(&cus("cus_1")).await;
    assert_eq!(w.run(&mut worker).await.unwrap().skew, None);
    w.advance(S(1));
    w.notify(&cus("cus_1")).await;
    assert!(w.run(&mut worker).await.unwrap().skew.is_some());
}

#[tokio::test]
async fn a_stalled_holder_cannot_write_after_a_takeover() {
    let w = World::customers();
    let lock = MemoryLock::new(w.clock.clone());
    let keeper = |holder: &str| {
        LeaseKeeper::new(
            Arc::new(lock.clone()),
            Arc::new(w.clock.clone()),
            PipelineId("p".into()),
            holder.into(),
        )
    };
    let mut a = keeper("a");
    a.tick(&w.settings.lease).await;
    let permit_a = a.status().borrow().permit_at(w.now()).unwrap();

    w.put(EntityType::Customer, json!({"id": "cus_1", "version": 1}));
    w.notify(&cus("cus_1")).await;
    w.apply.hold();
    let task = w.spawn_unit(w.worker(), permit_a);
    until(|| w.apply.calls() == 1).await;

    // A stalls in its apply past its lease; B takes over and writes version 2.
    w.put(EntityType::Customer, json!({"id": "cus_1", "version": 2}));
    w.advance(S(30));
    let mut b = keeper("b");
    b.tick(&w.settings.lease).await;
    w.advance(S(5));
    let permit_b = b.status().borrow().permit_at(w.now()).unwrap();
    assert!(permit_b.token > permit_a.token);
    let mut worker_b = w.worker_on(Arc::new(w.target.clone()));
    let report = worker_b
        .work_once(Some(permit_b), &w.ctx())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.acked, 1);

    w.apply.release();
    // The target refuses the late write; the step fails and nothing is acknowledged.
    let err = task.await.unwrap().unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Unavailable);
    assert_eq!(w.row(&cus("cus_1")).unwrap().snapshot["version"], 2);
}

// Confirming refetch.

fn confirm_after(seconds: u64) -> impl FnOnce(&mut Settings) {
    move |s| s.schedule.confirm_refetch_after = Some(S(seconds))
}

#[tokio::test]
async fn a_changed_write_is_fetched_again_after_the_delay() {
    let w = World::with(&[EntityType::Customer], confirm_after(10));
    let mut worker = w.worker();
    w.put(EntityType::Customer, json!({"id": "cus_1", "version": 1}));
    w.notify(&cus("cus_1")).await;
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.acked, 1);
    let written_at = w.now();
    assert_eq!(report.next_due_at, Some(written_at + S(10)));
    let record = w.record(&cus("cus_1")).await;
    assert_eq!((record.seq, record.delete_seen), (Seq(2), false));

    w.advance(S(9));
    assert_eq!(w.run(&mut worker).await.unwrap().read, 0);
    w.advance(S(1));
    w.put(EntityType::Customer, json!({"id": "cus_1", "version": 2}));
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.read, 1);
    assert_eq!(w.row(&cus("cus_1")).unwrap().snapshot["version"], 2);
    assert_eq!(
        w.written(),
        [
            (cus("cus_1"), RowOutcome::Inserted),
            (cus("cus_1"), RowOutcome::Updated)
        ]
    );
}

#[tokio::test]
async fn a_failing_required_observer_with_confirm_on_keeps_event_ids() {
    let w = World::with(&[EntityType::Customer], confirm_after(10));
    let mut worker = w.worker();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.observer.faults().fail_next(1, unavailable());

    let err = w.run(&mut worker).await.unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Unavailable);
    let record = w.record(&cus("cus_1")).await;
    assert_eq!(record.seq, Seq(1), "no confirm was published");
    assert!(w.row(&cus("cus_1")).is_some());

    w.advance(S(1));
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.acked, 1);
    let ids: Vec<String> = w.observer.events().into_iter().map(|e| e.id).collect();
    assert_eq!(
        ids,
        [
            "acct_test/customer/cus_1#n1#fetched",
            "acct_test/customer/cus_1#n1#written"
        ]
    );
    // The repeat finds the row already written and gets `Unchanged` (design 7.9's
    // known limit). The entity was not marked, so the confirm is still published.
    assert_eq!(w.written()[0].1, RowOutcome::Unchanged);
    assert_eq!(report.next_due_at, Some(w.now() + S(10)));
    let record = w.record(&cus("cus_1")).await;
    assert_eq!(record.seq, Seq(2), "the confirm was published");
}

#[tokio::test]
async fn a_stale_unchanged_write_is_still_confirmed() {
    let w = World::with(&[EntityType::Customer], confirm_after(10));
    let mut worker = w.worker();
    w.put(EntityType::Customer, json!({"id": "cus_1", "version": 1}));
    w.notify(&cus("cus_1")).await;
    w.run(&mut worker).await.unwrap();
    // The first fetch's confirm finds nothing new: the chain ends.
    w.advance(S(10));
    w.run(&mut worker).await.unwrap();
    assert_eq!(w.stats().await.pending, 0);

    // A change is announced, but the fetch reads version 1 again (stale).
    w.advance(S(5));
    w.notify(&cus("cus_1")).await;
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.acked, 1);
    assert_eq!(w.written()[2].1, RowOutcome::Unchanged);
    assert_eq!(report.next_due_at, Some(w.now() + S(10)));
    assert_eq!(w.stats().await.pending, 1, "pending again after the delay");

    w.advance(S(9));
    assert_eq!(w.run(&mut worker).await.unwrap().read, 0);
    w.advance(S(1));
    w.put(EntityType::Customer, json!({"id": "cus_1", "version": 2}));
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.read, 1);
    assert_eq!(w.written()[3].1, RowOutcome::Updated);
    assert_eq!(w.row(&cus("cus_1")).unwrap().snapshot["version"], 2);
}

#[tokio::test]
async fn a_notification_during_the_confirm_window_is_confirmed_itself() {
    let w = World::with(&[EntityType::Customer], confirm_after(10));
    let mut worker = w.worker();
    w.put(EntityType::Customer, json!({"id": "cus_1", "version": 1}));
    w.notify(&cus("cus_1")).await;
    assert_eq!(w.run(&mut worker).await.unwrap().acked, 1);

    // A change is announced inside the confirm window; it merges into the record.
    w.advance(S(9));
    w.notify(&cus("cus_1")).await;
    assert_eq!(
        w.run(&mut worker).await.unwrap().read,
        0,
        "not due before the confirm"
    );

    // At the due time the fetch reads version 1 again (stale).
    w.advance(S(1));
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!((report.read, report.acked), (1, 1));
    assert_eq!(w.written()[1].1, RowOutcome::Unchanged);
    assert_eq!(report.next_due_at, Some(w.now() + S(10)));
    assert_eq!(w.stats().await.pending, 1, "pending again after the delay");

    w.advance(S(10));
    w.put(EntityType::Customer, json!({"id": "cus_1", "version": 2}));
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.read, 1);
    assert_eq!(w.written()[2].1, RowOutcome::Updated);
    assert_eq!(w.row(&cus("cus_1")).unwrap().snapshot["version"], 2);
}

#[tokio::test]
async fn a_failed_confirm_publish_leaves_the_entity_unmarked() {
    let w = World::with(&[EntityType::Customer], confirm_after(10));
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    // The confirm publish goes to a sink that fails once.
    let sink = GatedSink {
        inner: w.notes.clone(),
        publish: Faults::default(),
    };
    sink.publish.fail_next(1, unavailable());
    let mut worker = w.worker_with_sink(Arc::new(sink));
    let err = w.run(&mut worker).await.unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Unavailable);
    assert_eq!(w.record(&cus("cus_1")).await.seq, Seq(1));

    // The repeat writes `Unchanged`; the entity is not marked, so it is confirmed.
    w.advance(S(1));
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(report.acked, 1);
    assert_eq!(w.written().last().unwrap().1, RowOutcome::Unchanged);
    assert_eq!(report.next_due_at, Some(w.now() + S(10)));
    assert_eq!(w.record(&cus("cus_1")).await.seq, Seq(2));
}

#[tokio::test]
async fn a_delete_is_not_confirmed() {
    let w = World::with(&[EntityType::Customer], confirm_after(10));
    w.stripe
        .delete(&Scope::Platform, EntityType::Customer, "cus_1", true);
    w.notify(&cus("cus_1")).await;
    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!(report.acked, 1);
    assert_eq!(w.stats().await.pending, 0);
}

#[tokio::test]
async fn an_unchanged_confirm_schedules_nothing_more() {
    let w = World::with(&[EntityType::Customer], confirm_after(10));
    let mut worker = w.worker();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.run(&mut worker).await.unwrap();
    w.advance(S(10));
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!((report.read, report.acked), (1, 1));
    assert_eq!(w.written()[1].1, RowOutcome::Unchanged);
    assert_eq!(w.stats().await.pending, 0);
}

#[tokio::test]
async fn no_confirm_when_the_setting_is_off() {
    let w = World::customers();
    assert_eq!(w.settings.schedule.confirm_refetch_after, None);
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    w.run(&mut w.worker()).await.unwrap();
    assert_eq!(w.stats().await.pending, 0);
}

// Children with a deleted row (rule 4).

/// A subscription with items `si_1` and `si_2`, notified.
async fn subscription_with_items(w: &World) -> EntityKey {
    w.put(
        EntityType::Subscription,
        json!({"id": "sub_1", "items": {"data": [
            {"id": "si_1", "subscription": "sub_1"},
            {"id": "si_2", "subscription": "sub_1"},
        ], "has_more": false}}),
    );
    let sub = key(EntityType::Subscription, "sub_1");
    w.notify(&sub).await;
    sub
}

#[tokio::test]
async fn a_child_with_a_confirmed_delete_is_not_restored_through_its_parent() {
    let w = World::new(&[EntityType::Subscription, EntityType::SubscriptionItem]);
    let gone = key(EntityType::SubscriptionItem, "si_1");
    w.mark(&gone, t(1), true).await;
    let before = w.row(&gone).unwrap();
    // A stale read of the subscription still lists the deleted item.
    let sub = subscription_with_items(&w).await;

    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!((report.rows_written, report.acked), (3, 1));
    assert!(w.row(&sub).is_some());
    assert_eq!(w.row(&gone).unwrap(), before, "a confirmed delete is final");
    assert!(w.row(&key(EntityType::SubscriptionItem, "si_2")).is_some());
    assert!(w.written().contains(&(gone, RowOutcome::SkippedDeleted)));
}

#[tokio::test]
async fn a_child_with_a_provisional_delete_follows_rule_3() {
    // Read after the delete's evidence: the child is live again.
    let w = World::new(&[EntityType::Subscription, EntityType::SubscriptionItem]);
    let item = key(EntityType::SubscriptionItem, "si_1");
    w.mark(&item, t(1), false).await;
    subscription_with_items(&w).await;
    w.run(&mut w.worker()).await.unwrap();
    let row = w.row(&item).unwrap();
    assert_eq!(row.deleted_at, None);
    assert_eq!(row.snapshot["subscription"], "sub_1");

    // Read before it: the child stays deleted.
    let w = World::new(&[EntityType::Subscription, EntityType::SubscriptionItem]);
    w.mark(&item, t(5000), false).await;
    let before = w.row(&item).unwrap();
    subscription_with_items(&w).await;
    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!((report.rows_written, report.acked), (3, 1));
    assert_eq!(w.row(&item).unwrap(), before);
    assert!(w.written().contains(&(item, RowOutcome::SkippedOlder)));
}

// No tombstones: the row is the record of a delete.

#[tokio::test]
async fn a_unit_reads_and_writes_no_tombstone() {
    let w = World::customers();
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.stripe
        .delete(&Scope::Platform, EntityType::Customer, "cus_2", true);
    w.notify(&cus("cus_1")).await;
    w.notify(&cus("cus_2")).await;

    let calls = w.store.faults().calls();
    let report = w.run(&mut w.worker()).await.unwrap();
    assert_eq!((report.read, report.rows_written, report.acked), (2, 2, 2));
    // The unit's notification calls go to the notification store; it has no state
    // of its own to read or write in the datastore.
    assert_eq!(w.store.faults().calls(), calls, "no datastore call");
    let tombstones = w
        .store
        .scan(&StoreKey("tomb/".into()), None, 100)
        .await
        .unwrap();
    assert!(tombstones.is_empty());
    assert_eq!(w.row(&cus("cus_1")).unwrap().deleted_at, None);
    assert!(w.row(&cus("cus_2")).unwrap().delete_confirmed);
}

#[tokio::test]
async fn a_notification_for_a_confirmed_delete_is_fetched_and_skipped() {
    let w = World::customers();
    let mut worker = w.worker();
    // The worker confirms the delete from a stub.
    w.stripe
        .delete(&Scope::Platform, EntityType::Customer, "cus_1", true);
    w.notify(&cus("cus_1")).await;
    w.run(&mut worker).await.unwrap();
    let before = w.row(&cus("cus_1")).unwrap();
    assert!(before.delete_confirmed);

    // A stale answer: Stripe serves the object again.
    w.advance(S(1));
    w.put(EntityType::Customer, json!({"id": "cus_1"}));
    w.notify(&cus("cus_1")).await;
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(
        w.stripe.requests(),
        ["retrieve customer cus_1", "retrieve customer cus_1"],
        "fetched, with no tombstone to stop it"
    );
    assert_eq!(
        w.written().last(),
        Some(&(cus("cus_1"), RowOutcome::SkippedDeleted))
    );
    assert_eq!(report.acked, 1);
    assert_eq!(w.stats().await.pending, 0);
    assert_eq!(w.row(&cus("cus_1")).unwrap(), before);
}

#[tokio::test]
async fn a_not_found_for_a_provisional_delete_is_rechecked_then_unchanged() {
    let w = World::customers();
    // The worker deletes cus_1 provisionally after a recheck.
    let mut worker = bare_not_found(&w).await;
    w.advance(S(60));
    w.run(&mut worker).await.unwrap();
    let before = w.row(&cus("cus_1")).unwrap();
    assert_eq!(
        (before.deleted_at.is_some(), before.delete_confirmed),
        (true, false)
    );
    let written = w.written().len();

    // Another notification; Stripe still answers "not found".
    w.advance(S(1));
    w.notify(&cus("cus_1")).await;
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!(
        (report.rechecks, report.rows_written, report.acked),
        (1, 0, 0)
    );

    w.advance(S(60));
    let report = w.run(&mut worker).await.unwrap();
    assert_eq!((report.rows_written, report.acked), (1, 1));
    assert_eq!(
        w.written()[written..],
        [(cus("cus_1"), RowOutcome::Unchanged)]
    );
    let row = w.row(&cus("cus_1")).unwrap();
    assert_eq!(
        (row.deleted_at, row.delete_confirmed, row.changed_at),
        (before.deleted_at, false, before.changed_at)
    );
    assert_eq!(row.fetched_at, w.now(), "fetched_at moves forwards");
    assert_eq!(w.stats().await.pending, 0);
}
