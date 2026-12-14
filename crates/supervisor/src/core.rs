//! The loop of a supervisor (design section 6).
//!
//! The loop keeps each stop, time limit, restart and `stable_after` time as state with a
//! deadline. It never awaits one child or one timer in a branch, so no branch blocks the
//! others.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::mem;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use ductkit_observer::Emitter;
use rand::RngExt;
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinError, JoinSet};
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::context::Progress;
use crate::spec::{ChildDef, ChildError};
use crate::{
    Action, ChildContext, ChildFailure, ChildPath, Escalation, Lifetime, RestartLimit,
    ShutdownOrder, Stability, SupervisorConfig, SupervisorEvent,
};

/// The time between two logs while the supervisor waits for a task that does not end.
const WAIT_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// The identity of a child in one supervisor.
pub(crate) type ChildId = u64;

/// The source of the children of a dynamic supervisor: its key set (design section 5.6).
pub(crate) trait Source: Send {
    /// Completes when the set changes, or when no clone of the set is left.
    fn changed(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// False after each clone of the set is dropped. Then the set cannot change.
    fn is_open(&self) -> bool;
    /// Compares the set with the children, and starts and stops children.
    fn apply(&mut self, core: &mut Core);
    /// True if a key waits for the end of an old child with the same name.
    fn waits(&self) -> bool;
    /// Called after the end of a task. Forgets an old child that has ended, and starts a
    /// key that waited for its name. It costs little when no old child stops.
    fn on_end(&mut self, core: &mut Core);
}

/// The output of the task of a child.
type Outcome = Result<(), ChildError>;

/// The task of one start of a child.
struct Task {
    abort: AbortHandle,
    cancel: CancellationToken,
    /// The progress signal of the start.
    progress: Arc<Progress>,
}

/// The state of a child.
enum State {
    /// The task runs, and the supervisor did not cancel it.
    Running(Task),
    /// The supervisor cancelled the task. At `deadline`, it aborts the task, or (after the
    /// abort) logs again.
    Stopping {
        task: Task,
        deadline: Instant,
        aborted: bool,
    },
    /// The child waits for a restart at `at`.
    Waiting { at: Instant },
    /// A child with `Lifetime::UntilDone` returned `Ok`.
    Done,
    /// The child ended, and does not start again.
    Ended,
}

/// The part of a child in the indexes of the supervisor. The supervisor computes it again
/// after each change of the state of the child, so that a pass of the loop does not scan
/// all the children.
#[derive(Debug, Default, Clone, Copy)]
struct View {
    /// The time limit or the restart time of the child.
    timer: Option<Instant>,
    /// The `stable_after` deadline of the current start.
    stable_at: Option<Instant>,
    /// True if the child keeps the supervisor unstable.
    unstable: bool,
    /// True if the start is stable, but becomes unstable when it runs a nested supervisor.
    /// The child sets this from its task, so the supervisor checks it again when it reads
    /// the stability.
    watched: bool,
    /// True if the child is not done.
    not_done: bool,
}

/// A child and its state.
struct Child {
    def: ChildDef,
    path: ChildPath,
    /// The attempt of the current start, or of the next start while the child waits.
    attempt: u32,
    state: State,
    /// The number of the current start in the supervisor. A later start has a larger number.
    start: u64,
    /// The time of the current start.
    started: Instant,
    /// True if the current start is stable.
    stable: bool,
    /// The count and the cool-down before the start became stable, while the stability
    /// did not come from a nested supervisor. If the start then runs a nested supervisor,
    /// the supervisor sets them back at the end of the start (design section 6.2).
    undo: Option<(u32, bool)>,
    /// True from the first `RestartAfter` until a start becomes stable (design section 6.2).
    cool_down: bool,
    /// The restarts since the last stable start, for the restart limit.
    count: u32,
    /// The restarts since the last start that ran for `stable_after` with no failure, for
    /// the backoff.
    backoff: u32,
    /// The part of the child in the indexes of the supervisor.
    view: View,
}

impl Child {
    /// Makes the current start stable: the count becomes 0, and the cool-down ends.
    /// `nested` is true if a nested supervisor reported the stability. A start that is
    /// already stable gets no second event.
    fn mark_stable(&mut self, events: &Emitter<SupervisorEvent>, nested: bool) {
        if self.stable {
            if nested {
                self.undo = None;
            }
            return;
        }
        self.undo = (!nested).then_some((self.count, self.cool_down));
        self.stable = true;
        self.count = 0;
        self.cool_down = false;
        events.send(SupervisorEvent::ChildStable {
            path: self.path.clone(),
        });
    }

