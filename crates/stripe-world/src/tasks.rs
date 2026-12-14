//! The one task queue and the clock that runs it (spec 8.5, 11).
//!
//! All follow-on work is a timed task in one queue; the generator's next draw per flow sits
//! beside it. `advance_to` runs both in time order, one at a time, in a loop.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fmt;

use crate::flows::{Continues, Flow, FlowError};
use crate::id::AccountId;
use crate::time::SimTime;
use crate::world::{Continued, World};

/// How a queued task behaves while the world's activity is off (spec 8.5).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TaskClass {
    /// Completes a step already announced, changes only objects of that step and queues
    /// nothing. Runs while activity is off.
    FillIn,
    /// Starts new activity. Frozen while activity is off.
    Scheduled,
}

/// Why the clock did not move.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClockError {
    InThePast {
        now: SimTime,
        target: SimTime,
    },
    /// The target is later than the clock's limit, `World::time_limit`.
    TooFar {
        now: SimTime,
        target: SimTime,
    },
}

/// How far past the configured start the clock may go: 1,000 years.
pub(crate) const TIME_SPAN: std::time::Duration =
    std::time::Duration::from_secs(1_000 * 365 * 86_400);

impl fmt::Display for ClockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClockError::InThePast { now, target } => write!(
                f,
                "cannot move the clock into the past: it is {}, the target is {} ms since the epoch",
                now.rfc3339_millis(),
                target.0
            ),
            ClockError::TooFar { now, target } => write!(
                f,
                "cannot move the clock that far: it is {}, the target is {} ms since the epoch, \
                 more than 1,000 years after the start",
                now.rfc3339_millis(),
                target.0
            ),
        }
    }
}

impl std::error::Error for ClockError {}

/// A place in time order. At one instant, scopes go in their order (the platform, then
/// connected accounts in connection order); within a scope, queued tasks go in queue order,
/// then generator draws in the order of the generator's table.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) struct Slot {
    pub(crate) at: SimTime,
    /// The scope's place in `World::scopes`.
    pub(crate) scope: usize,
    pub(crate) kind: SlotKind,
    /// A task's place in queue order, or a draw's flow in the generator's table.
    pub(crate) n: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum SlotKind {
    Task,
    Draw,
}

/// A queued flow: it runs in `scope` at `slot.at`, continuing the cause it names.
struct Task {
    slot: Slot,
    scope: AccountId,
    flow: Flow,
    continues: Continues,
}

impl PartialEq for Task {
    fn eq(&self, other: &Task) -> bool {
        self.slot == other.slot
    }
}

impl Eq for Task {}

impl PartialOrd for Task {
    fn partial_cmp(&self, other: &Task) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Task {
    fn cmp(&self, other: &Task) -> Ordering {
        self.slot.cmp(&other.slot)
    }
}

/// The one queue, kept as one heap per class so that the scheduled tasks can freeze while
/// fill-ins run. Both share the queue order.
#[derive(Default)]
pub(crate) struct TaskQueue {
    fill_in: BinaryHeap<Reverse<Task>>,
    scheduled: BinaryHeap<Reverse<Task>>,
    /// The number of tasks queued so far.
    queued: u64,
}

impl TaskQueue {
    fn push(
        &mut self,
        at: SimTime,
        scope: (usize, AccountId),
        class: TaskClass,
        flow: Flow,
        continues: Continues,
    ) {
        self.queued += 1;
        let task = Task {
            slot: Slot {
                at,
                scope: scope.0,
                kind: SlotKind::Task,
                n: self.queued,
            },
            scope: scope.1,
            flow,
            continues,
        };
        self.heap(class).push(Reverse(task));
    }

    /// The number of tasks queued and not yet run.
    #[cfg_attr(not(feature = "testing"), allow(dead_code))]
    pub(crate) fn len(&self) -> usize {
        self.fill_in.len() + self.scheduled.len()
    }

