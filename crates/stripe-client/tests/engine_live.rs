//! The stage 3b live path end to end against the Stripe mock: the lease keeper, the v1
//! poller and the notification worker on a SQLite store, the HTTP client behind the
//! throttle, and core's in-memory target, all on the mock's virtual clock with the
//! mock's faults on. The target is compared with the mock's truth log.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ductkit_core::engine::worker::{WorkContext, Worker, WorkerDeps};
use ductkit_core::engine::{
    CALL_TIMEOUT, Engine, EngineDeps, EngineOptions, EventPoller, Lane, LeaseKeeper, LeaseStatus,
    Observers, RunState, Throttle, bounded_stripe, resolve_platform_account,
};
use ductkit_core::fakes::{MemoryTarget, RecordingObserver, StaticConfig, control_channel};
use ductkit_core::{
    AccountId, Clock, Command, DeferItem, Delivery, EntityKey, EntityType, ErrorClass, EventKind,
    EventPage, EventStream, EventsRequest, FencingToken, ListRequest, NotificationSource,
    NotificationStats, Observer, Page, ParkItem, PendingPage, PendingQuery, PipelineId, PortError,
    PortErrorKind, RetrieveRequest, Retrieved, Scope, Seq, Settings, StripeApi, Timestamp,
};
use ductkit_store_sqlite::{SqliteStore, StoreOptions};
use ductkit_stripe_mock::{Action, CustomerUpdate, NewCustomer};
use tokio::sync::{Notify, mpsc, watch};

mod common;

use common::{
    Comparison, Lockstep, PIPELINE, REAL_CALL_TIMEOUT, Recorder, RowLog, Signalling, TYPES, Truth,
    assert_lag_within_settle_age, http, platform, row_of,
};

/// Simulated time per step.
const STEP: Duration = Duration::from_secs(5);
const SETTLE_AGE: Duration = Duration::from_secs(30);
/// A forced 429 storm every this many steps, in runs with storms on.
const STORM_EVERY: u64 = 60;
/// Real time a storm lasts: long enough to catch the next request.
const STORM: Duration = Duration::from_millis(5);
/// Units one step may run before the test calls it a loop.
const MAX_UNITS_PER_STEP: usize = 500;
/// The longest the final phase may step before the test fails.
const MAX_TAIL: Duration = Duration::from_secs(2 * 3600);

fn kinds() -> Vec<EntityType> {
    TYPES.iter().map(|(_, kind)| *kind).collect()
}

/// An hour of history, so some objects predate the first poll; then customers,
/// products, prices, subscriptions and invoices generated with everything their
/// actions fan out to; visibility lag and same-second shuffle on; embedded lists cut
/// to two items. `api` is the `[api]` section.
fn config(seed: u64, api: &str) -> String {
    format!(
        r#"
seed = {seed}
[history]
duration = "1h"
[actions]
new_customer = 90.0
start_subscription = 45.0
cancel_subscription = 10.0
catalog_change = 15.0
one_off_invoice = 30.0
[churn.customer]
update = 40.0
delete = 6.0
[churn.product]
update = 10.0
archive = 3.0
[churn.price]
update = 10.0
archive = 3.0
[churn.subscription]
update = 15.0
[churn.invoice]
update = 15.0
[events]
visibility_lag = {{ distribution = "lognormal", median_ms = 1000, p99_ms = 5000 }}
same_second_shuffle = true
[payloads]
nested_list_page_size = 2
[api]
{api}
"#
    )
}

/// 5xx and connection resets; `timeout` stays off, it holds a response for 80 s of
/// real time.
const ERRORS: &str = r#"errors = { "500" = 0.01, "503" = 0.01, reset = 0.005 }"#;

/// One run's configuration.
#[derive(Clone)]
struct Scenario {
    name: &'static str,
    seed: u64,
    /// `api.stale_read` as `(probability, max_lag)`; off when `None`.
    stale_read: Option<(f64, &'static str)>,
    /// A forced 429 storm every `STORM_EVERY` steps.
    storms: bool,
    refetch_wait: Duration,
    confirm_refetch_after: Option<Duration>,
    delete_recheck_after: Duration,
    /// Simulated time with generation on.
    run: Duration,
    /// After quiesce: `None` steps until nothing is pending (and at least the settle
    /// age, the largest lag, the delete recheck delay and the refetch waits have
    /// passed); `Some(d)` steps for exactly `d`.
    tail: Option<Duration>,
    /// The observer delivery mode; `None` for no observer.
    observer: Option<Delivery>,
}

impl Scenario {
    /// 429s and 5xx on, stale reads off, the default refetch wait.
    fn faulty(name: &'static str) -> Self {
        Self {
            name,
            seed: 11,
            stale_read: None,
            storms: true,
            refetch_wait: Duration::from_secs(2),
            confirm_refetch_after: None,
            delete_recheck_after: Duration::from_secs(60),
            run: Duration::from_secs(2 * 3600),
            tail: None,
            observer: Some(Delivery::Required),
        }
    }

