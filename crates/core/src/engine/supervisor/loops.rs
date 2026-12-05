//! The session's loops: each repeats one step (a poll, a unit of work or a unit of a
//! pass) under the session's permit until it is stopped.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{oneshot, watch};

use super::{
    Context, Failed, Generations, Message, Raise, TASK_BACKOFF_BASE, WORKER_IDLE, kind_name,
    step_failed,
};
use crate::engine::backfill::{BackfillDeps, Backfiller, Did, PASS_IDLE, PassContext};
use crate::engine::health::TaskName;
use crate::engine::lease_keeper::{LeaseStatus, Permit};
use crate::engine::poller::EventPoller;
use crate::engine::settings_gate::AppliedSettings;
use crate::engine::worker::{WorkContext, Worker, WorkerDeps};
use crate::error::{ErrorClass, PortError, PortErrorKind};
use crate::ids::{AccountId, EntityType, FencingToken};
use crate::ports::config::ConfigProvider;
use crate::ports::observer::EventKind;
use crate::ports::stripe::EventStream;
use crate::settings::Settings;
use crate::state::pipeline::ErrorScope;

/// How a loop ended by itself.
pub(super) enum LoopExit {
    /// Stopped, or ended after asking for a halt.
    Stopped,
    /// A store refused the session's token.
    Fenced,
    /// The lease no longer gives the session's token a permit.
    Lost,
}

/// What a loop needs between its steps.
pub(super) struct Runner {
    ctx: Arc<Context>,
    task: TaskName,
    token: FencingToken,
    lease: watch::Receiver<LeaseStatus>,
    stop: watch::Receiver<bool>,
    halted: watch::Receiver<BTreeSet<EntityType>>,
    /// The generations the coordinator last published; `None` before it has.
    generations: watch::Receiver<Option<Generations>>,
    /// The settings last read, with the types they cannot serve.
    last: Option<Arc<AppliedSettings>>,
}

impl Runner {
    pub(super) fn new(
        ctx: Arc<Context>,
        task: TaskName,
        token: FencingToken,
        lease: watch::Receiver<LeaseStatus>,
        stop: watch::Receiver<bool>,
        halted: watch::Receiver<BTreeSet<EntityType>>,
        generations: watch::Receiver<Option<Generations>>,
    ) -> Self {
        Self {
            ctx,
            task,
            token,
            lease,
            stop,
            halted,
            generations,
            last: None,
        }
    }

    /// The published generations if they are for `settings`' version.
    fn generations_for(&self, settings: &AppliedSettings) -> Option<Generations> {
        self.generations
            .borrow()
            .as_ref()
            .filter(|g| g.version == settings.settings.version)
            .cloned()
    }

    /// Sleeps `d` on the clock (yields when it is zero). False once the loop is to stop.
    async fn pause(&mut self, d: Duration) -> bool {
        if d.is_zero() {
            tokio::task::yield_now().await;
            return !*self.stop.borrow();
        }
        let clock = self.ctx.clock.clone();
        let stop = &mut self.stop;
        tokio::select! {
            biased;
            _ = stopping(stop) => false,
            _ = clock.sleep(d) => !*self.stop.borrow(),
        }
    }

    /// The settings for one step, read through the gate, as the gate applied them:
    /// with the types they cannot serve. A failed read was reported by the gate under
    /// `Settings`; the loop keeps the settings it last read. `None` before any were
    /// read.
    async fn settings(&mut self) -> Option<Arc<AppliedSettings>> {
        if self.ctx.gate.current().await.is_ok() {
            // The version in force, which the read just returned or a newer one.
            if let Some(applied) = self.ctx.gate.applied().borrow().clone() {
                self.last = Some(applied);
            }
        }
        self.last.clone()
    }

    /// The halted types under `current`: those the error records halt, and those whose
    /// mapping has a problem in these settings, whatever the error records say (its
    /// `settings/{type}` record may not be raised yet, or may have been cleared).
    fn halted(&self, current: &AppliedSettings) -> BTreeSet<EntityType> {
        let mut halted = self.halted.borrow().clone();
        halted.extend(current.type_problems.keys().copied());
        halted
    }