    /// At the end of a start: applies a report that the supervisor did not read yet, and
    /// takes back a stability that a nested supervisor did not give.
    fn settle_stability(&mut self, task: &Task, events: &Emitter<SupervisorEvent>) {
        let (reported, nested) = task.progress.state();
        if reported {
            self.mark_stable(events, nested);
        } else if nested && let Some((count, cool_down)) = self.undo.take() {
            self.stable = false;
            self.count = count;
            self.cool_down = cool_down;
        }
    }
}

/// A time far in the future: the deadline of a duration that does not fit in an `Instant`.
const FAR_FUTURE: Duration = Duration::from_secs(30 * 365 * 24 * 3600);

/// `at + duration`, or a time far in the future if the sum does not fit.
fn deadline(at: Instant, duration: Duration) -> Instant {
    at.checked_add(duration).unwrap_or_else(|| at + FAR_FUTURE)
}

/// The state of one run of a supervisor.
pub(crate) struct Core {
    path: ChildPath,
    config: SupervisorConfig,
    order: ShutdownOrder,
    events: Emitter<SupervisorEvent>,
    tracker: TaskTracker,
    join_set: JoinSet<Outcome>,
    children: BTreeMap<ChildId, Child>,
    tasks: HashMap<tokio::task::Id, ChildId>,
    /// The child of each start whose task has not ended.
    starts: HashMap<u64, ChildId>,
    /// The time limits and the restart times of the children, in order.
    timers: BTreeSet<(Instant, ChildId)>,
    /// The `stable_after` deadlines of the children, in order. An entry of a start that
    /// runs a nested supervisor is removed when the loop finds it.
    stable_ats: BTreeSet<(Instant, ChildId)>,
    /// The number of children that keep the supervisor unstable.
    unstable: usize,
    /// The stable children whose stability a nested supervisor can take back.
    watched: BTreeSet<ChildId>,
    /// The number of children that are not done.
    not_done: usize,
    next_child: ChildId,
    next_start: u64,
    /// The sender of the progress signals. Each `Progress` holds a clone.
    progress: mpsc::UnboundedSender<u64>,
    /// The numbers of the starts that reported progress.
    progress_receiver: mpsc::UnboundedReceiver<u64>,
    /// The progress signal of the context of a nested supervisor. `None` for the root.
    parent: Option<Arc<Progress>>,
    /// The `stable_after` deadline for which the loop yielded one time, so that an end at
    /// the same time wins (design section 6.2).
    stable_yield: Option<Instant>,
    /// The key set of a dynamic supervisor. `None` for a `Supervisor`.
    source: Option<Box<dyn Source>>,
}

impl Core {
    pub(crate) fn new(
        path: ChildPath,
        config: SupervisorConfig,
        order: ShutdownOrder,
        events: Emitter<SupervisorEvent>,
        tracker: TaskTracker,
        parent: Option<Arc<Progress>>,
    ) -> Core {
        let (progress, progress_receiver) = mpsc::unbounded_channel();
        Core {
            path,
            config,
            order,
            events,
            tracker,
            join_set: JoinSet::new(),
            children: BTreeMap::new(),
            tasks: HashMap::new(),
            starts: HashMap::new(),
            timers: BTreeSet::new(),
            stable_ats: BTreeSet::new(),
            unstable: 0,
            watched: BTreeSet::new(),
            not_done: 0,
            next_child: 0,
            next_start: 0,
            progress,
            progress_receiver,
            parent,
            stable_yield: None,
            source: None,
        }
    }

    /// Makes the children follow a key set.
    pub(crate) fn set_source(&mut self, source: Box<dyn Source>) {
        self.source = Some(source);
    }

