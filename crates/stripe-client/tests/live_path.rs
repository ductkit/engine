//! The stage 3a live path end to end against the Stripe mock: the HTTP client behind
//! the throttle, the lease keeper on a SQLite store, platform account resolution and
//! the v1 and v2 event pollers, all on the mock's virtual clock with event visibility
//! lag on.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ductkit_core::engine::poller::CursorRecord;
use ductkit_core::engine::{
    CALL_TIMEOUT, EventPoller, Lane, LeaseKeeper, LeaseStatus, PollReport, Throttle,
    bounded_stripe, resolve_platform_account,
};
use ductkit_core::fakes::settings::with_mappings;
use ductkit_core::fakes::{FakeClock, StaticSecrets};
use ductkit_core::state::keys;
use ductkit_core::{
    AccountId, Clock, Datastore, EntityKey, EntityType, EventPage, EventStream, EventsRequest,
    FencingToken, ListRequest, NotificationSource, Page, PendingQuery, PipelineId, PortError,
    RetrieveRequest, Retrieved, Scope, SecretRef, Settings, StripeApi, Timestamp,
};
use ductkit_store_sqlite::{SqliteStore, StoreOptions};
use ductkit_stripe_client::{HttpStripe, HttpStripeConfig};
use ductkit_stripe_mock::{Config, EventFormat, MockStripe, ObjectType};
use tokio::sync::{mpsc, watch};

const KEY_REF: &str = "stripe_key";
const PLATFORM: &str = "acct_1PlatformMock000";
const PIPELINE: &str = "live";
/// Simulated time between polls.
const STEP: Duration = Duration::from_secs(30);
/// Simulated time with generation on.
const RUN: Duration = Duration::from_secs(2 * 3600);
const SETTLE_AGE: Duration = Duration::from_secs(60);
/// Real time a single engine call may take before the test fails instead of hanging
/// (a call blocked on the throttle would wait for a clock nobody advances).
const REAL_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// The five mapped types, as the mock and the engine name them.
const MAPPED: [(ObjectType, EntityType); 5] = [
    (ObjectType::Customer, EntityType::Customer),
    (ObjectType::Product, EntityType::Product),
    (ObjectType::Price, EntityType::Price),
    (ObjectType::Subscription, EntityType::Subscription),
    (ObjectType::Invoice, EntityType::Invoice),
];

/// Platform only; customers, products, prices, subscriptions and invoices being
/// generated (with everything their actions fan out to); visibility lag and
/// same-second shuffle on. The lag is long enough that a poll often sees an event
/// before an older one (a cursor that ignored the settle age misses a customer with
/// this seed), and its tail stays inside `SETTLE_AGE`, which
/// `assert_lag_within_settle_age` checks.
const CONFIG: &str = r#"
seed = 3
[actions]
new_customer = 100.0
start_subscription = 40.0
cancel_subscription = 5.0
catalog_change = 10.0
one_off_invoice = 20.0
[churn.customer]
update = 30.0
delete = 2.5
[churn.product]
update = 10.0
archive = 2.5
[churn.price]
update = 10.0
archive = 2.5
[churn.subscription]
update = 10.0
[churn.invoice]
update = 10.0
[events]
visibility_lag = { distribution = "lognormal", median_ms = 2000, p99_ms = 10000 }
same_second_shuffle = true
"#;

/// Drives the mock's clock and the engine's together, so they always agree.
struct Lockstep {
    mock: MockStripe,
    clock: FakeClock,
}

impl Lockstep {
    async fn start(toml: &str) -> Self {
        let mock = MockStripe::start(Config::from_toml_str(toml).expect("valid config"))
            .await
            .expect("mock starts");
        let clock = FakeClock::new(mock.now().to_datetime());
        Self { mock, clock }
    }

    /// `d`, rounded up to whole milliseconds (the mock's resolution).
    async fn advance(&self, d: Duration) {
        let ms = d.as_nanos().div_ceil(1_000_000);
        let ms = u64::try_from(ms).expect("advance in range");
        let target = self.mock.now().plus_ms(ms as i64);
        self.mock.advance_to(target).await.expect("mock advances");
        self.clock.advance(Duration::from_millis(ms));
        assert_eq!(self.mock.now().to_datetime(), self.clock.now());
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(self.clock.clone())
    }
}