    /// Raises each of a step's type errors as `{component}/{type}/{kind}`, which halts
    /// the type; returns once the coordinator has.
    async fn raise_type_errors(&self, component: &str, errors: &[(EntityType, PortError)]) {
        for (kind, error) in errors {
            let error_kind = kind_name(error.kind);
            self.raise(Raise {
                id: format!("{component}/{}/{error_kind}", kind.as_str()),
                scope: ErrorScope::Type(*kind),
                kind: error_kind.into(),
                message: error.to_string(),
            })
            .await;
        }
    }

    /// Raises each failed removal of deleted rows as a notice,
    /// `remove_deleted/{type}/{kind}`, which halts nothing; returns once the coordinator
    /// has. A record already raised under the ID counts up, keeping its first-seen time.
    async fn raise_removal_errors(&self, errors: &[(EntityType, PortError)]) {
        for (kind, error) in errors {
            let error_kind = kind_name(error.kind);
            self.raise(Raise {
                id: removal_id(*kind, error),
                scope: ErrorScope::Notice,
                kind: error_kind.into(),
                message: error.to_string(),
            })
            .await;
        }
    }

    /// After a removal step, once its notices are raised: clears the removal notices,
    /// whatever their kind, of the types whose removal succeeded and of the types
    /// `settings` no longer map, which are not asked any more; and of each type whose
    /// removal failed, every notice but the one of the current error's kind, so a type
    /// shows only how its removal fails now. A halted type keeps its notice: its cause
    /// may still be there. Returns once the coordinator has.
    async fn clear_removal_notices(
        &self,
        removed_from: &[EntityType],
        failed: &[(EntityType, PortError)],
        settings: &Settings,
    ) {
        let unmapped = EntityType::all()
            .iter()
            .filter(|kind| !settings.mappings.contains_key(kind));
        let prefixes = removed_from
            .iter()
            .chain(unmapped)
            .chain(failed.iter().map(|(kind, _)| kind))
            .map(|kind| removal_prefix(*kind))
            .collect();
        let keep = failed
            .iter()
            .map(|(kind, error)| removal_id(*kind, error))
            .collect();
        let (done, cleared) = oneshot::channel();
        if self
            .ctx
            .messages
            .send(Message::ClearNotices {
                prefixes,
                keep,
                done,
            })
            .is_ok()
        {
            let _ = cleared.await;
        }
    }

    /// The session's permit, if the lease still gives it now.
    fn permit(&self) -> Option<Permit> {
        self.lease
            .borrow()
            .permit_at(self.ctx.clock.now())
            .filter(|permit| permit.token == self.token)
    }

    /// After a failed step: how long to wait before the next one, or how the loop ends.
    async fn failed(&self, error: PortError, settings: &Settings) -> Result<Duration, LoopExit> {
        if error.kind == PortErrorKind::Fenced {
            return Err(LoopExit::Fenced);
        }
        let permanent = error.class() == ErrorClass::Permanent;
        let halt_after = settings.thresholds.halt_failing_task_after;
        let kind = kind_name(error.kind);
        match step_failed(&self.ctx, self.task, &error, kind, permanent, halt_after).await {
            Failed::Retry(wait) => Ok(wait),
            Failed::Halt(raise) => {
                self.raise(raise).await;
                Err(LoopExit::Stopped)
            }
        }
    }

    /// Asks the coordinator to raise `raise`, and waits until it has.
    async fn raise(&self, raise: Raise) {
        let (done, raised) = oneshot::channel();
        if self
            .ctx
            .messages
            .send(Message::Raise { raise, done })
            .is_ok()
        {
            let _ = raised.await;
        }
    }
}

/// The start of the ID of every removal notice of `kind`: `remove_deleted/{type}/`.
fn removal_prefix(kind: EntityType) -> String {
    format!("remove_deleted/{}/", kind.as_str())
}

