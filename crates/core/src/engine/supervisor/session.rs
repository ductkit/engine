//! The coordinator: one session per holding of the lease, from the fence to the end.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::{JoinError, JoinSet};

use self::commands::Answer;
use super::loops::{LoopExit, Runner, backfill_loop, poll_loop, work_loop};
use super::{
    Context, Failed, Generations, Message, Raise, SHUTDOWN_GRACE, TASK_BACKOFF_BASE,
    TASK_BACKOFF_MAX, add, kind_name, lease_gone, sleep_until, step_failed,
};
use crate::engine::account::{AccountError, resolve_platform_account};
use crate::engine::control::STANDBY;
use crate::engine::health::TaskName;
use crate::engine::lease_keeper::{LeaseStatus, Permit};
use crate::engine::settings_gate::AppliedSettings;
use crate::engine::{CALL_TIMEOUT, bounded};
use crate::error::{ErrorClass, PortError, PortErrorKind};
use crate::ids::{AccountId, EntityType, FencingToken, Generation};
use crate::mapping::Mapping;
use crate::ports::config::ConfigProvider;
use crate::ports::observer::EventKind;
use crate::ports::stripe::EventStream;
use crate::settings::{SettingsVersion, Thresholds};
use crate::state::generations::{AppliedMapping, GenerationStore, reconcile};
use crate::state::pipeline::{ErrorScope, PipelineState, PipelineStore, RunState};
use crate::time::{Clock, Timestamp};

mod commands;

/// How a session ended.
pub(super) enum End {
    Shutdown,
    /// The lease no longer gives the session's token a permit.
    Lost,
    /// A fenced call: a newer token has written.
    Fenced,
}

/// Owns the pipeline state and decides what runs.
pub(super) struct Coordinator {
    ctx: Arc<Context>,
    messages: mpsc::UnboundedReceiver<Message>,
    /// Each loop gets a clone and takes its permit from it before every step.
    lease: watch::Receiver<LeaseStatus>,
    applied: watch::Receiver<Option<Arc<AppliedSettings>>>,
    /// The halted types, for the worker.
    halted: watch::Sender<BTreeSet<EntityType>>,
    /// The generations of the settings version mappings were last applied for.
    generations: watch::Sender<Option<Generations>>,
    /// `PipelineStarted` was sent.
    started: bool,
    /// Command answers not yet sent, oldest first.
    answers: Vec<Answer>,
    /// An error was cleared through control: the types are checked again, so a
    /// `settings/{type}` or `target/{type}` record whose problem is still there comes
    /// back.
    recheck_types: bool,
    /// A loop of the current session was aborted when its stop's grace ran out, so a
    /// target write of its unit may still be in flight.
    aborted: bool,
}

/// One holding of the lease, from the fence to the end.
struct Session {
    token: FencingToken,
    /// The fence writes went through.
    fenced: bool,
    records: Records,
    /// The settings version the type checks last ran for.
    types_checked: Option<SettingsVersion>,
    /// The settings version `apply_mappings` last ran for.
    mappings_applied: Option<SettingsVersion>,
    platform: Option<AccountId>,
    loops: Option<Loops>,
    /// A failed start step is retried at this time.
    retry_at: Option<Timestamp>,
    /// Whether the pipeline ran at the last pass, for the session streak.
    was_running: Option<bool>,
}

/// The pipeline state as one session knows it.
struct Records {
    token: FencingToken,
    state: Option<PipelineState>,
    /// The state was read from the store, so changes to it are saved. Until then a
    /// raise is kept in memory only, so it cannot overwrite what is stored; it is
    /// merged into the state once that is read.
    loaded: bool,
    /// A change not yet saved.
    unsaved: bool,
}

/// The session's running loops.
struct Loops {
    set: JoinSet<LoopExit>,
    names: HashMap<tokio::task::Id, TaskName>,
    stop: watch::Sender<bool>,
    /// Set once they are told to stop: when the stop's grace runs out.
    grace_ends: Option<Timestamp>,
}

