//! What the end-to-end tests against the Stripe mock share: the lockstep clocks, the
//! HTTP Stripe stack, the settings, the comparison of a synced target with the mock's
//! truth log, and the harness that drives engine nodes built from the step functions
//! (lease keeper, poller, worker, and the backfiller) one step at a time.

// Each test binary uses its own part of this module.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ductkit_core::engine::worker::{WorkContext, Worker, WorkerDeps};
use ductkit_core::engine::{
    BackfillDeps, Backfiller, CALL_TIMEOUT, Did, Engine, EngineDeps, EngineOptions, EventPoller,
    FIRST_GENERATION, Lane, LeaseKeeper, LeaseStatus, Observers, PassContext, PassReport, Throttle,
    bounded_stripe, resolve_platform_account,
};
use ductkit_core::fakes::control::ControlHandle;
use ductkit_core::fakes::settings::with_mappings;
use ductkit_core::fakes::target::MemoryRow;
use ductkit_core::fakes::{
    FakeClock, MemoryTarget, RecordingObserver, StaticConfig, StaticSecrets, control_channel,
};
use ductkit_core::state::generations::{GenerationStore, reconcile};
use ductkit_core::state::passes::{PassState, PassStore};
use ductkit_core::{
    AccountId, ApplyBatch, Clock, Command, DeferItem, Delivery, EntityKey, EntityType, ErrorClass,
    EventKind, EventPage, EventStream, EventsRequest, FencingToken, Generation, LeftoverPage,
    LeftoverScan, ListRequest, Mapping, NotificationSource, NotificationStats, Observer, Page,
    ParkItem, PendingPage, PendingQuery, PipelineId, PortError, PortErrorKind, RemoveDeleted,
    RetrieveRequest, Retrieved, RowKey, RowOp, RowOutcome, Scope, SecretRef, Seq, Settings,
    StripeApi, TableReport, Target, Timestamp,
};
use ductkit_store_sqlite::{SqliteStore, StoreOptions};
use ductkit_stripe_client::{HttpStripe, HttpStripeConfig};
use ductkit_stripe_mock::{ChangeKind, Config, MockStripe, ObjectType};
use serde_json::Value;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

pub const KEY_REF: &str = "stripe_key";
pub const PLATFORM: &str = "acct_1PlatformMock000";
pub const PIPELINE: &str = "live";
/// The start of time: what a comparison starts from when the engine backfills, so every
/// announced object is expected.
pub const BEGINNING: Timestamp = Timestamp::MIN_UTC;
/// Real time a single engine call may take before the test fails instead of hanging
/// (a call blocked on the throttle would wait for a clock nobody advances).
pub const REAL_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Every type the engine syncs, as the mock and the engine name them.
pub const TYPES: [(ObjectType, EntityType); 7] = [
    (ObjectType::Customer, EntityType::Customer),
    (ObjectType::Product, EntityType::Product),
    (ObjectType::Price, EntityType::Price),
    (ObjectType::Subscription, EntityType::Subscription),
    (ObjectType::SubscriptionItem, EntityType::SubscriptionItem),
    (ObjectType::Invoice, EntityType::Invoice),
    (ObjectType::InvoiceLineItem, EntityType::InvoiceLineItem),
];

/// Drives the mock's clock and the engine's together, so they always agree.
pub struct Lockstep {
    pub mock: MockStripe,
    pub clock: FakeClock,
}

impl Lockstep {
    pub async fn start(toml: &str) -> Self {
        let mock = MockStripe::start(Config::from_toml_str(toml).expect("valid config"))
            .await
            .expect("mock starts");
        let clock = FakeClock::new(mock.now().to_datetime());
        Self { mock, clock }
    }

    /// `d`, rounded up to whole milliseconds (the mock's resolution).
    pub async fn advance(&self, d: Duration) {
        let ms = d.as_nanos().div_ceil(1_000_000);
        let ms = u64::try_from(ms).expect("advance in range");
        let target = self.mock.now().plus_ms(ms as i64);
        self.mock.advance_to(target).await.expect("mock advances");
        self.clock.advance(Duration::from_millis(ms));
        assert_eq!(self.mock.now().to_datetime(), self.clock.now());
    }

    pub fn now(&self) -> Timestamp {
        self.clock.now()
    }

    pub fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(self.clock.clone())
    }
}

/// Valid settings mapping `kinds`, with `settle_age`, a lease renewed well inside its
/// duration by a test that ticks every few seconds, and room for every page of a poll:
/// a test that drives polls one at a time would otherwise wait on the throttle for
/// ever (`REAL_CALL_TIMEOUT` catches it).
pub fn settings(kinds: &[EntityType], settle_age: Duration) -> Settings {
    let mut s = with_mappings(kinds);
    s.schedule.settle_age = settle_age;
    s.lease.duration = Duration::from_secs(120);
    s.lease.margin = Duration::from_secs(5);
    s.limits.events_rps = 50.0;
    assert!(s.validate().is_empty(), "{:?}", s.validate());
    s
}