/// The ID of the removal notice of `kind` failing with `error`:
/// `remove_deleted/{type}/{kind}`.
fn removal_id(kind: EntityType, error: &PortError) -> String {
    format!("{}{}", removal_prefix(kind), kind_name(error.kind))
}

/// Resolves once `stop` is true (or its sender is gone).
async fn stopping(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            return;
        }
    }
}

/// An event poller's loop. A poller whose source is off idles for `poll_interval`.
pub(super) async fn poll_loop(
    mut runner: Runner,
    stream: EventStream,
    platform: AccountId,
    delay: Duration,
) -> LoopExit {
    let ctx = runner.ctx.clone();
    let mut poller = EventPoller::new(
        stream,
        platform.clone(),
        ctx.stripe.clone(),
        ctx.sink.clone(),
        ctx.store.clone(),
        ctx.clock.clone(),
    );
    let mut wait = delay;
    loop {
        if !runner.pause(wait).await {
            return LoopExit::Stopped;
        }
        let Some(current) = runner.settings().await else {
            wait = TASK_BACKOFF_BASE;
            continue;
        };
        let settings = &current.settings.settings;
        wait = settings.schedule.poll_interval;
        let sources = &settings.stripe.sources;
        let on = match stream {
            EventStream::V1 => sources.poll_v1,
            EventStream::V2 => sources.poll_v2,
        };
        if !on {
            continue;
        }
        let Some(permit) = runner.permit() else {
            wait = WORKER_IDLE;
            continue;
        };
        match poller.poll_once(Some(permit.token), settings).await {
            Ok(report) => {
                let now = ctx.clock.now();
                ctx.health.ok(runner.task, now);
                let Some(report) = report else { continue };
                if report.gap {
                    ctx.observers
                        .notice(EventKind::EventGapDetected {
                            account: platform.clone(),
                            stream: stream_name(stream).into(),
                        })
                        .await;
                }
                ctx.live(|live| {
                    live.polls.insert(stream, (now, report));
                });
            }
            Err(e) => match runner.failed(e, settings).await {
                Ok(retry) => wait = retry,
                Err(exit) => return exit,
            },
        }
    }
}

fn stream_name(stream: EventStream) -> &'static str {
    match stream {
        EventStream::V1 => "v1",
        EventStream::V2 => "v2",
    }
}

/// The notification worker's loop. It goes on at once after a unit that read records,
/// else sleeps until the earlier of the next due time and `WORKER_IDLE`.
pub(super) async fn work_loop(
    mut runner: Runner,
    platform: AccountId,
    delay: Duration,
) -> LoopExit {
    let ctx = runner.ctx.clone();
    let mut worker = Worker::new(WorkerDeps {
        stripe: ctx.stripe.clone(),
        source: ctx.source.clone(),
        sink: ctx.sink.clone(),
        target: ctx.target.clone(),
        observers: ctx.observers.clone(),
        clock: ctx.clock.clone(),
        platform,
        lease: Some(runner.lease.clone()),
        stop: Some(runner.stop.clone()),
        units: Some(ctx.units.clone()),
    });
    let mut wait = delay;
    loop {
        if !runner.pause(wait).await {
            return LoopExit::Stopped;
        }
        let Some(current) = runner.settings().await else {
            wait = TASK_BACKOFF_BASE;
            continue;
        };
        // Rows are stamped with the generations of the settings they are written
        // under: none is written until the coordinator has applied this version's
        // mappings.
        let Some(generations) = runner.generations_for(&current) else {
            wait = WORKER_IDLE;
            continue;
        };
        let Some(permit) = runner.permit() else {
            wait = WORKER_IDLE;
            continue;
        };
        let halted = runner.halted(&current);
        let settings = &current.settings.settings;
        let unit = WorkContext {
            settings,
            halted: &halted,
            generations: &generations.by_type,
            wait: ctx.long_poll,
        };
        wait = match worker.work_once(Some(permit), &unit).await {
            Ok(Some(report)) => {
                let now = ctx.clock.now();
                ctx.health.ok(runner.task, now);
                runner
                    .raise_type_errors("worker", &report.type_errors)
                    .await;
                let next = if report.read > 0 {
                    Duration::ZERO
                } else {
                    report.next_due_at.map_or(WORKER_IDLE, |at| {
                        (at - now).to_std().unwrap_or_default().min(WORKER_IDLE)
                    })
                };
                ctx.live(|live| live.worked(now, &report));
                next
            }
            Ok(None) => WORKER_IDLE,
            // The lease lapsed or moved on: the session ends as lost, and the keeper
            // keeps the token (it may still win the lease back).
            Err(_) if worker.take_lease_lapsed() => return LoopExit::Lost,
            Err(e) => match runner.failed(e, settings).await {
                Ok(retry) => retry,
                Err(exit) => return exit,
            },
        };
    }
}