impl Coordinator {
    pub(super) fn new(
        ctx: Arc<Context>,
        messages: mpsc::UnboundedReceiver<Message>,
        lease: watch::Receiver<LeaseStatus>,
    ) -> Self {
        Self {
            applied: ctx.gate.applied(),
            ctx,
            messages,
            lease,
            halted: watch::channel(BTreeSet::new()).0,
            generations: watch::channel(None).0,
            started: false,
            answers: Vec::new(),
            recheck_types: false,
            aborted: false,
        }
    }

    /// One session under `permit`: start-up, then the loops while the pipeline runs.
    /// Returns once the lease is gone, a step is fenced, or `shutdown` resolves, with
    /// the loops stopped and, unless it was a shutdown, `LeaseLost` sent.
    pub(super) async fn session<F: Future<Output = ()>>(
        &mut self,
        permit: Permit,
        lease: &mut watch::Receiver<LeaseStatus>,
        mut shutdown: Pin<&mut F>,
    ) -> End {
        self.aborted = false;
        // A streak never spans the time without a session.
        self.ctx.health.end_streak(TaskName::Session);
        let mut session = Session {
            token: permit.token,
            fenced: false,
            records: Records {
                token: permit.token,
                state: None,
                loaded: false,
                unsaved: false,
            },
            types_checked: None,
            mappings_applied: None,
            platform: None,
            loops: None,
            retry_at: None,
            was_running: None,
        };
        self.ctx.live(|live| {
            live.token = Some(permit.token);
            live.state = None;
        });
        let clock = self.ctx.clock.clone();
        let end = tokio::select! {
            biased;
            _ = &mut shutdown => End::Shutdown,
            _ = lease_gone(lease, &*clock, permit.token) => End::Lost,
            end = self.drive(&mut session) => end,
        };
        // Whatever the end, the loops stop before the caller goes on.
        let _ = self.stop_loops(&mut session).await;
        self.answer().await;
        self.ctx.live(|live| {
            live.token = None;
            live.state = None;
        });
        // `LeaseLost` answers the `LeaseAcquired` sent once the fence went through.
        if session.fenced && !matches!(end, End::Shutdown) {
            self.ctx.observers.notice(EventKind::LeaseLost).await;
        }
        end
    }

    /// The session's own loop: runs pending start steps, then waits for a message, a
    /// loop's end, a settings change or a retry.
    async fn drive(&mut self, session: &mut Session) -> End {
        loop {
            if let Some(end) = self.advance(session).await {
                return end;
            }
            // After `advance`, so a pause has stopped the loops and a resume has
            // started them before the reply.
            self.answer().await;
            let clock = self.ctx.clock.clone();
            let retry_at = session.retry_at;
            tokio::select! {
                Some(message) = self.messages.recv() => {
                    // An operator's resume or clear tries a waiting start step now.
                    if message.wakes() {
                        session.retry_at = None;
                    }
                    if let Some(end) = self.handle(&mut session.records, message).await {
                        return end;
                    }
                }
                Some(joined) = join_next(&mut session.loops) => {
                    if let Some(end) = self.joined(session, joined).await {
                        return end;
                    }
                }
                // `advance` checks the types again for the new version.
                Ok(()) = self.applied.changed() => {}
                _ = sleep_until_some(&*clock, retry_at) => session.retry_at = None,
            }
        }
    }

    /// The settings in force: read through the gate if none were ever applied.
    async fn applied_now(&mut self) -> Option<Arc<AppliedSettings>> {
        if self.applied.borrow().is_none() {
            // A failure is the gate's to report (under `Settings`).
            let _ = self.ctx.gate.current().await;
        }
        self.applied.borrow_and_update().clone()
    }

    fn thresholds(&self) -> Thresholds {
        self.applied
            .borrow()
            .as_ref()
            .map(|a| a.settings.settings.thresholds.clone())
            .unwrap_or_default()
    }

