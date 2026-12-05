use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::oneshot;

use super::*;
use crate::engine::FIRST_GENERATION;
use crate::engine::backfill::REMOVE_DELETED_LIMIT;
use crate::engine::status::StatusHandle;
use crate::engine::status::TypeStatus;
use crate::engine::testutil::finish;
use crate::error::{PortError, PortErrorKind};
use crate::fakes::settings::with_mappings;
use crate::fakes::target::MemoryRow;
use crate::fakes::{
    ControlHandle, FakeClock, FakeStripe, Faults, MemoryDatastore, MemoryLock, MemoryNotifications,
    MemoryTarget, RecordingObserver, StaticConfig, control_channel,
};
use crate::ids::{AccountId, EntityType, FencingToken, Generation, PipelineId, Scope};
use crate::mapping::Mapping;
use crate::ports::control::Command;
use crate::ports::datastore::{Datastore, StoreKey, StoreOp};
use crate::ports::lock::{Lease, Lock};
use crate::ports::notify::NotificationSource;
use crate::ports::notify::{Notification, NotificationSink, Source};
use crate::ports::observer::{Delivery, Event, EventKind, Observer};
use crate::ports::stripe::{
    EventHint, EventPage, EventStream, EventsRequest, ListRequest, Page, RetrieveRequest,
    Retrieved, StripeApi,
};
use crate::ports::target::{
    ApplyBatch, LeftoverPage, LeftoverScan, RemoveDeleted, RowKey, RowOp, RowOutcome, TableRef,
    TableReport, Target,
};
use crate::rules::pass::{PassDone, PassReason};
use crate::rules::testutil::t;
use crate::settings::{Settings, SettingsVersion};
use crate::state::generations::{AppliedMapping, GenerationStore};
use crate::state::keys;
use crate::state::pipeline::{ErrorScope, PipelineState, PipelineStore, RunState};
use crate::time::{Clock, Timestamp};

use EntityType::{Customer, Invoice};

mod commands;
mod snapshots;

const S: fn(u64) -> Duration = Duration::from_secs;

fn platform() -> AccountId {
    AccountId("acct_test".into())
}

fn pipeline() -> PipelineId {
    PipelineId("p".into())
}

/// Runs a future that never waits (the in-memory fakes do not, unless held).
fn ready<T>(f: impl Future<Output = T>) -> T {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    match std::pin::pin!(f).as_mut().poll(&mut cx) {
        std::task::Poll::Ready(v) => v,
        std::task::Poll::Pending => panic!("the fake waited"),
    }
}

/// The rig's lock: a `MemoryLock` that fails every call while `down`.
struct FlakyLock {
    inner: MemoryLock,
    down: Arc<AtomicBool>,
}

impl FlakyLock {
    fn check(&self) -> Result<(), PortError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(PortError::new(PortErrorKind::Unavailable, "lock down"));
        }
        Ok(())
    }
}

#[async_trait]
impl Lock for FlakyLock {
    async fn acquire(
        &self,
        pipeline: &PipelineId,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<Lease>, PortError> {
        self.check()?;
        self.inner.acquire(pipeline, holder, ttl).await
    }

    async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<Lease, PortError> {
        self.check()?;
        self.inner.renew(lease, ttl).await
    }

    async fn release(&self, lease: &Lease) -> Result<(), PortError> {
        self.check()?;
        self.inner.release(lease).await
    }
}

/// The rig's required observer: records what it accepts, refuses everything while `down`.
struct SwitchObserver {
    inner: RecordingObserver,
    down: Arc<AtomicBool>,
}

#[async_trait]
impl Observer for SwitchObserver {
    async fn emit(&self, events: &[Event]) -> Result<(), PortError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(PortError::new(PortErrorKind::Unavailable, "observer down"));
        }
        self.inner.emit(events).await
    }
}

/// A `FakeStripe` with faults of its own on `events`, retrieves and lists, a number of
/// `events` calls that panic, a type whose retrieves are not permitted and one whose
/// lists are not.
struct Rigged {
    inner: FakeStripe,
    events: Faults,
    retrieves: Faults,
    lists: Faults,
    panics: AtomicU32,
    deny: Mutex<Option<EntityType>>,
    deny_lists: Mutex<Option<EntityType>>,
}

impl Rigged {
    fn deny(&self, kind: Option<EntityType>) {
        *self.deny.lock().unwrap() = kind;
    }

    fn deny_lists(&self, kind: Option<EntityType>) {
        *self.deny_lists.lock().unwrap() = kind;
    }
}

#[async_trait]
impl StripeApi for Rigged {
    async fn account(&self) -> Result<AccountId, PortError> {
        self.inner.account().await
    }

    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError> {
        let denied = *self.deny.lock().unwrap() == Some(req.kind);
        if denied {
            return Err(PortError::new(
                PortErrorKind::NotPermitted,
                "the key may not read this type",
            ));
        }
        self.retrieves.check().await?;
        self.inner.retrieve(req).await
    }

    async fn list(&self, req: &ListRequest) -> Result<Page, PortError> {
        // Counted before the denial, so `lists.calls()` counts denied lists too.
        self.lists.check().await?;
        let denied = *self.deny_lists.lock().unwrap() == Some(req.kind);
        if denied {
            return Err(PortError::new(
                PortErrorKind::NotPermitted,
                "the key may not list this type",
            ));
        }
        self.inner.list(req).await
    }

    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        if self
            .panics
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            panic!("an events call panicked");
        }
        self.events.check().await?;
        self.inner.events(req).await
    }
}

/// The rig's target: a `MemoryTarget` whose `validate` and `remove_deleted` have faults
/// of their own.
struct GatedTarget {
    inner: MemoryTarget,
    validate: Faults,
    removes: Faults,
    /// When the removal call with this number (counted by `removes`) has returned,
    /// `removes` is held; zero: never.
    hold_removes_after: Arc<AtomicU64>,
}

#[async_trait]
impl Target for GatedTarget {
    async fn validate(&self, mappings: &[Mapping]) -> Result<Vec<TableReport>, PortError> {
        self.validate.check().await?;
        self.inner.validate(mappings).await
    }

    async fn apply(&self, batch: &ApplyBatch) -> Result<Vec<RowOutcome>, PortError> {
        self.inner.apply(batch).await
    }

    async fn scan_leftovers(&self, scan: &LeftoverScan) -> Result<LeftoverPage, PortError> {
        self.inner.scan_leftovers(scan).await
    }

    async fn remove_deleted(&self, batch: &RemoveDeleted) -> Result<u32, PortError> {
        self.removes.check().await?;
        let removed = self.inner.remove_deleted(batch).await;
        if self.removes.calls() == self.hold_removes_after.load(Ordering::SeqCst) {
            self.removes.hold();
        }
        removed
    }

    async fn now(&self) -> Result<Timestamp, PortError> {
        self.inner.now().await
    }
}

/// The rig's datastore: a `MemoryDatastore` whose writes of the pipeline state have
/// faults of their own, and whose writes of applied mappings fail while `mappings_down`.
struct GatedStore {
    inner: MemoryDatastore,
    state_writes: Faults,
    writes: Faults,
    mappings_down: Arc<AtomicBool>,
}

#[async_trait]
impl Datastore for GatedStore {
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
        let state = |op: &StoreOp| match op {
            StoreOp::Put { key, .. } | StoreOp::Delete { key } => key.0 == keys::PIPELINE_STATE,
        };
        if ops.iter().any(state) {
            self.state_writes.check().await?;
        }
        let mapping = |op: &StoreOp| match op {
            StoreOp::Put { key, .. } | StoreOp::Delete { key } => EntityType::all()
                .iter()
                .any(|kind| keys::applied_mapping(*kind) == *key),
        };
        if ops.iter().any(mapping) && self.mappings_down.load(Ordering::SeqCst) {
            return Err(PortError::new(PortErrorKind::Unavailable, "mappings down"));
        }
        self.writes.check().await?;
        self.inner.write(token, ops).await
    }
}

/// A running `Engine::run`, the way to stop it, its control channel and its status.
struct Instance {
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
    control: ControlHandle,
    status: StatusHandle,
}

impl Instance {
    /// Signals shutdown and waits for `run` to return, driving the clock.
    async fn shutdown(mut self, rig: &Rig) {
        let _ = self.stop.take().expect("not yet stopped").send(());
        finish(&rig.clock, self.task, S(600)).await;
    }
}

struct Rig {
    clock: FakeClock,
    lock: MemoryLock,
    lock_down: Arc<AtomicBool>,
    stripe: FakeStripe,
    notes: MemoryNotifications,
    store: MemoryDatastore,
    target: MemoryTarget,
    config: StaticConfig,
    settings: Settings,
    observer: RecordingObserver,
    observer_down: Arc<AtomicBool>,
    event_ids: AtomicU64,
    /// Checked before each `target.validate`.
    validate: Faults,
    /// Checked before each `target.remove_deleted`.
    removes: Faults,
    /// `removes` is held once the removal call with this number has returned; zero:
    /// never.
    hold_removes_after: Arc<AtomicU64>,
    /// Checked before each datastore write of the pipeline state.
    state_writes: Faults,
    /// Checked before every datastore write, the fence's included.
    writes: Faults,
    /// While true, every datastore write of an applied mapping fails.
    mappings_down: Arc<AtomicBool>,
}

