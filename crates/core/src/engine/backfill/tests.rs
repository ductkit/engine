use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::engine::apply::op_table;
use crate::engine::lease_keeper::Permit;
use crate::engine::observers::Observers;
use crate::engine::poller::{CursorRecord, GapReport};
use crate::error::{PortError, PortErrorKind};
use crate::fakes::settings::with_mappings;
use crate::fakes::target::MemoryRow;
use crate::fakes::{
    FakeClock, FakeStripe, Faults, MemoryDatastore, MemoryNotifications, MemoryTarget,
    RecordingObserver,
};
use crate::ids::{AccountId, EntityKey, EntityType, FencingToken, Generation, PipelineId, Scope};
use crate::mapping::{ColumnMap, ColumnType, Mapping};
use crate::ports::datastore::{Datastore, StoreKey, StoreOp};
use crate::ports::notify::{NotificationSource, PendingQuery};
use crate::ports::observer::{Delivery, Event, EventKind, Work};
use crate::ports::stripe::{
    EventPage, EventStream, EventsRequest, ListRequest, Page, RetrieveRequest, Retrieved, StripeApi,
};
use crate::ports::target::{
    ApplyBatch, LeftoverPage, LeftoverScan, RemoveDeleted, RowKey, RowOp, RowOutcome, TableReport,
    Target,
};
use crate::rules::notify::PendingRecord;
use crate::rules::pass::{PassDone, PassReason};
use crate::rules::testutil::t;
use crate::settings::Settings;
use crate::state::keys;
use crate::state::passes::{PassRecord, PassState, PassStore, Phase};
use crate::time::{Clock, Timestamp};

use EntityType::{Customer, Product, Subscription, SubscriptionItem};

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

fn cus(i: usize) -> EntityKey {
    key(Customer, &format!("cus_{i:03}"))
}

fn unavailable() -> PortError {
    PortError::new(PortErrorKind::Unavailable, "down")
}

/// A datastore over a shared `MemoryDatastore` whose writes can be failed on their own.
struct GatedWrites {
    inner: MemoryDatastore,
    writes: Faults,
    /// `Some(n)`: the write after the next `n` fails once.
    fail_after: Arc<Mutex<Option<u32>>>,
}

#[async_trait]
impl Datastore for GatedWrites {
    async fn get(&self, keys: &[StoreKey]) -> Result<Vec<Option<Vec<u8>>>, PortError> {
        self.inner.get(keys).await
    }

    async fn scan(
        &self,
        prefix: &StoreKey,
        after: Option<&StoreKey>,
        limit: u32,
    ) -> Result<Vec<(StoreKey, Vec<u8>)>, PortError> {
        self.inner.scan(prefix, after, limit).await
    }

    async fn write(&self, token: FencingToken, ops: &[StoreOp]) -> Result<(), PortError> {
        self.writes.check().await?;
        {
            let mut fail_after = self.fail_after.lock().unwrap();
            match *fail_after {
                Some(0) => {
                    *fail_after = None;
                    return Err(unavailable());
                }
                Some(n) => *fail_after = Some(n - 1),
                None => {}
            }
        }
        self.inner.write(token, ops).await
    }
}

/// A `StripeApi` over a `FakeStripe` that records the cursor of every list request and
/// answers `Invalid` to the first `refusals` requests that carry one (`None`: to all).
struct ListSpy {
    inner: FakeStripe,
    refusals: Mutex<Option<u32>>,
    cursors: Mutex<Vec<Option<String>>>,
}

impl ListSpy {
    fn new(inner: &FakeStripe, refusals: Option<u32>) -> Arc<Self> {
        Arc::new(Self {
            inner: inner.clone(),
            refusals: Mutex::new(refusals),
            cursors: Mutex::new(Vec::new()),
        })
    }

    fn cursors(&self) -> Vec<Option<String>> {
        self.cursors.lock().unwrap().clone()
    }
}

#[async_trait]
impl StripeApi for ListSpy {
    async fn account(&self) -> Result<AccountId, PortError> {
        self.inner.account().await
    }

    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError> {
        self.inner.retrieve(req).await
    }

    async fn list(&self, req: &ListRequest) -> Result<Page, PortError> {
        self.cursors.lock().unwrap().push(req.cursor.clone());
        if req.cursor.is_some() {
            let mut refusals = self.refusals.lock().unwrap();
            let refuse = match *refusals {
                None => true,
                Some(0) => false,
                Some(n) => {
                    *refusals = Some(n - 1);
                    true
                }
            };
            if refuse {
                return Err(PortError::new(PortErrorKind::Invalid, "no such object"));
            }
        }
        self.inner.list(req).await
    }

    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        self.inner.events(req).await
    }
}

