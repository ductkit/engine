//! What the end-to-end tests against the Stripe mock share: the lockstep clocks, the
//! HTTP Stripe stack, the settings, and the comparison of a synced target with the
//! mock's truth log.

// Each test binary uses its own part of this module.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ductkit_core::fakes::settings::with_mappings;
use ductkit_core::fakes::target::MemoryRow;
use ductkit_core::fakes::{FakeClock, MemoryTarget, StaticSecrets};
use ductkit_core::{
    AccountId, ApplyBatch, Clock, EntityKey, EntityType, LeftoverPage, LeftoverScan, Mapping,
    PortError, RowKey, RowOp, RowOutcome, SecretRef, Settings, StripeApi, TableReport, Target,
    Timestamp,
};
use ductkit_stripe_client::{HttpStripe, HttpStripeConfig};
use ductkit_stripe_mock::{ChangeKind, Config, MockStripe, ObjectType};
use serde_json::Value;
use tokio::sync::mpsc;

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
/// whose child was removed, or whose parent was deleted, stays until a sweep (stage 4)
/// and is tolerated here, but counted.
#[derive(Debug, Default)]
pub struct Comparison {
    /// Live objects and children expected to have a row.
    pub expected_live: usize,
    /// Deleted objects expected to have no row.
    pub expected_deleted: usize,
    /// Expected rows equal to the latest state.
    pub equal: usize,
    /// Rows behind the latest state only by changes no event announced, and children
    /// with no row that appeared after their parent's last announced change.
    pub silently_behind: usize,
    /// Expected objects whose row holds a state older than their last announced change.
    pub behind: Vec<EntityKey>,
    /// Child rows kept after their child was removed.
    pub removed_children: usize,
    /// Child rows kept after their parent was deleted.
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
                    (true, None, Some(_)) => {
                        c.expected_deleted += 1;
                        c.problems.push(format!("{key:?}: deleted, but has a row"));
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
                c.orphaned_children += row.is_some() as usize;
                continue;
            }
            // What the parent's last announced change carried.
            let horizon = self.objects[&p]
                .announced
                .expect("expected parents announced")
                .0;
            match (latest, row) {
                (None, None) => {}
                (None, Some(_)) => c.removed_children += 1,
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
                    | RowOp::HardDelete { table, key }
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
    /// Reads the rows `recorder` saw written since the last call.
    pub fn observe(&mut self, recorder: &Recorder) {
        for key in recorder.take_touched() {
            let now = row_of(&recorder.inner, &key).map(|r| r.snapshot);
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
