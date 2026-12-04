//! The backfiller (design 9.5): one pass at a time over a listed type and the mapped
//! child types under it (a group). A pass lists the type page by page, writes rows
//! straight from the pages, then settles the rows it did not touch and completes. Only
//! its reason tells a backfill from a sweep, and with it the observer events.
//!
//! `Backfiller::step` does one unit (start a pass, one list page, or completion) and
//! saves progress per unit. The order of effects per unit is fixed: target write,
//! tombstone change, required observers, notifications handed to the worker, progress
//! save (rule 6, design 7.9). Everything before the save is safe to repeat.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::TimeDelta;
use tokio::sync::watch;

use crate::engine::apply::Writer;
use crate::engine::lease_keeper::{LeaseStatus, Permit};
use crate::engine::observers::Observers;
use crate::engine::worker::FIRST_GENERATION;
use crate::engine::{CALL_TIMEOUT, bounded};
use crate::error::{ErrorClass, PortError, PortErrorKind};
use crate::ids::{AccountId, EntityType, FencingToken, Generation, Scope};
use crate::ports::datastore::Datastore;
use crate::ports::notify::{NotificationSink, NotificationSource};
use crate::ports::observer::{Event, EventKind};
use crate::ports::stripe::{EventStream, StripeApi};
use crate::ports::target::Target;
use crate::registry::{self, List};
use crate::rules::pass::{Covered, Demands, PassDone, PassReason, next_sweep_at, pass_reason};
use crate::settings::Settings;
use crate::state::passes::{PassRecord, PassState, PassStore, Phase};
use crate::time::{Clock, Timestamp};

mod listing;

/// Items per list page.
pub const LIST_PAGE_LIMIT: u32 = 100;
/// How long a step with nothing to do waits before it looks again.
pub const PASS_IDLE: Duration = Duration::from_secs(10);

/// Every pass runs in the platform's scope until connected accounts are synced.
const SCOPE: Scope = Scope::Platform;

pub struct BackfillDeps {
    /// Throttled on the Background lane and bounded.
    pub stripe: Arc<dyn StripeApi>,
    /// Takes the entities handed to the worker.
    pub sink: Arc<dyn NotificationSink>,
    pub source: Arc<dyn NotificationSource>,
    pub store: Arc<dyn Datastore>,
    pub target: Arc<dyn Target>,
    pub observers: Observers,
    pub clock: Arc<dyn Clock>,
    pub platform: AccountId,
    /// The lease keeper's status. Before each target call the step takes a fresh
    /// permit from it for the token it started with; `None` keeps the permit the step
    /// was given (for tests that pass a fixed one). Read once, by `Backfiller::new`.
    pub lease: Option<watch::Receiver<LeaseStatus>>,
    /// The unit gate (rule 9, plan decision D6), shared with the notification worker:
    /// a list page holds it from reading tombstones to saving progress, never during
    /// a Stripe call.
    pub units: Arc<tokio::sync::Mutex<()>>,
}

/// What one step works with; it never changes during the step.
pub struct PassContext<'a> {
    pub settings: &'a Settings,
    /// Halted types and types whose mapping has a problem.
    pub halted: &'a BTreeSet<EntityType>,
    pub generations: &'a BTreeMap<EntityType, Generation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Did {
    Idle,
    Started,
    Listed,
    Leftovers,
    Completed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PassReport {
    pub did: Did,
    /// The listed type of the pass the step worked on.
    pub kind: Option<EntityType>,
    /// Row ops the target applied, whatever their outcome.
    pub rows_written: usize,
    /// Entities handed to the worker as notifications.
    pub handed_over: usize,
    /// Problems confined to a type; nothing of the unit was saved.
    pub type_errors: Vec<(EntityType, PortError)>,
    /// With `Did::Idle`: when to look again at the latest.
    pub idle_until: Option<Timestamp>,
    /// The engine-clock duration of the step's last apply call.
    pub last_apply: Option<Duration>,
    /// The target's clock minus the engine's, when this step checked it.
    pub skew: Option<TimeDelta>,
}

impl PassReport {
    fn new(did: Did, kind: Option<EntityType>) -> Self {
        Self {
            did,
            kind,
            rows_written: 0,
            handed_over: 0,
            type_errors: Vec::new(),
            idle_until: None,
            last_apply: None,
            skew: None,
        }
    }