    fn toml(&self) -> String {
        let mut api = ERRORS.to_string();
        if let Some((p, lag)) = self.stale_read {
            api.push_str(&format!(
                "\nstale_read = {{ probability = {p}, max_lag = \"{lag}\" }}"
            ));
        }
        config(self.seed, &api)
    }

    fn settings(&self) -> Settings {
        let mut s = common::settings(&kinds(), SETTLE_AGE);
        s.schedule.refetch_wait = self.refetch_wait;
        s.schedule.confirm_refetch_after = self.confirm_refetch_after;
        s.schedule.delete_recheck_after = self.delete_recheck_after;
        // No step waits on the throttle: the test drives one step at a time.
        s.limits.api_rps = 1000.0;
        s.limits.events_rps = 1000.0;
        assert!(s.validate().is_empty(), "{:?}", s.validate());
        s
    }
}

/// Counts what the mock answered, under the throttle.
#[derive(Default)]
struct Answers {
    requests: AtomicU64,
    rate_limited: AtomicU64,
    unavailable: AtomicU64,
    /// Every live platform object retrieved, with the time of its request.
    retrieved: Mutex<Vec<(EntityKey, serde_json::Value, Timestamp)>>,
}

struct Counted {
    inner: Arc<dyn StripeApi>,
    answers: Arc<Answers>,
    clock: Arc<dyn Clock>,
}

impl Counted {
    fn count<T>(&self, result: Result<T, PortError>) -> Result<T, PortError> {
        let a = &self.answers;
        a.requests.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = &result {
            match e.kind {
                PortErrorKind::RateLimited { .. } => a.rate_limited.fetch_add(1, Ordering::SeqCst),
                PortErrorKind::Unavailable => a.unavailable.fetch_add(1, Ordering::SeqCst),
                _ => 0,
            };
        }
        result
    }
}

#[async_trait]
impl StripeApi for Counted {
    async fn account(&self) -> Result<AccountId, PortError> {
        self.count(self.inner.account().await)
    }
    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError> {
        let at = self.clock.now();
        let retrieved = self.count(self.inner.retrieve(req).await);
        if let (Ok(Retrieved::Live(object)), Scope::Platform) = (&retrieved, &req.scope) {
            let key = EntityKey {
                account: platform(),
                kind: req.kind,
                id: req.id.clone(),
            };
            let mut seen = self.answers.retrieved.lock().unwrap();
            seen.push((key, object.clone(), at));
        }
        retrieved
    }
    async fn list(&self, req: &ListRequest) -> Result<Page, PortError> {
        self.count(self.inner.list(req).await)
    }
    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        self.count(self.inner.events(req).await)
    }
}

/// A notification source over the store whose `ack` hangs once armed: the unit that
/// reaches it is the one the test kills. It keeps what that ack would have settled.
struct HangingAcks {
    inner: Arc<SqliteStore>,
    armed: AtomicBool,
    caught: Mutex<Vec<(EntityKey, Seq)>>,
    hit: Notify,
}

#[async_trait]
impl NotificationSource for HangingAcks {
    async fn pending(&self, query: &PendingQuery) -> Result<PendingPage, PortError> {
        self.inner.pending(query).await
    }

