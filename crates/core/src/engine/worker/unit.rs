//! One unit of notification work (design 9.3): read due records, fetch their entities,
//! write the rows, record tombstones, tell required observers, and only then settle the
//! records. The order of effects per entity is fixed: target write, tombstone change,
//! required observers, acknowledgement (rules 6 and 7, section 7.9).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

use chrono::TimeDelta;
use tokio::sync::{Semaphore, watch};

use super::{FIRST_GENERATION, Fetch, Step, TombstoneChange, fetch_entity, plan};
use crate::engine::lease_keeper::{LeaseStatus, Permit};
use crate::engine::observers::Observers;
use crate::engine::{CALL_TIMEOUT, bounded};
use crate::error::{ErrorClass, PortError, PortErrorKind};
use crate::ids::{AccountId, EntityKey, EntityType, FencingToken, Generation, Seq};
use crate::ports::datastore::Datastore;
use crate::ports::notify::{
    DeferItem, DeferReason, Notification, NotificationSink, NotificationSource, ParkItem,
    PendingPage, PendingQuery, Source,
};
use crate::ports::observer::{Event, EventKind, Work};
use crate::ports::stripe::StripeApi;
use crate::ports::target::{ApplyBatch, RowOp, RowOutcome, Target};
use crate::registry::{self, Retrieve};
use crate::rules::delete::Tombstone;
use crate::rules::lease::skew_ok;
use crate::rules::notify::PendingRecord;
use crate::settings::Settings;
use crate::state::tombstones::Tombstones;
use crate::time::{Clock, Timestamp};

/// Records read per unit.
pub const WORK_BATCH: u32 = 64;
/// Row ops per target call.
pub const APPLY_BATCH: usize = 100;
/// The first error deferral; each further attempt doubles it, up to the max.
pub const ENTITY_BACKOFF_BASE: Duration = Duration::from_secs(5);
pub const ENTITY_BACKOFF_MAX: Duration = Duration::from_secs(900);
/// How often the target's clock is compared with the engine's (rule 8).
pub const SKEW_CHECK_EVERY: Duration = Duration::from_secs(10);

pub struct WorkerDeps {
    /// Already throttled on the Live lane and bounded.
    pub stripe: Arc<dyn StripeApi>,
    pub source: Arc<dyn NotificationSource>,
    /// For the confirming refetch (rule 10).
    pub sink: Arc<dyn NotificationSink>,
    pub store: Arc<dyn Datastore>,
    pub target: Arc<dyn Target>,
    pub observers: Observers,
    pub clock: Arc<dyn Clock>,
    pub platform: AccountId,
    /// The lease keeper's status. Before each target call the unit takes a fresh
    /// permit from it for the token it started with; `None` keeps the permit the
    /// unit was given (for tests that pass a fixed one).
    pub lease: Option<watch::Receiver<LeaseStatus>>,
    /// Set to true when the worker's loop is to stop: a long-poll in `pending` that is
    /// still waiting then ends at once, with nothing read. A unit that has read
    /// records runs to its end.
    pub stop: Option<watch::Receiver<bool>>,
}

/// What one unit works with; it never changes during the unit (design 7.8).
pub struct WorkContext<'a> {
    pub settings: &'a Settings,
    pub halted: &'a BTreeSet<EntityType>,
    pub generations: &'a BTreeMap<EntityType, Generation>,
    /// The long-poll wait for `pending`; zero under a virtual clock.
    pub wait: Duration,
}

/// What one unit did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkReport {
    /// Records read.
    pub read: usize,
    /// Row ops the target applied, whatever their outcome.
    pub rows_written: usize,
    pub acked: usize,
    /// Records deferred to look again after `schedule.delete_recheck_after` (rule 4).
    pub rechecks: usize,
    /// Records deferred after an error.
    pub deferred: usize,
    pub parked: usize,
    /// Problems confined to a type; its records were left as they were.
    pub type_errors: Vec<(EntityType, PortError)>,
    /// The earliest time a record not handled now becomes due: the pending page's
    /// `next_due_at`, a deferral made by this unit, or a confirming refetch.
    pub next_due_at: Option<Timestamp>,
    /// The engine-clock duration of the unit's last apply call.
    pub last_apply: Option<Duration>,
    /// The target's clock minus the engine's, when this unit checked it.
    pub skew: Option<TimeDelta>,
}