    /// Runs the start steps (`start`), then stops the loops if the pipeline no longer
    /// runs, whatever the steps did: a halt takes effect even while a start step waits
    /// to be retried or keeps failing.
    async fn advance(&mut self, session: &mut Session) -> Option<End> {
        // When the pipeline stops or starts running (a pause or halt taking effect, a
        // resume or a cleared halt), the session streak ends: steps that run only while
        // running, such as the account read, must not carry a streak across the time
        // they did not run. A step failing all the while the pipeline runs still
        // reaches the threshold.
        let running = self.running(session);
        if session
            .was_running
            .replace(running)
            .is_some_and(|was| was != running)
        {
            self.ctx.health.end_streak(TaskName::Session);
        }
        if let Some(end) = self.start(session).await {
            return Some(end);
        }
        if session.loops.is_some() && !self.running(session) {
            return self.stop_loops(session).await;
        }
        None
    }

    /// Runs the start steps not yet done (fence, state, types, mappings, and the account
    /// before the loops first start), then starts the loops if the pipeline runs. Stops at
    /// the first failed step, which is retried at `retry_at`.
    async fn start(&mut self, session: &mut Session) -> Option<End> {
        if session.retry_at.is_some() {
            return None;
        }
        let Some(applied) = self.applied_now().await else {
            session.retry_at = Some(add(self.ctx.clock.now(), TASK_BACKOFF_BASE));
            return None;
        };
        if let Err(end) = self.fence(session).await {
            return end;
        }
        if let Err(end) = self.load(session).await {
            return end;
        }
        if let Err(end) = self.save_unsaved(session).await {
            return end;
        }
        if std::mem::take(&mut self.recheck_types) {
            // A type whose error the check no longer finds is applied too.
            session.types_checked = None;
            session.mappings_applied = None;
        }
        if session.types_checked.as_ref() != Some(&applied.settings.version)
            && let Err(end) = self.check_types(session, &applied).await
        {
            return end;
        }
        if session.mappings_applied.as_ref() != Some(&applied.settings.version)
            && let Err(end) = self.apply_mappings(session, &applied).await
        {
            return end;
        }
        if self.running(session) && session.loops.is_none() {
            if let Err(end) = self.resolve_account(session, &applied).await {
                return end;
            }
            self.start_loops(session);
        }
        None
    }

    /// Whether the pipeline runs under the session's state (saved or not) and the
    /// settings in force.
    fn running(&self, session: &Session) -> bool {
        let halt_on_type = self.thresholds().halt_pipeline_on_type_error;
        session
            .records
            .state
            .as_ref()
            .is_some_and(|s| s.run_state(halt_on_type) == RunState::Running)
    }

    /// Step 1 (D2): an empty fenced write to the datastore and the notification store,
    /// so the previous holder's token is refused from now on. Then the notices.
    async fn fence(&mut self, session: &mut Session) -> Result<(), Option<End>> {
        if session.fenced {
            return Ok(());
        }
        let ctx = self.ctx.clone();
        let token = session.token;
        let fence = async {
            let clock = &*ctx.clock;
            bounded(
                clock,
                CALL_TIMEOUT,
                "fence write",
                ctx.store.write(token, &[]),
            )
            .await?;
            bounded(clock, CALL_TIMEOUT, "fence ack", ctx.source.ack(token, &[])).await
        };
        if let Err(e) = fence.await {
            return Err(self.start_failed(session, e, None).await);
        }
        session.fenced = true;
        ctx.health.ok(TaskName::Session, ctx.clock.now());
        ctx.observers
            .notice(EventKind::LeaseAcquired { token })
            .await;
        if !self.started {
            self.started = true;
            ctx.observers.notice(EventKind::PipelineStarted).await;
        }
        Ok(())
    }

    /// A change whose save failed is saved again before anything else.
    async fn save_unsaved(&mut self, session: &mut Session) -> Result<(), Option<End>> {
        if !(session.records.unsaved && session.records.loaded) {
            return Ok(());
        }
        match self.save(&mut session.records).await {
            Ok(()) => {
                self.ctx.health.ok(TaskName::Session, self.ctx.clock.now());
                Ok(())
            }
            Err(e) => Err(self.start_failed(session, e, None).await),
        }
    }