    async fn ack(&self, token: FencingToken, items: &[(EntityKey, Seq)]) -> Result<(), PortError> {
        if self.armed.load(Ordering::SeqCst) && !items.is_empty() {
            *self.caught.lock().unwrap() = items.to_vec();
            self.hit.notify_one();
            std::future::pending::<()>().await;
        }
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

/// One engine instance, driven step by step.
struct Node {
    keeper: LeaseKeeper,
    status: watch::Receiver<LeaseStatus>,
    poller: EventPoller,
    worker: Worker,
    observer: RecordingObserver,
    /// Set when the node's acks can be made to hang.
    hang: Option<Arc<HangingAcks>>,
}

impl Node {
    /// IDs of the `written` events this node's observer received for records of `seqs`.
    fn written_ids(&self, seqs: &BTreeSet<Seq>) -> BTreeSet<String> {
        self.observer
            .events()
            .into_iter()
            .filter(|e| matches!(e.kind, EventKind::EntityWritten { .. }))
            .map(|e| e.id)
            .filter(|id| {
                seqs.iter()
                    .any(|s| id.ends_with(&format!("#n{}#written", s.0)))
            })
            .collect()
    }
}

/// Polls `fut` to completion, advancing the lockstep clocks to every deadline the
/// throttle sleeps to meanwhile (after a 429 it blocks, then ramps up from empty).
/// Fails the test if `fut` takes `REAL_CALL_TIMEOUT` of real time.
async fn drive<T>(
    ls: &Lockstep,
    sleeps: &mut mpsc::UnboundedReceiver<Timestamp>,
    fut: impl Future<Output = T>,
) -> T {
    let fut = tokio::time::timeout(REAL_CALL_TIMEOUT, fut);
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            out = &mut fut => return out.expect("a step finishes"),
            Some(deadline) = sleeps.recv() => {
                if let Ok(d) = (deadline - ls.now()).to_std()
                    && !d.is_zero()
                {
                    ls.advance(d).await;
                }
            }
        }
    }
}

/// The test's side of a run: the mock and the clocks, the store and the target every
/// node shares, and what the run has seen.
struct Harness {
    scenario: Scenario,
    ls: Lockstep,
    /// Deadlines the throttle sleeps to.
    sleeps: mpsc::UnboundedReceiver<Timestamp>,
    settings: Settings,
    store: Arc<SqliteStore>,
    target: Recorder,
    /// Throttled on the Live lane, bounded, counted.
    stripe: Arc<dyn StripeApi>,
    throttle: Throttle,
    answers: Arc<Answers>,
    /// The engine's first poll: the cursor it set.
    since: Option<Timestamp>,
    steps: u64,
    max_pending: u64,
    rows: RowLog,
}

/// What a finished run shows.
struct Outcome {
    comparison: Comparison,
    regressions: Vec<String>,
    stats: NotificationStats,
}

/// A unit's end: done for this step, or killed at its ack.
enum Worked {
    Idle,
    Killed,
}

impl Harness {
    async fn new(scenario: Scenario) -> Self {
        let ls = Lockstep::start(&scenario.toml()).await;
        let settings = scenario.settings();
        let store = Arc::new(
            SqliteStore::open_in_memory(ls.clock(), StoreOptions::default()).expect("store opens"),
        );
        let target = MemoryTarget::new(ls.clock.clone());
        for mapping in settings.mappings.values() {
            target.create_table(mapping);
        }
        let (tx, sleeps) = mpsc::unbounded_channel();
        let throttle = Throttle::new(
            Arc::new(Signalling {
                inner: ls.clock.clone(),
                sleeps: tx,
            }),
            &settings.limits,
        );
        let answers = Arc::new(Answers::default());
        let counted = Arc::new(Counted {
            inner: http(&ls.mock),
            answers: answers.clone(),
            clock: ls.clock(),
        });
        let stripe = throttle.stripe(
            bounded_stripe(counted, ls.clock(), CALL_TIMEOUT),
            Lane::Live,
        );
        Self {
            scenario,
            ls,
            sleeps,
            settings,
            store,
            target: Recorder::new(target),
            stripe,
            throttle,
            answers,
            since: None,
            steps: 0,
            max_pending: 0,
            rows: RowLog::default(),
        }
    }

    /// An instance named `holder` on the shared store; its acks hang once armed when
    /// `hang` is set.
    fn node(&self, holder: &str, hang: bool) -> Node {
        let clock = self.ls.clock();
        let keeper = LeaseKeeper::new(
            self.store.clone(),
            clock.clone(),
            PipelineId(PIPELINE.into()),
            holder.into(),
        );
        let status = keeper.status();
        let poller = EventPoller::new(
            EventStream::V1,
            platform(),
            self.stripe.clone(),
            self.store.clone(),
            self.store.clone(),
            clock.clone(),
        );
        let hang = hang.then(|| {
            Arc::new(HangingAcks {
                inner: self.store.clone(),
                armed: AtomicBool::new(false),
                caught: Mutex::default(),
                hit: Notify::new(),
            })
        });
        let source: Arc<dyn NotificationSource> = match &hang {
            Some(h) => h.clone(),
            None => self.store.clone(),
        };
        let observer = RecordingObserver::new();
        let observers = self
            .scenario
            .observer
            .map(|delivery| (delivery, Arc::new(observer.clone()) as Arc<dyn Observer>))
            .into_iter()
            .collect();
        let worker = Worker::new(WorkerDeps {
            stripe: self.stripe.clone(),
            source,
            sink: self.store.clone(),
            store: self.store.clone(),
            target: Arc::new(self.target.clone()),
            observers: Observers::new(PipelineId(PIPELINE.into()), clock.clone(), observers),
            clock,
            platform: platform(),
            lease: Some(status.clone()),
            stop: None,
            units: None,
        });
        Node {
            keeper,
            status,
            poller,
            worker,
            observer,
            hang,
        }
    }