/// Runs units of notification work. Holds no state between units except when the
/// target's clock was last checked and which entities have a confirming refetch
/// outstanding.
pub struct Worker {
    deps: WorkerDeps,
    last_skew_check: Option<Timestamp>,
    /// Entities with a confirming refetch published and not yet picked up, with the
    /// sequence the confirm was given. Memory only: after a restart an outstanding
    /// confirm costs one extra fetch. The map lives as long as the `Worker`, which is
    /// one session.
    marked: HashMap<EntityKey, Seq>,
    /// The last unit ended because the lease no longer gave its token a permit.
    lease_lapsed: AtomicBool,
}

/// What becomes of one record read.
enum Fate {
    /// To be fetched; its tombstone as read.
    Fetch(Option<Tombstone>),
    /// Acknowledge: unmapped, a confirmed tombstone, or nothing to write.
    Ack,
    /// Leave as it is: a problem of its type.
    Leave,
    /// Look again at `until`, after the delete-recheck delay (rule 4).
    Recheck {
        until: Timestamp,
    },
    /// A failed attempt, to be retried at `until`.
    Defer {
        until: Timestamp,
        error: String,
    },
    Park {
        error: String,
    },
    /// Rows to write. `outcomes` has one slot per op, filled as batches succeed;
    /// `failed` is set when a batch holding one of the ops failed.
    Write {
        ops: Vec<(EntityKey, RowOp)>,
        tombstone: TombstoneChange,
        outcomes: Vec<Option<RowOutcome>>,
        failed: bool,
    },
}

struct Item {
    record: PendingRecord,
    /// The record is the engine's own confirm, with nothing merged into it since: its
    /// sequence is the one the confirm was given.
    marked: bool,
    /// When the entity was fetched, if it was.
    fetched_at: Option<Timestamp>,
    fate: Fate,
}

impl Item {
    /// Written in full: every batch holding one of its ops succeeded.
    fn complete(&self) -> bool {
        matches!(self.fate, Fate::Write { failed: false, .. })
    }
}

impl Worker {
    pub fn new(deps: WorkerDeps) -> Self {
        Self {
            deps,
            last_skew_check: None,
            marked: HashMap::new(),
            lease_lapsed: AtomicBool::new(false),
        }
    }

    /// Whether the last unit's error was a lapsed lease: no permit for its token any
    /// more (lost, past its deadline, or held under another token). Clears the flag.
    /// The error itself is `Unavailable`; a store's refusal is `Fenced`.
    pub fn take_lease_lapsed(&mut self) -> bool {
        std::mem::take(self.lease_lapsed.get_mut())
    }