    async fn load(&mut self, session: &mut Session) -> Result<(), Option<End>> {
        if session.records.loaded {
            return Ok(());
        }
        let ctx = self.ctx.clone();
        let store = PipelineStore { store: &*ctx.store };
        match bounded(
            &*ctx.clock,
            CALL_TIMEOUT,
            "pipeline state read",
            store.load(),
        )
        .await
        {
            Ok(mut state) => {
                let records = &mut session.records;
                // Raised in memory before the state could be read.
                if let Some(early) = records.state.take() {
                    for (id, record) in early.errors {
                        state.errors.entry(id).or_insert(record);
                    }
                    records.unsaved = true;
                }
                records.state = Some(state);
                records.loaded = true;
                ctx.health.ok(TaskName::Session, ctx.clock.now());
                self.publish(records);
                Ok(())
            }
            Err(e) => Err(self.start_failed(session, e, None).await),
        }
    }

    /// Step 5: a `Type` error per type the settings cannot serve (`settings/{type}`)
    /// and per table the target reports problems with (`target/{type}`). An error of
    /// either kind is cleared once this version is clean for its type (D7), after the
    /// pass its clearing calls for is demanded (D14).
    async fn check_types(
        &mut self,
        session: &mut Session,
        applied: &AppliedSettings,
    ) -> Result<(), Option<End>> {
        let settings = &applied.settings.settings;
        let mut raises: Vec<Raise> = applied
            .type_problems
            .iter()
            .map(|(kind, problems)| Raise {
                id: format!("settings/{}", kind.as_str()),
                scope: ErrorScope::Type(*kind),
                kind: "mapping".into(),
                message: format!(
                    "the {} mapping has {} problem(s)",
                    kind.as_str(),
                    problems.len()
                ),
            })
            .collect();

        let checked: Vec<(EntityType, &Mapping)> = settings
            .mappings
            .iter()
            .filter(|(kind, _)| !applied.type_problems.contains_key(kind))
            .map(|(kind, mapping)| (*kind, mapping))
            .collect();
        let mappings: Vec<Mapping> = checked.iter().map(|(_, m)| (*m).clone()).collect();
        let ctx = self.ctx.clone();
        let validated = bounded(
            &*ctx.clock,
            CALL_TIMEOUT,
            "target validate",
            ctx.target.validate(&mappings),
        )
        .await
        .and_then(|reports| {
            if reports.len() == mappings.len() {
                Ok(reports)
            } else {
                Err(PortError::new(
                    PortErrorKind::Invalid,
                    format!(
                        "the target gave {} reports for {} mappings",
                        reports.len(),
                        mappings.len()
                    ),
                ))
            }
        });
        let reports = match validated {
            Ok(reports) => reports,
            Err(e) => {
                // The settings' own findings do not wait for the target: raised now,
                // those not raised yet.
                let errors = session.records.state.as_ref().map(|s| &s.errors);
                raises.retain(|r| errors.is_none_or(|errors| !errors.contains_key(&r.id)));
                if let Some(end) = self
                    .apply_changes(&mut session.records, raises, Vec::new())
                    .await
                {
                    return Err(Some(end));
                }
                return Err(self.start_failed(session, e, None).await);
            }
        };
        ctx.health.ok(TaskName::Session, ctx.clock.now());

        let mut clean = BTreeSet::new();
        for ((kind, _), report) in checked.iter().zip(&reports) {
            if report.problems.is_empty() {
                clean.insert(*kind);
            } else {
                raises.push(Raise {
                    id: format!("target/{}", kind.as_str()),
                    scope: ErrorScope::Type(*kind),
                    kind: "table".into(),
                    message: format!(
                        "table {} has {} problem(s)",
                        report.table,
                        report.problems.len()
                    ),
                });
            }
        }
        let clears: Vec<String> = session
            .records
            .state
            .iter()
            .flat_map(|state| state.errors.values())
            .filter(|record| {
                let ErrorScope::Type(kind) = record.scope else {
                    return false;
                };
                match record.component.as_str() {
                    "settings" => !applied.type_problems.contains_key(&kind),
                    "target" => clean.contains(&kind) || !settings.mappings.contains_key(&kind),
                    _ => false,
                }
            })
            .map(|record| record.id.clone())
            .collect();
        // D14: the passes the cleared records call for are demanded first, saved before
        // the pipeline state that no longer has them. A failed save fails the check,
        // which is run again.
        let errors = session.records.state.as_ref().map(|s| &s.errors);
        let cleared = clears.iter().filter_map(|id| errors?.get(id));
        let backfills = self.backfills_on_clearing(cleared);
        if !backfills.is_empty()
            && let Err(e) = self.demand_backfills(session.token, &backfills).await
        {
            return Err(self.start_failed(session, e, None).await);
        }
        session.types_checked = Some(applied.settings.version.clone());
        match self
            .apply_changes(&mut session.records, raises, clears)
            .await
        {
            None => Ok(()),
            end => Err(end),
        }
    }