    /// The first node takes the lease, resolves the platform account and polls once,
    /// which sets the cursor the expected set starts at.
    async fn start(&mut self, node: &mut Node) {
        node.keeper.tick(&self.settings.lease).await;
        let token = node
            .status
            .borrow()
            .token_at(self.ls.now())
            .expect("the only instance holds the lease");
        let resolve =
            resolve_platform_account(&*self.stripe, &*self.store, &self.ls.clock, None, token);
        let account = drive(&self.ls, &mut self.sleeps, resolve)
            .await
            .expect("the account resolves");
        assert_eq!(account, platform());
        self.poll(node).await;
        assert!(self.since.is_some(), "the first poll sets the cursor");
    }

    async fn poll(&mut self, node: &mut Node) {
        let token = node.status.borrow().token_at(self.ls.now());
        let poll = node.poller.poll_once(token, &self.settings);
        match drive(&self.ls, &mut self.sleeps, poll).await {
            Ok(Some(report)) => {
                if self.since.is_none() {
                    self.since = report.cursor;
                }
            }
            Ok(None) => {}
            // The supervisor retries a transient failure; so does the next step.
            Err(e) => assert_eq!(e.class(), ErrorClass::Transient, "poll failed: {e}"),
        }
    }

    /// Units until one reads nothing, or one is killed at its ack.
    async fn work(&mut self, node: &mut Node) -> Worked {
        let (halted, generations) = (BTreeSet::new(), BTreeMap::new());
        let ctx = WorkContext {
            settings: &self.settings,
            halted: &halted,
            generations: &generations,
            wait: Duration::ZERO,
        };
        for _ in 0..MAX_UNITS_PER_STEP {
            let permit = node.status.borrow().permit_at(self.ls.now());
            let worker = &mut node.worker;
            let hang = node.hang.clone();
            let unit = async {
                match hang {
                    Some(h) => tokio::select! {
                        report = worker.work_once(permit, &ctx) => Some(report),
                        () = h.hit.notified() => None,
                    },
                    None => Some(worker.work_once(permit, &ctx).await),
                }
            };
            match drive(&self.ls, &mut self.sleeps, unit).await {
                None => return Worked::Killed,
                Some(Ok(Some(report))) if report.read > 0 => {}
                Some(Ok(_)) => return Worked::Idle,
                Some(Err(e)) => {
                    assert_eq!(e.class(), ErrorClass::Transient, "unit failed: {e}");
                    return Worked::Idle;
                }
            }
        }
        panic!("still reading after {MAX_UNITS_PER_STEP} units");
    }

    /// Records the pending count and the rows written since the last look.
    async fn observe(&mut self) -> NotificationStats {
        let stats = self.store.stats().await.expect("stats");
        self.max_pending = self.max_pending.max(stats.pending);
        self.rows.observe(&self.target);
        stats
    }

    /// One step: time moves, the keeper ticks, the poller polls, the worker works.
    async fn step(&mut self, node: &mut Node) -> Worked {
        self.ls.advance(STEP).await;
        self.steps += 1;
        node.keeper.tick(&self.settings.lease).await;
        if self.scenario.storms && self.steps.is_multiple_of(STORM_EVERY) {
            self.ls.mock.force_rate_limit(STORM);
        }
        self.poll(node).await;
        let worked = self.work(node).await;
        self.observe().await;
        worked
    }

    async fn generate(&mut self, node: &mut Node, d: Duration) {
        for _ in 0..d.as_secs() / STEP.as_secs() {
            self.step(node).await;
        }
    }