    /// One batch. `None` permit: does nothing and returns `Ok(None)`.
    ///
    /// The unit keeps `permit`'s token for every fenced call, and takes a fresh permit
    /// for that token from the lease just before each target call, so a unit may
    /// outlast the window it started with while the keeper renews.
    ///
    /// Returns an error, and acknowledges nothing, when Stripe rejects the key, the
    /// target's clock is off (`Unavailable`), a target call fails transiently, a write
    /// reaches the lease deadline (`Unavailable`: retried with a fresh permit), the
    /// lease no longer gives the token a permit (`Unavailable`, with
    /// `take_lease_lapsed` true), a store refuses the token (`Fenced`), or a datastore,
    /// notification or required observer call fails. Everything done before is safe to
    /// repeat.
    pub async fn work_once(
        &mut self,
        permit: Option<Permit>,
        ctx: &WorkContext<'_>,
    ) -> Result<Option<WorkReport>, PortError> {
        let Some(permit) = permit else {
            return Ok(None);
        };
        *self.lease_lapsed.get_mut() = false;
        let now = self.deps.clock.now();
        let page = self.read(now, ctx).await?;
        let mut report = WorkReport {
            read: page.records.len(),
            next_due_at: page.next_due_at,
            ..WorkReport::default()
        };
        let marked: Vec<bool> = page
            .records
            .iter()
            .map(|r| self.marked.remove(&r.key) == Some(r.seq))
            .collect();
        let mut items = self.triage(page.records, ctx.settings).await?;
        for (item, marked) in items.iter_mut().zip(marked) {
            item.marked = marked;
        }
        self.fetch_and_plan(&mut items, now, ctx, &mut report)
            .await?;
        let has_ops = items.iter().any(|i| matches!(i.fate, Fate::Write { .. }));
        if has_ops {
            self.permit(permit)?;
            self.check_skew(now, ctx.settings, &mut report).await?;
        }
        self.apply(&mut items, permit, &mut report).await?;
        self.write_tombstones(&items, permit.token).await?;
        // Observers before the confirm: a failed delivery then leaves the record's
        // sequence as read, so the repeat sends the same event IDs.
        self.tell_observers(&items, ctx.generations).await?;
        self.confirm(&items, now, ctx.settings, &mut report).await?;
        self.settle(&items, permit.token, &mut report).await?;
        Ok(Some(report))
    }

    /// The permit for the unit's token now: `started` itself without a lease to read,
    /// else the lease's current one. If the lease no longer gives the token a permit
    /// (lost, past its deadline, or held under another token), an `Unavailable` error
    /// and the lapsed flag: the lease is gone, which is not a store's fence.
    fn permit(&self, started: Permit) -> Result<Permit, PortError> {
        let Some(lease) = &self.deps.lease else {
            return Ok(started);
        };
        let current = lease
            .borrow()
            .permit_at(self.deps.clock.now())
            .filter(|permit| permit.token == started.token);
        current.ok_or_else(|| {
            self.lease_lapsed.store(true, Ordering::SeqCst);
            PortError::new(
                PortErrorKind::Unavailable,
                format!(
                    "the lease no longer gives token {} a permit",
                    started.token.0
                ),
            )
        })
    }

    /// A datastore, notification or target call, bounded by `CALL_TIMEOUT`.
    async fn bounded<T>(
        &self,
        what: &str,
        call: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        bounded(&*self.deps.clock, CALL_TIMEOUT, what, call).await
    }

    /// Step 1: the due records, past the refetch wait, of types not halted.
    async fn read(&self, now: Timestamp, ctx: &WorkContext<'_>) -> Result<PendingPage, PortError> {
        let query = PendingQuery {
            first_pending_before: earlier(now, ctx.settings.schedule.refetch_wait),
            now,
            limit: WORK_BATCH,
            wait: ctx.wait,
            exclude_kinds: ctx.halted.iter().copied().collect(),
            exclude_accounts: Vec::new(),
            exclude_keys: Vec::new(),
        };
        // The long-poll waits on its own; the bound covers the call on top of it.
        let bound = CALL_TIMEOUT.saturating_add(ctx.wait);
        let pending = self.deps.source.pending(&query);
        let read = bounded(&*self.deps.clock, bound, "pending read", pending);
        let Some(mut stop) = self.deps.stop.clone() else {
            return read.await;
        };
        tokio::select! {
            biased;
            page = read => page,
            // Only waiting: a read cut short changes nothing in the store.
            () = stopping(&mut stop) => Ok(PendingPage {
                records: Vec::new(),
                next_due_at: None,
            }),
        }
    }