/// What the target of backfillers made by `World::backfiller` was asked to do.
#[derive(Default)]
struct Seen {
    ops: Vec<RowOp>,
    scans: Vec<LeftoverScan>,
    removes: Vec<RemoveDeleted>,
    /// Apply batches and removals for this table are refused (`Invalid`), not recorded.
    refuse: Option<String>,
    /// The next removal fails with this error, once, and is not recorded.
    fail_remove: Option<PortError>,
    /// How far the target's clock is ahead of the engine's.
    clock_ahead: Duration,
}

/// A `Target` over a shared `MemoryTarget` that records the ops and scans it is given.
struct TargetSpy {
    inner: MemoryTarget,
    seen: Arc<Mutex<Seen>>,
}

#[async_trait]
impl Target for TargetSpy {
    async fn validate(&self, mappings: &[Mapping]) -> Result<Vec<TableReport>, PortError> {
        self.inner.validate(mappings).await
    }

    async fn apply(&self, batch: &ApplyBatch) -> Result<Vec<RowOutcome>, PortError> {
        {
            let mut seen = self.seen.lock().unwrap();
            let table = batch.ops.first().map(|op| op_table(op).to_string());
            if seen.refuse.is_some() && table == seen.refuse {
                return Err(PortError::new(PortErrorKind::Invalid, "no such column"));
            }
            seen.ops.extend(batch.ops.clone());
        }
        self.inner.apply(batch).await
    }

    async fn scan_leftovers(&self, scan: &LeftoverScan) -> Result<LeftoverPage, PortError> {
        self.seen.lock().unwrap().scans.push(scan.clone());
        self.inner.scan_leftovers(scan).await
    }

    async fn remove_deleted(&self, batch: &RemoveDeleted) -> Result<u32, PortError> {
        {
            let mut seen = self.seen.lock().unwrap();
            if let Some(e) = seen.fail_remove.take() {
                return Err(e);
            }
            if seen.refuse.as_ref() == Some(&batch.table.table) {
                return Err(PortError::new(PortErrorKind::Invalid, "no such column"));
            }
            seen.removes.push(batch.clone());
        }
        self.inner.remove_deleted(batch).await
    }

    async fn now(&self) -> Result<Timestamp, PortError> {
        let ahead = self.seen.lock().unwrap().clock_ahead;
        Ok(self.inner.now().await? + ahead)
    }
}

struct World {
    clock: FakeClock,
    stripe: FakeStripe,
    notes: MemoryNotifications,
    store: MemoryDatastore,
    /// Gates the datastore writes of backfillers made by `backfiller`.
    writes: Faults,
    fail_after: Arc<Mutex<Option<u32>>>,
    target: MemoryTarget,
    seen: Arc<Mutex<Seen>>,
    observer: RecordingObserver,
    settings: Settings,
    halted: BTreeSet<EntityType>,
    generations: BTreeMap<EntityType, Generation>,
    units: Arc<tokio::sync::Mutex<()>>,
}

impl World {
    async fn new(kinds: &[EntityType]) -> Self {
        Self::build(kinds, true, |_| {}).await
    }

    /// Settings from `with_mappings(kinds)` changed by `edit`, a table for every
    /// mapping, and a stored v1 event cursor if `cursor`.
    async fn build(kinds: &[EntityType], cursor: bool, edit: impl FnOnce(&mut Settings)) -> Self {
        let clock = FakeClock::new(t(1000));
        let mut settings = with_mappings(kinds);
        edit(&mut settings);
        let target = MemoryTarget::new(clock.clone());
        for mapping in settings.mappings.values() {
            target.create_table(mapping);
        }
        let w = Self {
            stripe: FakeStripe::new(platform()),
            notes: MemoryNotifications::new(),
            store: MemoryDatastore::new(),
            writes: Faults::default(),
            fail_after: Arc::default(),
            target,
            seen: Arc::default(),
            observer: RecordingObserver::new(),
            settings,
            halted: BTreeSet::new(),
            generations: kinds.iter().map(|k| (*k, Generation(1))).collect(),
            units: Arc::new(tokio::sync::Mutex::new(())),
            clock,
        };
        if cursor {
            let record = CursorRecord {
                created: None,
                polled_at: t(0),
            };
            w.put(
                keys::event_cursor(&Scope::Platform, EventStream::V1),
                &record,
            )
            .await;
        }
        w
    }