    /// Records a problem of `kind`, once per type.
    fn type_error(&mut self, kind: EntityType, error: PortError) {
        if !self.type_errors.iter().any(|(k, _)| *k == kind) {
            self.type_errors.push((kind, error));
        }
    }
}

/// The types a pass over a listed type covers, the listed type included, each with its
/// current generation.
type Group = BTreeMap<EntityType, Generation>;

/// What a step does when it has no pass in hand.
enum Choice {
    Resume(EntityType),
    Start(EntityType, PassReason),
    Idle(Timestamp),
}

/// Runs passes one unit at a time. Holds the pass state last loaded or written, and the
/// pass in hand: the listed type whose pass the last step worked on, which the next
/// step goes on with without loading or choosing again.
pub struct Backfiller {
    deps: BackfillDeps,
    /// Writes the rows; its lapsed flag tells whether the last step ended because the
    /// lease no longer gave its token a permit.
    writer: Writer,
    state: PassState,
    in_hand: Option<EntityType>,
}

impl Backfiller {
    pub fn new(deps: BackfillDeps) -> Self {
        let writer = Writer::new(deps.target.clone(), deps.clock.clone(), deps.lease.clone());
        Self {
            deps,
            writer,
            state: PassState::default(),
            in_hand: None,
        }
    }

    /// Whether the last step's error was a lapsed lease: no permit for its token any
    /// more. Clears the flag. The error itself is `Unavailable`.
    pub fn take_lease_lapsed(&mut self) -> bool {
        self.writer.take_lease_lapsed()
    }

    /// The pass and done records as last loaded or written, for status.
    pub fn state(&self) -> &PassState {
        &self.state
    }

    /// One unit. `None` permit: does nothing and returns `Ok(None)`.
    ///
    /// Returns an error, and saves nothing of the unit, when Stripe rejects the key, a
    /// Stripe call fails transiently, a list does not advance (`Unavailable`), the
    /// target's clock is off (`Unavailable`), a target call fails transiently, a write
    /// reaches the lease deadline (`Unavailable`), the lease no longer gives the token
    /// a permit (`Unavailable`, with `take_lease_lapsed` true), a store refuses the
    /// token (`Fenced`), or a datastore, notification or required observer call fails.
    /// The next step loads the pass state again and repeats the unit.
    pub async fn step(
        &mut self,
        permit: Option<Permit>,
        ctx: &PassContext<'_>,
    ) -> Result<Option<PassReport>, PortError> {
        let Some(permit) = permit else {
            return Ok(None);
        };
        self.writer.take_lease_lapsed();
        let result = self.unit(permit, ctx).await;
        if result.is_err() {
            self.in_hand = None;
        }
        result.map(Some)
    }

    async fn unit(
        &mut self,
        permit: Permit,
        ctx: &PassContext<'_>,
    ) -> Result<PassReport, PortError> {
        let now = self.deps.clock.now();
        let groups = groups(ctx);
        // A pass whose listed type was halted or unmapped is put down.
        self.in_hand = self
            .in_hand
            .filter(|kind| groups.contains_key(kind) && self.state.passes.contains_key(kind));
        let choice = match self.in_hand {
            Some(kind) => self.resume_or_restart(kind, &groups[&kind]),
            None => {
                self.load(permit.token, ctx.settings).await?;
                self.choose(now, &groups, ctx.settings)
            }
        };
        match choice {
            Choice::Idle(until) => Ok(PassReport {
                idle_until: Some(until),
                ..PassReport::new(Did::Idle, None)
            }),
            Choice::Start(kind, reason) => {
                self.start(kind, reason, &groups[&kind], now, permit.token)
                    .await?;
                Ok(PassReport::new(Did::Started, Some(kind)))
            }
            Choice::Resume(kind) => {
                self.in_hand = Some(kind);
                let group = &groups[&kind];
                match self.state.passes[&kind].phase {
                    Phase::Listing { .. } => self.list_page(kind, group, permit, ctx).await,
                    // Until leftovers units exist, a listing that is done completes.
                    Phase::Leftovers { .. } => self.complete(kind, group, permit.token).await,
                }
            }
        }
    }

    /// A datastore or notification call, bounded by `CALL_TIMEOUT`.
    async fn bounded<T>(
        &self,
        what: &str,
        call: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        bounded(&*self.deps.clock, CALL_TIMEOUT, what, call).await
    }