    /// Steps 2 and 3: settles what needs no fetch, and reads the tombstones of the rest.
    async fn triage(
        &self,
        records: Vec<PendingRecord>,
        settings: &Settings,
    ) -> Result<Vec<Item>, PortError> {
        let mut items: Vec<Item> = records
            .into_iter()
            .map(|record| {
                let kind = record.key.kind;
                let fate = if !settings.mappings.contains_key(&kind) {
                    // Design 8: a removed type stops syncing.
                    Fate::Ack
                } else if matches!(registry::info(kind).retrieve, Retrieve::None) {
                    Fate::Park {
                        error: "fetched through its parent".into(),
                    }
                } else {
                    Fate::Fetch(None)
                };
                Item {
                    record,
                    marked: false,
                    fetched_at: None,
                    fate,
                }
            })
            .collect();

        let to_fetch: Vec<usize> = (0..items.len())
            .filter(|&i| matches!(items[i].fate, Fate::Fetch(_)))
            .collect();
        if to_fetch.is_empty() {
            return Ok(items);
        }
        let keys: Vec<EntityKey> = to_fetch
            .iter()
            .map(|&i| items[i].record.key.clone())
            .collect();
        let tombstones = Tombstones {
            store: &*self.deps.store,
        };
        let found = self
            .bounded("tombstone read", tombstones.get(&keys))
            .await?;
        for (&i, tombstone) in to_fetch.iter().zip(found) {
            items[i].fate = match tombstone {
                // Rule 4: a confirmed delete is final, whatever a fetch would say.
                Some(Tombstone::Confirmed { .. }) => Fate::Ack,
                other => Fate::Fetch(other),
            };
        }
        Ok(items)
    }

    /// Steps 4 to 6: fetches at most `worker_concurrency` entities at once and plans
    /// the rows of each.
    async fn fetch_and_plan(
        &self,
        items: &mut [Item],
        now: Timestamp,
        ctx: &WorkContext<'_>,
        report: &mut WorkReport,
    ) -> Result<(), PortError> {
        let settings = ctx.settings;
        let to_fetch: Vec<usize> = (0..items.len())
            .filter(|&i| matches!(items[i].fate, Fate::Fetch(_)))
            .collect();
        let permits = Semaphore::new(settings.limits.worker_concurrency.max(1) as usize);
        // A halted child type is left alone like an unmapped one, so it cannot keep
        // its parent's record pending.
        let halted = ctx.halted;
        let fetches = to_fetch
            .iter()
            .map(|&i| {
                let key = &items[i].record.key;
                let permits = &permits;
                Box::pin(async move {
                    let _permit = permits.acquire().await.expect("the semaphore stays open");
                    fetch_entity(
                        &*self.deps.stripe,
                        &*self.deps.clock,
                        &self.deps.platform,
                        key,
                        settings,
                        halted,
                    )
                    .await
                })
                    as Pin<Box<dyn Future<Output = Result<Fetch, PortError>> + Send + '_>>
            })
            .collect();
        let results = join_all(fetches).await;
        let child_tombstones = self.child_tombstones(&results).await?;

        for (i, result) in to_fetch.into_iter().zip(results) {
            let item = &mut items[i];
            let Fate::Fetch(tombstone) = item.fate else {
                unreachable!("only records to fetch were fetched");
            };
            let fetch = match result {
                Ok(fetch) => fetch,
                Err(e) => {
                    item.fate = match e.kind {
                        PortErrorKind::Unauthorized | PortErrorKind::Fenced => return Err(e),
                        PortErrorKind::NotPermitted => {
                            type_error(report, item.record.key.kind, e);
                            Fate::Leave
                        }
                        _ => failure(&item.record, &e, now, settings),
                    };
                    continue;
                }
            };
            item.fetched_at = Some(match &fetch {
                Fetch::Live { row, .. } => row.fetched_at,
                Fetch::DeletedStub { fetched_at } | Fetch::NotFound { fetched_at } => *fetched_at,
            });
            let planned = plan(
                &item.record,
                tombstone,
                &fetch,
                settings,
                ctx.generations,
                &child_tombstones,
            );
            item.fate = match planned {
                Err(e) => Fate::Park {
                    error: format!(
                        "column {}: {} is {}, expected {:?}",
                        e.column, e.path, e.found, e.expected
                    ),
                },
                Ok(Step::Write { ops, tombstone }) => Fate::Write {
                    outcomes: vec![None; ops.len()],
                    ops,
                    tombstone,
                    failed: false,
                },
                Ok(Step::Recheck) => Fate::Recheck {
                    until: later(now, settings.schedule.delete_recheck_after),
                },
                Ok(Step::Skip) => Fate::Ack,
            };
        }
        Ok(())
    }