fn settings() -> Settings {
    let mut s = with_mappings(&MAPPED.map(|(_, kind)| kind));
    s.schedule.settle_age = SETTLE_AGE;
    // Renewed every `STEP`, well inside the lease.
    s.lease.duration = Duration::from_secs(120);
    s.lease.margin = Duration::from_secs(5);
    // Room for every page of a poll: the test drives polls one at a time, so a poll
    // waiting on the throttle would wait for ever (`REAL_CALL_TIMEOUT` catches it).
    s.limits.events_rps = 50.0;
    assert!(s.validate().is_empty(), "{:?}", s.validate());
    s
}

fn http(m: &MockStripe) -> Arc<dyn StripeApi> {
    let secrets = StaticSecrets::new();
    secrets.set(KEY_REF, &["sk_test_mock"]);
    Arc::new(
        HttpStripe::new(
            HttpStripeConfig {
                base_url: m.api_url(),
                key: SecretRef(KEY_REF.into()),
                request_timeout: Duration::from_secs(30),
            },
            Arc::new(secrets),
        )
        .expect("client builds"),
    )
}

/// Records the engine-clock time of every events request it passes on.
struct Counting {
    inner: Arc<dyn StripeApi>,
    clock: FakeClock,
    events: Mutex<Vec<Timestamp>>,
}

impl Counting {
    fn new(inner: Arc<dyn StripeApi>, clock: FakeClock) -> Arc<Self> {
        Arc::new(Self {
            inner,
            clock,
            events: Mutex::new(Vec::new()),
        })
    }

    fn event_requests(&self) -> Vec<Timestamp> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait]
impl StripeApi for Counting {
    async fn account(&self) -> Result<AccountId, PortError> {
        self.inner.account().await
    }
    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError> {
        self.inner.retrieve(req).await
    }
    async fn list(&self, req: &ListRequest) -> Result<Page, PortError> {
        self.inner.list(req).await
    }
    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        self.events.lock().unwrap().push(self.clock.now());
        self.inner.events(req).await
    }
}

/// The engine side of one instance: a lease keeper on `store`.
struct Instance {
    store: Arc<SqliteStore>,
    keeper: LeaseKeeper,
    status: watch::Receiver<LeaseStatus>,
    clock: FakeClock,
}

impl Instance {
    fn new(store: Arc<SqliteStore>, clock: &FakeClock, holder: &str) -> Self {
        let keeper = LeaseKeeper::new(
            store.clone(),
            Arc::new(clock.clone()),
            PipelineId(PIPELINE.into()),
            holder.into(),
        );
        let status = keeper.status();
        Self {
            store,
            keeper,
            status,
            clock: clock.clone(),
        }
    }

    /// Read at the moment of the write it gates.
    fn token(&self) -> Option<FencingToken> {
        self.status.borrow().token_at(self.clock.now())
    }

    fn poller(&self, stream: EventStream, stripe: Arc<dyn StripeApi>) -> EventPoller {
        EventPoller::new(
            stream,
            AccountId(PLATFORM.into()),
            stripe,
            self.store.clone(),
            self.store.clone(),
            Arc::new(self.clock.clone()),
        )
    }

    async fn cursor(&self, stream: EventStream) -> Option<CursorRecord> {
        let key = keys::event_cursor(&Scope::Platform, stream);
        let got = self.store.get(&[key]).await.expect("store read");
        got.into_iter()
            .next()
            .flatten()
            .map(|b| serde_json::from_slice(&b).expect("cursor record"))
    }

    /// Acks every pending record, as the fenced engine side does, and returns their keys.
    async fn drain(&self) -> Vec<EntityKey> {
        let mut keys = Vec::new();
        loop {
            let now = self.clock.now();
            let page = self
                .store
                .pending(&PendingQuery {
                    first_pending_before: now,
                    now,
                    limit: 500,
                    wait: Duration::ZERO,
                    exclude_kinds: vec![],
                    exclude_accounts: vec![],
                    exclude_keys: vec![],
                })
                .await
                .expect("pending");
            if page.records.is_empty() {
                return keys;
            }
            let items: Vec<_> = page
                .records
                .iter()
                .map(|r| (r.key.clone(), r.seq))
                .collect();
            let token = self.token().expect("still writable");
            self.store.ack(token, &items).await.expect("ack");
            keys.extend(items.into_iter().map(|(k, _)| k));
        }
    }
}