    fn passes(&self) -> PassStore<'_> {
        PassStore {
            store: &*self.deps.store,
        }
    }

    /// Loads the pass state, and deletes the pass records of listed types no longer
    /// mapped.
    async fn load(&mut self, token: FencingToken, settings: &Settings) -> Result<(), PortError> {
        let state = self
            .bounded("pass state read", self.passes().load(&SCOPE))
            .await?;
        self.state = state;
        let unmapped: Vec<EntityType> = self
            .state
            .passes
            .keys()
            .filter(|kind| !settings.mappings.contains_key(kind))
            .copied()
            .collect();
        if !unmapped.is_empty() {
            self.bounded(
                "pass record delete",
                self.passes().delete_passes(token, &SCOPE, &unmapped),
            )
            .await?;
            for kind in unmapped {
                self.state.passes.remove(&kind);
            }
        }
        Ok(())
    }

    /// The first group, in `EntityType` order, with a stored pass or a reason for one.
    fn choose(
        &self,
        now: Timestamp,
        groups: &BTreeMap<EntityType, Group>,
        settings: &Settings,
    ) -> Choice {
        // D11: no new pass before every poller that is on has its event cursor.
        let sources = &settings.stripe.sources;
        let may_start = [
            (sources.poll_v1, EventStream::V1),
            (sources.poll_v2, EventStream::V2),
        ]
        .iter()
        .all(|(on, stream)| !on || self.state.cursors.contains(stream));
        for (&kind, group) in groups {
            if self.state.passes.contains_key(&kind) {
                match self.resume_or_restart(kind, group) {
                    Choice::Start(..) if !may_start => continue,
                    choice => return choice,
                }
            }
            if !may_start {
                continue;
            }
            let reason = pass_reason(
                now,
                &self.covered(kind, group),
                &self.demands(kind, settings),
            );
            if let Some(reason) = reason {
                return Choice::Start(kind, reason);
            }
        }
        let latest = later(now, PASS_IDLE);
        let until = groups
            .iter()
            .filter_map(|(&kind, group)| {
                next_sweep_at(&self.covered(kind, group), settings.schedule.sweep_interval)
            })
            .filter(|at| *at > now)
            .fold(latest, Timestamp::min);
        Choice::Idle(until)
    }

    /// The stored pass of `kind` goes on if every covered type still in the group is on
    /// the generation it started with; otherwise a new pass replaces it.
    fn resume_or_restart(&self, kind: EntityType, group: &Group) -> Choice {
        let record = &self.state.passes[&kind];
        let same = record
            .covers
            .iter()
            .all(|(covered, generation)| group.get(covered).is_none_or(|g| g == generation));
        if same {
            Choice::Resume(kind)
        } else {
            Choice::Start(kind, PassReason::Generation)
        }
    }

    /// The group as `pass_reason` sees it: the listed type first, then its children.
    fn covered<'a>(&'a self, kind: EntityType, group: &Group) -> Vec<Covered<'a>> {
        let children = group.keys().copied().filter(|c| *c != kind);
        std::iter::once(kind)
            .chain(children)
            .map(|covered| Covered {
                kind: covered,
                generation: group[&covered],
                done: self.state.done.get(&covered),
            })
            .collect()
    }

    fn demands(&self, kind: EntityType, settings: &Settings) -> Demands {
        let demand = &self.state.demand;
        Demands {
            gap: self.state.gap.as_ref().map(|gap| gap.detected_at),
            silence: None,
            backfill: demand.backfill_all.max(demand.backfill.get(&kind).copied()),
            sweep: demand.sweep,
            sweep_interval: settings.schedule.sweep_interval,
        }
    }

    /// Starts a pass over `group`, replacing any stored pass of `kind`, once the
    /// required observers accepted its start.
    async fn start(
        &mut self,
        kind: EntityType,
        reason: PassReason,
        group: &Group,
        now: Timestamp,
        token: FencingToken,
    ) -> Result<(), PortError> {
        let account = self.deps.platform.clone();
        let event = if reason.is_sweep() {
            EventKind::SweepStarted { kind, account }
        } else {
            EventKind::BackfillStarted {
                kind,
                account,
                generation: group[&kind],
            }
        };
        self.tell(kind, now, "started", event).await?;
        let record = PassRecord {
            reason,
            started_at: now,
            covers: group.clone(),
            phase: Phase::Listing { cursor: None },
            unit: 0,
            rows: 0,
            leftovers: 0,
            restarted: false,
        };
        self.save(token, kind, record).await?;
        self.in_hand = Some(kind);
        Ok(())
    }

    /// Completes the pass of `kind`: a `PassDone` for every covered type still in the
    /// group, and the pass record deleted, in one fenced write.
    async fn complete(
        &mut self,
        kind: EntityType,
        group: &Group,
        token: FencingToken,
    ) -> Result<PassReport, PortError> {
        let record = self.state.passes[&kind].clone();
        let account = self.deps.platform.clone();
        let event = if record.reason.is_sweep() {
            EventKind::SweepCompleted {
                kind,
                account,
                rows: record.rows,
                leftovers: record.leftovers,
            }
        } else {
            EventKind::BackfillCompleted {
                kind,
                account,
                rows: record.rows,
            }
        };
        self.tell(kind, record.started_at, "completed", event)
            .await?;
        let now = self.deps.clock.now();
        let done: Vec<(EntityType, PassDone)> = record
            .covers
            .iter()
            .filter(|(covered, _)| group.contains_key(covered))
            .map(|(covered, generation)| {
                let done = PassDone {
                    generation: *generation,
                    reason: record.reason,
                    started_at: record.started_at,
                    completed_at: now,
                    rows: record.rows,
                    leftovers: record.leftovers,
                };
                (*covered, done)
            })
            .collect();
        self.bounded(
            "pass completion",
            self.passes().complete(token, &SCOPE, kind, &done),
        )
        .await?;
        self.state.passes.remove(&kind);
        self.state.done.extend(done);
        self.in_hand = None;
        Ok(PassReport::new(Did::Completed, Some(kind)))
    }

    /// One of the pass's own events, to the observers; a required one must accept it.
    async fn tell(
        &self,
        kind: EntityType,
        pass: Timestamp,
        tag: &str,
        event: EventKind,
    ) -> Result<(), PortError> {
        let observers = &self.deps.observers;
        let id = Event::pass_event_id(&self.deps.platform, kind, pass, tag);
        observers.deliver(vec![observers.event(id, event)]).await
    }

    /// Saves the pass record of `kind`, in one fenced write, and keeps it.
    async fn save(
        &mut self,
        token: FencingToken,
        kind: EntityType,
        record: PassRecord,
    ) -> Result<(), PortError> {
        self.bounded(
            "pass record write",
            self.passes().put_pass(token, &SCOPE, kind, &record),
        )
        .await?;
        self.state.passes.insert(kind, record);
        Ok(())
    }
}