    /// The tombstones of every child fetched with a live parent, in one read (rule 4:
    /// a child written through its parent is checked like the parent).
    async fn child_tombstones(
        &self,
        results: &[Result<Fetch, PortError>],
    ) -> Result<HashMap<EntityKey, Tombstone>, PortError> {
        let keys: Vec<EntityKey> = results
            .iter()
            .filter_map(|result| match result {
                Ok(Fetch::Live { children, .. }) => Some(children),
                _ => None,
            })
            .flatten()
            .map(|child| child.key.clone())
            .collect();
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        let tombstones = Tombstones {
            store: &*self.deps.store,
        };
        let found = self
            .bounded("child tombstone read", tombstones.get(&keys))
            .await?;
        Ok(keys
            .into_iter()
            .zip(found)
            .filter_map(|(key, tombstone)| Some((key, tombstone?)))
            .collect())
    }

    /// Step 7 (rule 8): refuses to write while the target's clock is more than half the
    /// lease margin away from the engine's. Checked at most every `SKEW_CHECK_EVERY`.
    async fn check_skew(
        &mut self,
        now: Timestamp,
        settings: &Settings,
        report: &mut WorkReport,
    ) -> Result<(), PortError> {
        let every = TimeDelta::from_std(SKEW_CHECK_EVERY).unwrap_or(TimeDelta::MAX);
        if self
            .last_skew_check
            .is_some_and(|at| now.signed_duration_since(at) < every)
        {
            return Ok(());
        }
        let before = self.deps.clock.now();
        let target_now = self
            .bounded("target clock read", self.deps.target.now())
            .await?;
        let after = self.deps.clock.now();
        let midpoint = before + (after - before) / 2;
        let skew = target_now - midpoint;
        report.skew = Some(skew);
        if !skew_ok(midpoint, target_now, settings.lease.margin) {
            return Err(PortError::new(
                PortErrorKind::Unavailable,
                format!(
                    "target clock differs from the engine's by {} ms, more than half the \
                     lease margin of {:?}",
                    skew.num_milliseconds(),
                    settings.lease.margin
                ),
            ));
        }
        self.last_skew_check = Some(after);
        Ok(())
    }

    /// Step 8: applies the ops grouped by table, in order, in batches of at most
    /// `APPLY_BATCH`, each with the lease deadline.
    async fn apply(
        &self,
        items: &mut [Item],
        permit: Permit,
        report: &mut WorkReport,
    ) -> Result<(), PortError> {
        // (item, op) slots per table, tables in order of first appearance.
        let mut tables: Vec<(&str, Vec<(usize, usize)>)> = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let Fate::Write { ops, .. } = &item.fate else {
                continue;
            };
            for (j, (_, op)) in ops.iter().enumerate() {
                let table = op_table(op);
                match tables.iter_mut().find(|(name, _)| *name == table) {
                    Some((_, slots)) => slots.push((i, j)),
                    None => tables.push((table, vec![(i, j)])),
                }
            }
        }
        let batches: Vec<Vec<(usize, usize)>> = tables
            .into_iter()
            .flat_map(|(_, slots)| {
                slots
                    .chunks(APPLY_BATCH)
                    .map(<[_]>::to_vec)
                    .collect::<Vec<_>>()
            })
            .collect();

