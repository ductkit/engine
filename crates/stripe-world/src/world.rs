//! The simulated Stripe state: the truth log and the event timeline.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::config::WorldConfig;
use crate::events::EventRecord;
use crate::flows::{Flow, FlowError};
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
    /// The world's accounts in tie order: the platform first, then every account that
    /// ever connected, in connection order. A disconnected account keeps its place.
    pub(crate) scopes: Vec<AccountId>,
    /// Per scope in `scopes`, whether it is connected; the platform always is.
    pub(crate) connected: Vec<bool>,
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

    /// A world at `config.start`. The `accounts.initial` accounts connect first, at the
    /// clock's first time, in order. With `history`, the generator then runs from
    /// `start - history.duration` up to `start` at every rate times `history.scale`.
    pub fn new(config: WorldConfig) -> World {
        let start = config.start;
        let history = config.history.clone().filter(|h| !h.duration.is_zero());
        let began = history.as_ref().map_or(start, |h| start.minus(h.duration));
        let scopes = vec![config.accounts.platform_account.clone()];
        let mut world = World {
            now: began,
            began,
            generator: Generator::new(config.rates.clone(), &config.accounts, &scopes),
            config,
            truth: Truth::default(),
            events: Vec::new(),
            runs: 0,
            scopes,
            connected: vec![true],
            tasks: TaskQueue::default(),
            activity: true,
            in_task: None,
            continued: BTreeMap::new(),
            rngs: BTreeMap::new(),
            steps: Vec::new(),
        };
        if let Some(h) = &history {
            world.generator.set_scale(h.scale);
        }
        for _ in 0..world.config.accounts.initial {
            world.connect_account();
        }
        world.retune();
        if history.is_some() {
            world.run_due(start.minus(std::time::Duration::from_millis(1)));
            world.now = start;
            world.generator.set_scale(1.0);
            world.retune();
        }
        world
    }

    /// Connects a new account now (the flow `connect_account`, in the platform's scope):
    /// its account object is written in the platform's scope, `account.application.authorized`
    /// is emitted in its own, and its generator starts drawing from now at the world's rates.
    /// Its ID is new: never one an account of the world has or had.
    pub fn connect_account(&mut self) -> AccountId {
        let platform = self.platform().clone();
        let run = self
            .run(&platform, Flow::ConnectAccount)
            .expect("the platform can always connect an account");
        let id = &run.created[0].id;
        AccountId::parse(id).expect("an account's ID is an account ID")
    }

    /// Disconnects the connected account `id` now (the flow `disconnect_account`): its
    /// account object is deleted, `account.application.deauthorized` is emitted in its scope,
    /// and its generator and queued tasks are dropped. Its objects stay. Refused, before any
    /// write, for the platform, an unknown account and one already disconnected.
    pub fn disconnect_account(&mut self, id: &AccountId) -> Result<(), FlowError> {
        let platform = self.platform().clone();
        self.run(&platform, Flow::DisconnectAccount { id: id.clone() })
            .map(|_| ())
    }

    /// Every account of the world in tie order, the platform first, each with whether it
    /// is connected.
    pub fn scopes(&self) -> Vec<(AccountId, bool)> {
        self.scopes
            .iter()
            .cloned()
            .zip(self.connected.iter().copied())
            .collect()
    }

    /// Whether `scope` is a connected account of the world or the platform.
    pub fn is_connected(&self, scope: &AccountId) -> bool {
        self.scopes
            .iter()
            .position(|s| s == scope)
            .is_some_and(|rank| self.connected[rank])
    }

    /// Adds a connected scope last in tie order; its generator lanes draw from now.
    pub(crate) fn add_scope(&mut self, id: AccountId) {
        self.scopes.push(id.clone());
        self.connected.push(true);
        self.generator.add_scope(&id);
        self.retune();
    }

    /// Closes the scope of rank `rank`: its generator lanes and queued tasks are dropped.
    pub(crate) fn drop_scope(&mut self, rank: usize) {
        self.connected[rank] = false;
        self.disarm_scope(rank);
        for run in self.tasks.drop_scope(rank) {
            let c = self
                .continued
                .get_mut(&run)
                .expect("a queued task's run is continued");
            c.pending -= 1;
            if c.pending == 0 {
                self.continued.remove(&run);
            }
        }
    }

    /// The simulated clock.
    pub fn now(&self) -> SimTime {
        self.now
    }

    pub fn platform(&self) -> &AccountId {
        &self.config.accounts.platform_account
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