    /// Quiesces the mock and steps on as the scenario's tail says.
    async fn settle(&mut self, node: &mut Node) -> NotificationStats {
        self.ls.mock.quiesce().await.expect("quiesce");
        let start = self.ls.now();
        let elapsed = |h: &Self| (h.ls.now() - start).to_std().unwrap();
        if let Some(tail) = self.scenario.tail {
            while elapsed(self) < tail {
                self.step(node).await;
            }
            return self.observe().await;
        }
        let lag = assert_lag_within_settle_age(&self.ls.mock, SETTLE_AGE);
        let s = &self.settings.schedule;
        let least = SETTLE_AGE
            + lag
            + s.delete_recheck_after
            + s.refetch_wait
            + s.confirm_refetch_after.unwrap_or_default()
            + STEP;
        loop {
            self.step(node).await;
            let stats = self.observe().await;
            if elapsed(self) >= least && stats.pending == 0 {
                return stats;
            }
            assert!(
                elapsed(self) < MAX_TAIL,
                "still {} pending {MAX_TAIL:?} after quiesce",
                stats.pending
            );
        }
    }

    /// Compares the target with the truth, and prints what the run saw.
    fn outcome(&self, stats: NotificationStats) -> Outcome {
        let truth = Truth::new(&self.ls.mock);
        let since = self.since.expect("polled");
        let comparison = truth.compare(&self.target.inner, since);
        let regressions = self.rows.regressions(&truth);
        let a = &self.answers;
        println!(
            "{}: seed {}, {} steps; largest stats().pending {}; {} rows tracked; \
             {} expected live ({} equal, {} silently behind, {} behind), {} expected \
             deleted; tolerated children: {} removed, {} orphaned; {} requests, {} rate \
             limited, {} unavailable; final {:?}; equal rows by type {:?}",
            self.scenario.name,
            self.scenario.seed,
            self.steps,
            self.max_pending,
            self.rows.rows_seen(),
            comparison.expected_live,
            comparison.equal,
            comparison.silently_behind,
            comparison.behind.len(),
            comparison.expected_deleted,
            comparison.removed_children,
            comparison.orphaned_children,
            a.requests.load(Ordering::SeqCst),
            a.rate_limited.load(Ordering::SeqCst),
            a.unavailable.load(Ordering::SeqCst),
            stats,
            comparison.equal_by_type,
        );
        Outcome {
            comparison,
            regressions,
            stats,
        }
    }

    /// The faults the scenario turns on happened.
    fn assert_faults_seen(&self) {
        let a = &self.answers;
        assert!(a.unavailable.load(Ordering::SeqCst) > 0, "no 5xx or reset");
        if self.scenario.storms {
            assert!(a.rate_limited.load(Ordering::SeqCst) > 0, "no 429");
            assert!(self.throttle.stats().last_rate_limited_at.is_some());
        }
    }
}

/// One instance through the scenario: generation for `run`, then the tail.
async fn single(scenario: Scenario) -> (Harness, Outcome) {
    let mut h = Harness::new(scenario).await;
    let mut node = h.node("a", false);
    h.start(&mut node).await;
    let run = h.scenario.run;
    h.generate(&mut node, run).await;
    let stats = h.settle(&mut node).await;
    let outcome = h.outcome(stats);
    (h, outcome)
}

fn assert_no_regression(outcome: &Outcome) {
    assert!(
        outcome.regressions.is_empty(),
        "{} rows regressed: {:#?}",
        outcome.regressions.len(),
        outcome.regressions
    );
}

#[tokio::test]
async fn the_target_matches_the_truth_after_quiesce() {
    let (h, outcome) = single(Scenario::faulty("matches the truth")).await;
    h.assert_faults_seen();
    outcome.comparison.assert_holds();
    assert!(outcome.comparison.expected_live > 0);
    assert_eq!(outcome.stats.parked, 0, "something was parked");
}

#[tokio::test]
async fn rows_never_regress_without_stale_reads() {
    let (h, outcome) = single(Scenario::faulty("never regress")).await;
    h.assert_faults_seen();
    assert!(h.rows.rows_seen() > 0);
    assert_no_regression(&outcome);
}

#[tokio::test]
async fn the_refetch_wait_covers_stale_reads() {
    let scenario = Scenario {
        stale_read: Some((0.3, "2s")),
        refetch_wait: Duration::from_secs(5),
        ..Scenario::faulty("refetch wait")
    };
    let (h, outcome) = single(scenario.clone()).await;
    assert_no_regression(&outcome);
    outcome.comparison.assert_holds();
    println!("refetch wait: {} stale reads", stale_reads(&h));

    // The same faults without the wait: retrieves do come back stale, so the run above
    // was exposed to them.
    let unwaited = Scenario {
        refetch_wait: Duration::ZERO,
        run: Duration::from_secs(3600),
        ..scenario
    };
    let (h, _) = single(unwaited).await;
    let stale = stale_reads(&h);
    println!("no refetch wait: {stale} stale reads");
    assert!(stale > 0, "no retrieve was stale; the fault is off");
}