    /// Every queued task, in due order: when, its class, its flow.
    #[cfg_attr(not(feature = "testing"), allow(dead_code))]
    pub(crate) fn pending(&self) -> Vec<(SimTime, TaskClass, Flow)> {
        let mut all: Vec<(Slot, TaskClass, Flow)> = [
            (&self.fill_in, TaskClass::FillIn),
            (&self.scheduled, TaskClass::Scheduled),
        ]
        .into_iter()
        .flat_map(|(heap, class)| {
            heap.iter()
                .map(move |Reverse(t)| (t.slot, class, t.flow.clone()))
        })
        .collect();
        all.sort_by_key(|(slot, ..)| *slot);
        all.into_iter()
            .map(|(slot, class, flow)| (slot.at, class, flow))
            .collect()
    }

    /// Drops every queued task of the scope of rank `scope`; the run each continued, one
    /// entry per task.
    pub(crate) fn drop_scope(&mut self, scope: usize) -> Vec<u64> {
        let mut dropped = Vec::new();
        for heap in [&mut self.fill_in, &mut self.scheduled] {
            let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(heap)
                .into_vec()
                .into_iter()
                .partition(|Reverse(t)| t.slot.scope == scope);
            *heap = BinaryHeap::from(kept);
            dropped.extend(gone.into_iter().map(|Reverse(t)| t.continues.run));
        }
        dropped
    }

    fn heap(&mut self, class: TaskClass) -> &mut BinaryHeap<Reverse<Task>> {
        match class {
            TaskClass::FillIn => &mut self.fill_in,
            TaskClass::Scheduled => &mut self.scheduled,
        }
    }

    fn head(&self, class: TaskClass) -> Option<Slot> {
        let heap = match class {
            TaskClass::FillIn => &self.fill_in,
            TaskClass::Scheduled => &self.scheduled,
        };
        heap.peek().map(|Reverse(t)| t.slot)
    }
}

/// What runs next.
#[derive(Clone, Copy)]
enum Next {
    Task(TaskClass),
    Draw,
}

impl World {
    /// Queues `flow` in `scope` at `at` (see `Step::queue`). In debug and test builds,
    /// panics inside a `FillIn` task: a fill-in queues nothing.
    pub(crate) fn queue_task(
        &mut self,
        at: SimTime,
        scope: &AccountId,
        class: TaskClass,
        flow: Flow,
        continues: Continues,
    ) {
        if cfg!(debug_assertions) && self.in_task == Some(TaskClass::FillIn) {
            panic!("a FillIn task queued {flow:?}: fill-in tasks must queue nothing (spec 8.5)");
        }
        let run = self.continued.entry(continues.run).or_insert(Continued {
            last_step: continues.step,
            pending: 0,
        });
        run.last_step = run.last_step.max(continues.step);
        run.pending += 1;
        let rank = self.scope_rank(scope);
        self.tasks
            .push(at, (rank, scope.clone()), class, flow, continues);
    }

    /// Moves the clock to `t`, running every runnable task and generator draw due by then in
    /// time order, each at its due time.
    pub fn advance_to(&mut self, t: SimTime) -> Result<(), ClockError> {
        if t < self.now {
            return Err(ClockError::InThePast {
                now: self.now,
                target: t,
            });
        }
        if t > self.time_limit() {
            return Err(ClockError::TooFar {
                now: self.now,
                target: t,
            });
        }
        self.run_due(t);
        self.now = t;
        Ok(())
    }

    /// The latest time the clock may reach: 1,000 years after the configured start.
    pub fn time_limit(&self) -> SimTime {
        self.config.start.plus(TIME_SPAN)
    }

    /// The due time of the earliest runnable task or generator draw: while activity is off,
    /// only fill-in tasks are runnable.
    pub fn next_due(&self) -> Option<SimTime> {
        self.next().map(|(slot, _)| slot.at)
    }

    /// Off: the generator stops and scheduled tasks freeze; fill-in tasks still run. On:
    /// the generator draws again from now, and scheduled tasks that fell due meanwhile run
    /// at once, at the current time, in due order.
    pub fn set_activity(&mut self, on: bool) {
        if on == self.activity {
            return;
        }
        self.activity = on;
        if on {
            self.arm_generator();
            self.run_due(self.now);
        } else {
            self.disarm_generator();
        }
    }

    pub fn activity(&self) -> bool {
        self.activity
    }

