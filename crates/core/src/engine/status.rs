//! The status snapshot (design 7.11): what the engine knows about itself, read from
//! memory so any host can serve it, on standby too.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::TimeDelta;
use serde::Serialize;
use tokio::sync::watch;

use super::backfill::PassReport;
use super::health::{Health, TaskHealth, TaskName};
use super::lease_keeper::LeaseStatus;
use super::observers::Observers;
use super::poller::PollReport;
use super::settings_gate::SettingsGate;
use super::throttle::{Throttle, ThrottleStats};
use super::worker::{FIRST_GENERATION, WorkReport};
use super::{CALL_TIMEOUT, bounded};
use crate::ids::{EntityType, FencingToken, Generation, PipelineId};
use crate::ports::notify::{NotificationSource, NotificationStats};
use crate::ports::stripe::EventStream;
use crate::rules::pass::{PassDone, PassReason};
use crate::settings::{Schedule, SettingsVersion};
use crate::state::passes::{PassRecord, PassState, Phase};
use crate::state::pipeline::{ErrorRecord, Paused, PipelineState, RunState};
use crate::time::{Clock, Timestamp};

/// How often the status task reads the notification stats.
pub const STATUS_REFRESH: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusSnapshot {
    pub at: Timestamp,
    pub pipeline: PipelineId,
    pub holder: String,
    pub state: RunState,
    pub paused: Option<Paused>,
    pub lease: Option<LeaseInfo>,
    pub tasks: Vec<TaskHealth>,
    pub config: ConfigStatus,
    pub types: BTreeMap<EntityType, TypeStatus>,
    pub notifications: Option<NotificationStats>,
    pub polling: PollingStatus,
    /// `None` until webhook ingest exists (stage 6).
    pub last_webhook_at: Option<Timestamp>,
    pub stripe: ThrottleStats,
    pub target: TargetStatus,
    pub errors: Vec<ErrorRecord>,
    pub observer_drops: u64,
    /// Whether the target is sure to converge on Stripe whatever events were missed
    /// (rule 10): scheduled sweeps are on, and no type's last pass left child rows
    /// unsettled (`PassDone::children_unseen`). A parent that stays unwritable keeps
    /// every pass from removing child rows, so sweeps alone do not promise it.
    pub convergence_guaranteed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LeaseInfo {
    pub token: FencingToken,
    pub writable_from: Timestamp,
    pub deadline: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConfigStatus {
    pub applied: Option<SettingsVersion>,
    pub rejected: Option<SettingsVersion>,
    /// Zero when nothing is rejected.
    pub rejected_problems: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TypeStatus {
    pub generation: Generation,
    pub halted: bool,
    /// The pass under way or set aside; on its listed type only.
    pub pass: Option<PassStatus>,
    /// The last completed pass that covered this type.
    pub last_pass: Option<PassDone>,
    /// `None` with sweeps off or before a first pass completed.
    pub next_sweep_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PassStatus {
    pub reason: PassReason,
    pub started_at: Timestamp,
    /// "listing" or "leftovers".
    pub phase: &'static str,
    pub rows: u64,
    pub leftovers: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PollingStatus {
    pub settle_age_ms: u64,
    pub v1: Option<PollStatus>,
    pub v2: Option<PollStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PollStatus {
    pub cursor: Option<Timestamp>,
    pub polled_at: Timestamp,
    /// `now − cursor` at snapshot time; zero without a cursor.
    pub lag_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct TargetStatus {
    pub last_write_at: Option<Timestamp>,
    pub last_apply_ms: Option<u64>,
    pub skew_ms: Option<i64>,
    /// Empty until stage 5.
    pub agents: Vec<String>,
}

/// What the coordinator and its loops know, kept for the snapshot.
#[derive(Debug, Default)]
pub(crate) struct Live {
    /// The session's token, while there is a session.
    pub(crate) token: Option<FencingToken>,
    /// The pipeline state as the session knows it; `None` without a session.
    pub(crate) state: Option<PipelineState>,
    /// Each poller's last report and when it was made.
    pub(crate) polls: HashMap<EventStream, (Timestamp, PollReport)>,
    pub(crate) target: TargetStatus,
    /// The generations the coordinator last published.
    pub(crate) generations: BTreeMap<EntityType, Generation>,
    /// The pass and done records as the backfill loop last published them.
    pub(crate) passes: PassState,
}

impl Live {
    /// Takes in a unit's report made at `now`. A value the unit did not measure keeps
    /// the last one.
    pub(crate) fn worked(&mut self, now: Timestamp, report: &WorkReport) {
        self.wrote(now, report.rows_written, report.last_apply, report.skew);
    }

    /// Takes in a backfill step's report made at `now`, as `worked` does, and the pass
    /// state the backfiller holds after it. `None` (a backfiller that has not loaded
    /// the pass state yet) keeps the pass state last published.
    pub(crate) fn passed(
        &mut self,
        now: Timestamp,
        report: &PassReport,
        passes: Option<&PassState>,
    ) {
        self.wrote(now, report.rows_written, report.last_apply, report.skew);
        if let Some(passes) = passes {
            self.passes = passes.clone();
        }
    }

    fn wrote(
        &mut self,
        now: Timestamp,
        rows_written: usize,
        last_apply: Option<Duration>,
        skew: Option<TimeDelta>,
    ) {
        if rows_written > 0 {
            self.target.last_write_at = Some(now);
        }
        if let Some(apply) = last_apply {
            self.target.last_apply_ms = Some(u64::try_from(apply.as_millis()).unwrap_or(u64::MAX));
        }
        if let Some(skew) = skew {
            self.target.skew_ms = Some(skew.num_milliseconds());
        }
    }
}

impl PassStatus {
    fn of(record: &PassRecord) -> Self {
        Self {
            reason: record.reason,
            started_at: record.started_at,
            phase: match record.phase {
                Phase::Listing { .. } => "listing",
                Phase::Leftovers { .. } | Phase::Done => "leftovers",
            },
            rows: record.rows,
            leftovers: record.leftovers,
        }
    }
}

/// What a `StatusHandle` reads.
pub(crate) struct StatusParts {
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) pipeline: PipelineId,
    pub(crate) holder: String,
    pub(crate) health: Health,
    pub(crate) gate: Arc<SettingsGate>,
    pub(crate) throttle: Throttle,
    pub(crate) observers: Observers,
    pub(crate) lease: watch::Receiver<LeaseStatus>,
    pub(crate) live: Arc<Mutex<Live>>,
}

struct Inner {
    parts: StatusParts,
    notifications: Mutex<Option<NotificationStats>>,
}

/// Clones share state. Works on standby.
#[derive(Clone)]
pub struct StatusHandle {
    inner: Arc<Inner>,
}

impl StatusHandle {
    pub(crate) fn new(parts: StatusParts) -> Self {
        Self {
            inner: Arc::new(Inner {
                parts,
                notifications: Mutex::new(None),
            }),
        }
    }

    /// Reads only memory.
    pub fn snapshot(&self) -> StatusSnapshot {
        let parts = &self.inner.parts;
        let now = parts.clock.now();
        let applied = parts.gate.applied().borrow().clone();
        let settings = applied.as_ref().map(|a| &a.settings.settings);
        let halt_on_type = settings.is_some_and(|s| s.thresholds.halt_pipeline_on_type_error);
        let lease = match &*parts.lease.borrow() {
            LeaseStatus::Held {
                lease,
                writable_from,
                deadline,
            } => Some(LeaseInfo {
                token: lease.token,
                writable_from: *writable_from,
                deadline: *deadline,
            }),
            LeaseStatus::Standby => None,
        };
        let live = parts.live.lock().unwrap_or_else(|p| p.into_inner());
        let state = live.token.map(|_| live.state.clone().unwrap_or_default());
        let halted = state
            .as_ref()
            .map(PipelineState::halted_types)
            .unwrap_or_default();
        let sweep_interval = settings.and_then(|s| s.schedule.sweep_interval);
        let types = settings
            .iter()
            .flat_map(|s| s.mappings.keys())
            .map(|kind| {
                let last_pass = live.passes.done.get(kind).cloned();
                let status = TypeStatus {
                    // The first until a generation is published for the type.
                    generation: live
                        .generations
                        .get(kind)
                        .copied()
                        .unwrap_or(FIRST_GENERATION),
                    halted: halted.contains(kind),
                    pass: live.passes.passes.get(kind).map(PassStatus::of),
                    next_sweep_at: last_pass
                        .as_ref()
                        .and_then(|done| later(done.started_at, sweep_interval?)),
                    last_pass,
                };
                (*kind, status)
            })
            .collect();
        let convergence_guaranteed = converges(sweep_interval.is_some(), &types);
        let poll = |stream| {
            live.polls
                .get(&stream)
                .map(|(polled_at, report)| PollStatus {
                    cursor: report.cursor,
                    polled_at: *polled_at,
                    lag_ms: report.cursor.map_or(0, |cursor| {
                        u64::try_from((now - cursor).num_milliseconds()).unwrap_or(0)
                    }),
                })
        };
        let settle_age = settings.map_or(Schedule::default().settle_age, |s| s.schedule.settle_age);
        let polling = PollingStatus {
            settle_age_ms: u64::try_from(settle_age.as_millis()).unwrap_or(u64::MAX),
            v1: poll(EventStream::V1),
            v2: poll(EventStream::V2),
        };
        let rejected = parts.gate.rejected();
        StatusSnapshot {
            at: now,
            pipeline: parts.pipeline.clone(),
            holder: parts.holder.clone(),
            state: state
                .as_ref()
                .map_or(RunState::Standby, |s| s.run_state(halt_on_type)),
            paused: state.as_ref().and_then(|s| s.paused.clone()),
            lease,
            tasks: parts.health.snapshot(),
            config: ConfigStatus {
                applied: applied.as_ref().map(|a| a.settings.version.clone()),
                rejected_problems: rejected.as_ref().map_or(0, |(_, n)| *n),
                rejected: rejected.map(|(version, _)| version),
            },
            types,
            notifications: self
                .inner
                .notifications
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            polling,
            last_webhook_at: None,
            stripe: parts.throttle.stats(),
            target: live.target.clone(),
            errors: state
                .map(|s| s.errors.into_values().collect())
                .unwrap_or_default(),
            observer_drops: parts.observers.dropped(),
            convergence_guaranteed,
        }
    }

    fn set_notifications(&self, stats: NotificationStats) {
        *self
            .inner
            .notifications
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(stats);
    }
}

/// Sweeps are on and no type's last pass left child rows unsettled.
fn converges(sweeps_on: bool, types: &BTreeMap<EntityType, TypeStatus>) -> bool {
    sweeps_on
        && !types.values().any(|t| {
            t.last_pass
                .as_ref()
                .is_some_and(|done| done.children_unseen)
        })
}

/// `at + d`; `None` past the end of time.
fn later(at: Timestamp, d: Duration) -> Option<Timestamp> {
    at.checked_add_signed(TimeDelta::from_std(d).ok()?)
}

/// The status task: reads the notification stats at once and then every
/// `STATUS_REFRESH`, until it is aborted. A failed read is recorded under
/// `TaskName::Status`, and the last stats are kept.
pub(crate) async fn refresh_notifications(
    status: StatusHandle,
    source: Arc<dyn NotificationSource>,
    health: Health,
) {
    let clock = status.inner.parts.clock.clone();
    loop {
        match bounded(&*clock, CALL_TIMEOUT, "notification stats", source.stats()).await {
            Ok(stats) => {
                status.set_notifications(stats);
                health.ok(TaskName::Status, clock.now());
            }
            Err(e) => {
                health.failed(TaskName::Status, clock.now(), &e);
            }
        }
        clock.sleep(STATUS_REFRESH).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(children_unseen: Option<bool>) -> BTreeMap<EntityType, TypeStatus> {
        let last_pass = children_unseen.map(|children_unseen| PassDone {
            generation: FIRST_GENERATION,
            reason: PassReason::Sweep,
            started_at: Timestamp::UNIX_EPOCH,
            completed_at: Timestamp::UNIX_EPOCH,
            rows: 0,
            leftovers: 0,
            children_unseen,
        });
        BTreeMap::from([(
            EntityType::Customer,
            TypeStatus {
                generation: FIRST_GENERATION,
                halted: false,
                pass: None,
                last_pass,
                next_sweep_at: None,
            },
        )])
    }

    #[test]
    fn convergence_needs_sweeps_and_every_child_list_seen() {
        assert!(converges(true, &types(None)), "no pass yet");
        assert!(converges(true, &types(Some(false))));
        assert!(!converges(true, &types(Some(true))), "child rows unsettled");
        assert!(!converges(false, &types(Some(false))), "sweeps off");
    }
}