/// How many of the run's retrieves returned a state older than the truth's at the time.
fn stale_reads(h: &Harness) -> usize {
    let truth = Truth::new(&h.ls.mock);
    truth.stale_reads(&h.answers.retrieved.lock().unwrap())
}

/// Stale reads up to 5 s with no refetch wait, compared 30 s after quiesce.
fn stale_writes(confirm_refetch_after: Option<Duration>) -> Scenario {
    Scenario {
        seed: 3,
        stale_read: Some((0.3, "5s")),
        storms: false,
        refetch_wait: Duration::ZERO,
        confirm_refetch_after,
        // Short enough to finish inside the tail.
        delete_recheck_after: Duration::from_secs(10),
        run: Duration::from_secs(3600),
        tail: Some(Duration::from_secs(30)),
        // A required observer that failed after the write would skip the confirm.
        observer: None,
        ..Scenario::faulty("stale writes")
    }
}

#[tokio::test]
async fn a_confirming_refetch_repairs_a_stale_write() {
    let (_, outcome) = single(stale_writes(Some(Duration::from_secs(10)))).await;
    outcome.comparison.assert_holds();

    // The same seed without the confirming refetch leaves a row behind: the test bites.
    let (_, unconfirmed) = single(stale_writes(None)).await;
    assert!(
        !unconfirmed.comparison.behind.is_empty(),
        "without the confirming refetch no row was left behind; pick another seed"
    );
}

#[tokio::test]
async fn a_killed_holder_is_repeated_by_the_next() {
    let scenario = Scenario {
        storms: false,
        run: Duration::from_secs(1800),
        ..Scenario::faulty("killed holder")
    };
    let mut h = Harness::new(scenario).await;
    let mut a = h.node("a", true);
    h.start(&mut a).await;
    h.generate(&mut a, h.scenario.run).await;
    // Everything so far settled, and generation off, so that nothing changes between
    // A's fetches and B's.
    h.settle(&mut a).await;

    // Fresh work: customers with a subscription (items) and an invoice (lines).
    for i in 0..3 {
        let customer =
            h.ls.mock
                .create_customer(NewCustomer {
                    email: Some(format!("killed{i}@example.com")),
                    ..NewCustomer::default()
                })
                .expect("customer");
        h.ls.mock
            .run_action(Action::StartSubscription {
                customer: Some(customer.clone()),
                prices: None,
            })
            .expect("subscription");
        h.ls.mock
            .run_action(Action::OneOffInvoice {
                customer: Some(customer),
                outcome: None,
            })
            .expect("invoice");
    }

    // A applies a unit and dies at its ack.
    a.hang.as_ref().unwrap().armed.store(true, Ordering::SeqCst);
    let mut killed = false;
    for _ in 0..12 {
        if matches!(h.step(&mut a).await, Worked::Killed) {
            killed = true;
            break;
        }
    }
    assert!(killed, "no unit reached its ack");
    let caught = a.hang.as_ref().unwrap().caught.lock().unwrap().clone();
    let seqs: BTreeSet<Seq> = caught.iter().map(|(_, s)| *s).collect();
    let by_a = a.written_ids(&seqs);
    assert!(!by_a.is_empty(), "the killed unit wrote nothing");
    // Dropped without releasing its lease.
    drop(a);

    // B waits out A's lease and takes over on the same store.
    let mut b = h.node("b", false);
    let waited = h.ls.now();
    loop {
        h.ls.advance(STEP).await;
        b.keeper.tick(&h.settings.lease).await;
        if b.status.borrow().permit_at(h.ls.now()).is_some() {
            break;
        }
        assert!(
            (h.ls.now() - waited).to_std().unwrap() < Duration::from_secs(600),
            "B never got a permit"
        );
    }
    // B repeats A's unit before polling anything new.
    for _ in 0..20 {
        h.work(&mut b).await;
        if h.observe().await.pending == 0 {
            break;
        }
        h.ls.advance(STEP).await;
        b.keeper.tick(&h.settings.lease).await;
    }
    assert_eq!(b.written_ids(&seqs), by_a, "B's events for A's unit");

    h.ls.mock.resume_generation();
    h.generate(&mut b, Duration::from_secs(1800)).await;
    let stats = h.settle(&mut b).await;
    let outcome = h.outcome(stats);
    outcome.comparison.assert_holds();
    assert_eq!(outcome.stats.parked, 0);
}