    /// After the type checks: reconciles every type's applied mapping with the mapping
    /// in force, saves the changes in one fenced write and publishes the generations
    /// for this version. A type with a `settings/{type}` or `target/{type}` error keeps
    /// what is stored.
    async fn apply_mappings(
        &mut self,
        session: &mut Session,
        applied: &AppliedSettings,
    ) -> Result<(), Option<End>> {
        let ctx = self.ctx.clone();
        let store = GenerationStore { store: &*ctx.store };
        let read = bounded(
            &*ctx.clock,
            CALL_TIMEOUT,
            "applied mappings read",
            store.load(),
        )
        .await;
        let mut stored = match read {
            Ok(stored) => stored,
            Err(e) => return Err(self.start_failed(session, e, None).await),
        };
        let errors = session.records.state.as_ref().map(|s| &s.errors);
        let has_type_error = |kind: EntityType| {
            errors.is_some_and(|errors| {
                errors.values().any(|record| {
                    record.scope == ErrorScope::Type(kind)
                        && matches!(record.component.as_str(), "settings" | "target")
                })
            })
        };
        let mappings = &applied.settings.settings.mappings;
        let changes: Vec<(EntityType, AppliedMapping)> = EntityType::all()
            .iter()
            .filter_map(|kind| {
                let old = stored.get(kind);
                let current = if has_type_error(*kind) {
                    old.filter(|a| !a.removed).map(|a| &a.mapping)
                } else {
                    mappings.get(kind)
                };
                reconcile(old, current).map(|new| (*kind, new))
            })
            .collect();
        if !changes.is_empty() {
            let save = store.save(session.token, &changes);
            let saved = bounded(&*ctx.clock, CALL_TIMEOUT, "applied mappings write", save).await;
            if let Err(e) = saved {
                return Err(self.start_failed(session, e, None).await);
            }
            stored.extend(changes);
        }
        ctx.health.ok(TaskName::Session, ctx.clock.now());
        let by_type: BTreeMap<EntityType, Generation> = stored
            .into_iter()
            .filter(|(_, a)| !a.removed)
            .map(|(kind, a)| (kind, a.generation))
            .collect();
        ctx.live(|live| live.generations = by_type.clone());
        let version = applied.settings.version.clone();
        self.generations.send_replace(Some(Generations {
            version: version.clone(),
            by_type,
        }));
        session.mappings_applied = Some(version);
        Ok(())
    }

    /// Step 3, before the loops first start in this session (rule 2).
    async fn resolve_account(
        &mut self,
        session: &mut Session,
        applied: &AppliedSettings,
    ) -> Result<(), Option<End>> {
        if session.platform.is_some() {
            return Ok(());
        }
        let ctx = self.ctx.clone();
        let expected = applied.settings.settings.stripe.expected_account.as_ref();
        let resolved = resolve_platform_account(
            &*ctx.stripe,
            &*ctx.store,
            &*ctx.clock,
            expected,
            session.token,
        )
        .await;
        let error = match resolved {
            Ok(platform) => {
                session.platform = Some(platform);
                ctx.health.ok(TaskName::Session, ctx.clock.now());
                return Ok(());
            }
            Err(error) => error,
        };
        if error.halts() {
            let kind = match &error {
                AccountError::Mismatch { .. } => "mismatch",
                AccountError::Unknown => "unknown",
                AccountError::Changed { .. } => "changed",
                AccountError::Stripe(e) | AccountError::Store(e) => kind_name(e.kind),
            };
            let raise = Raise {
                id: format!("account/{kind}"),
                scope: ErrorScope::Pipeline,
                kind: kind.into(),
                message: error.to_string(),
            };
            return Err(self
                .apply_changes(&mut session.records, vec![raise], Vec::new())
                .await);
        }
        match error {
            // Not halting: a transient error, a fenced store write, or a body that is
            // not an account (`Other`, which the next try may fix).
            AccountError::Stripe(e) | AccountError::Store(e) => {
                Err(self.start_failed(session, e, Some(false)).await)
            }
            other => Err(self
                .start_failed(
                    session,
                    PortError::new(PortErrorKind::Other, other.to_string()),
                    Some(false),
                )
                .await),
        }
    }