/// The backfiller's loop. It goes on at once after a step that did something, and after
/// an idle one sleeps until the step's `idle_until`. A type error halts its type: the
/// backfiller repeats the unit until the type is in the halted set, which is read again
/// before every step. A failed removal of deleted rows is a notice, which halts nothing;
/// a later successful removal for the type clears it, as does a removal step once the
/// type is no longer mapped, and a later failure of another kind replaces it. A removal
/// step neither ends nor extends the backfiller's failure streak.
pub(super) async fn backfill_loop(
    mut runner: Runner,
    platform: AccountId,
    delay: Duration,
) -> LoopExit {
    let ctx = runner.ctx.clone();
    let mut backfiller = Backfiller::new(BackfillDeps {
        stripe: ctx.stripe_background.clone(),
        sink: ctx.sink.clone(),
        source: ctx.source.clone(),
        store: ctx.store.clone(),
        target: ctx.target.clone(),
        observers: ctx.observers.clone(),
        clock: ctx.clock.clone(),
        platform,
        lease: Some(runner.lease.clone()),
        units: ctx.units.clone(),
    });
    let mut wait = delay;
    loop {
        if !runner.pause(wait).await {
            return LoopExit::Stopped;
        }
        let Some(current) = runner.settings().await else {
            wait = TASK_BACKOFF_BASE;
            continue;
        };
        // A pass stamps its rows and records with the generations of the settings it
        // runs under: none is taken until the coordinator has applied this version's
        // mappings.
        let Some(generations) = runner.generations_for(&current) else {
            wait = WORKER_IDLE;
            continue;
        };
        let Some(permit) = runner.permit() else {
            wait = WORKER_IDLE;
            continue;
        };
        let halted = runner.halted(&current);
        let settings = &current.settings.settings;
        let pass = PassContext {
            settings,
            halted: &halted,
            generations: &generations.by_type,
        };
        wait = match backfiller.step(Some(permit), &pass).await {
            Ok(Some(report)) => {
                let now = ctx.clock.now();
                // A removal step is optional work beside the passes: it neither ends nor
                // extends the backfiller's failure streak.
                if report.did != Did::Removed {
                    ctx.health.ok(runner.task, now);
                }
                runner
                    .raise_type_errors("backfill", &report.type_errors)
                    .await;
                if report.did == Did::Removed {
                    runner.raise_removal_errors(&report.removal_errors).await;
                    runner
                        .clear_removal_notices(
                            &report.removed_from,
                            &report.removal_errors,
                            settings,
                        )
                        .await;
                }
                ctx.live(|live| live.passed(now, &report, backfiller.state()));
                match report.did {
                    Did::Idle => report.idle_until.map_or(PASS_IDLE, |until| {
                        (until - now).to_std().unwrap_or_default()
                    }),
                    _ => Duration::ZERO,
                }
            }
            Ok(None) => WORKER_IDLE,
            // The lease lapsed or moved on: the session ends as lost, and the keeper
            // keeps the token (it may still win the lease back).
            Err(_) if backfiller.take_lease_lapsed() => return LoopExit::Lost,
            Err(e) => match runner.failed(e, settings).await {
                Ok(retry) => retry,
                Err(exit) => return exit,
            },
        };
    }
}