    fn backfiller(&self) -> Backfiller {
        self.backfiller_on(Arc::new(self.stripe.clone()))
    }

    fn backfiller_on(&self, stripe: Arc<dyn StripeApi>) -> Backfiller {
        Backfiller::new(self.deps(stripe))
    }

    /// A backfiller that takes a fresh permit from `lease` before each target call.
    fn backfiller_with_lease(&self, lease: watch::Receiver<LeaseStatus>) -> Backfiller {
        Backfiller::new(BackfillDeps {
            lease: Some(lease),
            ..self.deps(Arc::new(self.stripe.clone()))
        })
    }

    fn deps(&self, stripe: Arc<dyn StripeApi>) -> BackfillDeps {
        let clock: Arc<dyn Clock> = Arc::new(self.clock.clone());
        BackfillDeps {
            stripe,
            sink: Arc::new(self.notes.clone()),
            source: Arc::new(self.notes.clone()),
            store: Arc::new(GatedWrites {
                inner: self.store.clone(),
                writes: self.writes.clone(),
                fail_after: self.fail_after.clone(),
            }),
            target: Arc::new(TargetSpy {
                inner: self.target.clone(),
                seen: self.seen.clone(),
            }),
            observers: Observers::new(
                PipelineId("p".into()),
                clock.clone(),
                vec![(Delivery::Required, Arc::new(self.observer.clone()))],
            ),
            clock,
            platform: platform(),
            lease: None,
            units: self.units.clone(),
        }
    }

