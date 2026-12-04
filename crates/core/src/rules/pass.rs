//! When a type needs a pass (a full listing into the target, then a settling of the rows
//! it did not touch), and why.

use std::time::Duration;

use chrono::TimeDelta;
use serde::{Deserialize, Serialize};

use crate::ids::{EntityType, Generation};
use crate::time::Timestamp;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassReason {
    Generation,
    Gap,
    Silence,
    Backfill,
    Sweep,
}

impl PassReason {
    /// `Sweep` sends sweep events; every other reason sends backfill events.
    pub fn is_sweep(self) -> bool {
        self == PassReason::Sweep
    }
}

/// The last completed pass that covered a type. Stored at `keys::pass_done(scope, kind)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PassDone {
    pub generation: Generation,
    pub reason: PassReason,
    pub started_at: Timestamp,
    pub completed_at: Timestamp,
    pub rows: u64,
    pub leftovers: u64,
    /// The pass handed a parent to the worker without its child list written, so it
    /// settled no child type's leftovers: child rows whose entity is gone were kept.
    #[serde(default)]
    pub children_unseen: bool,
}

/// One covered type as the rule sees it.
pub struct Covered<'a> {
    pub kind: EntityType,
    pub generation: Generation,
    pub done: Option<&'a PassDone>,
}

/// The newest time each trigger asked for a pass of this group.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Demands {
    pub gap: Option<Timestamp>,
    pub silence: Option<Timestamp>,
    pub backfill: Option<Timestamp>,
    pub sweep: Option<Timestamp>,
    pub sweep_interval: Option<Duration>,
}