    /// Adds a child that does not run yet.
    pub(crate) fn add(&mut self, def: ChildDef) -> ChildId {
        let path = self.path.join(&def.name);
        let id = self.next_child;
        self.next_child += 1;
        self.children.insert(
            id,
            Child {
                def,
                path,
                attempt: 0,
                state: State::Ended,
                start: 0,
                started: Instant::now(),
                stable: false,
                undo: None,
                cool_down: false,
                count: 0,
                backoff: 0,
                view: View::default(),
            },
        );
        self.refresh(id);
        id
    }

    /// Computes the view of the child again, and updates the indexes.
    fn refresh(&mut self, id: ChildId) {
        let view = self.view_of(id);
        let child = self.children.get_mut(&id).expect("a known child");
        let old = mem::replace(&mut child.view, view);
        self.unindex(id, old);
        self.index(id, view);
    }

    /// The view of the child from its current state.
    fn view_of(&self, id: ChildId) -> View {
        let child = &self.children[&id];
        // The same rule as the stability of design section 6.2: each child that runs has a
        // stable start, and no child waits for a restart. A child that is done, a child in a
        // cool-down, and a child that stops do not count. For a start that runs a nested
        // supervisor, only the stability that the nested supervisor reported counts.
        let (unstable, watched) = match &child.state {
            State::Running(_) if child.cool_down => (false, false),
            State::Running(_) if !child.stable => (true, false),
            State::Running(_) if child.undo.is_none() => (false, false),
            State::Running(task) if task.progress.is_nested() => (true, false),
            State::Running(_) => (false, true),
            State::Waiting { .. } => (!child.cool_down, false),
            State::Stopping { .. } | State::Done | State::Ended => (false, false),
        };
        let timer = match child.state {
            State::Stopping { deadline, .. } => Some(deadline),
            State::Waiting { at } => Some(at),
            _ => None,
        };
        View {
            timer,
            stable_at: self.stable_deadline(id, child),
            unstable,
            watched,
            not_done: !matches!(child.state, State::Done),
        }
    }

    /// Adds a view to the indexes.
    fn index(&mut self, id: ChildId, view: View) {
        if let Some(at) = view.timer {
            self.timers.insert((at, id));
        }
        if let Some(at) = view.stable_at {
            self.stable_ats.insert((at, id));
        }
        if view.watched {
            self.watched.insert(id);
        }
        self.unstable += usize::from(view.unstable);
        self.not_done += usize::from(view.not_done);
    }

    /// Removes a view from the indexes.
    fn unindex(&mut self, id: ChildId, view: View) {
        if let Some(at) = view.timer {
            self.timers.remove(&(at, id));
        }
        if let Some(at) = view.stable_at {
            self.stable_ats.remove(&(at, id));
        }
        if view.watched {
            self.watched.remove(&id);
        }
        self.unstable -= usize::from(view.unstable);
        self.not_done -= usize::from(view.not_done);
    }

    /// Stops the child of a removed key (design section 5.6). Returns true if its task still
    /// runs: then its end comes later, with one end event. A restart that waits is dropped,
    /// with `ChildStopped`.
    pub(crate) fn stop(&mut self, id: ChildId) -> bool {
        let child = self.children.get_mut(&id).expect("a known child");
        match child.state {
            State::Running(_) => {
                self.cancel(id);
                true
            }
            State::Stopping { .. } => true,
            State::Waiting { .. } => {
                child.state = State::Ended;
                self.events.send(SupervisorEvent::ChildStopped {
                    path: child.path.clone(),
                });
                self.refresh(id);
                false
            }
            State::Done | State::Ended => false,
        }
    }

    /// True if the task of the child has ended, and the child does not start again.
    pub(crate) fn has_ended(&self, id: ChildId) -> bool {
        matches!(self.children[&id].state, State::Done | State::Ended)
    }

    /// Forgets a child whose task has ended.
    pub(crate) fn remove(&mut self, id: ChildId) {
        debug_assert!(self.has_ended(id));
        let child = self.children.remove(&id).expect("a known child");
        self.unindex(id, child.view);
    }

    /// Tells the key set, if the supervisor has one, that a task has ended.
    fn source_on_end(&mut self) {
        if let Some(mut source) = self.source.take() {
            source.on_end(self);
            self.source = Some(source);
        }
    }