    fn ctx(&self) -> PassContext<'_> {
        PassContext {
            settings: &self.settings,
            halted: &self.halted,
            generations: &self.generations,
        }
    }

    fn permit() -> Permit {
        Permit {
            token: FencingToken(1),
            deadline: t(1_000_000_000),
        }
    }

    async fn step(&self, bf: &mut Backfiller) -> Result<PassReport, PortError> {
        bf.step(Some(Self::permit()), &self.ctx())
            .await
            .map(|report| report.expect("a permit was given"))
    }

    /// Steps until `Did::Idle`, at most `n` times, advancing the clock a second after
    /// each step.
    async fn run(&self, bf: &mut Backfiller, n: usize) -> Vec<PassReport> {
        let mut reports = Vec::new();
        for _ in 0..n {
            let report = self.step(bf).await.unwrap();
            let idle = report.did == Did::Idle;
            reports.push(report);
            if idle {
                return reports;
            }
            self.clock.advance(S(1));
        }
        panic!("not idle after {n} steps: {reports:?}");
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// Fails the backfillers' datastore write after the next `n`, once.
    fn fail_write_after(&self, n: u32) {
        *self.fail_after.lock().unwrap() = Some(n);
    }

    /// Moves the clock on to `at`.
    fn advance_to(&self, at: Timestamp) {
        self.clock.advance((at - self.now()).to_std().unwrap());
    }

    async fn put<T: serde::Serialize>(&self, key: StoreKey, value: &T) {
        let op = StoreOp::Put {
            key,
            value: serde_json::to_vec(value).unwrap(),
        };
        self.store.write(FencingToken(1), &[op]).await.unwrap();
    }

    /// `n` customers, `cus_000` onwards.
    fn customers(&self, n: usize) {
        for i in 0..n {
            self.stripe.put(
                &Scope::Platform,
                Customer,
                json!({"id": format!("cus_{i:03}")}),
            );
        }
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

    async fn state(&self) -> PassState {
        PassStore { store: &self.store }
            .load(&Scope::Platform)
            .await
            .unwrap()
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

    fn events(&self) -> Vec<Event> {
        self.observer.events()
    }
}

fn dids(reports: &[PassReport]) -> Vec<Did> {
    reports.iter().map(|r| r.did).collect()
}

fn pass_id(kind: EntityType, pass: Timestamp, tag: &str) -> String {
    Event::pass_event_id(&platform(), kind, pass, tag)
}

/// Lets spawned tasks run.
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn a_first_pass_writes_every_listed_row() {
    let w = World::new(&[Customer]).await;
    w.customers(250);
    let mut bf = w.backfiller();
    let reports = w.run(&mut bf, 20).await;
    let dids = dids(&reports);
    assert_eq!(
        dids[..4],
        [Did::Started, Did::Listed, Did::Listed, Did::Listed]
    );
    assert_eq!(dids[dids.len() - 2..], [Did::Completed, Did::Idle]);
    assert_eq!(
        reports[1..4]
            .iter()
            .map(|r| r.rows_written)
            .collect::<Vec<_>>(),
        [100, 100, 50]
    );
    assert!(
        reports
            .iter()
            .all(|r| r.kind.is_none() == (r.did == Did::Idle))
    );

    for i in 0..250 {
        let row = w.row(&cus(i)).expect("a row");
        assert_eq!(row.generation, Generation(1));
        // Started at t(1000); the pages were listed at t(1001), t(1002) and t(1003).
        assert_eq!(row.fetched_at, t(1001 + i as i64 / 100), "cus_{i:03}");
    }
    let state = w.state().await;
    assert!(state.passes.is_empty(), "no pass record is left");
    let done = &state.done[&Customer];
    assert_eq!(
        (done.rows, done.reason, done.generation, done.started_at),
        (250, PassReason::Generation, Generation(1), t(1000))
    );
    assert_eq!(bf.state().unwrap().done, state.done);
    assert!(bf.state().unwrap().passes.is_empty());

    let kinds: Vec<EventKind> = w.events().into_iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds[0],
        EventKind::BackfillStarted {
            kind: Customer,
            account: platform(),
            generation: Generation(1)
        }
    );
    assert_eq!(
        kinds.last().unwrap(),
        &EventKind::BackfillCompleted {
            kind: Customer,
            account: platform(),
            rows: 250
        }
    );
    let progress: Vec<u64> = kinds
        .iter()
        .filter_map(|k| match k {
            EventKind::BackfillProgressed { rows, .. } => Some(*rows),
            _ => None,
        })
        .collect();
    assert_eq!(progress, [100, 200, 250]);
}

#[tokio::test]
async fn nothing_starts_before_the_event_cursor_exists() {
    let w = World::build(&[Customer], false, |_| {}).await;
    w.customers(1);
    let mut bf = w.backfiller();
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!(report.did, Did::Idle);
    assert!(
        report
            .idle_until
            .is_some_and(|at| at <= w.now() + PASS_IDLE)
    );
    assert!(w.stripe.requests().is_empty(), "no list request");
    assert!(w.state().await.passes.is_empty());

    let w = World::build(&[Customer], false, |s| s.stripe.sources.poll_v1 = false).await;
    w.customers(1);
    let mut bf = w.backfiller();
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
}

#[tokio::test]
async fn children_come_from_the_embedded_list_or_their_own_pages() {
    let w = World::new(&[Subscription, SubscriptionItem]).await;
    let embedded: Vec<_> = (0..3)
        .map(|i| json!({"id": format!("si_a{i}"), "subscription": "sub_1"}))
        .collect();
    w.stripe.put(
        &Scope::Platform,
        Subscription,
        json!({"id": "sub_1", "items": {"data": embedded, "has_more": false}}),
    );
    w.stripe.put(
        &Scope::Platform,
        Subscription,
        json!({"id": "sub_2", "items": {"data": [], "has_more": true}}),
    );
    for i in 0..150 {
        w.stripe.put(
            &Scope::Platform,
            SubscriptionItem,
            json!({"id": format!("si_b{i:03}"), "subscription": "sub_2"}),
        );
    }
    let mut bf = w.backfiller();
    w.run(&mut bf, 10).await;

    let items: Vec<EntityKey> = (0..3)
        .map(|i| key(SubscriptionItem, &format!("si_a{i}")))
        .chain((0..150).map(|i| key(SubscriptionItem, &format!("si_b{i:03}"))))
        .collect();
    assert_eq!(items.len(), 153);
    for item in &items {
        assert!(w.row(item).is_some(), "{}", item.id);
    }
    assert!(w.row(&key(Subscription, "sub_2")).is_some());
    let state = w.state().await;
    assert!(state.done.contains_key(&Subscription));
    assert!(state.done.contains_key(&SubscriptionItem));
}

#[tokio::test]
async fn a_repeated_page_sends_the_same_event_ids() {
    let w = World::new(&[Customer]).await;
    w.customers(150);
    let spy = ListSpy::new(&w.stripe, Some(0));
    let mut bf = w.backfiller_on(spy.clone());
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    w.clock.advance(S(1));
    let started = w.events().len();

    // The page's progress save fails: its target write, observers and notifications
    // are done.
    w.writes.fail_next(1, unavailable());
    let err = w.step(&mut bf).await.unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Unavailable);
    let first: HashSet<String> = w.events()[started..].iter().map(|e| e.id.clone()).collect();
    assert_eq!(first.len(), 101, "100 rows written and the progress");
    let rows: Vec<MemoryRow> = (0..100).map(|i| w.row(&cus(i)).unwrap()).collect();

    let repeated = w.events().len();
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!(report.did, Did::Listed);
    assert_eq!(spy.cursors(), [None, None], "the page is listed again");
    let second: HashSet<String> = w.events()[repeated..]
        .iter()
        .map(|e| e.id.clone())
        .collect();
    assert_eq!(first, second);
    let again: Vec<MemoryRow> = (0..100).map(|i| w.row(&cus(i)).unwrap()).collect();
    assert_eq!(rows, again);
    assert!(w.row(&cus(100)).is_none());

    let record = &w.state().await.passes[&Customer];
    assert_eq!((record.rows, record.unit), (100, 1));
    assert_eq!(
        record.phase,
        Phase::Listing {
            cursor: Some("cus_099".into())
        }
    );
}

