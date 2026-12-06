//! The simulated Stripe state: the truth log and the event timeline.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::config::WorldConfig;
use crate::events::EventRecord;
use crate::id::AccountId;
use crate::rng::{RngStreams, SimRng};
use crate::time::SimTime;
use crate::truth::{Cause, Entry, Truth};
use crate::write::Step;

pub struct World {
    pub(crate) config: WorldConfig,
    pub(crate) now: SimTime,
    pub(crate) truth: Truth,
    pub(crate) events: Vec<EventRecord>,
    /// The number of the last flow run.
    pub(crate) runs: u64,
    /// The named random streams drawn from so far.
    rngs: BTreeMap<&'static str, SimRng>,
}

impl World {
    pub fn new(config: WorldConfig) -> World {
        World {
            now: config.start,
            config,
            truth: Truth::default(),
            events: Vec::new(),
            runs: 0,
            rngs: BTreeMap::new(),
        }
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

    pub fn events(&self) -> &[EventRecord] {
        &self.events
    }

    /// The random stream called `name`, continuing where its last draw left off.
    pub(crate) fn rng(&mut self, name: &'static str) -> &mut SimRng {
        let seed = self.config.seed;
        self.rngs
            .entry(name)
            .or_insert_with(|| RngStreams::new(seed).stream(name))
    }

    /// Runs one flow step in `scope`: every write goes through the `Step`, and the step's
    /// rules are checked when `f` returns.
    pub(crate) fn step<R>(
        &mut self,
        scope: &AccountId,
        cause: Cause,
        f: impl FnOnce(&mut Step<'_>) -> R,
    ) -> R {
        let mut step = Step::new(self, scope.clone(), cause);
        let r = f(&mut step);
        step.finish();
        r
    }
}