    /// A failed start step, under `TaskName::Session` (`session/{kind}`). `permanent`
    /// overrides the error's class.
    async fn start_failed(
        &mut self,
        session: &mut Session,
        error: PortError,
        permanent: Option<bool>,
    ) -> Option<End> {
        if error.kind == PortErrorKind::Fenced {
            return Some(End::Fenced);
        }
        let permanent = permanent.unwrap_or(error.class() == ErrorClass::Permanent);
        let halt_after = self.thresholds().halt_failing_task_after;
        let kind = kind_name(error.kind);
        let ctx = self.ctx.clone();
        let wait =
            match step_failed(&ctx, TaskName::Session, &error, kind, permanent, halt_after).await {
                Failed::Retry(wait) => wait,
                Failed::Halt(raise) => {
                    let records = &mut session.records;
                    if let Some(end) = self.apply_changes(records, vec![raise], Vec::new()).await {
                        return Some(end);
                    }
                    // Halted: what failed is tried again only rarely.
                    TASK_BACKOFF_MAX
                }
            };
        session.retry_at = Some(add(ctx.clock.now(), wait));
        None
    }

    /// Raises and clears records: changes the state, saves it with the session's
    /// token, then sends `ErrorRaised` for each new record, `ErrorCleared` for each
    /// cleared one, and `Halted` when the run state became `Halted`. The loops are
    /// stopped by the next `advance` if the pipeline no longer runs.
    async fn apply_changes(
        &mut self,
        records: &mut Records,
        raises: Vec<Raise>,
        clears: Vec<String>,
    ) -> Option<End> {
        if raises.is_empty() && clears.is_empty() {
            return None;
        }
        let halt_on_type = self.thresholds().halt_pipeline_on_type_error;
        let now = self.ctx.clock.now();
        let state = records.state.get_or_insert_with(PipelineState::default);
        let before = state.run_state(halt_on_type);
        let raised: Vec<Raise> = raises
            .into_iter()
            .filter(|r| state.raise(&r.id, r.scope, r.component(), &r.kind, &r.message, now))
            .collect();
        let cleared: Vec<String> = clears
            .iter()
            .flat_map(|id| state.clear(Some(id)))
            .map(|record| record.id)
            .collect();
        let halted_by = (before != RunState::Halted
            && state.run_state(halt_on_type) == RunState::Halted)
            .then(|| {
                raised.iter().find(|r| match r.scope {
                    ErrorScope::Pipeline => true,
                    ErrorScope::Type(_) => halt_on_type,
                    ErrorScope::Notice => false,
                })
            })
            .flatten()
            .map(|r| r.id.clone());
        records.unsaved = true;
        self.publish(records);
        if records.loaded {
            match self.save(records).await {
                Ok(()) => {}
                Err(e) if e.kind == PortErrorKind::Fenced => return Some(End::Fenced),
                // Kept in memory; `advance` saves it again first.
                Err(_) => {}
            }
        }
        let observers = &self.ctx.observers;
        for r in raised {
            observers
                .notice(EventKind::ErrorRaised {
                    error_id: r.id.clone(),
                    component: r.component().to_owned(),
                    message: r.message,
                })
                .await;
        }
        for error_id in cleared {
            observers.notice(EventKind::ErrorCleared { error_id }).await;
        }
        if let Some(error_id) = halted_by {
            observers.notice(EventKind::Halted { error_id }).await;
        }
        None
    }