#[tokio::test]
async fn a_page_does_not_write_back_a_deleted_entity() {
    let w = World::new(&[Customer]).await;
    w.customers(3);
    leftovers::mark_row_deleted(&w, &cus(0), t(0), true).await;
    // Marked with evidence newer than the page's read, at t(1001).
    leftovers::mark_row_deleted(&w, &cus(1), t(5000), false).await;
    leftovers::mark_row_deleted(&w, &cus(2), t(10), false).await;
    let before = [cus(0), cus(1)].map(|key| w.row(&key).unwrap());
    let mut bf = w.backfiller();
    w.run(&mut bf, 10).await;

    // The target decides: a confirmed delete is final, and a provisional one is
    // restored only by a newer read.
    assert_eq!(w.row(&cus(0)).unwrap(), before[0]);
    assert_eq!(w.row(&cus(1)).unwrap(), before[1]);
    assert_eq!(w.row(&cus(2)).unwrap().deleted_at, None);
    assert_eq!(w.state().await.done[&Customer].rows, 3);
}

#[tokio::test]
async fn a_page_waits_for_the_gate() {
    let w = World::new(&[Customer]).await;
    w.customers(1);
    let mut bf = w.backfiller();
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);

    let gate = w.units.clone().lock_owned().await;
    let (settings, halted, generations) =
        (w.settings.clone(), w.halted.clone(), w.generations.clone());
    let task = tokio::spawn(async move {
        let ctx = PassContext {
            settings: &settings,
            halted: &halted,
            generations: &generations,
        };
        bf.step(Some(World::permit()), &ctx).await
    });
    settle().await;
    assert!(!task.is_finished());
    assert_eq!(w.stripe.requests(), ["list customer"]);
    assert!(w.row(&cus(0)).is_none(), "nothing written");
    assert_eq!(w.state().await.passes[&Customer].unit, 0, "nothing saved");

    drop(gate);
    let report = task.await.unwrap().unwrap().unwrap();
    assert_eq!((report.did, report.rows_written), (Did::Listed, 1));
    assert!(w.row(&cus(0)).is_some());
}

#[tokio::test]
async fn a_refused_cursor_restarts_the_listing_once() {
    let w = World::new(&[Customer]).await;
    w.customers(250);
    let spy = ListSpy::new(&w.stripe, Some(1));
    let mut bf = w.backfiller_on(spy.clone());
    let reports = w.run(&mut bf, 20).await;

    let page = |id: &str| Some(id.to_string());
    assert_eq!(
        spy.cursors(),
        [
            None,
            page("cus_099"),
            None,
            page("cus_099"),
            page("cus_199")
        ]
    );
    // The refused request is a unit with no rows.
    assert_eq!((reports[2].did, reports[2].rows_written), (Did::Listed, 0));
    assert!(reports.iter().all(|r| r.type_errors.is_empty()));
    for i in 0..250 {
        assert!(w.row(&cus(i)).is_some(), "cus_{i:03}");
    }
    let done = &w.state().await.done[&Customer];
    assert_eq!(done.started_at, t(1000), "the pass kept its start");

    // A second refusal is a type error, and drops the pass: once the error is cleared,
    // a new pass starts from the first page.
    let w = World::new(&[Customer]).await;
    w.customers(250);
    let mut bf = w.backfiller_on(ListSpy::new(&w.stripe, None));
    let mut errors = Vec::new();
    for _ in 0..6 {
        let report = w.step(&mut bf).await.unwrap();
        if !report.type_errors.is_empty() {
            errors = report.type_errors;
            break;
        }
        w.clock.advance(S(1));
    }
    let kinds: Vec<(EntityType, PortErrorKind)> =
        errors.iter().map(|(k, e)| (*k, e.kind)).collect();
    assert_eq!(kinds, [(Customer, PortErrorKind::Invalid)]);
    assert!(w.state().await.passes.is_empty(), "no pass record is left");
    assert!(bf.state().unwrap().passes.is_empty());

    w.clock.advance(S(1));
    let spy = ListSpy::new(&w.stripe, Some(0));
    let mut bf = w.backfiller_on(spy.clone());
    let reports = w.run(&mut bf, 20).await;
    assert_eq!(reports[0].did, Did::Started);
    assert_eq!(spy.cursors()[0], None, "from the first page");
    for i in 0..250 {
        assert!(w.row(&cus(i)).is_some(), "cus_{i:03}");
    }
    let state = w.state().await;
    assert!(state.passes.is_empty());
    assert!(state.done[&Customer].started_at > t(1000), "a new pass");
}