impl Rig {
    fn new(kinds: &[EntityType]) -> Self {
        Self::with(kinds, |_| {})
    }

    /// Settings from `with_mappings(kinds)` changed by `edit`, and a table per mapping.
    fn with(kinds: &[EntityType], edit: impl FnOnce(&mut Settings)) -> Self {
        let rig = Self::bare(kinds, edit);
        for kind in kinds {
            rig.create_table(*kind);
        }
        rig
    }

    /// As `with`, without tables.
    fn bare(kinds: &[EntityType], edit: impl FnOnce(&mut Settings)) -> Self {
        let clock = FakeClock::new(t(1000));
        let mut settings = with_mappings(kinds);
        edit(&mut settings);
        Self {
            lock: MemoryLock::new(clock.clone()),
            lock_down: Arc::default(),
            stripe: FakeStripe::new(platform()),
            notes: MemoryNotifications::new(),
            store: MemoryDatastore::new(),
            target: MemoryTarget::new(clock.clone()),
            config: StaticConfig::new(settings.clone()),
            settings,
            observer: RecordingObserver::new(),
            observer_down: Arc::default(),
            event_ids: AtomicU64::new(0),
            validate: Faults::default(),
            removes: Faults::default(),
            hold_removes_after: Arc::default(),
            state_writes: Faults::default(),
            writes: Faults::default(),
            mappings_down: Arc::default(),
            clock,
        }
    }

    /// For a test about the live path alone: no scheduled sweeps, and a completed pass
    /// stored for every mapped type, so no pass runs unless a demand or a new
    /// generation asks for one.
    fn live(kinds: &[EntityType]) -> Self {
        let rig = Self::with(kinds, no_sweeps);
        rig.passes_done();
        rig
    }

    /// Stores a completed pass on the first generation, started now, for every mapped
    /// type.
    fn passes_done(&self) {
        let now = self.clock.now();
        let done = PassDone {
            generation: FIRST_GENERATION,
            reason: PassReason::Generation,
            started_at: now,
            completed_at: now,
            rows: 0,
            leftovers: 0,
            children_unseen: false,
        };
        let ops: Vec<StoreOp> = self
            .settings
            .mappings
            .keys()
            .map(|kind| StoreOp::Put {
                key: keys::pass_done(&Scope::Platform, *kind),
                value: serde_json::to_vec(&done).unwrap(),
            })
            .collect();
        ready(self.store.write(FencingToken(0), &ops)).unwrap();
    }

    /// Stores the error `id` of `kind`'s type, first seen at `first_seen`, before a start.
    fn store_type_error(&self, id: &str, kind: EntityType, first_seen: Timestamp) {
        let mut state = self.state();
        let component = id.split('/').next().unwrap();
        state.raise(id, ErrorScope::Type(kind), component, "x", "m", first_seen);
        ready(PipelineStore { store: &self.store }.save(FencingToken(0), &state)).unwrap();
    }

    fn create_table(&self, kind: EntityType) {
        self.target.create_table(&self.settings.mappings[&kind]);
    }

    /// Stores a customer object in Stripe, without an event.
    fn put_customer(&self, id: &str) {
        self.stripe.put(
            &Scope::Platform,
            Customer,
            json!({ "id": id, "object": "customer" }),
        );
    }

    /// The list requests made so far.
    fn lists(&self) -> Vec<String> {
        let requests = self.stripe.requests().into_iter();
        requests.filter(|r| r.starts_with("list ")).collect()
    }

    /// A `Rigged` over the rig's `FakeStripe`.
    fn rigged(&self, deny: Option<EntityType>) -> Arc<Rigged> {
        Arc::new(Rigged {
            inner: self.stripe.clone(),
            events: Faults::default(),
            retrieves: Faults::default(),
            lists: Faults::default(),
            panics: AtomicU32::new(0),
            deny: Mutex::new(deny),
            deny_lists: Mutex::new(None),
        })
    }

    fn deps(&self, stripe: Arc<dyn StripeApi>) -> EngineDeps {
        EngineDeps {
            lock: Arc::new(FlakyLock {
                inner: self.lock.clone(),
                down: self.lock_down.clone(),
            }),
            clock: Arc::new(self.clock.clone()),
            stripe,
            sink: Arc::new(self.notes.clone()),
            source: Arc::new(self.notes.clone()),
            store: Arc::new(GatedStore {
                inner: self.store.clone(),
                state_writes: self.state_writes.clone(),
                writes: self.writes.clone(),
                mappings_down: self.mappings_down.clone(),
            }),
            target: Arc::new(GatedTarget {
                inner: self.target.clone(),
                validate: self.validate.clone(),
                removes: self.removes.clone(),
                hold_removes_after: self.hold_removes_after.clone(),
            }),
            config: Arc::new(self.config.clone()),
            control: None,
            observers: vec![(
                Delivery::Required,
                Arc::new(SwitchObserver {
                    inner: self.observer.clone(),
                    down: self.observer_down.clone(),
                }),
            )],
        }
    }

    /// Spawns `Engine::run` over the rig's `FakeStripe`, as holder "a".
    fn start(&self) -> Instance {
        self.start_on(Arc::new(self.stripe.clone()), "a")
    }

    fn start_on(&self, stripe: Arc<dyn StripeApi>, holder: &str) -> Instance {
        self.start_with(stripe, holder, Duration::ZERO)
    }

    /// As `start_on`, with the worker's long-poll wait set to `long_poll`.
    fn start_with(
        &self,
        stripe: Arc<dyn StripeApi>,
        holder: &str,
        long_poll: Duration,
    ) -> Instance {
        let (control, source) = control_channel();
        let mut deps = self.deps(stripe);
        deps.control = Some(Arc::new(source));
        let engine = Engine::new(
            deps,
            EngineOptions {
                pipeline: pipeline(),
                holder: holder.into(),
                long_poll,
            },
        );
        let status = engine.status();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(engine.run(async move {
            let _ = stopped.await;
        }));
        Instance {
            stop: Some(stop),
            task,
            control,
            status,
        }
    }

    /// Sends `command` to `engine` and waits for the reply, driving the clock.
    async fn command(&self, engine: &Instance, command: Command) -> Result<(), String> {
        let control = engine.control.clone();
        let reply = tokio::spawn(async move { control.send(command).await });
        finish(&self.clock, reply, S(600)).await
    }

    /// Advances the clock a second at a time, yielding in between so the engine's tasks
    /// run, until `cond` holds; panics after 10 simulated minutes.
    async fn until(&self, what: &str, cond: impl FnMut() -> bool) {
        self.until_within(what, S(600), cond).await;
    }

    /// As `until`, panicking after `limit` of simulated time.
    async fn until_within(&self, what: &str, limit: Duration, mut cond: impl FnMut() -> bool) {
        let start = self.clock.now();
        loop {
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
            if cond() {
                return;
            }
            let spent = (self.clock.now() - start).to_std().unwrap();
            assert!(spent < limit, "{what}: still not so after {spent:?}");
            self.clock.advance(S(1));
        }
    }

    /// Lets `d` pass on the clock, a second at a time.
    async fn idle(&self, d: Duration) {
        let end = self.clock.now() + d;
        self.until("idle", || self.clock.now() >= end).await;
    }

    /// The v1 poller has polled once, so later events are read.
    async fn polling(&self) {
        self.until("the first poll", || {
            ready(
                self.store
                    .get(&[keys::event_cursor(&Scope::Platform, EventStream::V1)]),
            )
            .unwrap()[0]
                .is_some()
        })
        .await;
    }

    /// Stores an object of `kind` and pushes a v1 `{kind}.updated` event for it.
    fn notify(&self, kind: EntityType, id: &str) {
        self.stripe.put(
            &Scope::Platform,
            kind,
            json!({ "id": id, "object": kind.as_str(), "email": "jo@example.com" }),
        );
        let n = self.event_ids.fetch_add(1, Ordering::SeqCst);
        self.stripe.push_event(
            &Scope::Platform,
            EventStream::V1,
            EventHint {
                event_id: format!("evt_{n}"),
                created: self.clock.now(),
                event_type: format!("{}.updated", kind.as_str()),
                object: kind.as_str().into(),
                object_id: id.into(),
                account: None,
            },
        );
    }

    fn row(&self, kind: EntityType, id: &str) -> Option<MemoryRow> {
        self.target.row(
            kind.as_str(),
            &RowKey {
                account: platform(),
                id: id.into(),
            },
        )
    }

    fn kinds(&self) -> Vec<EventKind> {
        self.observer.events().into_iter().map(|e| e.kind).collect()
    }

    fn count(&self, f: impl Fn(&EventKind) -> bool) -> usize {
        self.kinds().iter().filter(|k| f(k)).count()
    }

    fn halted(&self) -> bool {
        self.count(|k| matches!(k, EventKind::Halted { .. })) > 0
    }

    fn state(&self) -> PipelineState {
        ready(PipelineStore { store: &self.store }.load()).unwrap()
    }

    fn has_error(&self, id: &str) -> bool {
        self.state().errors.contains_key(id)
    }

    fn pending(&self) -> u64 {
        ready(self.notes.stats()).unwrap().pending
    }
}

/// Settings without scheduled sweeps.
fn no_sweeps(s: &mut Settings) {
    s.schedule.sweep_interval = None;
}