        for slots in batches {
            let batch = ApplyBatch {
                deadline: self.permit(permit)?.deadline,
                ops: slots
                    .iter()
                    .map(|&(i, j)| op_at(items, i, j).1.clone())
                    .collect(),
            };
            let started = self.deps.clock.now();
            let applied = self
                .bounded("target apply", self.deps.target.apply(&batch))
                .await;
            report.last_apply = Some(
                (self.deps.clock.now() - started)
                    .to_std()
                    .unwrap_or_default(),
            );
            match applied {
                Ok(outcomes) if outcomes.len() == slots.len() => {
                    if outcomes.contains(&RowOutcome::PastDeadline) {
                        // Late, not fenced: the step is retried with a fresh permit.
                        return Err(PortError::new(
                            PortErrorKind::Unavailable,
                            "a target write reached the lease deadline",
                        ));
                    }
                    report.rows_written += outcomes.len();
                    for (&(i, j), outcome) in slots.iter().zip(outcomes) {
                        if let Fate::Write { outcomes, .. } = &mut items[i].fate {
                            outcomes[j] = Some(outcome);
                        }
                    }
                }
                Ok(outcomes) => {
                    return Err(PortError::new(
                        PortErrorKind::Other,
                        format!(
                            "the target gave {} outcomes for {} ops",
                            outcomes.len(),
                            slots.len()
                        ),
                    ));
                }
                Err(e) if e.class() == ErrorClass::Transient || e.kind == PortErrorKind::Fenced => {
                    return Err(e);
                }
                Err(e) => {
                    for &(i, j) in &slots {
                        let kind = op_at(items, i, j).0.kind;
                        type_error(report, kind, e.clone());
                        if let Fate::Write { failed, .. } = &mut items[i].fate {
                            *failed = true;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Step 9: the tombstone changes of the complete entities, and the revocable
    /// tombstones of the children they revived, in one fenced write.
    async fn write_tombstones(&self, items: &[Item], token: FencingToken) -> Result<(), PortError> {
        let mut changes: Vec<(EntityKey, Option<Tombstone>)> = Vec::new();
        for item in items.iter().filter(|item| item.complete()) {
            let Fate::Write { ops, tombstone, .. } = &item.fate else {
                continue;
            };
            match tombstone {
                TombstoneChange::Put(t) => changes.push((item.record.key.clone(), Some(*t))),
                TombstoneChange::Revoke => changes.push((item.record.key.clone(), None)),
                TombstoneChange::Keep => {}
            }
            let revived_children = ops
                .iter()
                .skip(1)
                .filter(|(_, op)| matches!(op, RowOp::Upsert { revive: true, .. }))
                .map(|(key, _)| (key.clone(), None));
            changes.extend(revived_children);
        }
        if changes.is_empty() {
            return Ok(());
        }
        let tombstones = Tombstones {
            store: &*self.deps.store,
        };
        self.bounded("tombstone write", tombstones.set(token, &changes))
            .await
    }

    /// Step 11 (rule 10): after a complete live write the entity is notified again,
    /// observed so that it comes of age `confirm_refetch_after` from now, unless the
    /// write was itself a confirm that found nothing new (`Unchanged` while marked, and
    /// no notification merged into the confirm since it was published):
    /// so a first fetch is always confirmed, and a confirm that finds a difference is
    /// confirmed again. Deletes and skips are not confirmed. Published after the
    /// observers accepted the unit's events (so a failed delivery is repeated under
    /// the same sequence and event IDs) and before the acknowledgement, which then
    /// leaves the record pending. A published entity is marked.
    async fn confirm(
        &mut self,
        items: &[Item],
        now: Timestamp,
        settings: &Settings,
        report: &mut WorkReport,
    ) -> Result<(), PortError> {
        let Some(after) = settings.schedule.confirm_refetch_after else {
            return Ok(());
        };
        let observed_at = earlier(later(now, after), settings.schedule.refetch_wait);
        let notes: Vec<Notification> = items
            .iter()
            .filter(|item| item.complete())
            .filter(|item| match &item.fate {
                Fate::Write { ops, outcomes, .. } => {
                    let live = matches!(ops.first(), Some((_, RowOp::Upsert { .. })));
                    let changed = matches!(
                        outcomes.first(),
                        Some(Some(RowOutcome::Inserted | RowOutcome::Updated))
                    );
                    let unchanged = matches!(outcomes.first(), Some(Some(RowOutcome::Unchanged)));
                    live && (changed || (unchanged && !item.marked))
                }
                _ => false,
            })
            .map(|item| Notification {
                key: item.record.key.clone(),
                source: Source::Confirm,
                observed_at,
                delete_seen: false,
            })
            .collect();
        if notes.is_empty() {
            return Ok(());
        }
        let seqs = self
            .bounded("confirm publish", self.deps.sink.publish(&notes))
            .await?;
        self.marked
            .extend(notes.into_iter().map(|n| n.key).zip(seqs));
        due_by(report, later(now, after));
        Ok(())
    }

    /// Step 10: one delivery to the observers; required ones must accept it before
    /// anything is acknowledged. Event IDs follow the record's sequence, so a repeat
    /// after a crash sends the same IDs.
    async fn tell_observers(
        &self,
        items: &[Item],
        generations: &BTreeMap<EntityType, Generation>,
    ) -> Result<(), PortError> {
        let observers = &self.deps.observers;
        let mut events = Vec::new();
        for item in items {
            let record = &item.record;
            let work = Work::Notification(record.seq);
            let mut event = |key: &EntityKey, tag: &str, kind: EventKind| {
                let id = Event::entity_event_id(key, &work, tag);
                events.push(observers.event(id, kind));
            };
            if let Some(fetched_at) = item.fetched_at {
                let kind = EventKind::EntityFetched {
                    key: record.key.clone(),
                    fetched_at,
                };
                event(&record.key, "fetched", kind);
            }
            match &item.fate {
                Fate::Write { ops, outcomes, .. } => {
                    for ((key, op), outcome) in ops.iter().zip(outcomes) {
                        let Some(outcome) = *outcome else {
                            continue;
                        };
                        let (fetched_at, generation) = op_stamp(op).unwrap_or_else(|| {
                            let generation = generations
                                .get(&key.kind)
                                .copied()
                                .unwrap_or(FIRST_GENERATION);
                            (item.fetched_at.expect("written after a fetch"), generation)
                        });
                        let kind = EventKind::EntityWritten {
                            key: key.clone(),
                            fetched_at,
                            outcome,
                            generation,
                        };
                        event(key, "written", kind);
                    }
                }
                Fate::Defer { .. } => {
                    let attempts = record.attempts.saturating_add(1);
                    let kind = EventKind::EntityDeferred {
                        key: record.key.clone(),
                        attempts,
                    };
                    event(&record.key, &format!("deferred{attempts}"), kind);
                }
                Fate::Recheck { .. } => {
                    let kind = EventKind::EntityDeferred {
                        key: record.key.clone(),
                        attempts: record.attempts,
                    };
                    event(&record.key, "recheck", kind);
                }
                Fate::Park { .. } => {
                    let kind = EventKind::EntityParked {
                        key: record.key.clone(),
                    };
                    event(&record.key, "parked", kind);
                }
                Fate::Fetch(_) | Fate::Ack | Fate::Leave => {}
            }
        }
        observers.deliver(events).await
    }

    /// Step 12: acknowledges, defers and parks, each with the sequence it was read at.
    async fn settle(
        &self,
        items: &[Item],
        token: FencingToken,
        report: &mut WorkReport,
    ) -> Result<(), PortError> {
        let mut acks = Vec::new();
        let mut defers = Vec::new();
        let mut parks = Vec::new();
        for item in items {
            let key = item.record.key.clone();
            let seq = item.record.seq;
            match &item.fate {
                Fate::Ack => acks.push((key, seq)),
                Fate::Write { .. } if item.complete() => acks.push((key, seq)),
                Fate::Recheck { until } => {
                    report.rechecks += 1;
                    defers.push(DeferItem {
                        key,
                        seq,
                        until: *until,
                        reason: DeferReason::Recheck,
                    });
                }
                Fate::Defer { until, error } => {
                    report.deferred += 1;
                    defers.push(DeferItem {
                        key,
                        seq,
                        until: *until,
                        reason: DeferReason::Error(error.clone()),
                    });
                }
                Fate::Park { error } => parks.push(ParkItem {
                    key,
                    seq,
                    error: error.clone(),
                }),
                Fate::Write { .. } | Fate::Fetch(_) | Fate::Leave => {}
            }
        }
        for item in &defers {
            due_by(report, item.until);
        }
        report.acked = acks.len();
        report.parked = parks.len();
        let source = &*self.deps.source;
        if !acks.is_empty() {
            self.bounded("ack", source.ack(token, &acks)).await?;
        }
        if !defers.is_empty() {
            self.bounded("defer", source.defer(token, &defers)).await?;
        }
        if !parks.is_empty() {
            self.bounded("park", source.park(token, &parks)).await?;
        }
        Ok(())
    }
}

/// Resolves once `stop` is true; never if its sender is gone.
async fn stopping(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|stop| *stop).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// What to do after a failed fetch: defer with backoff, or park after too many attempts.
fn failure(record: &PendingRecord, error: &PortError, now: Timestamp, settings: &Settings) -> Fate {
    let error = error.to_string();
    if record.attempts.saturating_add(1) >= settings.thresholds.max_entity_attempts {
        return Fate::Park { error };
    }
    Fate::Defer {
        until: later(now, backoff(record.attempts)),
        error,
    }
}

/// `min(BASE × 2^attempts, MAX)`.
fn backoff(attempts: u32) -> Duration {
    let factor = 1u32.checked_shl(attempts).unwrap_or(u32::MAX);
    ENTITY_BACKOFF_BASE
        .saturating_mul(factor)
        .min(ENTITY_BACKOFF_MAX)
}

/// Records a problem of `kind`, once per type.
fn type_error(report: &mut WorkReport, kind: EntityType, error: PortError) {
    if !report.type_errors.iter().any(|(k, _)| *k == kind) {
        report.type_errors.push((kind, error));
    }
}

fn due_by(report: &mut WorkReport, at: Timestamp) {
    report.next_due_at = Some(report.next_due_at.map_or(at, |due| due.min(at)));
}

fn op_at(items: &[Item], i: usize, j: usize) -> &(EntityKey, RowOp) {
    match &items[i].fate {
        Fate::Write { ops, .. } => &ops[j],
        _ => unreachable!("slots point at ops to write"),
    }
}

fn op_table(op: &RowOp) -> &str {
    match op {
        RowOp::Upsert { table, .. }
        | RowOp::MarkDeleted { table, .. }
        | RowOp::HardDelete { table, .. }
        | RowOp::Restamp { table, .. } => &table.table,
    }
}

/// The `fetched_at` and generation an op carries; a hard delete carries neither.
fn op_stamp(op: &RowOp) -> Option<(Timestamp, Generation)> {
    match op {
        RowOp::Upsert {
            fetched_at,
            generation,
            ..
        }
        | RowOp::MarkDeleted {
            fetched_at,
            generation,
            ..
        }
        | RowOp::Restamp {
            fetched_at,
            generation,
            ..
        } => Some((*fetched_at, *generation)),
        RowOp::HardDelete { .. } => None,
    }
}

fn delta(d: Duration) -> TimeDelta {
    TimeDelta::from_std(d).unwrap_or(TimeDelta::MAX)
}

/// `at + d`, saturating at the end of time.
fn later(at: Timestamp, d: Duration) -> Timestamp {
    at.checked_add_signed(delta(d))
        .unwrap_or(Timestamp::MAX_UTC)
}

/// `at - d`, saturating at the start of time.
fn earlier(at: Timestamp, d: Duration) -> Timestamp {
    at.checked_sub_signed(delta(d))
        .unwrap_or(Timestamp::MIN_UTC)
}

/// Runs the futures concurrently in this task and returns their outputs in order.
async fn join_all<'a, T>(futures: Vec<Pin<Box<dyn Future<Output = T> + Send + 'a>>>) -> Vec<T> {
    let mut futures: Vec<_> = futures.into_iter().map(Some).collect();
    let mut outputs: Vec<Option<T>> = futures.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (slot, output) in futures.iter_mut().zip(outputs.iter_mut()) {
            if let Some(future) = slot {
                match future.as_mut().poll(cx) {
                    Poll::Ready(value) => {
                        *output = Some(value);
                        *slot = None;
                    }
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    outputs
        .into_iter()
        .map(|o| o.expect("every future finished"))
        .collect()
}

#[cfg(test)]
mod tests;