#[tokio::test]
async fn an_item_that_cannot_be_projected_is_handed_to_the_worker() {
    let w = World::build(&[Customer], true, |s| {
        let mapping = s.mappings.get_mut(&Customer).unwrap();
        mapping.columns.push(ColumnMap {
            path: "balance".into(),
            column: "balance".into(),
            ty: ColumnType::BigInt,
        });
    })
    .await;
    for (id, balance) in [
        ("cus_000", json!(5)),
        ("cus_001", json!("lots")),
        ("cus_002", json!(7)),
    ] {
        w.stripe.put(
            &Scope::Platform,
            Customer,
            json!({"id": id, "balance": balance}),
        );
    }
    let mut bf = w.backfiller();
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!(report.did, Did::Listed);
    assert_eq!((report.handed_over, report.rows_written), (1, 2));

    assert!(w.row(&cus(0)).is_some());
    assert!(w.row(&cus(1)).is_none());
    assert!(w.row(&cus(2)).is_some());
    let records = w.records().await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].key, cus(1));
    assert!(!records[0].delete_seen);
    assert_eq!(records[0].last_observed_at, w.now());
}

#[tokio::test]
async fn a_generation_change_restarts_the_pass() {
    let mut w = World::new(&[Customer]).await;
    w.customers(150);
    let mut bf = w.backfiller();
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    w.clock.advance(S(1));
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Listed);
    w.clock.advance(S(1));

    w.generations.insert(Customer, Generation(2));
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!(report.did, Did::Started);
    let record = &w.state().await.passes[&Customer];
    assert_eq!(record.started_at, w.now());
    assert_eq!(record.unit, 0);
    assert_eq!(record.covers, BTreeMap::from([(Customer, Generation(2))]));

    w.run(&mut bf, 10).await;
    for i in 0..150 {
        assert_eq!(w.row(&cus(i)).unwrap().generation, Generation(2));
    }
    assert_eq!(w.state().await.done[&Customer].generation, Generation(2));
}

#[tokio::test]
async fn a_halted_listed_type_is_set_aside() {
    let mut w = World::new(&[Customer, Product]).await;
    w.customers(150);
    w.stripe
        .put(&Scope::Platform, Product, json!({"id": "prod_1"}));
    let mut bf = w.backfiller();
    let started = w.step(&mut bf).await.unwrap();
    assert_eq!((started.did, started.kind), (Did::Started, Some(Customer)));
    w.clock.advance(S(1));
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Listed);
    w.clock.advance(S(1));

    w.halted.insert(Customer);
    let reports = w.run(&mut bf, 10).await;
    assert_eq!(
        dids(&reports)[..2],
        [Did::Started, Did::Listed],
        "{reports:?}"
    );
    assert!(
        reports
            .iter()
            .all(|r| r.did == Did::Idle || r.kind == Some(Product))
    );
    assert!(w.row(&key(Product, "prod_1")).is_some());
    let state = w.state().await;
    assert!(state.done.contains_key(&Product));
    assert!(!state.done.contains_key(&Customer));
    assert_eq!(
        state.passes[&Customer].phase,
        Phase::Listing {
            cursor: Some("cus_099".into())
        }
    );

    w.halted.clear();
    w.clock.advance(S(1));
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!(
        (report.did, report.kind, report.rows_written),
        (Did::Listed, Some(Customer), 50),
        "resumed from the saved cursor"
    );
    assert_eq!(w.row(&cus(0)).unwrap().fetched_at, t(1001));
    assert!(w.row(&cus(149)).is_some());
}