    /// The `at` of the newest truth entry; the clock's first time if there is none.
    pub fn last_change_at(&self) -> SimTime {
        self.truth.last().map_or(self.began, |e| e.at)
    }

    /// Runs every runnable task and draw due at or before `t`, one at a time in time
    /// order, each at its due time or at the current time if that is later. Work they queue
    /// joins the queue; this is a loop, never recursion.
    pub(crate) fn run_due(&mut self, t: SimTime) {
        while let Some((slot, next)) = self.next()
            && slot.at <= t
        {
            self.now = self.now.max(slot.at);
            match next {
                Next::Task(class) => self.run_task(class),
                Next::Draw => self.run_draw(),
            }
        }
    }

    /// The earliest runnable slot and what it holds.
    fn next(&self) -> Option<(Slot, Next)> {
        let active = |slot: Option<Slot>| slot.filter(|_| self.activity);
        [
            (
                self.tasks.head(TaskClass::FillIn),
                Next::Task(TaskClass::FillIn),
            ),
            (
                active(self.tasks.head(TaskClass::Scheduled)),
                Next::Task(TaskClass::Scheduled),
            ),
            (active(self.generator.head()), Next::Draw),
        ]
        .into_iter()
        .filter_map(|(slot, next)| Some((slot?, next)))
        .min_by_key(|&(slot, _)| slot)
    }

    /// Runs the head task of `class` as the next steps of the run it continues, after the
    /// run's last step so far. A task whose object is gone (`Deleted`) or no longer in the
    /// state the task needs (`Stale`) fails before writing and is dropped; any other failure
    /// is a bug, and panics naming the flow and the error.
    fn run_task(&mut self, class: TaskClass) {
        let Reverse(task) = self.tasks.heap(class).pop().expect("a task is due");
        let name = task.flow.name();
        let run = task.continues.run;
        let continues = Continues {
            step: self.continued[&run].last_step,
            ..task.continues
        };
        self.in_task = Some(class);
        let result = self.run_as(&task.scope, task.flow, Some(continues));
        self.in_task = None;
        let pending = self
            .continued
            .get_mut(&run)
            .expect("the run has this task pending");
        pending.pending -= 1;
        if pending.pending == 0 {
            self.continued.remove(&run);
        }
        match result {
            Ok(_) | Err(FlowError::Deleted(_) | FlowError::Stale(_)) => {}
            Err(e) => panic!(
                "the queued {name} task (continuing {} run {run}) failed: {e}",
                continues.flow
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use std::time::Duration;

    use super::*;
    use crate::config::{AccountsConfig, Rates, WorldConfig};
    use crate::truth::{Cause, Origin};

    fn world() -> World {
        World::new(WorldConfig {
            seed: 7,
            start: SimTime(1_767_225_600_000),
            silent_changes: true,
            accounts: AccountsConfig {
                platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
                ..AccountsConfig::default()
            },
            nested_list_page_size: 10,
            rates: Rates::default(),
            history: None,
        })
    }

    /// A step's two continuations, queued in the reverse of their time order: each gets
    /// its own step, in the order they run.
    #[test]
    fn continuations_are_numbered_in_the_order_they_run() {
        let mut w = world();
        let scope = w.platform().clone();
        let cause = Cause {
            flow: "test",
            run: 3,
            step: 4,
            origin: Origin::Request,
        };
        let product = |name: &str| Flow::CreateProduct { name: name.into() };
        w.step(&scope, cause, None, |s| {
            s.queue(Duration::from_secs(2), TaskClass::FillIn, product("b"));
            s.queue(Duration::from_secs(1), TaskClass::Scheduled, product("a"));
        });
        assert_eq!(w.continued[&3].pending, 2);
        w.advance_to(w.now().plus(Duration::from_secs(5))).unwrap();
        let steps: Vec<(u64, u32)> = w
            .entries(0..w.truth_len())
            .iter()
            .map(|e| (e.cause.run, e.cause.step))
            .collect();
        assert_eq!(steps, [(3, 5), (3, 6)]);
        // Nothing is kept for a run once its tasks have run.
        assert!(w.continued.is_empty());
    }
}