/// Yields until `cond` holds; fails the test at `deadline` (real time).
async fn until(what: &str, deadline: Instant, cond: impl Fn() -> bool) {
    while !cond() {
        assert!(
            Instant::now() < deadline,
            "{what}: not within the real-time bound"
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn the_engine_runs_end_to_end() {
    let ls = Arc::new(
        Lockstep::start(
            r#"
seed = 5
[events]
visibility_lag = { distribution = "lognormal", median_ms = 500, p99_ms = 3000 }
"#,
        )
        .await,
    );
    let settings = common::settings(&kinds(), SETTLE_AGE);
    let store = Arc::new(
        SqliteStore::open_in_memory(ls.clock(), StoreOptions::default()).expect("store opens"),
    );
    let target = MemoryTarget::new(ls.clock.clone());
    for mapping in settings.mappings.values() {
        target.create_table(mapping);
    }
    let (control, source) = control_channel();
    let engine = Engine::new(
        EngineDeps {
            lock: store.clone(),
            clock: ls.clock(),
            stripe: http(&ls.mock),
            sink: store.clone(),
            source: store.clone(),
            store: store.clone(),
            target: Arc::new(target.clone()),
            config: Arc::new(StaticConfig::new(settings)),
            control: Some(Arc::new(source)),
            observers: vec![],
        },
        EngineOptions {
            pipeline: PipelineId(PIPELINE.into()),
            holder: "a".into(),
            long_poll: Duration::ZERO,
        },
    );
    let status = engine.status();
    let run = tokio::spawn(engine.run(std::future::pending()));
    let pumping = Arc::new(AtomicBool::new(true));
    let max_pending = Arc::new(AtomicU64::new(0));
    let pump = tokio::spawn({
        let (ls, pumping, store, max_pending) = (
            ls.clone(),
            pumping.clone(),
            store.clone(),
            max_pending.clone(),
        );
        async move {
            while pumping.load(Ordering::SeqCst) {
                ls.advance(Duration::from_millis(250)).await;
                let pending = store.stats().await.expect("stats").pending;
                max_pending.fetch_max(pending, Ordering::SeqCst);
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(60);
    let id = ls
        .mock
        .create_customer(NewCustomer {
            email: Some("first@example.com".into()),
            ..NewCustomer::default()
        })
        .expect("customer");
    let key = EntityKey {
        account: platform(),
        kind: EntityType::Customer,
        id: id.clone(),
    };
    let email = |target: &MemoryTarget| {
        row_of(target, &key).map(|r| r.snapshot["email"].as_str().unwrap_or_default().to_owned())
    };
    until("the row", deadline, || email(&target).is_some()).await;
    assert_eq!(status.snapshot().state, RunState::Running);

    ls.mock
        .update_customer(
            &id,
            CustomerUpdate::SetEmail(Some("second@example.com".into())),
        )
        .expect("update");
    until("the update", deadline, || {
        email(&target).as_deref() == Some("second@example.com")
    })
    .await;

    ls.mock.delete_customer(&id).expect("delete");
    until("the delete", deadline, || email(&target).is_none()).await;
    assert_eq!(status.snapshot().state, RunState::Running);

    let left = deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(left, control.send(Command::Shutdown))
        .await
        .expect("the shutdown is answered in time")
        .expect("the shutdown is accepted");
    let left = deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(left, run)
        .await
        .expect("run ends in time")
        .expect("run does not panic");
    pumping.store(false, Ordering::SeqCst);
    pump.await.expect("the pump does not panic");
    println!(
        "engine run: largest stats().pending {}",
        max_pending.load(Ordering::SeqCst)
    );
}

/// `Engine::run` against the mock with faults on (5xx, resets and 429 storms, the
/// faulty runs' config): half an hour of simulated generation, quiesce, then on until
/// nothing is pending. The engine never halts, and the target matches the truth. The
/// restart threshold is the default.
#[tokio::test]
async fn the_engine_rides_out_faults_end_to_end() {
    let scenario = Scenario {
        run: Duration::from_secs(1800),
        ..Scenario::faulty("engine run with faults")
    };
    let ls = Lockstep::start(&scenario.toml()).await;
    let mut settings = scenario.settings();
    // The engine waits on the throttle itself here, on the clock the test advances.
    settings.limits = Default::default();
    settings.limits.events_rps = 50.0;
    let store = Arc::new(
        SqliteStore::open_in_memory(ls.clock(), StoreOptions::default()).expect("store opens"),
    );
    let target = MemoryTarget::new(ls.clock.clone());
    for mapping in settings.mappings.values() {
        target.create_table(mapping);
    }
    let answers = Arc::new(Answers::default());
    let stripe = Arc::new(Counted {
        inner: http(&ls.mock),
        answers: answers.clone(),
        clock: ls.clock(),
    });
    let (control, source) = control_channel();
    let engine = Engine::new(
        EngineDeps {
            lock: store.clone(),
            clock: ls.clock(),
            stripe,
            sink: store.clone(),
            source: store.clone(),
            store: store.clone(),
            target: Arc::new(target.clone()),
            config: Arc::new(StaticConfig::new(settings.clone())),
            control: Some(Arc::new(source)),
            observers: vec![],
        },
        EngineOptions {
            pipeline: PipelineId(PIPELINE.into()),
            holder: "a".into(),
            long_poll: Duration::ZERO,
        },
    );
    let status = engine.status();
    let run = tokio::spawn(engine.run(std::future::pending()));
    let real = Instant::now() + Duration::from_secs(120);

    // The first poll sets the cursor the expected set starts at.
    let cursor = || status.snapshot().polling.v1.and_then(|p| p.cursor);
    until("the first poll", real, || cursor().is_some()).await;
    let since = cursor().expect("polled");

    let tick = Duration::from_millis(250);
    let mut ticks = 0u64;
    let end = ls.now() + chrono::TimeDelta::from_std(scenario.run).unwrap();
    while ls.now() < end {
        ls.advance(tick).await;
        ticks += 1;
        if ticks.is_multiple_of(STORM_EVERY * 4) {
            ls.mock.force_rate_limit(STORM);
        }
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(
            Instant::now() < real,
            "generation: not within the real-time bound"
        );
    }

    ls.mock.quiesce().await.expect("quiesce");
    let lag = assert_lag_within_settle_age(&ls.mock, SETTLE_AGE);
    let s = &settings.schedule;
    let least = SETTLE_AGE + lag + s.delete_recheck_after + s.refetch_wait + STEP;
    let quiet = ls.now();
    let mut max_pending = 0;
    loop {
        ls.advance(tick).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let pending = store.stats().await.expect("stats").pending;
        max_pending = max_pending.max(pending);
        let elapsed = (ls.now() - quiet).to_std().unwrap();
        if elapsed >= least && pending == 0 {
            break;
        }
        assert!(elapsed < MAX_TAIL, "still {pending} pending after quiesce");
        assert!(
            Instant::now() < real,
            "tail: not within the real-time bound"
        );
    }

    let snapshot = status.snapshot();
    assert_eq!(snapshot.state, RunState::Running);
    assert!(snapshot.errors.is_empty(), "{:?}", snapshot.errors);
    assert!(
        answers.unavailable.load(Ordering::SeqCst) > 0,
        "no 5xx or reset"
    );
    assert!(answers.rate_limited.load(Ordering::SeqCst) > 0, "no 429");
    let comparison = Truth::new(&ls.mock).compare(&target, since);
    println!(
        "engine run with faults: {} requests, {} rate limited, {} unavailable; {} \
         expected live ({} equal, {} silently behind), {} expected deleted; largest \
         pending after quiesce {max_pending}; {:?} real",
        answers.requests.load(Ordering::SeqCst),
        answers.rate_limited.load(Ordering::SeqCst),
        answers.unavailable.load(Ordering::SeqCst),
        comparison.expected_live,
        comparison.equal,
        comparison.silently_behind,
        comparison.expected_deleted,
        Instant::now() + Duration::from_secs(120) - real,
    );
    comparison.assert_holds();
    assert!(comparison.expected_live > 0);

    tokio::time::timeout(Duration::from_secs(30), control.send(Command::Shutdown))
        .await
        .expect("the shutdown is answered in time")
        .expect("the shutdown is accepted");
    // The loops stop within the grace, which only moves with the clock.
    let shutdown = async {
        while !run.is_finished() {
            ls.advance(tick).await;
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), shutdown)
        .await
        .expect("run ends in time");
}