#[tokio::test]
async fn a_list_that_is_not_permitted_is_a_type_error() {
    let w = World::new(&[Customer]).await;
    w.customers(1);
    let mut bf = w.backfiller();
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    let before = w.state().await.passes[&Customer].clone();

    w.stripe
        .faults()
        .fail_next(1, PortError::new(PortErrorKind::NotPermitted, "no"));
    let report = w.step(&mut bf).await.unwrap();
    let kinds: Vec<(EntityType, PortErrorKind)> = report
        .type_errors
        .iter()
        .map(|(k, e)| (*k, e.kind))
        .collect();
    assert_eq!(kinds, [(Customer, PortErrorKind::NotPermitted)]);
    assert_eq!(report.rows_written, 0);
    assert_eq!(w.state().await.passes[&Customer], before, "nothing saved");
    assert!(w.row(&cus(0)).is_none());
}

#[tokio::test]
async fn a_gap_report_newer_than_the_last_pass_starts_a_backfill() {
    let w = World::new(&[Customer]).await;
    w.customers(1);
    let done = PassDone {
        generation: Generation(1),
        reason: PassReason::Generation,
        started_at: t(500),
        completed_at: t(501),
        rows: 0,
        leftovers: 0,
        children_unseen: false,
    };
    w.put(keys::pass_done(&Scope::Platform, Customer), &done)
        .await;
    let gap = GapReport {
        detected_at: t(900),
        last_polled_at: t(800),
        streams: vec![EventStream::V1],
    };
    w.put(keys::gap_report(&Scope::Platform), &gap).await;

    let mut bf = w.backfiller();
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    assert_eq!(w.state().await.passes[&Customer].reason, PassReason::Gap);
    let started = &w.events()[0];
    assert_eq!(started.id, pass_id(Customer, t(1000), "started"));
    assert_eq!(
        started.kind,
        EventKind::BackfillStarted {
            kind: Customer,
            account: platform(),
            generation: Generation(1)
        }
    );

    w.clock.advance(S(1));
    let reports = w.run(&mut bf, 10).await;
    assert_eq!(dids(&reports).last(), Some(&Did::Idle));
    let state = w.state().await;
    assert_eq!(state.gap, Some(gap), "the report is still stored");
    assert_eq!(state.done[&Customer].reason, PassReason::Gap);
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Idle);
}

#[tokio::test]
async fn a_sweep_is_due_one_interval_after_the_last_pass_started() {
    let w = World::build(&[Customer], true, |s| {
        s.schedule.sweep_interval = Some(S(3600));
    })
    .await;
    w.customers(2);
    let mut bf = w.backfiller();
    w.run(&mut bf, 10).await;

    w.advance_to(t(1000 + 59 * 60));
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!(report.did, Did::Idle);
    let until = report.idle_until.unwrap();
    assert!(until > w.now() && until <= w.now() + PASS_IDLE, "{until}");

    w.advance_to(t(1000 + 3600));
    let sweep_start = w.events().len();
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    assert_eq!(w.state().await.passes[&Customer].reason, PassReason::Sweep);
    w.clock.advance(S(1));
    w.run(&mut bf, 10).await;

    let sweep: Vec<Event> = w.events()[sweep_start..].to_vec();
    assert_eq!(sweep[0].id, pass_id(Customer, t(4600), "started"));
    assert_eq!(
        sweep[0].kind,
        EventKind::SweepStarted {
            kind: Customer,
            account: platform()
        }
    );
    let last = sweep.last().unwrap();
    assert_eq!(last.id, pass_id(Customer, t(4600), "completed"));
    assert_eq!(
        last.kind,
        EventKind::SweepCompleted {
            kind: Customer,
            account: platform(),
            rows: 2,
            leftovers: 0
        }
    );
    assert!(
        !sweep
            .iter()
            .any(|e| matches!(e.kind, EventKind::BackfillProgressed { .. })),
        "a sweep sends no progress"
    );
    assert_eq!(w.state().await.done[&Customer].reason, PassReason::Sweep);
}