    /// Applies the key set to the children, if the supervisor has one.
    fn sync_source(&mut self) {
        if let Some(mut source) = self.source.take() {
            source.apply(self);
            self.source = Some(source);
        }
    }

    /// Starts each child, and watches them until a cancel or an escalation (section 6.1).
    pub(crate) async fn run(&mut self, cancel: CancellationToken) -> Result<(), Escalation> {
        let ids: Vec<ChildId> = self.children.keys().copied().collect();
        for id in ids {
            self.start(id);
        }
        // The first read of the key set.
        self.sync_source();
        let escalation = loop {
            if self.config.exit_when_done && self.all_done() {
                return Ok(());
            }
            // A cancel that is already set wins before a check of the stability.
            if cancel.is_cancelled() {
                break None;
            }
            // Each pass of the loop follows a step that can change the state of a child.
            self.check_stable();
            let deadline = self.next_deadline();
            let stable_at = self.next_stable_deadline();
            let has_tasks = !self.join_set.is_empty();
            let watching = self.source.as_ref().is_some_and(|source| source.is_open());
            let source = &mut self.source;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break None,
                Some(end) = self.join_set.join_next_with_id(), if has_tasks => {
                    if let Some(escalation) = self.on_end(end, false) {
                        break Some(escalation);
                    }
                    // The end of an old child can let a new child of the same name start.
                    self.source_on_end();
                }
                _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.on_timer();
                }
                () = async {
                    match source {
                        Some(source) => source.changed().await,
                        None => std::future::pending().await,
                    }
                }, if watching => self.sync_source(),
                Some(start) = self.progress_receiver.recv() => self.on_progress(start),
                _ = sleep_until(stable_at.unwrap_or_else(Instant::now)), if stable_at.is_some() => {
                    let at = stable_at.expect("the branch is on only with a deadline");
                    if self.stable_yield == Some(at) {
                        self.on_stable_deadline();
                    } else {
                        // The end of a start can be ready at the same time, in a task that
                        // did not run yet. One yield lets it run, and then the end wins.
                        self.stable_yield = Some(at);
                        tokio::task::yield_now().await;
                    }
                }
            }
        };
        self.shutdown().await;
        match escalation {
            None => Ok(()),
            Some(escalation) => {
                self.events.send(SupervisorEvent::Escalated {
                    supervisor: self.path.clone(),
                    path: escalation.path.clone(),
                    failure: escalation.failure.summary(),
                });
                Err(escalation)
            }
        }
    }

    /// True if each child is done.
    fn all_done(&self) -> bool {
        self.not_done == 0
    }

    /// The limit that counts the restarts of the child: its own, or the limit of the
    /// supervisor.
    fn limit_of(&self, id: ChildId) -> RestartLimit {
        self.children[&id]
            .def
            .restart_limit
            .unwrap_or(self.config.restart_limit)
    }

    /// True if the supervisor is stable (design section 6.2): each child that runs has a
    /// stable start, and no child waits for a restart. A child that is done, a child in a
    /// cool-down, and a child that stops (a removed key) do not count.
    ///
    /// For a dynamic supervisor: a rejected key has no child here, so it does not count. A
    /// discarded key leaves `children` or stops. A new key adds a child with no stable start.
    /// A key that waits for the end of an old child with the same name keeps it unstable.
    ///
    /// The indexes hold the rule (`View`). Only the watched children need a check here: a
    /// child can start a nested supervisor at any time. Each check either finds the
    /// supervisor stable, or makes a watched child unstable. So the checks cost little.
    fn is_stable(&mut self) -> bool {
        let waits = self.source.as_ref().is_some_and(|source| source.waits());
        if waits || self.unstable > 0 {
            return false;
        }
        let nested: Vec<ChildId> = self
            .watched
            .iter()
            .copied()
            .filter(|id| {
                matches!(&self.children[id].state, State::Running(task) if task.progress.is_nested())
            })
            .collect();
        if nested.is_empty() {
            return true;
        }
        for id in nested {
            self.refresh(id);
        }
        false
    }

    /// Tells the context of a nested supervisor when the supervisor becomes stable. The
    /// parent takes only the first report of a start.
    fn check_stable(&mut self) {
        if let Some(parent) = self.parent.clone()
            && !parent.state().0
            && self.is_stable()
        {
            parent.report_nested();
        }
    }

    /// Handles a progress signal: makes the start stable if it still runs, the supervisor
    /// did not cancel it, and the report is one that the supervisor accepts. The signal of
    /// an old start has no effect.
    fn on_progress(&mut self, start: u64) {
        let Some(&id) = self.starts.get(&start) else {
            return;
        };
        let child = self.children.get_mut(&id).expect("a known child");
        if child.start == start
            && let State::Running(task) = &child.state
            && let (true, nested) = task.progress.state()
        {
            child.mark_stable(&self.events, nested);
        }
        self.refresh(id);
    }

    /// The earliest `stable_after` deadline of a start that can become stable by its run
    /// time: `Stability::AfterRun`, not stable yet, not cancelled, and with no nested
    /// supervisor.
    ///
    /// The child sets the nested supervisor from its task. So an entry of the index can be
    /// old: this function removes it.
    fn next_stable_deadline(&mut self) -> Option<Instant> {
        while let Some(&(at, id)) = self.stable_ats.first() {
            if self.stable_deadline(id, &self.children[&id]).is_some() {
                return Some(at);
            }
            self.refresh(id);
        }
        None
    }

    /// The `stable_after` deadline of the current start of the child, if it has one.
    fn stable_deadline(&self, id: ChildId, child: &Child) -> Option<Instant> {
        match &child.state {
            State::Running(task)
                if !child.stable
                    && child.def.stability == Stability::AfterRun
                    && !task.progress.is_nested() =>
            {
                Some(deadline(child.started, self.limit_of(id).stable_after))
            }
            _ => None,
        }
    }

    /// Makes each start whose `stable_after` deadline has come stable. A start whose task
    /// has ended is not stable: its end wins (design section 6.2).
    fn on_stable_deadline(&mut self) {
        let now = Instant::now();
        let mut due: Vec<ChildId> = self
            .stable_ats
            .iter()
            .take_while(|(at, _)| *at <= now)
            .map(|(_, id)| *id)
            .filter(|id| {
                let child = &self.children[id];
                let ended =
                    matches!(&child.state, State::Running(task) if task.abort.is_finished());
                !ended && self.stable_deadline(*id, child).is_some_and(|at| at <= now)
            })
            .collect();
        // The events come in the order of the children.
        due.sort_unstable();
        for id in due {
            let child = self.children.get_mut(&id).expect("a known child");
            child.mark_stable(&self.events, false);
            self.refresh(id);
        }
    }

    /// Starts a new task for the child.
    pub(crate) fn start(&mut self, id: ChildId) {
        let start = self.next_start;
        self.next_start += 1;
        let child = self.children.get_mut(&id).expect("a known child");
        let cancel = CancellationToken::new();
        let progress = Arc::new(Progress::new(start, self.progress.clone()));
        let ctx = ChildContext {
            cancel: cancel.clone(),
            path: child.path.clone(),
            attempt: child.attempt,
            tracker: self.tracker.clone(),
            progress: progress.clone(),
        };
        let function = child.def.start.clone();
        // The event comes before the spawn. On a multi-thread runtime, the task can run at
        // once, and a nested supervisor in it sends `ChildStarted` for its own children.
        self.events.send(SupervisorEvent::ChildStarted {
            path: child.path.clone(),
            attempt: child.attempt,
        });
        // The task calls the function, so a panic in the function is a panic of the task.
        let future = self
            .tracker
            .track_future(async move { function(ctx).await });
        #[expect(
            clippy::disallowed_methods,
            reason = "the supervisor starts each child"
        )]
        let abort = self.join_set.spawn(future);
        self.tasks.insert(abort.id(), id);
        self.starts.insert(start, id);
        child.start = start;
        child.started = Instant::now();
        child.stable = false;
        child.undo = None;
        child.state = State::Running(Task {
            abort,
            cancel,
            progress,
        });
        self.refresh(id);
    }

    /// The earliest time limit or restart time.
    fn next_deadline(&self) -> Option<Instant> {
        self.timers.first().map(|(at, _)| *at)
    }

    /// Handles the time limits and the restarts whose time has come.
    fn on_timer(&mut self) {
        let now = Instant::now();
        let mut due: Vec<ChildId> = self
            .timers
            .iter()
            .take_while(|(at, _)| *at <= now)
            .map(|(_, id)| *id)
            .collect();
        // The events and the restarts come in the order of the children.
        due.sort_unstable();
        let mut restarts = Vec::new();
        for id in due {
            let child = self.children.get_mut(&id).expect("a known child");
            match &mut child.state {
                State::Stopping {
                    task,
                    deadline,
                    aborted,
                } if *deadline <= now => {
                    if *aborted {
                        tracing::error!(path = %child.path, "the supervisor still waits for the aborted task of the child");
                    } else {
                        task.abort.abort();
                        *aborted = true;
                        let after = child.def.shutdown_timeout;
                        tracing::error!(path = %child.path, ?after, "the child did not stop in its time limit, so the supervisor aborted it");
                        self.events.send(SupervisorEvent::ChildAborted {
                            path: child.path.clone(),
                            after,
                        });
                    }
                    *deadline = now + WAIT_LOG_INTERVAL;
                    self.refresh(id);
                }
                State::Waiting { at } if *at <= now => restarts.push(id),
                _ => {}
            }
        }
        for id in restarts {
            self.start(id);
        }
    }

    /// Handles the end of a task. Returns the escalation, if the failure escalates.
    fn on_end(
        &mut self,
        end: Result<(tokio::task::Id, Outcome), JoinError>,
        shutting_down: bool,
    ) -> Option<Escalation> {
        let (task, outcome) = match end {
            Ok((task, outcome)) => (task, Ok(outcome)),
            Err(error) => (error.id(), Err(error)),
        };
        let id = self.tasks.remove(&task)?;
        self.starts.remove(&self.children[&id].start);
        let escalation = self.end(id, outcome, shutting_down);
        self.refresh(id);
        escalation
    }

    /// Handles the end of the task of the child.
    fn end(
        &mut self,
        id: ChildId,
        outcome: Result<Outcome, JoinError>,
        shutting_down: bool,
    ) -> Option<Escalation> {
        let stable_after = self.limit_of(id).stable_after;
        let child = self.children.get_mut(&id).expect("a known child");
        match mem::replace(&mut child.state, State::Ended) {
            State::Stopping { aborted: true, .. } => None,
            State::Stopping { .. } => {
                // The supervisor cancelled the child: the rule of the shutdown.
                match failure_of(outcome) {
                    None => self.events.send(SupervisorEvent::ChildStopped {
                        path: child.path.clone(),
                    }),
                    Some(failure) => {
                        tracing::warn!(path = %child.path, %failure, "the child failed after its cancel");
                        self.events.send(SupervisorEvent::ChildFailed {
                            path: child.path.clone(),
                            failure: failure.summary(),
                            action: None,
                        });
                    }
                }
                None
            }
            State::Running(task) => {
                // A start that reported progress before its end is stable before the end
                // (design section 6.2). This also applies to a start that ends on its own
                // during the shutdown, before its cancel.
                child.settle_stability(&task, &self.events);
                let failure = match failure_of(outcome) {
                    None if child.def.lifetime == Lifetime::UntilDone => {
                        // A done child leaves the count of its limit.
                        child.count = 0;
                        child.cool_down = false;
                        child.state = State::Done;
                        self.events.send(SupervisorEvent::ChildDone {
                            path: child.path.clone(),
                        });
                        return None;
                    }
                    None => ChildFailure::ExitedEarly,
                    Some(failure) => failure,
                };
                // A run of `stable_after` with no failure sets the backoff back. The end wins
                // when it comes at the deadline (design section 6.2).
                if child.started.elapsed() > stable_after {
                    child.backoff = 0;
                }
                if shutting_down {
                    tracing::warn!(path = %child.path, %failure, "the child failed during the shutdown");
                    self.events.send(SupervisorEvent::ChildFailed {
                        path: child.path.clone(),
                        failure: failure.summary(),
                        action: None,
                    });
                    return None;
                }
                self.on_failure(id, failure)
            }
            other => {
                child.state = other;
                None
            }
        }
    }

    /// Applies the rule and the restart limit to a failure (sections 5.4 and 6.2).
    fn on_failure(&mut self, id: ChildId, failure: ChildFailure) -> Option<Escalation> {
        let within_limit = self.within_limit(id);
        let limit = self.limit_of(id).max_restarts;
        let child = self.children.get_mut(&id).expect("a known child");
        let action = child.def.action(&failure);
        self.events.send(SupervisorEvent::ChildFailed {
            path: child.path.clone(),
            failure: failure.summary(),
            action: Some(action),
        });
        match action {
            Action::Restart if within_limit => {
                child.count += 1;
                let delay = backoff(&self.config, child.backoff);
                child.backoff = child.backoff.saturating_add(1);
                self.schedule(id, delay);
                None
            }
            Action::Restart => {
                let too_many = ChildFailure::TooManyRestarts {
                    restarts: limit,
                    last: Box::new(failure),
                };
                let mut action = child.def.action(&too_many);
                if action == Action::Restart {
                    tracing::warn!(path = %child.path, "the rule gave Restart for TooManyRestarts, so the supervisor escalates");
                    action = Action::Escalate;
                }
                self.events.send(SupervisorEvent::ChildFailed {
                    path: child.path.clone(),
                    failure: too_many.summary(),
                    action: Some(action),
                });
                match action {
                    Action::RestartAfter(delay) => {
                        self.cool_down(id, delay);
                        None
                    }
                    _ => Some(Escalation::of(&child.path, too_many)),
                }
            }
            Action::RestartAfter(delay) => {
                self.cool_down(id, delay);
                None
            }
            Action::Escalate => Some(Escalation::of(&child.path, failure)),
        }
    }

    /// A restart after `delay`, at least `backoff.initial`, that the limit does not count.
    /// The child is in a cool-down until a start becomes stable.
    fn cool_down(&mut self, id: ChildId, delay: Duration) {
        let delay = delay.max(self.config.backoff.initial);
        let child = self.children.get_mut(&id).expect("a known child");
        child.count = 0;
        child.cool_down = true;
        // A cool-down is a restart for the backoff (design section 6.2).
        child.backoff = child.backoff.saturating_add(1);
        self.schedule(id, delay);
    }

    /// Makes the child wait for a restart after `delay`.
    fn schedule(&mut self, id: ChildId, delay: Duration) {
        let child = self.children.get_mut(&id).expect("a known child");
        child.attempt += 1;
        child.state = State::Waiting {
            at: deadline(Instant::now(), delay),
        };
        self.events.send(SupervisorEvent::ChildRestarting {
            path: child.path.clone(),
            attempt: child.attempt,
            delay,
        });
    }

    /// True if the limit of the child allows one more restart. A child with its own limit,
    /// or in a cool-down, counts alone. The shared limit counts the sum of the other
    /// children (design section 6.2).
    fn within_limit(&self, id: ChildId) -> bool {
        let child = &self.children[&id];
        let max = self.limit_of(id).max_restarts;
        if child.def.restart_limit.is_some() || child.cool_down {
            return child.count < max;
        }
        let shared: u32 = self
            .children
            .values()
            .filter(|child| child.def.restart_limit.is_none() && !child.cool_down)
            .map(|child| child.count)
            .sum();
        shared < max
    }

    /// Stops the children in the shutdown order (section 6.4).
    async fn shutdown(&mut self) {
        let mut stopped = Vec::new();
        for (id, child) in &mut self.children {
            if matches!(child.state, State::Waiting { .. }) {
                child.state = State::Ended;
                self.events.send(SupervisorEvent::ChildStopped {
                    path: child.path.clone(),
                });
                stopped.push(*id);
            }
        }
        for id in stopped {
            self.refresh(id);
        }
        for group in self.groups() {
            for &id in &group {
                self.cancel(id);
            }
            // A child of the group that has ended does not run again during the shutdown,
            // so one pass over the group is enough.
            for &id in &group {
                while self.is_active(id) {
                    self.wait_step().await;
                }
            }
        }
        while !self.join_set.is_empty() {
            self.wait_step().await;
        }
    }

    /// The groups of the running children, in the order in which they stop.
    fn groups(&self) -> Vec<Vec<ChildId>> {
        let running = self
            .children
            .iter()
            .filter(|(_, child)| matches!(child.state, State::Running(_)));
        match self.order {
            ShutdownOrder::Reverse => {
                let mut running: Vec<_> = running.map(|(id, child)| (child.start, *id)).collect();
                running.sort_unstable_by(|a, b| b.cmp(a));
                running.into_iter().map(|(_, id)| vec![id]).collect()
            }
            ShutdownOrder::Parallel => vec![running.map(|(id, _)| *id).collect()],
            ShutdownOrder::Stages => {
                let mut stages: BTreeMap<u32, Vec<ChildId>> = BTreeMap::new();
                for (id, child) in running {
                    stages.entry(child.def.stop_stage).or_default().push(*id);
                }
                stages.into_values().collect()
            }
        }
    }

    /// True if the task of the child runs.
    fn is_active(&self, id: ChildId) -> bool {
        matches!(
            self.children[&id].state,
            State::Running(_) | State::Stopping { .. }
        )
    }

    /// Cancels the child if it still runs, and starts its time limit. A child of a later
    /// group can end on its own while an earlier group stops. Then it has nothing to cancel.
    fn cancel(&mut self, id: ChildId) {
        let child = self.children.get_mut(&id).expect("a known child");
        match mem::replace(&mut child.state, State::Ended) {
            State::Running(task) => {
                task.cancel.cancel();
                child.state = State::Stopping {
                    task,
                    deadline: deadline(Instant::now(), child.def.shutdown_timeout),
                    aborted: false,
                };
            }
            other => child.state = other,
        }
        self.refresh(id);
    }

    /// Waits for the next end of a task or the next time limit, during the shutdown.
    async fn wait_step(&mut self) {
        let deadline = self.next_deadline();
        let has_tasks = !self.join_set.is_empty();
        tokio::select! {
            biased;
            Some(end) = self.join_set.join_next_with_id(), if has_tasks => {
                self.on_end(end, true);
            }
            _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                self.on_timer();
            }
        }
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        if !self.join_set.is_empty() {
            tracing::error!(
                path = %self.path,
                children = self.join_set.len(),
                "the run future of the supervisor was dropped before it completed, so its children are aborted"
            );
        }
    }
}

