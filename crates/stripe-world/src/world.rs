//! The simulated Stripe state: the truth log and the event timeline.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::config::WorldConfig;
use crate::events::EventRecord;
use crate::generator::Generator;
use crate::id::AccountId;
use crate::registry::ObjectKey;
use crate::rng::{RngStreams, SimRng};
use crate::tasks::{TaskClass, TaskQueue};
use crate::time::SimTime;
use crate::truth::{Cause, Entry, Truth};
use crate::write::Step;

pub struct World {
    pub(crate) config: WorldConfig,
    pub(crate) now: SimTime,
    /// The clock's first time: `start`, or `start - history.duration`.
    pub(crate) began: SimTime,
    pub(crate) truth: Truth,
    pub(crate) events: Vec<EventRecord>,
    /// The number of the last flow run.
    pub(crate) runs: u64,
    /// The world's accounts in tie order: the platform first. Connected accounts, when
    /// they arrive, follow in connection order.
    pub(crate) scopes: Vec<AccountId>,
    pub(crate) tasks: TaskQueue,
    pub(crate) generator: Generator,
    /// Off: the generator stops and scheduled tasks freeze (spec 8.5, 11.2).
    pub(crate) activity: bool,
    /// The class of the task running now, if one is.
    pub(crate) in_task: Option<TaskClass>,
    /// Per run with queued tasks pending, its last step so far: a task continuing the run
    /// takes the steps after it when it runs (spec 8.5).
    pub(crate) continued: BTreeMap<u64, Continued>,
    /// The named random streams drawn from so far.
    pub(crate) rngs: BTreeMap<String, SimRng>,
    /// Every flow step taken so far, in order.
    pub(crate) steps: Vec<StepRecord>,
}

/// One flow step taken: which declared step of which flow it was, the outcome its events
/// fitted, its cause and the truth entries it wrote. A queued task's step names its own
/// flow (`renew_subscription`), while its cause names the run it continues.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StepRecord {
    pub scope: AccountId,
    /// The flow whose declaration the step is a step of.
    pub flow: &'static str,
    /// The declared step, from 1.
    pub step: u32,
    /// The name of the outcome its events fitted.
    pub outcome: &'static str,
    pub cause: Cause,
    /// The `seq` of the entry before the step's first; its entries are `(before_seq, last_seq]`.
    pub before_seq: u64,
    pub last_seq: u64,
}

/// A run with queued tasks pending.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Continued {
    /// The highest step number the run has used.
    pub(crate) last_step: u32,
    /// Its queued tasks not yet run.
    pub(crate) pending: u32,
}

impl World {
    /// Every flow step taken so far, in order.
    pub fn steps(&self) -> &[StepRecord] {
        &self.steps
    }

    /// A world at `config.start`. With `history`, the generator first runs from
    /// `start - history.duration` up to `start` at every rate times `history.scale`.
    pub fn new(config: WorldConfig) -> World {
        let start = config.start;
        let history = config.history.clone().filter(|h| !h.duration.is_zero());
        let began = history.as_ref().map_or(start, |h| start.minus(h.duration));
        let scopes = vec![config.platform_account.clone()];
        let mut world = World {
            now: began,
            began,
            generator: Generator::new(config.rates.clone(), &scopes),
            config,
            truth: Truth::default(),
            events: Vec::new(),
            runs: 0,
            scopes,
            tasks: TaskQueue::default(),
            activity: true,
            in_task: None,
            continued: BTreeMap::new(),
            rngs: BTreeMap::new(),
            steps: Vec::new(),
        };
        match history {
            Some(h) => {
                world.generator.set_scale(h.scale);
                world.retune();
                world.run_due(start.minus(std::time::Duration::from_millis(1)));
                world.now = start;
                world.generator.set_scale(1.0);
                world.retune();
            }
            None => world.retune(),
        }
        world
    }

    /// The simulated clock.
    pub fn now(&self) -> SimTime {
        self.now
    }

    pub fn platform(&self) -> &AccountId {
        &self.config.platform_account
    }

    /// The number of truth entries, which is also the last `seq`.
    pub fn truth_len(&self) -> u64 {
        self.truth.len()
    }

    /// Truth entries by index: `a..b` holds the entries with `seq` in `a + 1..=b`.
    pub fn entries(&self, range: Range<u64>) -> &[Entry] {
        self.truth.entries(range)
    }

    /// The key of every object ever written, deleted or not, in key order.
    pub fn keys(&self) -> impl Iterator<Item = &ObjectKey> {
        self.truth.all_keys()
    }

    /// The object's latest entry, deleted or not; `None` if it was never written.
    pub fn latest(&self, key: &ObjectKey) -> Option<&Entry> {
        self.truth.latest(key)
    }

    pub fn events(&self) -> &[EventRecord] {
        &self.events
    }

    /// The random stream called `name`, continuing where its last draw left off.
    pub(crate) fn rng(&mut self, name: &str) -> &mut SimRng {
        stream(&mut self.rngs, self.config.seed, name)
    }

    /// The scope's place in tie order.
    pub(crate) fn scope_rank(&self, scope: &AccountId) -> usize {
        self.scopes
            .iter()
            .position(|s| s == scope)
            .unwrap_or_else(|| panic!("{scope:?} is not an account of the world"))
    }

    /// Runs one flow step in `scope`: every write goes through the `Step`, and the step's
    /// rules are checked when `f` returns. `request_id` is the step's request, for a step a
    /// request caused; its events carry it.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn step<R>(
        &mut self,
        scope: &AccountId,
        cause: Cause,
        request_id: Option<&str>,
        f: impl FnOnce(&mut Step<'_>) -> R,
    ) -> R {
        self.step_of(scope, cause.flow, cause, request_id, f)
    }

    /// `step`, for a step of the flow `running` (whose streams the step's own draws use);
    /// a task's flow runs under the cause of the run it continues.
    pub(crate) fn step_of<R>(
        &mut self,
        scope: &AccountId,
        running: &'static str,
        cause: Cause,
        request_id: Option<&str>,
        f: impl FnOnce(&mut Step<'_>) -> R,
    ) -> R {
        let mut step = Step::new(self, scope.clone(), running, cause, request_id);
        let r = f(&mut step);
        step.finish();
        r
    }
}

/// The random stream called `name` among `rngs`, created from `seed` on first use. A free
/// function so that a caller can draw while it reads other parts of the world.
pub(crate) fn stream<'a>(
    rngs: &'a mut BTreeMap<String, SimRng>,
    seed: u64,
    name: &str,
) -> &'a mut SimRng {
    if !rngs.contains_key(name) {
        rngs.insert(name.to_owned(), RngStreams::new(seed).stream(name));
    }
    rngs.get_mut(name).expect("the stream was just created")
}