fn done_at(started: i64) -> PassDone {
    PassDone {
        generation: Generation(1),
        reason: PassReason::Generation,
        started_at: t(started),
        completed_at: t(started + 1),
        rows: 0,
        leftovers: 0,
        children_unseen: false,
    }
}

#[tokio::test]
async fn of_two_due_sweeps_the_longer_waiting_goes_first() {
    let w = World::build(&[Customer, Product], true, |s| {
        s.schedule.sweep_interval = Some(S(100));
    })
    .await;
    // Customer comes first in `EntityType` order but was swept more recently.
    w.put(keys::pass_done(&Scope::Platform, Customer), &done_at(800))
        .await;
    w.put(keys::pass_done(&Scope::Platform, Product), &done_at(500))
        .await;
    let mut bf = w.backfiller();
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.kind), (Did::Started, Some(Product)));
    assert_eq!(w.state().await.passes[&Product].reason, PassReason::Sweep);
}

#[tokio::test]
async fn a_type_never_done_goes_before_a_due_sweep() {
    let w = World::build(&[Customer, Product], true, |s| {
        s.schedule.sweep_interval = Some(S(100));
    })
    .await;
    w.put(keys::pass_done(&Scope::Platform, Customer), &done_at(100))
        .await;
    let mut bf = w.backfiller();
    let report = w.step(&mut bf).await.unwrap();
    assert_eq!((report.did, report.kind), (Did::Started, Some(Product)));
    assert_eq!(
        w.state().await.passes[&Product].reason,
        PassReason::Generation
    );
}

#[tokio::test]
async fn the_pass_of_a_type_no_longer_mapped_is_deleted() {
    let w = World::new(&[Customer]).await;
    let record = PassRecord {
        reason: PassReason::Backfill,
        started_at: t(10),
        covers: BTreeMap::from([(Product, Generation(1))]),
        phase: Phase::Listing { cursor: None },
        unit: 2,
        rows: 5,
        leftovers: 0,
        restarted: false,
        children_unseen: false,
    };
    w.put(keys::pass(&Scope::Platform, Product), &record).await;
    let mut bf = w.backfiller();
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    assert!(!w.state().await.passes.contains_key(&Product));
    assert!(!bf.state().unwrap().passes.contains_key(&Product));
}

#[tokio::test]
async fn no_permit_does_nothing() {
    let w = World::new(&[Customer]).await;
    w.customers(1);
    let mut bf = w.backfiller();
    assert_eq!(bf.step(None, &w.ctx()).await.unwrap(), None);
    assert!(w.state().await.passes.is_empty());
    assert!(w.events().is_empty());
}

mod leftovers;
mod remove;
mod silence;

#[tokio::test]
async fn a_page_the_target_refuses_in_part_finishes_what_was_applied() {
    use EntityType::{Invoice, InvoiceLineItem};
    let w = World::new(&[Invoice, InvoiceLineItem]).await;
    w.stripe.put(
        &Scope::Platform,
        Invoice,
        json!({"id": "in_1", "lines": {"data": [{"id": "il_1", "invoice": "in_1"}], "has_more": false}}),
    );
    let invoice = key(Invoice, "in_1");
    // Deleted before the pass: the page restores it.
    leftovers::mark_row_deleted(&w, &invoice, t(10), false).await;
    w.seen.lock().unwrap().refuse = Some("invoice_line_item".into());
    let mut bf = w.backfiller();
    assert_eq!(w.step(&mut bf).await.unwrap().did, Did::Started);
    w.clock.advance(S(1));
    let before = w.state().await.passes[&Invoice].clone();

    let report = w.step(&mut bf).await.unwrap();
    let kinds: Vec<(EntityType, PortErrorKind)> = report
        .type_errors
        .iter()
        .map(|(k, e)| (*k, e.kind))
        .collect();
    assert_eq!(kinds, [(InvoiceLineItem, PortErrorKind::Invalid)]);
    assert_eq!(w.row(&invoice).unwrap().deleted_at, None, "restored");
    assert!(w.row(&key(InvoiceLineItem, "il_1")).is_none());
    let work = Work::Page {
        pass: t(1000),
        unit: 0,
    };
    let ids: Vec<String> = w.events().into_iter().map(|e| e.id).collect();
    assert!(ids.contains(&Event::entity_event_id(&invoice, &work, "written")));
    assert!(!ids.contains(&Event::entity_event_id(
        &key(InvoiceLineItem, "il_1"),
        &work,
        "written"
    )));
    assert_eq!(w.state().await.passes[&Invoice], before, "nothing saved");
}