/// The HTTP client against `m`, unthrottled and unbounded.
pub fn http(m: &MockStripe) -> Arc<dyn StripeApi> {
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

/// A clock that reports each sleep's deadline before sleeping on the fake clock, so a
/// test can advance exactly to where something waits.
pub struct Signalling {
    pub inner: FakeClock,
    pub sleeps: mpsc::UnboundedSender<Timestamp>,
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

/// The largest visibility lag the mock drew. It must settle within `settle_age` (less
/// the one second `created` loses to rounding): otherwise a miss is the config's, not
/// the engine's.
pub fn assert_lag_within_settle_age(m: &MockStripe, settle_age: Duration) -> Duration {
    let max = m
        .event_timeline()
        .iter()
        .map(|e| e.visible_at.0 - e.created.0)
        .max()
        .unwrap_or(0);
    let max = Duration::from_millis(u64::try_from(max).expect("lag is not negative"));
    assert!(
        max + Duration::from_secs(1) < settle_age,
        "the seed draws a lag of {max:?}, too close to the settle age"
    );
    max
}

pub fn platform() -> AccountId {
    AccountId(PLATFORM.into())
}

fn entity_type(t: ObjectType) -> Option<EntityType> {
    TYPES.iter().find(|(o, _)| *o == t).map(|(_, e)| *e)
}

/// A child type's parent type and the field of the child naming its parent.
fn parent_of(kind: EntityType) -> Option<(EntityType, &'static str)> {
    match kind {
        EntityType::SubscriptionItem => Some((EntityType::Subscription, "subscription")),
        EntityType::InvoiceLineItem => Some((EntityType::Invoice, "invoice")),
        _ => None,
    }
}

pub fn row_key(key: &EntityKey) -> RowKey {
    RowKey {
        account: key.account.clone(),
        id: key.id.clone(),
    }
}

/// The row of `key` in the table `with_mappings` gives its type.
pub fn row_of(target: &MemoryTarget, key: &EntityKey) -> Option<MemoryRow> {
    target.row(key.kind.as_str(), &row_key(key))
}

/// One object's truth.
#[derive(Debug, Default)]
struct Object {
    /// Every live state, with its version and truth-log sequence, in truth-log order.
    states: Vec<State>,
    /// The latest entry's version, and its state if that entry is not a delete.
    latest: (u64, Option<Value>),
    /// The sequence and time of the latest entry that announced an event.
    announced: Option<(u64, Timestamp)>,
}

#[derive(Debug)]
struct State {
    version: u64,
    seq: u64,
    value: Value,
    /// When the state was written.
    at: Timestamp,
}

/// The mock's truth log for the synced types, as a test judges a target by it.
///
/// Like the reference consumer's (`crates/stripe-mock/tests/reference_consumer`), it
/// holds a consumer that refetches on events to the last announced change: a later
/// silent change (a customer's `next_invoice_sequence` when an invoice is finalized,
/// a subscription item's new period) sends no event, so only a sweep (stage 4) can
/// bring it. A row at such a state is tolerated and counted as silently behind.
pub struct Truth {
    objects: BTreeMap<EntityKey, Object>,
}

/// How a target compares with the truth. Children follow their parent: a child row
/// whose child was removed, or whose parent was deleted, stays live until a sweep (stage 4)
/// and is tolerated here, but counted; a marked row is the sweep's result and is not.
#[derive(Debug, Default)]
pub struct Comparison {
    /// Live objects and children expected to have a row.
    pub expected_live: usize,
    /// Deleted objects expected to have no row, or a row marked deleted.
    pub expected_deleted: usize,
    /// Expected rows equal to the latest state.
    pub equal: usize,
    /// Rows behind the latest state only by changes no event announced, and children
    /// with no row that appeared after their parent's last announced change.
    pub silently_behind: usize,
    /// Expected objects whose row holds a state older than their last announced change.
    pub behind: Vec<EntityKey>,
    /// Live child rows kept after their child was removed.
    pub removed_children: usize,
    /// Live child rows kept after their parent was deleted.
    pub orphaned_children: usize,
    /// Everything else that is wrong, one line each.
    pub problems: Vec<String>,
    /// Rows equal to the latest state, per type.
    pub equal_by_type: BTreeMap<EntityType, usize>,
}

impl Comparison {
    pub fn assert_holds(&self) {
        assert!(
            self.behind.is_empty() && self.problems.is_empty(),
            "the target differs from the truth: {} rows behind {:?}; {} problems: {:#?}",
            self.behind.len(),
            self.behind,
            self.problems.len(),
            self.problems
        );
    }

    /// `assert_holds`, and nothing is silently behind, no child row is kept after its
    /// child was removed or its parent deleted.
    pub fn assert_converged(&self) {
        self.assert_holds();
        assert!(
            self.silently_behind == 0 && self.removed_children == 0 && self.orphaned_children == 0,
            "the target has not converged: {} rows silently behind; child rows kept: {} \
             removed, {} orphaned",
            self.silently_behind,
            self.removed_children,
            self.orphaned_children
        );
    }
}

impl Truth {
    pub fn new(m: &MockStripe) -> Self {
        let mut objects: BTreeMap<EntityKey, Object> = BTreeMap::new();
        for u in m.truth_log() {
            let Some(kind) = entity_type(u.object_type) else {
                continue;
            };
            let key = EntityKey {
                account: AccountId(u.account.clone().unwrap_or_else(|| PLATFORM.into())),
                kind,
                id: u.object_id.clone(),
            };
            let o = objects.entry(key).or_default();
            if !u.events.snapshot.is_empty() {
                o.announced = Some((u.seq, u.at.to_datetime()));
            }
            if u.kind == ChangeKind::Deleted {
                o.latest = (u.version, None);
            } else {
                o.states.push(State {
                    version: u.version,
                    seq: u.seq,
                    value: u.state.clone(),
                    at: u.at.to_datetime(),
                });
                o.latest = (u.version, Some(u.state));
            }
        }
        Self { objects }
    }

    /// The highest version of `key` whose state equals `snapshot`.
    pub fn version_of(&self, key: &EntityKey, snapshot: &Value) -> Option<u64> {
        self.objects
            .get(key)?
            .states
            .iter()
            .rev()
            .find(|s| s.value == *snapshot)
            .map(|s| s.version)
    }

    /// How many of `reads` (a live object as retrieved, with the time of the request)
    /// were stale: they returned a state older than the one the truth held for the
    /// object when the request was made.
    pub fn stale_reads(&self, reads: &[(EntityKey, Value, Timestamp)]) -> usize {
        reads
            .iter()
            .filter(|(key, value, at)| {
                let Some(o) = self.objects.get(key) else {
                    return false;
                };
                let current = o.states.iter().rev().find(|s| s.at <= *at);
                let read = self.version_of(key, value);
                matches!((current, read), (Some(c), Some(r)) if r < c.version)
            })
            .count()
    }

    /// The version of the entry that deleted `key`, if its latest entry is a delete.
    pub fn deleted_at_version(&self, key: &EntityKey) -> Option<u64> {
        let o = self.objects.get(key)?;
        o.latest.1.is_none().then_some(o.latest.0)
    }

    /// The parent named by a child's last live state.
    fn parent(&self, key: &EntityKey) -> Option<EntityKey> {
        let (kind, field) = parent_of(key.kind)?;
        let state = self.objects.get(key)?.states.last()?;
        Some(EntityKey {
            account: key.account.clone(),
            kind,
            id: state.value[field].as_str()?.to_string(),
        })
    }

    /// Keys of the parent types with an announced truth-log entry at or after `since`.
    pub fn expected_parents(&self, since: Timestamp) -> BTreeSet<EntityKey> {
        self.objects
            .iter()
            .filter(|(k, o)| {
                parent_of(k.kind).is_none() && o.announced.is_some_and(|(_, at)| at >= since)
            })
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Compares `target` with the truth. The expected set is every object of a parent
    /// type with an announced truth-log entry at or after `since` (the engine's first
    /// poll), and every child the truth holds under one of them; earlier objects need
    /// a backfill (stage 4).
    pub fn compare(&self, target: &MemoryTarget, since: Timestamp) -> Comparison {
        let expected = self.expected_parents(since);
        let mut c = Comparison::default();
        for (key, o) in &self.objects {
            let row = row_of(target, key);
            let latest = o.latest.1.as_ref();
            let Some(parent) = parent_of(key.kind).map(|_| self.parent(key)) else {
                // A parent type.
                match (expected.contains(key), latest, row) {
                    (false, _, None) => {}
                    (false, _, Some(_)) => c.problems.push(format!(
                        "{key:?}: a row, but no announced change since the first poll"
                    )),
                    (true, None, None) => c.expected_deleted += 1,
                    (true, None, Some(row)) => {
                        c.expected_deleted += 1;
                        if row.deleted_at.is_none() {
                            c.problems
                                .push(format!("{key:?}: deleted, but its row is live"));
                        }
                    }
                    (true, Some(state), row) => {
                        c.expected_live += 1;
                        let horizon = o.announced.expect("expected objects announced").0;
                        self.judge_live(key, o, state, horizon, row, &mut c);
                    }
                }
                continue;
            };
            // A child: expected when its parent is.
            let parent = parent.filter(|p| expected.contains(p));
            let Some(p) = parent else {
                if row.is_some() {
                    c.problems
                        .push(format!("{key:?}: a row, but its parent was never expected"));
                }
                continue;
            };
            if !self.is_live(&p) {
                c.orphaned_children += row.is_some_and(|r| r.deleted_at.is_none()) as usize;
                continue;
            }
            // What the parent's last announced change carried.
            let horizon = self.objects[&p]
                .announced
                .expect("expected parents announced")
                .0;
            match (latest, row) {
                (None, None) => {}
                (None, Some(row)) => c.removed_children += row.deleted_at.is_none() as usize,
                (Some(state), row) => {
                    c.expected_live += 1;
                    self.judge_live(key, o, state, horizon, row, &mut c);
                }
            }
        }
        c
    }

    fn is_live(&self, key: &EntityKey) -> bool {
        self.objects.get(key).is_some_and(|o| o.latest.1.is_some())
    }

    /// Every object the truth holds live at its latest entry; a child only under a live
    /// parent (a deleted parent's children have no delete entry of their own).
    pub fn live_keys(&self) -> BTreeSet<EntityKey> {
        self.objects
            .keys()
            .filter(|key| self.is_live(key))
            .filter(|key| {
                parent_of(key.kind).is_none() || self.parent(key).is_some_and(|p| self.is_live(&p))
            })
            .cloned()
            .collect()
    }

    /// Judges the row of a live object against its latest `state`. Any state from the
    /// one current at `horizon` (the last announced change of the object, or of its
    /// parent) on is one an event-driven consumer can hold.
    fn judge_live(
        &self,
        key: &EntityKey,
        o: &Object,
        state: &Value,
        horizon: u64,
        row: Option<MemoryRow>,
        c: &mut Comparison,
    ) {
        let first = o.states.iter().rposition(|s| s.seq <= horizon);
        let acceptable = |snapshot: &Value| {
            o.states[first.unwrap_or(0)..]
                .iter()
                .any(|s| s.value == *snapshot)
        };
        match row {
            Some(row) if row.deleted_at.is_some() => c
                .problems
                .push(format!("{key:?}: live, but its row is marked deleted")),
            Some(row) if row.snapshot == *state => {
                c.equal += 1;
                *c.equal_by_type.entry(key.kind).or_default() += 1;
            }
            // Created after the horizon, silently.
            None if first.is_none() => c.silently_behind += 1,
            None => c.problems.push(format!("{key:?}: live, no row")),
            Some(row) if acceptable(&row.snapshot) => c.silently_behind += 1,
            Some(row) => match self.version_of(key, &row.snapshot) {
                Some(_) => c.behind.push(key.clone()),
                None => c.problems.push(format!(
                    "{key:?}: the row matches no state of its {} versions",
                    o.latest.0
                )),
            },
        }
    }
}

/// A target that remembers which rows each write touched, over a `MemoryTarget`.
#[derive(Clone)]
pub struct Recorder {
    pub inner: MemoryTarget,
    touched: Arc<Mutex<BTreeSet<EntityKey>>>,
}

impl Recorder {
    pub fn new(inner: MemoryTarget) -> Self {
        Self {
            inner,
            touched: Arc::default(),
        }
    }

    /// The keys written since the last call.
    pub fn take_touched(&self) -> BTreeSet<EntityKey> {
        std::mem::take(&mut *self.touched.lock().unwrap())
    }
}

#[async_trait]
impl Target for Recorder {
    async fn validate(&self, mappings: &[Mapping]) -> Result<Vec<TableReport>, PortError> {
        self.inner.validate(mappings).await
    }

    async fn apply(&self, batch: &ApplyBatch) -> Result<Vec<RowOutcome>, PortError> {
        {
            let mut touched = self.touched.lock().unwrap();
            for op in &batch.ops {
                let (table, key) = match op {
                    RowOp::Upsert { table, key, .. }
                    | RowOp::MarkDeleted { table, key, .. }
                    | RowOp::Restamp { table, key, .. } => (table, key),
                };
                let kind = *EntityType::all()
                    .iter()
                    .find(|k| k.as_str() == table.table)
                    .expect("tables are named after their type");
                touched.insert(EntityKey {
                    account: key.account.clone(),
                    kind,
                    id: key.id.clone(),
                });
            }
        }
        self.inner.apply(batch).await
    }

    async fn scan_leftovers(&self, scan: &LeftoverScan) -> Result<LeftoverPage, PortError> {
        self.inner.scan_leftovers(scan).await
    }

    async fn remove_deleted(&self, batch: &RemoveDeleted) -> Result<u32, PortError> {
        self.inner.remove_deleted(batch).await
    }

    async fn now(&self) -> Result<Timestamp, PortError> {
        self.inner.now().await
    }
}

/// Each row's snapshots as seen after successive steps (`None`: no row), kept only
/// when they change.
#[derive(Default)]
pub struct RowLog {
    seen: BTreeMap<EntityKey, Vec<Option<Value>>>,
}

impl RowLog {
    /// Reads the rows `recorder` saw written since the last call. A stub (a delete of an
    /// entity never written: marked deleted, snapshot JSON `null`) holds no state and is
    /// seen as no row; a live row with a null snapshot is kept, and matches no state.
    pub fn observe(&mut self, recorder: &Recorder) {
        for key in recorder.take_touched() {
            let now = row_of(&recorder.inner, &key)
                .filter(|r| !(r.snapshot.is_null() && r.deleted_at.is_some()))
                .map(|r| r.snapshot);
            let seen = self.seen.entry(key).or_default();
            if seen.last() != Some(&now) {
                seen.push(now);
            }
        }
    }

    /// Rows whose truth version (the highest version whose state equals the row) ever
    /// went down from one step to a later one, or that matched no state at all. A row
    /// that disappears counts at the version that deleted its object, if any.
    pub fn regressions(&self, truth: &Truth) -> Vec<String> {
        let mut problems = Vec::new();
        for (key, snapshots) in &self.seen {
            let mut high: Option<u64> = None;
            for snapshot in snapshots {
                let version = match snapshot {
                    Some(s) => match truth.version_of(key, s) {
                        Some(v) => v,
                        None => {
                            problems.push(format!("{key:?}: a row matching no state"));
                            continue;
                        }
                    },
                    None => match truth.deleted_at_version(key) {
                        Some(v) => v,
                        // Removed without a delete in the truth: nothing to compare.
                        None => continue,
                    },
                };
                if let Some(h) = high
                    && version < h
                {
                    problems.push(format!("{key:?}: went from version {h} back to {version}"));
                }
                high = Some(high.map_or(version, |h| h.max(version)));
            }
        }
        problems
    }

    pub fn rows_seen(&self) -> usize {
        self.seen.len()
    }
}

/// Simulated time per step.
pub const STEP: Duration = Duration::from_secs(5);
pub const SETTLE_AGE: Duration = Duration::from_secs(30);
/// A forced 429 storm every this many steps, in runs with storms on.
pub const STORM_EVERY: u64 = 60;
/// Real time a storm lasts: long enough to catch the next request.
pub const STORM: Duration = Duration::from_millis(5);
/// Units one step may run before the test calls it a loop.
pub const MAX_UNITS_PER_STEP: usize = 500;
/// Backfill units one step runs at most, so passes interleave with the live path.
pub const MAX_PASS_UNITS_PER_STEP: usize = 5;
/// The longest the final phase may step before the test fails.
pub const MAX_TAIL: Duration = Duration::from_secs(2 * 3600);

pub fn kinds() -> Vec<EntityType> {
    TYPES.iter().map(|(_, kind)| *kind).collect()
}

/// `history` of history, so some objects predate the first poll; then customers,
/// products, prices, subscriptions and invoices generated with everything their actions
/// fan out to; visibility lag and same-second shuffle on; embedded lists cut to two
/// items. `api` is the `[api]` section.
pub fn config(seed: u64, history: &str, api: &str) -> String {
    format!(
        r#"
seed = {seed}
[history]
duration = "{history}"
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

/// A mock that generates nothing of its own: no history, no actions, no churn, no
/// faults. Renewals of subscriptions a test starts still run. Visibility lag and
/// same-second shuffle on; embedded lists cut to two items.
pub fn quiet_config(seed: u64) -> String {
    format!(
        r#"
seed = {seed}
[events]
visibility_lag = {{ distribution = "lognormal", median_ms = 1000, p99_ms = 5000 }}
same_second_shuffle = true
[payloads]
nested_list_page_size = 2
"#
    )
}

/// 5xx and connection resets; `timeout` stays off, it holds a response for 80 s of
/// real time.
pub const ERRORS: &str = r#"errors = { "500" = 0.01, "503" = 0.01, reset = 0.005 }"#;

/// One run's configuration.
#[derive(Clone)]
pub struct Scenario {
    pub name: &'static str,
    pub seed: u64,
    /// The mock's `history.duration`.
    pub history: &'static str,
    /// `api.stale_read` as `(probability, max_lag)`; off when `None`.
    pub stale_read: Option<(f64, &'static str)>,
    /// A forced 429 storm every `STORM_EVERY` steps.
    pub storms: bool,
    pub refetch_wait: Duration,
    pub confirm_refetch_after: Option<Duration>,
    pub delete_recheck_after: Duration,
    /// Simulated time with generation on.
    pub run: Duration,
    /// After quiesce: `None` steps until nothing is pending (and at least the settle
    /// age, the largest lag, the delete recheck delay and the refetch waits have
    /// passed); `Some(d)` steps for exactly `d`.
    pub tail: Option<Duration>,
    /// The observer delivery mode; `None` for no observer.
    pub observer: Option<Delivery>,
}

impl Scenario {
    /// An hour of history; 429s and 5xx on, stale reads off, the default refetch wait.
    pub fn faulty(name: &'static str) -> Self {
        Self {
            name,
            seed: 11,
            history: "1h",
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

    pub fn toml(&self) -> String {
        let mut api = ERRORS.to_string();
        if let Some((p, lag)) = self.stale_read {
            api.push_str(&format!(
                "\nstale_read = {{ probability = {p}, max_lag = \"{lag}\" }}"
            ));
        }
        config(self.seed, self.history, &api)
    }

    pub fn settings(&self) -> Settings {
        let mut s = settings(&kinds(), SETTLE_AGE);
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
pub struct Answers {
    pub requests: AtomicU64,
    pub rate_limited: AtomicU64,
    pub unavailable: AtomicU64,
    /// Every live platform object retrieved, with the time of its request.
    pub retrieved: Mutex<Vec<(EntityKey, Value, Timestamp)>>,
    /// Every list request, in the order made.
    pub lists: Mutex<Vec<ListRequest>>,
}

pub struct Counted {
    pub inner: Arc<dyn StripeApi>,
    pub answers: Arc<Answers>,
    pub clock: Arc<dyn Clock>,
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
        self.answers.lists.lock().unwrap().push(req.clone());
        self.count(self.inner.list(req).await)
    }
    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        self.count(self.inner.events(req).await)
    }
}

/// A notification source over the store whose `ack` hangs once armed: the unit that
/// reaches it is the one the test kills. It keeps what that ack would have settled.
pub struct HangingAcks {
    inner: Arc<SqliteStore>,
    pub armed: AtomicBool,
    pub caught: Mutex<Vec<(EntityKey, Seq)>>,
    pub hit: Notify,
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
pub struct Node {
    pub keeper: LeaseKeeper,
    pub status: watch::Receiver<LeaseStatus>,
    pub poller: EventPoller,
    pub worker: Worker,
    pub observer: RecordingObserver,
    /// Set when the node's acks can be made to hang.
    pub hang: Option<Arc<HangingAcks>>,
    /// Set when the node runs passes.
    pub backfiller: Option<Backfiller>,
}

impl Node {
    /// IDs of the `written` events this node's observer received for records of `seqs`.
    pub fn written_ids(&self, seqs: &BTreeSet<Seq>) -> BTreeSet<String> {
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
pub async fn drive<T>(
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
pub struct Harness {
    pub scenario: Scenario,
    pub ls: Lockstep,
    /// Deadlines the throttle sleeps to.
    sleeps: mpsc::UnboundedReceiver<Timestamp>,
    pub settings: Settings,
    pub store: Arc<SqliteStore>,
    pub target: Recorder,
    /// Throttled on the Live lane, bounded, counted.
    pub stripe: Arc<dyn StripeApi>,
    /// The same, on the Background lane: the backfillers'.
    pub background: Arc<dyn StripeApi>,
    pub throttle: Throttle,
    pub answers: Arc<Answers>,
    /// Each type's generation, as the coordinator's `apply_mappings` publishes it.
    pub generations: BTreeMap<EntityType, Generation>,
    /// The engine's first poll: the cursor it set.
    pub since: Option<Timestamp>,
    pub steps: u64,
    pub max_pending: u64,
    pub rows: RowLog,
}

/// What a finished run shows.
pub struct Outcome {
    pub comparison: Comparison,
    pub regressions: Vec<String>,
    pub stats: NotificationStats,
}

/// A unit's end: done for this step, or killed at its ack.
pub enum Worked {
    Idle,
    Killed,
}

impl Harness {
    pub async fn new(scenario: Scenario) -> Self {
        let toml = scenario.toml();
        Self::with_config(scenario, &toml).await
    }

    /// A harness whose mock runs `toml` rather than the scenario's own config; the
    /// scenario still gives the settings, storms and observer.
    pub async fn with_config(scenario: Scenario, toml: &str) -> Self {
        let ls = Lockstep::start(toml).await;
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
        let bounded = bounded_stripe(counted, ls.clock(), CALL_TIMEOUT);
        let stripe = throttle.stripe(bounded.clone(), Lane::Live);
        let background = throttle.stripe(bounded, Lane::Background);
        Self {
            scenario,
            ls,
            sleeps,
            settings,
            store,
            target: Recorder::new(target),
            stripe,
            background,
            throttle,
            answers,
            generations: BTreeMap::new(),
            since: None,
            steps: 0,
            max_pending: 0,
            rows: RowLog::default(),
        }
    }

    /// An instance named `holder` on the shared store, without passes; its acks hang
    /// once armed when `hang` is set.
    pub fn node(&self, holder: &str, hang: bool) -> Node {
        self.build_node(holder, hang, false)
    }

    /// An instance named `holder` on the shared store that also runs passes, its
    /// backfiller and worker sharing one unit gate.
    pub fn backfilling_node(&self, holder: &str) -> Node {
        self.build_node(holder, false, true)
    }

    fn build_node(&self, holder: &str, hang: bool, backfill: bool) -> Node {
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
        let observers = Observers::new(PipelineId(PIPELINE.into()), clock.clone(), observers);
        let units = Arc::new(tokio::sync::Mutex::new(()));
        let worker = Worker::new(WorkerDeps {
            stripe: self.stripe.clone(),
            source: source.clone(),
            sink: self.store.clone(),
            target: Arc::new(self.target.clone()),
            observers: observers.clone(),
            clock: clock.clone(),
            platform: platform(),
            lease: Some(status.clone()),
            stop: None,
            units: Some(units.clone()),
        });
        let backfiller = backfill.then(|| {
            Backfiller::new(BackfillDeps {
                stripe: self.background.clone(),
                sink: self.store.clone(),
                source,
                store: self.store.clone(),
                target: Arc::new(self.target.clone()),
                observers,
                clock,
                platform: platform(),
                lease: Some(status.clone()),
                units,
            })
        });
        Node {
            keeper,
            status,
            poller,
            worker,
            observer,
            hang,
            backfiller,
        }
    }

    /// The first node takes the lease, resolves the platform account, applies the
    /// mappings and polls once, which sets the cursor the expected set starts at.
    pub async fn start(&mut self, node: &mut Node) {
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
        self.apply_mappings(node).await;
        self.poll(node).await;
        assert!(self.since.is_some(), "the first poll sets the cursor");
    }

    /// What the coordinator's `apply_mappings` does: reconciles every type's applied
    /// mapping with `settings`, saves the changes under the node's token and takes the
    /// generations of the types still mapped. Like the coordinator, only once the
    /// target fits every mapping: a type whose table lacks a column would keep its
    /// stored mapping with a target error, so a test that skips the schema step fails
    /// here.
    pub async fn apply_mappings(&mut self, node: &Node) {
        let token = node
            .status
            .borrow()
            .token_at(self.ls.now())
            .expect("the node holds the lease");
        let mappings: Vec<Mapping> = self.settings.mappings.values().cloned().collect();
        let reports = self
            .target
            .validate(&mappings)
            .await
            .expect("target validate");
        let problems: Vec<&TableReport> =
            reports.iter().filter(|r| !r.problems.is_empty()).collect();
        assert!(
            problems.is_empty(),
            "the target does not fit the mappings: {problems:?}"
        );
        let store = GenerationStore {
            store: &*self.store,
        };
        let mut stored = store.load().await.expect("applied mappings read");
        let changes: Vec<_> = EntityType::all()
            .iter()
            .filter_map(|kind| {
                let current = self.settings.mappings.get(kind);
                reconcile(stored.get(kind), current).map(|new| (*kind, new))
            })
            .collect();
        if !changes.is_empty() {
            store
                .save(token, &changes)
                .await
                .expect("applied mappings write");
            stored.extend(changes);
        }
        self.generations = stored
            .into_iter()
            .filter(|(_, a)| !a.removed)
            .map(|(kind, a)| (kind, a.generation))
            .collect();
    }

    pub async fn poll(&mut self, node: &mut Node) {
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
    pub async fn work(&mut self, node: &mut Node) -> Worked {
        let halted = BTreeSet::new();
        let ctx = WorkContext {
            settings: &self.settings,
            halted: &halted,
            generations: &self.generations,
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

    /// One backfill unit of `node`. `None`: the node runs no passes, holds no permit,
    /// or the unit failed transiently (the next step repeats it).
    pub async fn pass_unit(&mut self, node: &mut Node) -> Option<PassReport> {
        let backfiller = node.backfiller.as_mut()?;
        let halted = BTreeSet::new();
        let ctx = PassContext {
            settings: &self.settings,
            halted: &halted,
            generations: &self.generations,
        };
        let permit = node.status.borrow().permit_at(self.ls.now());
        match drive(&self.ls, &mut self.sleeps, backfiller.step(permit, &ctx)).await {
            Ok(report) => {
                if let Some(report) = &report {
                    assert!(
                        report.type_errors.is_empty(),
                        "a pass unit's type errors: {:?}",
                        report.type_errors
                    );
                }
                report
            }
            Err(e) => {
                assert!(!backfiller.take_lease_lapsed(), "the lease lapsed: {e}");
                assert_eq!(e.class(), ErrorClass::Transient, "pass unit failed: {e}");
                None
            }
        }
    }

    /// Backfill units of `node` until one is idle or fails, at most
    /// `MAX_PASS_UNITS_PER_STEP`.
    pub async fn pass(&mut self, node: &mut Node) {
        for _ in 0..MAX_PASS_UNITS_PER_STEP {
            match self.pass_unit(node).await {
                Some(report) if report.did != Did::Idle => {}
                _ => return,
            }
        }
    }

    /// Records the pending count and the rows written since the last look.
    pub async fn observe(&mut self) -> NotificationStats {
        let stats = self.store.stats().await.expect("stats");
        self.max_pending = self.max_pending.max(stats.pending);
        self.rows.observe(&self.target);
        stats
    }

    /// Time moves a step and the keeper ticks.
    pub async fn tick(&mut self, node: &mut Node) {
        self.ls.advance(STEP).await;
        self.steps += 1;
        node.keeper.tick(&self.settings.lease).await;
    }

    /// One step: time moves, the keeper ticks, the poller polls, the backfiller runs
    /// its units, the worker works.
    pub async fn step(&mut self, node: &mut Node) -> Worked {
        self.tick(node).await;
        if self.scenario.storms && self.steps.is_multiple_of(STORM_EVERY) {
            self.ls.mock.force_rate_limit(STORM);
        }
        self.poll(node).await;
        self.pass(node).await;
        let worked = self.work(node).await;
        self.observe().await;
        worked
    }

    pub async fn generate(&mut self, node: &mut Node, d: Duration) {
        for _ in 0..d.as_secs() / STEP.as_secs() {
            self.step(node).await;
        }
    }

    /// Ticks `node`'s keeper a step at a time until it holds a permit (a dropped
    /// holder's lease has to run out first).
    pub async fn wait_for_lease(&mut self, node: &mut Node) {
        let waited = self.ls.now();
        loop {
            self.tick(node).await;
            if node.status.borrow().permit_at(self.ls.now()).is_some() {
                return;
            }
            assert!(
                (self.ls.now() - waited).to_std().unwrap() < Duration::from_secs(600),
                "never got a permit"
            );
        }
    }

    /// Quiesces the mock and steps on as the scenario's tail says.
    pub async fn settle(&mut self, node: &mut Node) -> NotificationStats {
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

    /// The pass state as the backfiller loads it.
    pub async fn pass_state(&self) -> PassState {
        PassStore {
            store: &*self.store,
        }
        .load(&Scope::Platform)
        .await
        .expect("pass state read")
    }

    /// Steps until no pass is under way, nothing is pending and `done` holds for the
    /// pass state; fails after `MAX_TAIL`.
    pub async fn passes_until(
        &mut self,
        node: &mut Node,
        what: &str,
        done: impl Fn(&PassState) -> bool,
    ) -> (PassState, NotificationStats) {
        let start = self.ls.now();
        loop {
            self.step(node).await;
            let stats = self.observe().await;
            let state = self.pass_state().await;
            if state.passes.is_empty() && stats.pending == 0 && done(&state) {
                return (state, stats);
            }
            assert!(
                (self.ls.now() - start).to_std().unwrap() < MAX_TAIL,
                "{what}: not done {MAX_TAIL:?} on; passes under way: {:?}, {} pending",
                state.passes.keys().collect::<Vec<_>>(),
                stats.pending
            );
        }
    }

    /// Steps until every mapped type has completed a pass on its current generation.
    pub async fn run_passes(&mut self, node: &mut Node) -> PassState {
        let generations = self.generations.clone();
        let kinds: Vec<EntityType> = self.settings.mappings.keys().copied().collect();
        let current = move |state: &PassState| {
            kinds.iter().all(|kind| {
                let generation = generations.get(kind).copied();
                let generation = generation.unwrap_or(FIRST_GENERATION);
                state
                    .done
                    .get(kind)
                    .is_some_and(|d| d.generation == generation)
            })
        };
        self.passes_until(node, "the passes", current).await.0
    }

    /// Moves the clock past every type's scheduled sweep, ticking only the keeper (the
    /// mock is quiet), then steps until every mapped type has been swept and the
    /// notifications the sweeps handed over have drained.
    pub async fn sweep(&mut self, node: &mut Node) -> NotificationStats {
        let interval = self
            .settings
            .schedule
            .sweep_interval
            .expect("sweeps are on");
        let state = self.pass_state().await;
        let latest = state.done.values().map(|d| d.started_at).max();
        let due =
            latest.expect("a pass completed") + chrono::TimeDelta::from_std(interval).unwrap();
        while self.ls.now() < due {
            self.ls.advance(Duration::from_secs(30)).await;
            node.keeper.tick(&self.settings.lease).await;
        }
        let kinds: Vec<EntityType> = self.settings.mappings.keys().copied().collect();
        let swept = move |state: &PassState| {
            kinds.iter().all(|kind| {
                state
                    .done
                    .get(kind)
                    .is_some_and(|d| d.reason.is_sweep() && d.started_at >= due)
            })
        };
        self.passes_until(node, "the sweep", swept).await.1
    }

    /// Compares the target with the truth from the first poll, and prints what the run
    /// saw.
    pub fn outcome(&self, stats: NotificationStats) -> Outcome {
        self.outcome_from(stats, self.since.expect("polled"))
    }

    /// Compares the target with the truth from `since`, and prints what the run saw.
    pub fn outcome_from(&self, stats: NotificationStats, since: Timestamp) -> Outcome {
        let truth = Truth::new(&self.ls.mock);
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
    pub fn assert_faults_seen(&self) {
        let a = &self.answers;
        assert!(a.unavailable.load(Ordering::SeqCst) > 0, "no 5xx or reset");
        if self.scenario.storms {
            assert!(a.rate_limited.load(Ordering::SeqCst) > 0, "no 429");
            assert!(self.throttle.stats().last_rate_limited_at.is_some());
        }
    }
}

/// Yields until `cond` holds; fails the test at `deadline` (real time).
pub async fn until(what: &str, deadline: Instant, cond: impl Fn() -> bool) {
    while !cond() {
        assert!(
            Instant::now() < deadline,
            "{what}: not within the real-time bound"
        );
        tokio::task::yield_now().await;
    }
}

/// A whole `Engine` against the mock on the lockstep clock, with a control channel, the
/// store as every store port, and no observer.
pub fn engine(
    ls: &Lockstep,
    settings: Settings,
    store: Arc<SqliteStore>,
    target: &MemoryTarget,
    stripe: Arc<dyn StripeApi>,
) -> (Engine, ControlHandle) {
    let (control, source) = control_channel();
    let engine = Engine::new(
        EngineDeps {
            lock: store.clone(),
            clock: ls.clock(),
            stripe,
            sink: store.clone(),
            source: store.clone(),
            store,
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
    (engine, control)
}

/// Moves the lockstep clocks by `d`, then lets the engine's tasks run.
pub async fn tick_engine(ls: &Lockstep, d: Duration) {
    ls.advance(d).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

/// Shuts the engine down through `control` and waits for `run` to end, moving the
/// clock by `tick` meanwhile: the loops stop within the grace, which only moves with
/// the clock.
pub async fn shut_down<T>(ls: &Lockstep, control: &ControlHandle, run: JoinHandle<T>, d: Duration) {
    tokio::time::timeout(Duration::from_secs(30), control.send(Command::Shutdown))
        .await
        .expect("the shutdown is answered in time")
        .expect("the shutdown is accepted");
    let shutdown = async {
        while !run.is_finished() {
            tick_engine(ls, d).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), shutdown)
        .await
        .expect("run ends in time");
}