    async fn save(&self, records: &mut Records) -> Result<(), PortError> {
        let Some(state) = &records.state else {
            return Ok(());
        };
        let store = PipelineStore {
            store: &*self.ctx.store,
        };
        let save = store.save(records.token, state);
        bounded(&*self.ctx.clock, CALL_TIMEOUT, "pipeline state write", save).await?;
        records.unsaved = false;
        Ok(())
    }

    /// Hands the state to the worker (its halted types) and to the status snapshot.
    fn publish(&self, records: &Records) {
        if let Some(state) = &records.state {
            self.halted.send_replace(state.halted_types());
            self.ctx.live(|live| live.state = Some(state.clone()));
        }
    }

    async fn handle(&mut self, records: &mut Records, message: Message) -> Option<End> {
        match message {
            Message::Raise { raise, done } => {
                let end = self.apply_changes(records, vec![raise], Vec::new()).await;
                let _ = done.send(());
                end
            }
            Message::ClearNotices {
                prefixes,
                keep,
                done,
            } => {
                let clears: Vec<String> = records
                    .state
                    .iter()
                    .flat_map(|state| state.errors.values())
                    .filter(|record| record.scope == ErrorScope::Notice)
                    .filter(|record| prefixes.iter().any(|p| record.id.starts_with(p.as_str())))
                    .filter(|record| !keep.contains(&record.id))
                    .map(|record| record.id.clone())
                    .collect();
                let end = self.apply_changes(records, Vec::new(), clears).await;
                let _ = done.send(());
                end
            }
            Message::Control(request) => self.command(records, request).await,
        }
    }

    /// Sends the queued command answers: each one's notices, then its reply.
    async fn answer(&mut self) {
        while !self.answers.is_empty() {
            let Answer {
                reply,
                result,
                notices,
            } = self.answers.remove(0);
            for kind in notices {
                self.ctx.observers.notice(kind).await;
            }
            let _ = reply.send(result);
        }
    }

    /// Whether a loop of the last session was aborted rather than let finish.
    pub(super) fn aborted(&self) -> bool {
        self.aborted
    }

    /// Answers messages while there is no session; never returns. A command that
    /// needs the lease is refused; a raise or clear left over from an ended session is
    /// dropped.
    pub(super) async fn standby(&mut self) {
        while let Some(message) = self.messages.recv().await {
            match message {
                Message::Raise { done, .. } | Message::ClearNotices { done, .. } => {
                    let _ = done.send(());
                }
                Message::Control(request) => {
                    let _ = request.reply.send(Err(STANDBY.into()));
                }
            }
        }
        // The context holds a sender, so the channel never closes.
        std::future::pending::<()>().await;
    }

    /// A loop's task ended by itself, or panicked: a panic is a failed step with the
    /// message "panicked", and the loop is started again after the backoff.
    async fn joined(
        &mut self,
        session: &mut Session,
        joined: Result<(tokio::task::Id, LoopExit), JoinError>,
    ) -> Option<End> {
        let loops = session.loops.as_mut()?;
        let (id, exit) = match joined {
            Ok((id, exit)) => (id, Ok(exit)),
            Err(e) => (e.id(), Err(e)),
        };
        let task = loops.names.remove(&id)?;
        match exit {
            Ok(LoopExit::Fenced) => {
                self.ctx.health.set_running(task, false);
                Some(End::Fenced)
            }
            Ok(LoopExit::Lost) => {
                self.ctx.health.set_running(task, false);
                Some(End::Lost)
            }
            Ok(LoopExit::Stopped) => {
                self.ctx.health.set_running(task, false);
                None
            }
            Err(e) if e.is_panic() => {
                let error = PortError::new(PortErrorKind::Other, "panicked");
                let halt_after = self.thresholds().halt_failing_task_after;
                let ctx = self.ctx.clone();
                match step_failed(&ctx, task, &error, "panicked", false, halt_after).await {
                    Failed::Retry(wait) => {
                        self.spawn_loop(session, task, wait);
                        None
                    }
                    Failed::Halt(raise) => {
                        ctx.health.set_running(task, false);
                        self.apply_changes(&mut session.records, vec![raise], Vec::new())
                            .await
                    }
                }
            }
            Err(_) => {
                self.ctx.health.set_running(task, false);
                None
            }
        }
    }