/// What `engine`'s status shows for `kind`.
fn type_status(engine: &Instance, kind: EntityType) -> Option<TypeStatus> {
    engine.status.snapshot().types.get(&kind).cloned()
}

/// The last completed pass `engine`'s status shows for `kind`.
fn last_pass(engine: &Instance, kind: EntityType) -> Option<PassDone> {
    type_status(engine, kind).and_then(|t| t.last_pass)
}

fn restarts_of(task: &str) -> impl Fn(&EventKind) -> bool + '_ {
    move |k| matches!(k, EventKind::TaskRestarted { task: t, .. } if t == task)
}

#[tokio::test]
async fn a_started_engine_syncs_a_notified_entity() {
    let rig = Rig::new(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert_eq!(rig.pending(), 0);
    let kinds = rig.kinds();
    assert!(kinds.contains(&EventKind::PipelineStarted));
    assert!(kinds.contains(&EventKind::LeaseAcquired {
        token: FencingToken(1)
    }));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_second_instance_stays_on_standby() {
    let rig = Rig::new(&[Customer]);
    let a = rig.start();
    rig.polling().await;
    let b_stripe = FakeStripe::new(platform());
    let b = rig.start_on(Arc::new(b_stripe.clone()), "b");
    rig.notify(Customer, "cus_1");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    rig.idle(S(60)).await;
    assert!(b_stripe.requests().is_empty());
    assert_eq!(b_stripe.faults().calls(), 0, "not even an account read");
    assert_eq!(
        rig.count(|k| matches!(k, EventKind::LeaseAcquired { .. })),
        1
    );
    b.shutdown(&rig).await;
    a.shutdown(&rig).await;
}

#[tokio::test]
async fn the_new_holder_fences_the_old_token_before_any_work() {
    let rig = Rig::new(&[Customer]);
    let a = rig.start();
    rig.polling().await;
    a.shutdown(&rig).await;
    assert_eq!(rig.pending(), 0, "nothing pending");

    let b = rig.start_on(Arc::new(rig.stripe.clone()), "b");
    rig.until("b holds the lease", || {
        rig.kinds().contains(&EventKind::LeaseAcquired {
            token: FencingToken(2),
        })
    })
    .await;
    let write = ready(rig.store.write(FencingToken(1), &[]));
    assert_eq!(write.unwrap_err().kind, PortErrorKind::Fenced);
    let ack = ready(rig.notes.ack(FencingToken(1), &[]));
    assert_eq!(ack.unwrap_err().kind, PortErrorKind::Fenced);
    b.shutdown(&rig).await;
}

#[tokio::test]
async fn a_lost_lease_stops_work_and_a_new_one_resumes_it() {
    let rig = Rig::new(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    rig.lock_down.store(true, Ordering::SeqCst);
    rig.until("the lease is lost", || {
        rig.kinds().contains(&EventKind::LeaseLost)
    })
    .await;
    rig.notify(Customer, "cus_1");
    rig.idle(S(60)).await;
    assert!(rig.row(Customer, "cus_1").is_none(), "no work on standby");

    rig.lock_down.store(false, Ordering::SeqCst);
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    let kinds = rig.kinds();
    let lost = kinds
        .iter()
        .position(|k| *k == EventKind::LeaseLost)
        .unwrap();
    let acquired: Vec<usize> = kinds
        .iter()
        .enumerate()
        .filter(|(_, k)| matches!(k, EventKind::LeaseAcquired { .. }))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(acquired.len(), 2, "{kinds:?}");
    assert!(acquired[0] < lost && lost < acquired[1], "{kinds:?}");
    assert_eq!(
        rig.count(|k| *k == EventKind::PipelineStarted),
        1,
        "started once per process"
    );
    engine.shutdown(&rig).await;
}

/// When the observer saw the first event of `kind`.
fn first_at(rig: &Rig, f: impl Fn(&EventKind) -> bool) -> Option<Timestamp> {
    rig.observer
        .events()
        .into_iter()
        .find(|e| f(&e.kind))
        .map(|e| e.at)
}

#[tokio::test]
async fn a_task_failing_for_the_threshold_halts() {
    let rig = Rig::new(&[Customer]);
    let threshold = rig.settings.thresholds.halt_failing_task_after;
    assert_eq!(threshold, S(600), "the default");
    let stripe = rig.rigged(None);
    stripe
        .events
        .fail_next(10_000, PortError::new(PortErrorKind::Unavailable, "down"));
    let engine = rig.start_on(stripe.clone(), "a");
    rig.until_within("halted", S(900), || rig.halted()).await;

    // The poller fails at 0, 1, 3, 7, 15, 31 and 63 s, then every 60 s (the backoff
    // cap): the failure at 603 s is the first at or after the threshold.
    let first = first_at(&rig, restarts_of("poller_v1")).unwrap();
    let halted = first_at(&rig, |k| matches!(k, EventKind::Halted { .. })).unwrap();
    assert_eq!((halted - first).to_std().unwrap(), S(603));
    let kinds = rig.kinds();
    assert_eq!(rig.count(restarts_of("poller_v1")), 15, "{kinds:?}");
    let halted = kinds
        .iter()
        .position(|k| matches!(k, EventKind::Halted { .. }))
        .unwrap();
    assert_eq!(
        kinds[halted],
        EventKind::Halted {
            error_id: "poller_v1/unavailable".into()
        }
    );
    let last_restart = kinds.iter().rposition(restarts_of("poller_v1")).unwrap();
    assert!(last_restart < halted);
    let record = rig.state().errors["poller_v1/unavailable"].clone();
    assert_eq!(record.scope, ErrorScope::Pipeline);
    assert_eq!(record.component, "poller_v1");
    assert_eq!(record.kind, "unavailable");
    assert_eq!(rig.state().run_state(false), RunState::Halted);

    let (calls, requests) = (stripe.events.calls(), rig.stripe.requests().len());
    assert_eq!(calls, 16);
    rig.idle(S(120)).await;
    assert_eq!(stripe.events.calls(), calls, "no further events call");
    assert_eq!(rig.stripe.requests().len(), requests);
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_short_outage_is_ridden_out() {
    let rig = Rig::live(&[Customer]);
    let stripe = rig.rigged(None);
    let engine = rig.start_on(stripe.clone(), "a");
    rig.polling().await;
    // Failures at 0, 1, 3, 7, 15, 31, 63 and 123 s: about two minutes of outage.
    stripe
        .events
        .fail_next(8, PortError::new(PortErrorKind::Unavailable, "down"));
    rig.notify(Customer, "cus_1");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert_eq!(rig.count(restarts_of("poller_v1")), 8);
    assert!(!rig.halted());
    assert!(rig.state().errors.is_empty());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_permanent_error_halts_at_once() {
    let rig = Rig::new(&[Customer]);
    let stripe = rig.rigged(None);
    stripe.events.fail_next(
        10_000,
        PortError::new(PortErrorKind::Unauthorized, "bad key"),
    );
    let engine = rig.start_on(stripe.clone(), "a");
    rig.until("halted", || rig.halted()).await;
    assert_eq!(rig.count(restarts_of("poller_v1")), 0);
    assert!(rig.has_error("poller_v1/unauthorized"));
    assert_eq!(stripe.events.calls(), 1);
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn rate_limits_do_not_halt() {
    let rig = Rig::new(&[Customer]);
    let stripe = rig.rigged(None);
    stripe.events.fail_next(
        10,
        PortError::new(
            PortErrorKind::RateLimited { retry_after: None },
            "slow down",
        ),
    );
    let engine = rig.start_on(stripe.clone(), "a");
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert!(stripe.events.calls() > 10);
    assert_eq!(
        rig.count(|k| matches!(k, EventKind::RateLimited { .. })),
        10
    );
    assert_eq!(rig.count(restarts_of("poller_v1")), 0);
    assert!(!rig.halted());
    assert!(rig.state().errors.is_empty());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_type_error_halts_only_that_type() {
    let rig = Rig::new(&[Customer, Invoice]);
    let engine = rig.start_on(rig.rigged(Some(Customer)), "a");
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.notify(Invoice, "in_1");
    rig.until("the error", || {
        rig.has_error("worker/customer/not_permitted")
    })
    .await;
    rig.until("the invoice", || rig.row(Invoice, "in_1").is_some())
        .await;
    rig.idle(S(30)).await;
    assert!(rig.row(Customer, "cus_1").is_none());
    assert_eq!(rig.pending(), 1, "the customer's record stays pending");
    let record = rig.state().errors["worker/customer/not_permitted"].clone();
    assert_eq!(record.scope, ErrorScope::Type(Customer));
    assert_eq!(record.component, "worker");
    assert_eq!(rig.state().run_state(false), RunState::Running);
    assert!(!rig.halted());
    engine.shutdown(&rig).await;

    let rig = Rig::with(&[Customer, Invoice], |s| {
        s.thresholds.halt_pipeline_on_type_error = true
    });
    let engine = rig.start_on(rig.rigged(Some(Customer)), "a");
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.until("halted", || rig.halted()).await;
    assert!(rig.has_error("worker/customer/not_permitted"));
    assert_eq!(rig.state().run_state(true), RunState::Halted);
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_missing_table_halts_its_type_at_start() {
    let rig = Rig::bare(&[Customer, Invoice], |_| {});
    rig.create_table(Invoice);
    let engine = rig.start();
    rig.until("the error", || rig.has_error("target/customer"))
        .await;
    assert_eq!(
        rig.state().errors["target/customer"].scope,
        ErrorScope::Type(Customer)
    );
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.notify(Invoice, "in_1");
    rig.until("the invoice", || rig.row(Invoice, "in_1").is_some())
        .await;
    assert_eq!(rig.pending(), 1, "the customer waits");
    assert!(!rig.halted());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_fixed_mapping_clears_its_own_error() {
    let rig = Rig::bare(&[Customer, Invoice], |_| {});
    rig.create_table(Invoice);
    let engine = rig.start();
    rig.until("the error", || rig.has_error("target/customer"))
        .await;
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.idle(S(30)).await;
    assert!(rig.row(Customer, "cus_1").is_none());

    rig.create_table(Customer);
    rig.config.set(rig.settings.clone());
    rig.until("the customer", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert!(rig.state().errors.is_empty());
    assert!(rig.kinds().contains(&EventKind::ErrorCleared {
        error_id: "target/customer".into()
    }));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_changed_account_halts_and_writes_nothing() {
    let rig = Rig::new(&[Customer]);
    let op = StoreOp::Put {
        key: StoreKey(keys::PIPELINE_ACCOUNT.into()),
        value: serde_json::to_vec("acct_other").unwrap(),
    };
    ready(rig.store.write(FencingToken(0), &[op])).unwrap();
    rig.notify(Customer, "cus_1");
    let engine = rig.start();
    rig.until("halted", || rig.halted()).await;
    rig.idle(S(60)).await;
    assert_eq!(
        rig.state().errors["account/changed"].scope,
        ErrorScope::Pipeline
    );
    assert!(rig.row(Customer, "cus_1").is_none());
    assert!(rig.stripe.requests().is_empty(), "no events read");
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_halted_pipeline_stays_halted_after_a_restart() {
    let rig = Rig::new(&[Customer]);
    let stripe = rig.rigged(None);
    stripe
        .events
        .fail_next(1, PortError::new(PortErrorKind::Unauthorized, "bad key"));
    let first = rig.start_on(stripe, "a");
    rig.until("halted", || rig.halted()).await;
    first.shutdown(&rig).await;

    let fresh = FakeStripe::new(platform());
    let second = rig.start_on(Arc::new(fresh.clone()), "a");
    rig.until("the second session", || {
        rig.count(|k| matches!(k, EventKind::LeaseAcquired { .. })) == 2
    })
    .await;
    rig.idle(S(120)).await;
    assert_eq!(fresh.faults().calls(), 0, "no Stripe request at all");
    assert!(rig.has_error("poller_v1/unauthorized"));
    second.shutdown(&rig).await;
}

#[tokio::test]
async fn a_panicking_step_is_restarted() {
    let rig = Rig::new(&[Customer]);
    let stripe = rig.rigged(None);
    stripe.panics.store(1, Ordering::SeqCst);
    let engine = rig.start_on(stripe.clone(), "a");
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert_eq!(stripe.panics.load(Ordering::SeqCst), 0, "it did panic");
    assert!(rig.kinds().contains(&EventKind::TaskRestarted {
        task: "poller_v1".into(),
        restarts: 1
    }));
    assert!(rig.state().errors.is_empty());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn shutdown_stops_work_before_the_release() {
    let rig = Rig::live(&[Customer]);
    let mut engine = rig.start();
    rig.polling().await;
    rig.target.faults().hold();
    let calls = rig.target.faults().calls();
    rig.notify(Customer, "cus_1");
    rig.until("a unit reaches the target", || {
        rig.target.faults().calls() > calls
    })
    .await;

    let _ = engine.stop.take().unwrap().send(());
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert!(
        !engine.task.is_finished(),
        "the unit under way finishes first"
    );
    let meanwhile = ready(rig.lock.acquire(&pipeline(), "next", S(30))).unwrap();
    assert!(meanwhile.is_none(), "the lease is kept until the unit ends");
    rig.target.faults().release();
    finish(&rig.clock, engine.task, S(60)).await;
    assert!(rig.row(Customer, "cus_1").is_some());

    let next = ready(rig.lock.acquire(&pipeline(), "next", S(30)))
        .unwrap()
        .expect("the lease was released");
    assert!(next.previous_released_cleanly);
}

#[tokio::test]
async fn a_shutdown_while_a_halt_stops_the_loops_keeps_the_grace() {
    let rig = Rig::live(&[Customer]);
    let stripe = rig.rigged(None);
    let mut engine = rig.start_on(stripe.clone(), "a");
    rig.polling().await;
    rig.target.faults().hold();
    let calls = rig.target.faults().calls();
    rig.notify(Customer, "cus_1");
    rig.until("a unit reaches the target", || {
        rig.target.faults().calls() > calls
    })
    .await;
    stripe
        .events
        .fail_next(1, PortError::new(PortErrorKind::Unauthorized, "bad key"));
    rig.until("halted", || rig.halted()).await;

    // The halt is waiting for the held unit; a shutdown now must wait for it too.
    let _ = engine.stop.take().unwrap().send(());
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert!(!engine.task.is_finished());
    rig.target.faults().release();
    finish(&rig.clock, engine.task, S(60)).await;
    assert!(
        rig.row(Customer, "cus_1").is_some(),
        "the unit was not aborted"
    );
}

#[tokio::test]
async fn a_required_observer_outage_stalls_and_then_recovers() {
    let rig = Rig::new(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    rig.observer_down.store(true, Ordering::SeqCst);
    rig.notify(Customer, "cus_1");
    rig.notify(Customer, "cus_2");
    rig.until("the rows", || {
        rig.row(Customer, "cus_1").is_some() && rig.row(Customer, "cus_2").is_some()
    })
    .await;
    rig.idle(S(20)).await;
    assert_eq!(rig.pending(), 2, "nothing acked while the observer is down");

    rig.observer_down.store(false, Ordering::SeqCst);
    rig.until("the backlog drains", || rig.pending() == 0).await;
    assert!(!rig.halted());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_session_step_that_keeps_failing_halts_and_stops_the_loops() {
    // The step fails at 0, 1, 3 and 7 s; the last is past the threshold.
    let rig = Rig::with(&[Customer], |s| s.thresholds.halt_failing_task_after = S(5));
    let engine = rig.start();
    rig.polling().await;
    let unavailable = PortError::new(PortErrorKind::Unavailable, "target down");
    rig.validate.fail_next(10_000, unavailable);
    // A new version: the types are checked again, with the loops running.
    rig.config.set(rig.settings.clone());
    rig.until("halted", || rig.halted()).await;

    assert_eq!(rig.count(restarts_of("session")), 3);
    assert_eq!(
        rig.kinds()
            .into_iter()
            .find(|k| matches!(k, EventKind::Halted { .. })),
        Some(EventKind::Halted {
            error_id: "session/unavailable".into()
        })
    );
    assert!(rig.has_error("session/unavailable"));
    rig.idle(S(5)).await;
    let requests = rig.stripe.requests().len();
    rig.idle(S(120)).await;
    assert_eq!(
        rig.stripe.requests().len(),
        requests,
        "no Stripe call: {:?} {:?}",
        rig.stripe.requests(),
        rig.kinds()
    );
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_halt_whose_save_keeps_failing_still_stops_the_loops() {
    let rig = Rig::new(&[Customer]);
    let stripe = rig.rigged(None);
    let engine = rig.start_on(stripe.clone(), "a");
    rig.polling().await;
    let unavailable = PortError::new(PortErrorKind::Unavailable, "store down");
    rig.state_writes.fail_next(10_000, unavailable);
    stripe
        .events
        .fail_next(1, PortError::new(PortErrorKind::Unauthorized, "bad key"));
    rig.until("halted", || rig.halted()).await;
    assert!(rig.state().errors.is_empty(), "the halt was never saved");

    // The worker must be stopped too: a notification is not synced.
    rig.stripe.put(
        &Scope::Platform,
        Customer,
        json!({ "id": "cus_1", "object": "customer" }),
    );
    let note = Notification {
        key: crate::ids::EntityKey {
            account: platform(),
            kind: Customer,
            id: "cus_1".into(),
        },
        source: Source::Webhook,
        observed_at: rig.clock.now(),
        delete_seen: false,
    };
    ready(rig.notes.publish(&[note])).unwrap();
    rig.idle(S(120)).await;
    assert!(rig.row(Customer, "cus_1").is_none());
    assert!(rig.stripe.requests().is_empty(), "no retrieve");
    engine.shutdown(&rig).await;
}

/// Publishes a due notification for each of `ids`, of type `kind`, with its object stored
/// in Stripe.
fn publish_due(rig: &Rig, kind: EntityType, ids: &[String]) {
    let notes: Vec<Notification> = ids
        .iter()
        .map(|id| {
            rig.stripe.put(
                &Scope::Platform,
                kind,
                json!({ "id": id, "object": kind.as_str() }),
            );
            Notification {
                key: crate::ids::EntityKey {
                    account: platform(),
                    kind,
                    id: id.clone(),
                },
                source: Source::Webhook,
                observed_at: rig.clock.now(),
                delete_seen: false,
            }
        })
        .collect();
    ready(rig.notes.publish(&notes)).unwrap();
}

/// The health of `task` in `engine`'s status snapshot.
fn health_of(engine: &Instance, task: TaskName) -> Option<crate::engine::TaskHealth> {
    engine
        .status
        .snapshot()
        .tasks
        .into_iter()
        .find(|h| h.task == task)
}

#[tokio::test]
async fn a_unit_that_outlasts_the_lease_window_still_completes() {
    // The default lease (30 s, margin 5 s) and one Stripe call a second: a unit of 40
    // entities takes longer than the window left on the permit it starts with.
    let rig = Rig::with(&[Customer], |s| {
        no_sweeps(s);
        s.limits.api_rps = 1.0;
    });
    rig.passes_done();
    let lease = crate::settings::LeaseSettings::default();
    assert_eq!(
        (rig.settings.lease.duration, rig.settings.lease.margin),
        (lease.duration, lease.margin)
    );
    let ids: Vec<String> = (0..40).map(|i| format!("cus_{i:02}")).collect();
    publish_due(&rig, Customer, &ids);
    let engine = rig.start();
    rig.until("every row", || {
        ids.iter().all(|id| rig.row(Customer, id).is_some())
    })
    .await;
    assert_eq!(rig.pending(), 0);
    assert_eq!(rig.state().run_state(false), RunState::Running);
    assert!(
        !rig.kinds().contains(&EventKind::LeaseLost),
        "{:?}",
        rig.kinds()
    );
    assert_eq!(
        rig.count(|k| matches!(k, EventKind::LeaseAcquired { .. })),
        1
    );
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_fenced_session_makes_the_keeper_take_a_new_token() {
    let rig = Rig::new(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    // The store answers `Fenced` once, while the lock still shows token 1 held.
    rig.state_writes.fail_next(
        1,
        PortError::new(PortErrorKind::Fenced, "a newer token wrote"),
    );
    assert!(
        rig.command(&engine, Command::Pause { reason: "x".into() })
            .await
            .is_err()
    );
    rig.until("the reason is shown", || {
        health_of(&engine, TaskName::Session)
            .and_then(|h| h.last_error)
            .is_some_and(|e| e.contains("token 1 was fenced"))
    })
    .await;

    // The keeper gives the token up; once its lease expires it takes a new one.
    rig.until("a new token", || {
        rig.kinds().contains(&EventKind::LeaseAcquired {
            token: FencingToken(2),
        })
    })
    .await;
    rig.notify(Customer, "cus_1");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert_eq!(
        health_of(&engine, TaskName::Session)
            .unwrap()
            .consecutive_failures,
        0
    );
    engine.shutdown(&rig).await;
}

/// Gives the customer mapping an API version the engine does not vendor.
fn unvendored(s: &mut Settings) {
    s.mappings.get_mut(&Customer).unwrap().api_version =
        crate::ids::ApiVersion("2020-01-01".into());
}

#[tokio::test]
async fn clearing_all_errors_does_not_sync_a_type_with_a_bad_mapping() {
    let rig = Rig::with(&[Customer, Invoice], unvendored);
    let engine = rig.start();
    rig.until("the error", || rig.has_error("settings/customer"))
        .await;
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.notify(Invoice, "in_1");
    rig.until("the invoice", || rig.row(Invoice, "in_1").is_some())
        .await;

    let all = Command::ClearError { error_id: None };
    assert_eq!(rig.command(&engine, all).await, Ok(()));
    rig.idle(S(30)).await;
    assert!(
        rig.row(Customer, "cus_1").is_none(),
        "the bad mapping was used"
    );
    assert!(rig.has_error("settings/customer"), "the error is back");
    assert_eq!(rig.pending(), 1, "the customer waits");
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_type_with_a_problem_is_not_worked_before_its_error_is_raised() {
    let rig = Rig::new(&[Customer, Invoice]);
    let engine = rig.start();
    rig.polling().await;
    // A new version breaks the customer mapping, and the target's check of it fails
    // for a while, so the session cannot finish checking the types.
    rig.validate
        .fail_next(4, PortError::new(PortErrorKind::Unavailable, "target down"));
    let mut bad = rig.settings.clone();
    unvendored(&mut bad);
    rig.config.set(bad);
    rig.notify(Customer, "cus_1");
    rig.idle(S(10)).await;
    assert!(rig.row(Customer, "cus_1").is_none(), "worked meanwhile");
    assert!(
        rig.has_error("settings/customer"),
        "raised though the validate failed"
    );
    rig.idle(S(30)).await;
    assert!(rig.row(Customer, "cus_1").is_none());
    assert!(!rig.halted());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn an_aborted_unit_keeps_the_lease_from_a_clean_release() {
    let rig = Rig::live(&[Customer]);
    let mut engine = rig.start();
    rig.polling().await;
    rig.target.faults().hold();
    let calls = rig.target.faults().calls();
    rig.notify(Customer, "cus_1");
    rig.until("a unit reaches the target", || {
        rig.target.faults().calls() > calls
    })
    .await;

    // The unit never finishes: it is aborted when the grace runs out.
    let _ = engine.stop.take().unwrap().send(());
    finish(&rig.clock, engine.task, SHUTDOWN_GRACE + S(30)).await;
    let now = ready(rig.lock.acquire(&pipeline(), "next", S(30))).unwrap();
    assert!(now.is_none(), "not released: its write may be in flight");
    rig.clock.advance(S(30));
    let next = ready(rig.lock.acquire(&pipeline(), "next", S(30)))
        .unwrap()
        .expect("the lease expired");
    assert!(!next.previous_released_cleanly);
    rig.target.faults().release();
}

/// The fake clock's time since `at`.
fn since(rig: &Rig, at: Timestamp) -> Duration {
    (rig.clock.now() - at).to_std().unwrap()
}

// The fake notification store's long-poll waits on real time (5 s here), far longer
// than the test takes, so it ends only when woken by a publish or cut short by the
// engine; the fake clock moves meanwhile.
#[tokio::test]
async fn a_long_poll_is_woken_by_work_and_cut_short_by_pause_and_shutdown() {
    let rig = Rig::live(&[Customer]);
    let engine = rig.start_with(Arc::new(rig.stripe.clone()), "a", S(5));
    rig.polling().await;

    // A notification published while the worker waits is worked at once.
    rig.stripe.put(
        &Scope::Platform,
        Customer,
        json!({ "id": "cus_1", "object": "customer" }),
    );
    let at = rig.clock.now();
    let note = Notification {
        key: crate::ids::EntityKey {
            account: platform(),
            kind: Customer,
            id: "cus_1".into(),
        },
        source: Source::Webhook,
        observed_at: at - S(10),
        delete_seen: false,
    };
    ready(rig.notes.publish(&[note])).unwrap();
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert!(since(&rig, at) <= S(1), "took {:?}", since(&rig, at));

    // A pause and a shutdown do not wait out the long-poll under way.
    let at = rig.clock.now();
    let pause = Command::Pause {
        reason: "maintenance".into(),
    };
    assert_eq!(rig.command(&engine, pause).await, Ok(()));
    assert!(
        since(&rig, at) <= S(1),
        "the pause took {:?}",
        since(&rig, at)
    );
    assert_eq!(rig.command(&engine, Command::Resume).await, Ok(()));
    rig.idle(S(2)).await;

    let at = rig.clock.now();
    engine.shutdown(&rig).await;
    assert!(
        since(&rig, at) <= S(1),
        "the shutdown took {:?}",
        since(&rig, at)
    );
    let next = ready(rig.lock.acquire(&pipeline(), "next", S(30)))
        .unwrap()
        .expect("released");
    assert!(next.previous_released_cleanly, "no unit was aborted");
    assert!(!rig.halted());
}

fn unavailable(what: &str) -> PortError {
    PortError::new(PortErrorKind::Unavailable, what.to_owned())
}

/// Lets more than the default halt threshold pass, a second at a time.
async fn outlast_the_threshold(rig: &Rig) {
    assert_eq!(rig.settings.thresholds.halt_failing_task_after, S(600));
    rig.idle(S(350)).await;
    rig.idle(S(350)).await;
}

#[tokio::test]
async fn a_streak_ends_when_a_failed_state_save_succeeds() {
    let rig = Rig::new(&[Customer, Invoice]);
    let engine = rig.start_on(rig.rigged(Some(Customer)), "a");
    rig.polling().await;
    // A raise while the loops run: its save fails, and so does the session's first
    // try to save it again; the next try succeeds.
    rig.state_writes.fail_next(2, unavailable("store down"));
    rig.notify(Customer, "cus_1");
    rig.until("the error is saved", || {
        rig.has_error("worker/customer/not_permitted")
    })
    .await;
    let session = health_of(&engine, TaskName::Session).unwrap();
    assert!(session.restarts >= 1, "a session step failed: {session:?}");

    // Long after, one transient failure of a session step is retried.
    outlast_the_threshold(&rig).await;
    rig.validate.fail_next(1, unavailable("target down"));
    rig.config.set(rig.settings.clone());
    rig.idle(S(10)).await;
    assert!(!rig.halted(), "{:?}", rig.kinds());
    assert!(!rig.has_error("session/unavailable"));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_fenced_session_does_not_start_a_streak() {
    let rig = Rig::new(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    rig.state_writes.fail_next(
        1,
        PortError::new(PortErrorKind::Fenced, "a newer token wrote"),
    );
    // The lock goes away with it, so this instance stays on standby a long while.
    rig.lock_down.store(true, Ordering::SeqCst);
    assert!(
        rig.command(&engine, Command::Pause { reason: "x".into() })
            .await
            .is_err()
    );
    outlast_the_threshold(&rig).await;

    // Back: the first fence write fails once, and is retried.
    rig.writes.fail_next(1, unavailable("store down"));
    rig.lock_down.store(false, Ordering::SeqCst);
    rig.until("a new token", || {
        rig.kinds().contains(&EventKind::LeaseAcquired {
            token: FencingToken(2),
        })
    })
    .await;
    rig.idle(S(5)).await;
    assert!(!rig.halted(), "{:?}", rig.kinds());
    assert!(!rig.has_error("session/unavailable"));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_streak_does_not_span_a_pause() {
    let rig = Rig::new(&[Customer]);
    let stripe = rig.rigged(None);
    let engine = rig.start_on(stripe.clone(), "a");
    rig.polling().await;
    stripe.events.fail_next(1, unavailable("down"));
    rig.until("the poll fails", || {
        rig.count(restarts_of("poller_v1")) == 1
    })
    .await;
    // Paused before the retry, for longer than the threshold.
    let pause = Command::Pause {
        reason: "maintenance".into(),
    };
    assert_eq!(engine.control.send(pause).await, Ok(()));
    outlast_the_threshold(&rig).await;

    // The first poll after the resume fails once more: retried, no halt.
    stripe.events.fail_next(1, unavailable("down"));
    assert_eq!(engine.control.send(Command::Resume).await, Ok(()));
    rig.until("the poll fails again", || {
        rig.count(restarts_of("poller_v1")) == 2
    })
    .await;
    rig.idle(S(5)).await;
    assert!(!rig.halted(), "{:?}", rig.kinds());
    assert!(rig.state().errors.is_empty());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_lapsed_lease_ends_the_session_as_lost_and_keeps_the_token() {
    let rig = Rig::live(&[Customer]);
    let stripe = rig.rigged(None);
    let engine = rig.start_on(stripe.clone(), "a");
    rig.polling().await;
    stripe.retrieves.hold();
    rig.notify(Customer, "cus_1");
    rig.until("a unit is fetching", || stripe.retrieves.calls() > 0)
        .await;

    // The renewals fail until the deadline passes; then the unit goes on and finds no
    // permit for its token.
    rig.lock_down.store(true, Ordering::SeqCst);
    rig.until("past the deadline", || {
        engine.status.snapshot().lease.is_none()
    })
    .await;
    stripe.retrieves.release();
    rig.lock_down.store(false, Ordering::SeqCst);

    // A late renew wins the same lease back: the token was not given up.
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    let acquired: Vec<EventKind> = rig
        .kinds()
        .into_iter()
        .filter(|k| matches!(k, EventKind::LeaseAcquired { .. }))
        .collect();
    let one = EventKind::LeaseAcquired {
        token: FencingToken(1),
    };
    assert_eq!(acquired, [one.clone(), one]);
    let session = health_of(&engine, TaskName::Session).unwrap();
    assert!(
        session
            .last_error
            .as_ref()
            .is_none_or(|e| !e.contains("fenced")),
        "{session:?}"
    );
    // The lapsed unit ended its loop as lost; it was not a failed step.
    assert_eq!(rig.count(restarts_of("worker")), 0, "{:?}", rig.kinds());
    let worker = health_of(&engine, TaskName::Worker).unwrap();
    assert_eq!(worker.restarts, 0, "{worker:?}");
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_session_streak_does_not_span_a_pause() {
    let rig = Rig::new(&[Customer]);
    // The account read, the session's last start step, fails once.
    rig.stripe.faults().fail_next(1, unavailable("stripe down"));
    let engine = rig.start();
    rig.until("the account read fails", || {
        rig.count(restarts_of("session")) == 1
    })
    .await;
    // Paused before the retry, for longer than the threshold.
    let pause = Command::Pause {
        reason: "maintenance".into(),
    };
    assert_eq!(engine.control.send(pause).await, Ok(()));
    outlast_the_threshold(&rig).await;

    // On resume the account read fails once more: retried, no halt.
    rig.stripe.faults().fail_next(1, unavailable("stripe down"));
    assert_eq!(engine.control.send(Command::Resume).await, Ok(()));
    rig.polling().await;
    assert_eq!(rig.count(restarts_of("session")), 2, "{:?}", rig.kinds());
    assert!(!rig.halted(), "{:?}", rig.kinds());
    assert!(rig.state().errors.is_empty());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn an_account_step_failing_continuously_still_halts() {
    let rig = Rig::new(&[Customer]);
    rig.stripe
        .faults()
        .fail_next(10_000, unavailable("stripe down"));
    let engine = rig.start();
    rig.until_within("halted", S(900), || rig.halted()).await;
    let first = first_at(&rig, restarts_of("session")).unwrap();
    let halted = first_at(&rig, |k| matches!(k, EventKind::Halted { .. })).unwrap();
    assert_eq!((halted - first).to_std().unwrap(), S(603));
    assert!(rig.has_error("session/unavailable"));
    engine.shutdown(&rig).await;
}

/// Adds an `email` column to the customer mapping.
fn with_email(s: &mut Settings) {
    s.mappings
        .get_mut(&Customer)
        .unwrap()
        .columns
        .push(crate::mapping::ColumnMap {
            path: "email".into(),
            column: "email".into(),
            ty: crate::mapping::ColumnType::Text,
        });
}

/// The applied mappings in the rig's store.
fn applied_mappings(rig: &Rig) -> BTreeMap<EntityType, AppliedMapping> {
    ready(GenerationStore { store: &rig.store }.load()).unwrap()
}

/// The generation `engine`'s status shows for `kind`.
fn generation_of(engine: &Instance, kind: EntityType) -> Option<Generation> {
    engine
        .status
        .snapshot()
        .types
        .get(&kind)
        .map(|t| t.generation)
}

#[tokio::test]
async fn a_mapping_change_bumps_the_generation_once() {
    let rig = Rig::new(&[Customer, Invoice]);
    let engine = rig.start();
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.until("the first row", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert_eq!(
        rig.row(Customer, "cus_1").unwrap().generation,
        Generation(1)
    );

    let mut v2 = rig.settings.clone();
    with_email(&mut v2);
    rig.target.create_table(&v2.mappings[&Customer]);
    rig.config.set(v2.clone());
    rig.until("generation 2", || {
        generation_of(&engine, Customer) == Some(Generation(2))
    })
    .await;
    rig.notify(Customer, "cus_2");
    rig.until("the second row", || rig.row(Customer, "cus_2").is_some())
        .await;
    assert_eq!(
        rig.row(Customer, "cus_2").unwrap().generation,
        Generation(2)
    );
    assert_eq!(generation_of(&engine, Invoice), Some(Generation(1)));

    // Version 3 with the same mappings: worked under it, still on generation 2.
    rig.config.set(v2.clone());
    rig.notify(Customer, "cus_3");
    rig.until("the third row", || rig.row(Customer, "cus_3").is_some())
        .await;
    let snap = engine.status.snapshot();
    assert_eq!(snap.config.applied, Some(SettingsVersion("3".into())));
    assert_eq!(
        rig.row(Customer, "cus_3").unwrap().generation,
        Generation(2)
    );
    assert_eq!(generation_of(&engine, Customer), Some(Generation(2)));
    assert_eq!(generation_of(&engine, Invoice), Some(Generation(1)));
    let stored = applied_mappings(&rig);
    assert_eq!(
        stored[&Customer],
        AppliedMapping {
            mapping: v2.mappings[&Customer].clone(),
            generation: Generation(2),
            removed: false,
        }
    );
    assert_eq!(stored[&Invoice].generation, Generation(1));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn removing_a_column_keeps_the_generation() {
    let rig = Rig::with(&[Customer], with_email);
    let engine = rig.start();
    rig.polling().await;
    let mut v2 = rig.settings.clone();
    v2.mappings
        .get_mut(&Customer)
        .unwrap()
        .columns
        .retain(|c| c.column != "email");
    rig.config.set(v2.clone());
    rig.until("the new mapping is applied", || {
        applied_mappings(&rig)
            .get(&Customer)
            .is_some_and(|a| a.mapping == v2.mappings[&Customer])
    })
    .await;
    rig.notify(Customer, "cus_1");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert_eq!(
        rig.row(Customer, "cus_1").unwrap().generation,
        Generation(1)
    );
    assert_eq!(applied_mappings(&rig)[&Customer].generation, Generation(1));
    assert_eq!(generation_of(&engine, Customer), Some(Generation(1)));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_type_with_a_target_problem_keeps_its_generation() {
    let rig = Rig::new(&[Customer, Invoice]);
    let engine = rig.start();
    rig.polling().await;
    // The customer table lacks the new column.
    let mut v2 = rig.settings.clone();
    with_email(&mut v2);
    rig.config.set(v2);
    rig.until("the error", || rig.has_error("target/customer"))
        .await;
    // Worked under version 2, so its generations were published.
    rig.notify(Invoice, "in_1");
    rig.until("the invoice", || rig.row(Invoice, "in_1").is_some())
        .await;
    assert_eq!(
        applied_mappings(&rig)[&Customer],
        AppliedMapping {
            mapping: rig.settings.mappings[&Customer].clone(),
            generation: Generation(1),
            removed: false,
        }
    );
    assert_eq!(generation_of(&engine, Customer), Some(Generation(1)));
    assert_eq!(
        rig.state().errors["target/customer"].scope,
        ErrorScope::Type(Customer)
    );
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn the_worker_waits_for_the_generations_of_its_settings() {
    let rig = Rig::new(&[Customer]);
    let engine = rig.start();
    rig.polling().await;
    rig.mappings_down.store(true, Ordering::SeqCst);
    let mut v2 = rig.settings.clone();
    with_email(&mut v2);
    rig.target.create_table(&v2.mappings[&Customer]);
    rig.config.set(v2);
    rig.notify(Customer, "cus_1");
    rig.idle(S(30)).await;
    assert!(rig.count(restarts_of("session")) > 0, "{:?}", rig.kinds());
    assert!(rig.row(Customer, "cus_1").is_none(), "worked meanwhile");
    assert_eq!(rig.pending(), 1);
    assert_eq!(generation_of(&engine, Customer), Some(Generation(1)));

    rig.mappings_down.store(false, Ordering::SeqCst);
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    assert_eq!(
        rig.row(Customer, "cus_1").unwrap().generation,
        Generation(2)
    );
    assert_eq!(generation_of(&engine, Customer), Some(Generation(2)));
    assert!(!rig.halted());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn the_engine_backfills_every_type_on_first_run() {
    let rig = Rig::new(&[Customer]);
    for id in ["cus_1", "cus_2", "cus_3"] {
        rig.put_customer(id);
    }
    let engine = rig.start();
    rig.until("the first pass", || last_pass(&engine, Customer).is_some())
        .await;
    for id in ["cus_1", "cus_2", "cus_3"] {
        assert!(rig.row(Customer, id).is_some(), "{id}");
    }
    let status = type_status(&engine, Customer).unwrap();
    let done = status.last_pass.clone().unwrap();
    assert_eq!(done.reason, PassReason::Generation);
    assert_eq!(done.generation, FIRST_GENERATION);
    assert_eq!(status.pass, None);
    let interval = rig.settings.schedule.sweep_interval.unwrap();
    assert_eq!(status.next_sweep_at, Some(done.started_at + interval));
    assert!(rig.kinds().contains(&EventKind::BackfillCompleted {
        kind: Customer,
        account: platform(),
        rows: 3
    }));
    assert!(!rig.halted());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn the_backfiller_draws_from_the_background_lane() {
    let rig = Rig::new(&[Customer]);
    for id in ["cus_1", "cus_2", "cus_3"] {
        rig.put_customer(id);
    }
    // The rig's `FakeStripe` counts the requests that reach it.
    let engine = rig.start();
    rig.until("the first pass", || last_pass(&engine, Customer).is_some())
        .await;
    let lists = rig.lists().len() as u64;
    assert!(lists > 0);
    let stats = engine.status.snapshot().stripe;
    assert_eq!(
        (stats.live_requests, stats.background_requests),
        (0, lists),
        "{:?}",
        rig.stripe.requests()
    );

    // The worker's retrieve is on the Live lane.
    rig.notify(Customer, "cus_4");
    rig.until("the row", || rig.row(Customer, "cus_4").is_some())
        .await;
    let stats = engine.status.snapshot().stripe;
    assert_eq!((stats.live_requests, stats.background_requests), (1, lists));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_type_error_from_the_backfiller_halts_only_that_type() {
    let rig = Rig::new(&[Customer, EntityType::Product]);
    rig.stripe.put(
        &Scope::Platform,
        EntityType::Product,
        json!({ "id": "prod_1", "object": "product" }),
    );
    let stripe = rig.rigged(None);
    stripe.deny_lists(Some(Customer));
    let engine = rig.start_on(stripe.clone(), "a");
    rig.until("the error", || {
        rig.has_error("backfill/customer/not_permitted")
    })
    .await;
    rig.until("the product's pass", || {
        last_pass(&engine, EntityType::Product).is_some()
    })
    .await;
    assert!(rig.row(EntityType::Product, "prod_1").is_some());
    let record = rig.state().errors["backfill/customer/not_permitted"].clone();
    assert_eq!(record.scope, ErrorScope::Type(Customer));
    assert_eq!(record.component, "backfill");
    let customer = type_status(&engine, Customer).unwrap();
    assert!(customer.halted);
    assert_eq!(customer.last_pass, None);
    assert_eq!(rig.state().run_state(false), RunState::Running);
    assert!(!rig.halted());
    // A halted type is not listed again (nor is the product, its pass done).
    let lists = stripe.lists.calls();
    rig.idle(S(60)).await;
    assert_eq!(stripe.lists.calls(), lists);
    engine.shutdown(&rig).await;
}

/// As `Rig::live`, removing rows deleted longer ago than an hour.
fn removing(kinds: &[EntityType]) -> Rig {
    let rig = Rig::with(kinds, |s| {
        no_sweeps(s);
        s.schedule.remove_deleted_rows_after = Some(S(3600));
    });
    rig.passes_done();
    rig
}

#[tokio::test]
async fn a_removal_that_keeps_failing_is_a_notice_and_halts_nothing() {
    let rig = removing(&[Customer]);
    rig.removes.fail_next(10_000, unavailable("removal down"));
    let engine = rig.start();
    let id = "remove_deleted/customer/unavailable";
    rig.until("the notice", || rig.has_error(id)).await;
    assert_eq!(rig.removes.calls(), 1);

    // Tried again an hour later: failing for far longer than the halt threshold.
    rig.until_within("raised again", S(3700), || {
        rig.state().errors.get(id).is_some_and(|r| r.count == 2)
    })
    .await;
    assert_eq!(rig.removes.calls(), 2, "once an hour, not once a step");
    let record = rig.state().errors[id].clone();
    let failing_for = (record.last_seen - record.first_seen).to_std().unwrap();
    assert!(failing_for > rig.settings.thresholds.halt_failing_task_after);
    assert_eq!(record.scope, ErrorScope::Notice);
    assert_eq!(record.component, "remove_deleted");
    assert_eq!(record.kind, "unavailable");
    assert!(!rig.halted());
    assert_eq!(rig.state().run_state(true), RunState::Running);
    assert_eq!(rig.count(restarts_of("backfiller")), 0);
    let status = engine.status.snapshot();
    assert_eq!(status.state, RunState::Running);
    assert!(
        status
            .errors
            .iter()
            .any(|r| r.id == id && r.scope == ErrorScope::Notice),
        "{:?}",
        status.errors
    );
    assert!(!type_status(&engine, Customer).unwrap().halted);

    // Live syncing goes on.
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.until("the row", || rig.row(Customer, "cus_1").is_some())
        .await;
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_successful_removal_clears_its_types_notice() {
    let rig = removing(&[Customer]);
    let refused = PortError::new(PortErrorKind::NotPermitted, "may not remove rows");
    rig.removes.fail_next(1, refused);
    let engine = rig.start();
    let id = "remove_deleted/customer/not_permitted";
    rig.until("the notice", || rig.has_error(id)).await;
    assert_eq!(rig.state().errors[id].scope, ErrorScope::Notice);
    assert!(!type_status(&engine, Customer).unwrap().halted);

    rig.until_within("the next removal", S(3700), || rig.removes.calls() >= 2)
        .await;
    rig.until("cleared", || !rig.has_error(id)).await;
    let cleared =
        |k: &EventKind| matches!(k, EventKind::ErrorCleared { error_id } if error_id == id);
    assert_eq!(rig.count(cleared), 1);
    assert!(engine.status.snapshot().errors.is_empty());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_removal_failing_with_another_kind_replaces_its_types_notice() {
    let rig = removing(&[Customer]);
    let timeout = PortError::new(PortErrorKind::Timeout, "removal timed out");
    let refused = PortError::new(PortErrorKind::NotPermitted, "may not remove rows");
    rig.removes.fail_next(1, timeout);
    rig.removes.fail_next(2, refused);
    let engine = rig.start();
    let (timed_out, not_permitted) = (
        "remove_deleted/customer/timeout",
        "remove_deleted/customer/not_permitted",
    );
    rig.until("the first notice", || rig.has_error(timed_out))
        .await;

    // An hour later the call fails with another kind: its notice replaces the first.
    rig.until_within("the second notice", S(3700), || {
        rig.has_error(not_permitted)
    })
    .await;
    assert!(!rig.has_error(timed_out), "{:?}", rig.state().errors);
    let first = rig.state().errors[not_permitted].clone();
    assert_eq!(first.count, 1);

    // Failing again with the same kind counts up the same record.
    rig.until_within("raised again", S(3700), || {
        rig.state().errors[not_permitted].count == 2
    })
    .await;
    let again = rig.state().errors[not_permitted].clone();
    assert_eq!(again.first_seen, first.first_seen);
    assert!(again.last_seen > first.last_seen);
    assert_eq!(rig.state().errors.len(), 1, "{:?}", rig.state().errors);
    let cleared = |id: &'static str| move |k: &EventKind| matches!(k, EventKind::ErrorCleared { error_id } if error_id == id);
    assert_eq!(rig.count(cleared(timed_out)), 1);
    assert_eq!(rig.count(cleared(not_permitted)), 0);
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_removal_clears_the_notices_of_unmapped_types_but_not_of_halted_ones() {
    let rig = removing(&[Customer, Invoice]);
    let unmapped = "remove_deleted/product/unavailable";
    let halted = "remove_deleted/invoice/unavailable";
    let mut state = PipelineState::default();
    let now = rig.clock.now();
    for (id, scope, kind) in [
        (unmapped, ErrorScope::Notice, "unavailable"),
        (halted, ErrorScope::Notice, "unavailable"),
        (
            "backfill/invoice/not_permitted",
            ErrorScope::Type(Invoice),
            "not_permitted",
        ),
    ] {
        let component = id.split('/').next().unwrap();
        state.raise(id, scope, component, kind, "down", now);
    }
    ready(PipelineStore { store: &rig.store }.save(FencingToken(0), &state)).unwrap();
    let engine = rig.start();

    rig.until("cleared", || !rig.has_error(unmapped)).await;
    assert!(rig.has_error(halted), "a halted type keeps its notice");
    assert_eq!(rig.removes.calls(), 1, "the halted type is not asked");
    let cleared =
        |k: &EventKind| matches!(k, EventKind::ErrorCleared { error_id } if error_id == unmapped);
    assert_eq!(rig.count(cleared), 1);
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_removal_step_does_not_end_the_backfillers_failure_streak() {
    // A first pass is due, and every list page fails; the removal runs each hour.
    let rig = Rig::with(&[Customer], |s| {
        s.thresholds.halt_failing_task_after = S(2 * 3600);
        s.schedule.remove_deleted_rows_after = Some(S(3600));
    });
    let stripe = rig.rigged(None);
    stripe.lists.fail_next(10_000, unavailable("stripe down"));
    let engine = rig.start_on(stripe.clone(), "a");
    rig.until("the first failure", || stripe.lists.calls() > 0)
        .await;
    let first = rig.clock.now();

    rig.until_within("the halt", S(2 * 3600 + 600), || rig.halted())
        .await;
    assert!(rig.has_error("backfiller/unavailable"), "{:?}", rig.state());
    assert!(rig.removes.calls() >= 2, "a removal ran during the streak");
    let halted_after = (rig.clock.now() - first).to_std().unwrap();
    assert!(halted_after >= S(2 * 3600), "{halted_after:?}");
    engine.shutdown(&rig).await;
}

/// Stores `n` customer rows in the target, marked deleted (confirmed) at `at`.
fn deleted_customers(rig: &Rig, n: usize, at: Timestamp) {
    let ops = (0..n)
        .map(|i| RowOp::MarkDeleted {
            table: TableRef::from(&rig.settings.mappings[&Customer]),
            key: RowKey {
                account: platform(),
                id: format!("cus_{i:04}"),
            },
            deleted_at: at,
            fetched_at: at,
            generation: FIRST_GENERATION,
            confirmed: true,
        })
        .collect();
    let batch = ApplyBatch {
        deadline: t(1_000_000_000),
        ops,
    };
    ready(rig.target.apply(&batch)).unwrap();
}

#[tokio::test]
async fn a_restarted_backfiller_keeps_the_last_pass_in_status_while_it_removes() {
    // Sweeps on; the last pass left child rows unsettled.
    let rig = Rig::with(&[Customer], |s| {
        s.schedule.remove_deleted_rows_after = Some(S(3600));
    });
    let done = PassDone {
        generation: FIRST_GENERATION,
        reason: PassReason::Generation,
        started_at: rig.clock.now(),
        completed_at: rig.clock.now(),
        rows: 0,
        leftovers: 0,
        children_unseen: true,
    };
    let op = StoreOp::Put {
        key: keys::pass_done(&Scope::Platform, Customer),
        value: serde_json::to_vec(&done).unwrap(),
    };
    ready(rig.store.write(FencingToken(0), &[op])).unwrap();
    let engine = rig.start();
    rig.until("the last pass", || last_pass(&engine, Customer).is_some())
        .await;
    assert!(!engine.status.snapshot().convergence_guaranteed);

    // While paused, more than a batch of rows becomes due for removal.
    let pause = Command::Pause {
        reason: "maintenance".into(),
    };
    assert_eq!(engine.control.send(pause).await, Ok(()));
    let at = rig.clock.now() - TimeDelta::hours(2);
    deleted_customers(&rig, REMOVE_DELETED_LIMIT as usize + 1, at);
    // The first removal after the resume, a full batch, returns; the next one waits.
    let first = rig.removes.calls() + 1;
    rig.hold_removes_after.store(first, Ordering::SeqCst);
    assert_eq!(engine.control.send(Command::Resume).await, Ok(()));
    rig.until("the second removal", || rig.removes.calls() == first + 1)
        .await;

    // The restarted backfiller has not loaded the pass state: status keeps the last one.
    let shown = last_pass(&engine, Customer);
    assert_eq!(shown, Some(done), "{:?}", engine.status.snapshot().types);
    assert!(!engine.status.snapshot().convergence_guaranteed);
    rig.removes.release();
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_paused_pipeline_runs_no_pass() {
    let rig = Rig::new(&[Customer]);
    rig.put_customer("cus_1");
    let mut state = PipelineState::default();
    state.paused = Some(crate::state::pipeline::Paused {
        reason: "ops".into(),
        at: rig.clock.now(),
    });
    ready(PipelineStore { store: &rig.store }.save(FencingToken(0), &state)).unwrap();
    let engine = rig.start();
    rig.until("the session", || {
        rig.kinds().contains(&EventKind::LeaseAcquired {
            token: FencingToken(1),
        })
    })
    .await;
    rig.idle(S(60)).await;
    assert!(rig.lists().is_empty(), "{:?}", rig.stripe.requests());
    assert_eq!(engine.status.snapshot().state, RunState::Paused);

    assert_eq!(rig.command(&engine, Command::Resume).await, Ok(()));
    rig.until("the pass", || last_pass(&engine, Customer).is_some())
        .await;
    assert!(rig.row(Customer, "cus_1").is_some());
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn status_says_whether_convergence_is_guaranteed() {
    for (edit, guaranteed) in [(None, true), (Some(no_sweeps as fn(&mut Settings)), false)] {
        let rig = Rig::with(&[Customer], |s| {
            if let Some(edit) = edit {
                edit(s)
            }
        });
        let engine = rig.start();
        rig.polling().await;
        assert_eq!(
            engine.status.snapshot().convergence_guaranteed,
            guaranteed,
            "{:?}",
            rig.settings.schedule.sweep_interval
        );
        engine.shutdown(&rig).await;
    }
}

#[tokio::test]
async fn a_lapsed_lease_ends_the_backfillers_session_as_lost() {
    let rig = Rig::new(&[Customer]);
    rig.put_customer("cus_1");
    let stripe = rig.rigged(None);
    stripe.lists.hold();
    let engine = rig.start_on(stripe.clone(), "a");
    rig.until("a pass is listing", || stripe.lists.calls() > 0)
        .await;

    // The renewals fail until the deadline passes; then the unit goes on and finds no
    // permit for its token.
    rig.lock_down.store(true, Ordering::SeqCst);
    rig.until("past the deadline", || {
        engine.status.snapshot().lease.is_none()
    })
    .await;
    stripe.lists.release();
    rig.lock_down.store(false, Ordering::SeqCst);

    // A late renew wins the same lease back: the token was not given up.
    rig.until("the pass", || last_pass(&engine, Customer).is_some())
        .await;
    assert!(rig.row(Customer, "cus_1").is_some());
    let acquired: Vec<EventKind> = rig
        .kinds()
        .into_iter()
        .filter(|k| matches!(k, EventKind::LeaseAcquired { .. }))
        .collect();
    let one = EventKind::LeaseAcquired {
        token: FencingToken(1),
    };
    assert_eq!(acquired, [one.clone(), one]);
    // The lapsed unit ended its loop as lost; it was not a failed step.
    assert_eq!(rig.count(restarts_of("backfiller")), 0, "{:?}", rig.kinds());
    let backfiller = health_of(&engine, TaskName::Backfiller).unwrap();
    assert_eq!(backfiller.restarts, 0, "{backfiller:?}");
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_fixed_child_table_backfills_its_parent() {
    let rig = Rig::bare(&[Invoice, EntityType::InvoiceLineItem], |_| {});
    rig.create_table(Invoice);
    rig.passes_done();
    let engine = rig.start();
    rig.until("the error", || rig.has_error("target/invoice_line_item"))
        .await;
    rig.polling().await;
    rig.idle(S(1)).await;

    // The type checks clear the error: the line items' parent gets a pass.
    rig.create_table(EntityType::InvoiceLineItem);
    rig.config.set(rig.settings.clone());
    rig.until("the invoice pass", || {
        last_pass(&engine, Invoice).is_some_and(|d| d.reason == PassReason::Backfill)
    })
    .await;
    assert!(rig.state().errors.is_empty());
    assert_eq!(
        last_pass(&engine, EntityType::InvoiceLineItem).map(|d| d.reason),
        Some(PassReason::Backfill)
    );
    engine.shutdown(&rig).await;
}