async fn poll(
    instance: &Instance,
    poller: &mut EventPoller,
    settings: &Settings,
) -> Option<PollReport> {
    let token = instance.token();
    tokio::time::timeout(REAL_CALL_TIMEOUT, poller.poll_once(token, settings))
        .await
        .expect("a poll never waits on the throttle here")
        .expect("poll succeeds")
}

/// The entities named by every event of `format` of a mapped type created at or after
/// `since`: the mock's event timeline, typed through the truth log.
fn truth_keys(m: &MockStripe, format: EventFormat, since: Timestamp) -> BTreeSet<EntityKey> {
    let types: BTreeMap<u64, ObjectType> = m
        .truth_log()
        .into_iter()
        .map(|u| (u.seq, u.object_type))
        .collect();
    m.event_timeline()
        .into_iter()
        .filter(|e| e.format == format && e.created.to_datetime() >= since)
        .filter_map(|e| {
            let object_type = types.get(&e.truth_seq).expect("event's truth entry");
            let (_, kind) = MAPPED.iter().find(|(t, _)| t == object_type)?;
            Some(EntityKey {
                account: AccountId(e.account.unwrap_or_else(|| PLATFORM.into())),
                kind: *kind,
                id: e.object_id,
            })
        })
        .collect()
}

/// The fixture's lag must settle within `SETTLE_AGE` (less the one second `created`
/// loses to rounding): otherwise a miss is the config's, not the engine's.
fn assert_lag_within_settle_age(m: &MockStripe) -> Duration {
    let max = m
        .event_timeline()
        .iter()
        .map(|e| e.visible_at.0 - e.created.0)
        .max()
        .unwrap_or(0);
    let max = Duration::from_millis(u64::try_from(max).expect("lag is not negative"));
    assert!(
        max + Duration::from_secs(1) < SETTLE_AGE,
        "the seed draws a lag of {max:?}, too close to the settle age"
    );
    max
}

struct PollRun {
    collected: BTreeSet<EntityKey>,
    since: Timestamp,
    cursor: CursorRecord,
    now: Timestamp,
    lockstep: Lockstep,
}

/// One instance polling `stream` while the mock generates for `RUN`, then quiesced
/// for the settle age and the largest lag.
async fn polling_run(stream: EventStream) -> PollRun {
    let ls = Lockstep::start(CONFIG).await;
    let settings = settings();
    let store = Arc::new(
        SqliteStore::open_in_memory(ls.clock(), StoreOptions::default()).expect("store opens"),
    );
    let mut engine = Instance::new(store.clone(), &ls.clock, "a");
    engine.keeper.tick(&settings.lease).await;

    let throttle = Throttle::new(ls.clock(), &settings.limits);
    let stripe = throttle.stripe(
        bounded_stripe(http(&ls.mock), ls.clock(), CALL_TIMEOUT),
        Lane::Live,
    );
    let platform = resolve_platform_account(
        &*stripe,
        &*store,
        &ls.clock,
        None,
        engine.token().expect("the only instance holds the lease"),
    )
    .await
    .expect("account resolves");
    assert_eq!(platform, AccountId(PLATFORM.into()));

    let mut poller = engine.poller(stream, stripe);
    let mut collected = BTreeSet::new();
    let first = poll(&engine, &mut poller, &settings)
        .await
        .expect("writable");
    let since = first.cursor.expect("the first poll sets the cursor");

    // Over `RUN`, then (generation off) for the settle age and the largest lag.
    let steps = RUN.as_secs() / STEP.as_secs();
    let mut lag = None;
    let mut i = 0;
    loop {
        if i == steps {
            ls.mock.quiesce().await.expect("quiesce");
            lag = Some(assert_lag_within_settle_age(&ls.mock));
        }
        if let Some(lag) = lag
            && i >= steps + (SETTLE_AGE + lag + STEP).as_secs().div_ceil(STEP.as_secs())
        {
            break;
        }
        ls.advance(STEP).await;
        engine.keeper.tick(&settings.lease).await;
        poll(&engine, &mut poller, &settings)
            .await
            .expect("still writable");
        collected.extend(engine.drain().await);
        i += 1;
    }

    let cursor = engine.cursor(stream).await.expect("cursor stored");
    PollRun {
        collected,
        since,
        cursor,
        now: ls.now(),
        lockstep: ls,
    }
}