    fn start_loops(&mut self, session: &mut Session) {
        session.loops = Some(Loops {
            set: JoinSet::new(),
            names: HashMap::new(),
            stop: watch::channel(false).0,
            grace_ends: None,
        });
        let tasks = [
            TaskName::PollerV1,
            TaskName::PollerV2,
            TaskName::Worker,
            TaskName::Backfiller,
        ];
        for task in tasks {
            // A streak never spans the time the loops did not run.
            self.ctx.health.end_streak(task);
            self.spawn_loop(session, task, Duration::ZERO);
        }
    }

    /// Starts `task`'s loop, its first step after `delay`.
    fn spawn_loop(&self, session: &mut Session, task: TaskName, delay: Duration) {
        let (Some(loops), Some(platform)) = (session.loops.as_mut(), session.platform.clone())
        else {
            return;
        };
        let runner = Runner::new(
            self.ctx.clone(),
            task,
            session.token,
            self.lease.clone(),
            loops.stop.subscribe(),
            self.halted.subscribe(),
            self.generations.subscribe(),
        );
        let handle = match task {
            TaskName::PollerV1 => {
                loops
                    .set
                    .spawn(poll_loop(runner, EventStream::V1, platform, delay))
            }
            TaskName::PollerV2 => {
                loops
                    .set
                    .spawn(poll_loop(runner, EventStream::V2, platform, delay))
            }
            TaskName::Backfiller => loops.set.spawn(backfill_loop(runner, platform, delay)),
            _ => loops.set.spawn(work_loop(runner, platform, delay)),
        };
        loops.names.insert(handle.id(), task);
        self.ctx.health.set_running(task, true);
    }

    /// Signals the loops to stop and waits for them, answering messages meanwhile; a
    /// unit under way may finish until `SHUTDOWN_GRACE` after the first signal, then its
    /// task is aborted. The loops stay in the session until they have all ended, so a
    /// stop cut short (the session ended meanwhile) goes on under the same grace.
    async fn stop_loops(&mut self, session: &mut Session) -> Option<End> {
        let Session {
            loops: slot,
            records,
            ..
        } = session;
        let loops = slot.as_mut()?;
        let clock = self.ctx.clock.clone();
        let grace_ends = *loops
            .grace_ends
            .get_or_insert_with(|| add(clock.now(), SHUTDOWN_GRACE));
        loops.stop.send_replace(true);
        let mut end = None;
        loop {
            tokio::select! {
                joined = loops.set.join_next() => match joined {
                    None => break,
                    Some(Ok(LoopExit::Fenced)) => {
                        end.get_or_insert(End::Fenced);
                    }
                    Some(Ok(LoopExit::Lost)) => {
                        end.get_or_insert(End::Lost);
                    }
                    // A loop that panics while stopping is not started again.
                    Some(_) => {}
                },
                Some(message) = self.messages.recv() => {
                    if let Some(e) = self.handle(records, message).await {
                        end.get_or_insert(e);
                    }
                }
                _ = sleep_until(&*clock, grace_ends) => {
                    self.aborted = true;
                    loops.set.abort_all();
                    while loops.set.join_next().await.is_some() {}
                    break;
                }
            }
        }
        for task in loops.names.values() {
            self.ctx.health.set_running(*task, false);
        }
        *slot = None;
        end
    }
}

async fn join_next(
    loops: &mut Option<Loops>,
) -> Option<Result<(tokio::task::Id, LoopExit), JoinError>> {
    match loops {
        Some(loops) if !loops.set.is_empty() => loops.set.join_next_with_id().await,
        _ => std::future::pending().await,
    }
}

async fn sleep_until_some(clock: &dyn Clock, at: Option<Timestamp>) {
    match at {
        Some(at) => sleep_until(clock, at).await,
        None => std::future::pending().await,
    }
}