/// Every group: each mapped type listed at the top level that is not halted, with its
/// mapped children that are not halted.
fn groups(ctx: &PassContext<'_>) -> BTreeMap<EntityType, Group> {
    let usable =
        |kind: &EntityType| ctx.settings.mappings.contains_key(kind) && !ctx.halted.contains(kind);
    let generation = |kind: EntityType| {
        let generation = ctx.generations.get(&kind).copied();
        (kind, generation.unwrap_or(FIRST_GENERATION))
    };
    ctx.settings
        .mappings
        .keys()
        .filter(|kind| usable(kind))
        .filter(|kind| matches!(registry::info(**kind).list, List::TopLevel { .. }))
        .map(|&kind| {
            let children = registry::children(kind).into_iter().filter(usable);
            let group = std::iter::once(kind)
                .chain(children)
                .map(generation)
                .collect();
            (kind, group)
        })
        .collect()
}

/// Errors that fail the step rather than its type: transient ones, a rejected key and
/// a store's fence.
fn fails_the_step(error: &PortError) -> bool {
    error.class() == ErrorClass::Transient
        || matches!(
            error.kind,
            PortErrorKind::Unauthorized | PortErrorKind::Fenced
        )
}

/// `at + d`, saturating at the end of time.
fn later(at: Timestamp, d: Duration) -> Timestamp {
    TimeDelta::from_std(d)
        .ok()
        .and_then(|d| at.checked_add_signed(d))
        .unwrap_or(Timestamp::MAX_UTC)
}

#[cfg(test)]
mod tests;