/// The failure of an end, or `None` for `Ok(())`.
fn failure_of(outcome: Result<Outcome, JoinError>) -> Option<ChildFailure> {
    match outcome {
        Ok(Ok(())) => None,
        Ok(Err((severity, error))) => Some(ChildFailure::Error { severity, error }),
        Err(error) if error.is_panic() => Some(ChildFailure::Panicked {
            message: panic_message(error.into_panic()),
        }),
        // The supervisor aborts a task only when it stops the child, and then it does not
        // call this function. So this end comes only when the runtime shuts down.
        Err(_) => Some(ChildFailure::Panicked {
            message: "the task was cancelled by the shutdown of the Tokio runtime".to_string(),
        }),
    }
}

/// The text of a panic payload, if it is a string.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        text.to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        String::new()
    }
}

/// The delay before restart `n`: a random time between half of
/// `min(max, initial * 2^n)` and that value.
fn backoff(config: &SupervisorConfig, n: u32) -> Duration {
    let factor = 1u32.checked_shl(n.min(31)).unwrap_or(u32::MAX);
    let full = config
        .backoff
        .initial
        .saturating_mul(factor)
        .min(config.backoff.max);
    let full = u64::try_from(full.as_nanos()).unwrap_or(u64::MAX);
    Duration::from_nanos(rand::rng().random_range(full / 2..=full))
}

/// Closes the tracker of the tree and waits until each task of the tree has ended
/// (section 6.5). Logs an error every 10 seconds while it waits.
pub(crate) async fn wait_for_tree(tracker: &TaskTracker) {
    tracker.close();
    let wait = tracker.wait();
    tokio::pin!(wait);
    loop {
        tokio::select! {
            biased;
            _ = &mut wait => return,
            _ = sleep(WAIT_LOG_INTERVAL) => {
                tracing::error!(tasks = tracker.len(), "the root supervisor still waits for tasks of the tree");
            }
        }
    }
}