fn assert_settled_cursor(run: &PollRun) {
    let settled = run.now - chrono::TimeDelta::from_std(SETTLE_AGE).unwrap();
    let created = run.cursor.created.expect("cursor has a position");
    assert!(
        created <= settled,
        "cursor {created} is newer than now - settle age ({settled})"
    );
    assert_eq!(run.cursor.polled_at, run.now);
}

fn assert_same_keys(what: &str, got: &BTreeSet<EntityKey>, want: &BTreeSet<EntityKey>) {
    let missing: Vec<_> = want.difference(got).collect();
    let extra: Vec<_> = got.difference(want).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{what}: {} keys expected, {} collected; missing {missing:?}; extra {extra:?}",
        want.len(),
        got.len()
    );
}

#[tokio::test]
async fn polling_sees_every_change_once_settled() {
    let run = polling_run(EventStream::V1).await;
    let truth = truth_keys(&run.lockstep.mock, EventFormat::Snapshot, run.since);
    for (_, kind) in MAPPED {
        assert!(
            truth.iter().any(|k| k.kind == kind),
            "the run generates no {kind:?}"
        );
    }
    assert_same_keys("v1", &run.collected, &truth);
    assert_settled_cursor(&run);
}

#[tokio::test]
async fn v2_polling_agrees_with_v1() {
    let run = polling_run(EventStream::V2).await;
    let thin = truth_keys(&run.lockstep.mock, EventFormat::Thin, run.since);
    let snapshot = truth_keys(&run.lockstep.mock, EventFormat::Snapshot, run.since);
    assert_eq!(thin, snapshot, "the mock pairs every snapshot event");
    assert_same_keys("v2", &run.collected, &snapshot);
    assert_settled_cursor(&run);
}

#[tokio::test]
async fn a_second_instance_stays_on_standby() {
    let ls = Lockstep::start(CONFIG).await;
    let settings = settings();
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("engine.db");
    let open =
        || Arc::new(SqliteStore::open(&path, ls.clock(), StoreOptions::default()).expect("opens"));
    let mut first = Instance::new(open(), &ls.clock, "a");
    let mut second = Instance::new(open(), &ls.clock, "b");
    let counted = Counting::new(http(&ls.mock), ls.clock.clone());
    let mut standby = second.poller(EventStream::V1, counted.clone());

    for _ in 0..4 {
        first.keeper.tick(&settings.lease).await;
        second.keeper.tick(&settings.lease).await;
        assert!(matches!(*first.status.borrow(), LeaseStatus::Held { .. }));
        assert_eq!(*second.status.borrow(), LeaseStatus::Standby);
        assert_eq!(second.token(), None);

        assert_eq!(poll(&second, &mut standby, &settings).await, None);
        assert!(counted.event_requests().is_empty(), "standby asked Stripe");
        assert_eq!(second.cursor(EventStream::V1).await, None);
        ls.advance(STEP).await;
    }

    // The holder polls on the same file meanwhile.
    let mut active = first.poller(EventStream::V1, http(&ls.mock));
    assert!(poll(&first, &mut active, &settings).await.is_some());
    assert!(second.cursor(EventStream::V1).await.is_some());
}

/// A clock that reports each sleep's deadline before sleeping on the fake clock.
struct Signalling {
    inner: FakeClock,
    sleeps: mpsc::UnboundedSender<Timestamp>,
}

#[async_trait]
impl Clock for Signalling {
    fn now(&self) -> Timestamp {
        self.inner.now()
    }

    async fn sleep(&self, d: Duration) {
        let deadline = self.inner.now() + chrono::TimeDelta::from_std(d).unwrap();
        let _ = self.sleeps.send(deadline);
        self.inner.sleep(d).await;
    }
}