/// The earliest start among the group's done entries; `None` if any type was never done
/// or an empty group.
pub fn earliest_start(group: &[Covered<'_>]) -> Option<Timestamp> {
    group
        .iter()
        .map(|c| c.done.map(|d| d.started_at))
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .min()
}

/// Whether `demand` asks for a pass after one that started at `started`. Strictly
/// later: a pass that started at T makes every fetch at or after T, so it already
/// satisfies a demand stamped at T. (A child type cleared from a halt at T and not yet in
/// that pass's `covers` is still picked up: its own done record is older.)
fn after(demand: Option<Timestamp>, started: Timestamp) -> bool {
    demand.is_some_and(|at| at > started)
}

/// Why the group (the listed type first, then its covered children) needs a pass now.
pub fn pass_reason(now: Timestamp, group: &[Covered<'_>], demands: &Demands) -> Option<PassReason> {
    if group.is_empty() {
        return None;
    }
    let stale = group
        .iter()
        .any(|c| c.done.is_none_or(|d| d.generation != c.generation));
    if stale {
        return Some(PassReason::Generation);
    }
    let started = earliest_start(group)?;
    if after(demands.gap, started) {
        Some(PassReason::Gap)
    } else if after(demands.silence, started) {
        Some(PassReason::Silence)
    } else if after(demands.backfill, started) {
        Some(PassReason::Backfill)
    } else if after(demands.sweep, started)
        || next_sweep_at(group, demands.sweep_interval).is_some_and(|due| due <= now)
    {
        Some(PassReason::Sweep)
    } else {
        None
    }
}

/// When the group's next scheduled sweep is due; `None` with sweeps off or a type never done.
pub fn next_sweep_at(group: &[Covered<'_>], sweep_interval: Option<Duration>) -> Option<Timestamp> {
    let interval = TimeDelta::from_std(sweep_interval?).ok()?;
    earliest_start(group)?.checked_add_signed(interval)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::testutil::t;

    use EntityType::{Customer, Invoice};

    fn done(generation: u32, started: i64) -> PassDone {
        PassDone {
            generation: Generation(generation),
            reason: PassReason::Backfill,
            started_at: t(started),
            completed_at: t(started + 1),
            rows: 0,
            leftovers: 0,
            children_unseen: false,
        }
    }

    fn one(generation: u32, done: Option<&PassDone>) -> [Covered<'_>; 1] {
        [Covered {
            kind: Customer,
            generation: Generation(generation),
            done,
        }]
    }

    #[test]
    fn a_type_never_done_needs_a_generation_pass() {
        assert_eq!(
            pass_reason(t(10), &one(1, None), &Demands::default()),
            Some(PassReason::Generation)
        );
    }

    #[test]
    fn a_done_on_another_generation_needs_a_generation_pass() {
        let d = done(1, 0);
        assert_eq!(
            pass_reason(t(10), &one(2, Some(&d)), &Demands::default()),
            Some(PassReason::Generation)
        );
    }

    #[test]
    fn a_gap_after_the_start_asks_for_a_gap_pass() {
        let d = done(1, 100);
        let demands = Demands {
            gap: Some(t(101)),
            ..Demands::default()
        };
        assert_eq!(
            pass_reason(t(200), &one(1, Some(&d)), &demands),
            Some(PassReason::Gap)
        );
    }

    #[test]
    fn silence_after_the_start_asks_for_a_silence_pass() {
        let d = done(1, 100);
        let demands = Demands {
            silence: Some(t(101)),
            ..Demands::default()
        };
        assert_eq!(
            pass_reason(t(200), &one(1, Some(&d)), &demands),
            Some(PassReason::Silence)
        );
    }

    #[test]
    fn a_backfill_demand_after_the_start_asks_for_a_backfill_pass() {
        let d = done(1, 100);
        let demands = Demands {
            backfill: Some(t(101)),
            ..Demands::default()
        };
        assert_eq!(
            pass_reason(t(200), &one(1, Some(&d)), &demands),
            Some(PassReason::Backfill)
        );
    }

    #[test]
    fn a_sweep_demand_after_the_start_asks_for_a_sweep() {
        let d = done(1, 100);
        let demands = Demands {
            sweep: Some(t(101)),
            ..Demands::default()
        };
        assert_eq!(
            pass_reason(t(200), &one(1, Some(&d)), &demands),
            Some(PassReason::Sweep)
        );
    }

    #[test]
    fn the_sweep_interval_asks_for_a_sweep_once_it_has_run_out() {
        let d = done(1, 100);
        let demands = Demands {
            sweep_interval: Some(Duration::from_secs(50)),
            ..Demands::default()
        };
        assert_eq!(pass_reason(t(149), &one(1, Some(&d)), &demands), None);
        assert_eq!(
            pass_reason(t(150), &one(1, Some(&d)), &demands),
            Some(PassReason::Sweep)
        );
    }

    #[test]
    fn a_demand_at_the_pass_start_asks_for_nothing() {
        let d = done(1, 100);
        let demands = Demands {
            gap: Some(t(100)),
            silence: Some(t(100)),
            backfill: Some(t(100)),
            sweep: Some(t(100)),
            sweep_interval: None,
        };
        assert_eq!(pass_reason(t(200), &one(1, Some(&d)), &demands), None);
    }

    #[test]
    fn the_earliest_covered_start_counts() {
        let parent = done(1, 100);
        let child = done(1, 50);
        let group = [
            Covered {
                kind: Invoice,
                generation: Generation(1),
                done: Some(&parent),
            },
            Covered {
                kind: EntityType::InvoiceLineItem,
                generation: Generation(1),
                done: Some(&child),
            },
        ];
        let demands = Demands {
            gap: Some(t(60)),
            ..Demands::default()
        };
        assert_eq!(pass_reason(t(200), &group, &demands), Some(PassReason::Gap));
    }

    #[test]
    fn generation_comes_before_every_demand() {
        let d = done(1, 100);
        let demands = Demands {
            gap: Some(t(150)),
            silence: Some(t(150)),
            backfill: Some(t(150)),
            sweep: Some(t(150)),
            sweep_interval: Some(Duration::from_secs(1)),
        };
        assert_eq!(
            pass_reason(t(200), &one(2, Some(&d)), &demands),
            Some(PassReason::Generation)
        );
    }

    #[test]
    fn demands_are_taken_in_order() {
        let d = done(1, 100);
        let mut demands = Demands {
            gap: Some(t(150)),
            silence: Some(t(150)),
            backfill: Some(t(150)),
            sweep: Some(t(150)),
            sweep_interval: Some(Duration::from_secs(1)),
        };
        let reason = |demands: &Demands| pass_reason(t(200), &one(1, Some(&d)), demands);
        assert_eq!(reason(&demands), Some(PassReason::Gap));
        demands.gap = None;
        assert_eq!(reason(&demands), Some(PassReason::Silence));
        demands.silence = None;
        assert_eq!(reason(&demands), Some(PassReason::Backfill));
        demands.backfill = None;
        assert_eq!(reason(&demands), Some(PassReason::Sweep));
    }

    #[test]
    fn no_sweep_with_the_interval_off() {
        let d = done(1, 0);
        let group = one(1, Some(&d));
        assert_eq!(pass_reason(t(1_000_000), &group, &Demands::default()), None);
        assert_eq!(next_sweep_at(&group, None), None);
    }

    #[test]
    fn the_next_sweep_is_the_earliest_start_plus_the_interval() {
        let d = done(1, 100);
        assert_eq!(
            next_sweep_at(&one(1, Some(&d)), Some(Duration::from_secs(30))),
            Some(t(130))
        );
        assert_eq!(
            next_sweep_at(&one(1, None), Some(Duration::from_secs(30))),
            None
        );
    }

    #[test]
    fn only_a_sweep_reason_is_a_sweep() {
        assert!(PassReason::Sweep.is_sweep());
        assert!(!PassReason::Gap.is_sweep());
        assert!(!PassReason::Generation.is_sweep());
    }
}