#[tokio::test]
async fn rate_limits_hold_under_polling() {
    const EVENTS_RPS: f64 = 2.0;
    const WINDOW: Duration = Duration::from_secs(20);

    let ls = Lockstep::start(CONFIG).await;
    let mut settings = settings();
    settings.limits.events_rps = EVENTS_RPS;
    let store = Arc::new(
        SqliteStore::open_in_memory(ls.clock(), StoreOptions::default()).expect("store opens"),
    );
    let mut engine = Instance::new(store.clone(), &ls.clock, "a");
    engine.keeper.tick(&settings.lease).await;
    let first_token = engine.token().expect("held");

    // The throttle sleeps on a clock that tells the test where it waits to; the test
    // then advances exactly there, so polls always have a request waiting.
    let (tx, mut sleeps) = mpsc::unbounded_channel();
    let throttle_clock = Arc::new(Signalling {
        inner: ls.clock.clone(),
        sleeps: tx,
    });
    let counted = Counting::new(http(&ls.mock), ls.clock.clone());
    let throttle = Throttle::new(throttle_clock, &settings.limits);
    let stripe = throttle.stripe(
        bounded_stripe(counted.clone(), ls.clock(), CALL_TIMEOUT),
        Lane::Live,
    );
    resolve_platform_account(&*stripe, &*store, &ls.clock, None, first_token)
        .await
        .expect("account resolves");

    let mut poller = engine.poller(EventStream::V1, stripe);
    poll(&engine, &mut poller, &settings)
        .await
        .expect("the first poll sets the cursor");
    // A backlog of more than one page.
    for _ in 0..120 {
        ls.advance(STEP).await;
        engine.keeper.tick(&settings.lease).await;
    }
    let backlog = ls
        .mock
        .event_timeline()
        .iter()
        .filter(|e| e.format == EventFormat::Snapshot)
        .count();
    assert!(
        backlog > 200,
        "backlog of {backlog} events is under two pages"
    );

    let stop = Arc::new(AtomicBool::new(false));
    let polling = tokio::spawn({
        let stop = stop.clone();
        let status = engine.status.clone();
        let clock = ls.clock.clone();
        let settings = settings.clone();
        async move {
            while !stop.load(Ordering::SeqCst) {
                let token = status.borrow().token_at(clock.now());
                poller
                    .poll_once(token, &settings)
                    .await
                    .expect("poll succeeds")
                    .expect("writable");
            }
        }
    });

    let start = ls.now();
    let end = start + chrono::TimeDelta::from_std(WINDOW).unwrap();
    while ls.now() < end {
        let deadline = tokio::time::timeout(REAL_CALL_TIMEOUT, sleeps.recv())
            .await
            .expect("the poller waits on the throttle")
            .expect("the throttle is alive");
        if let Ok(d) = (deadline - ls.now()).to_std() {
            ls.advance(d).await;
        }
    }
    stop.store(true, Ordering::SeqCst);
    polling.abort();
    assert!(
        polling.await.unwrap_err().is_cancelled(),
        "the poll task ended early"
    );

    let requests: Vec<Timestamp> = counted
        .event_requests()
        .into_iter()
        .filter(|t| *t < end)
        .collect();
    let mut per_second: BTreeMap<i64, usize> = BTreeMap::new();
    for t in &requests {
        *per_second
            .entry((*t - start).num_milliseconds().div_euclid(1000))
            .or_default() += 1;
    }
    // Second 0 holds the burst (the bucket starts full).
    for (second, n) in per_second.range(1..) {
        assert!(
            *n as f64 <= EVENTS_RPS,
            "{n} event requests in second {second}: {per_second:?}"
        );
    }
    // The poller had a request waiting all along, so the limit, not demand, set the pace.
    let after_burst = per_second.range(1..).map(|(_, n)| n).sum::<usize>();
    let full = (WINDOW.as_secs() - 1) as usize * EVENTS_RPS as usize;
    assert!(
        after_burst + 2 >= full,
        "only {after_burst} event requests after the burst, expected about {full}: {per_second:?}"
    );
}
