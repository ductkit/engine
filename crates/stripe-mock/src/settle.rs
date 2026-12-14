//! `settle` and `resume` (spec 11.2): bringing the mock to a quiet, fully visible state, so
//! that a test can compare its synced copy with the truth, and turning activity back on.
//!
//! **The algorithm.** Under the stepping turn (the one `step`, `advance_to` and the
//! wall-mode delivery driver take, so none of them interleaves with it):
//!
//! 1. Activity off (`World::set_activity(false)`): the generator stops and scheduled tasks
//!    freeze; fill-in tasks still run.
//! 2. A loop. Each turn reads the stored values below (`Quiet`) under the world lock and
//!    moves the clock (`advance_turn`, sending each webhook attempt at its due time on the
//!    way) to the next fill-in or the quiet time, whichever is earlier, never before now.
//!    It ends when no fill-in is pending and the clock has reached the quiet time:
//!
//!    `quiet = max(last_change + stale_read.max_lag, latest visible_at, latest first-attempt due) + 1 ms`
//!
//!    - `last_change`: the newest truth entry's time; the term is left out when the truth is
//!      empty or `stale_read.probability` is 0. A stale read takes the last `seq` at or
//!      before `now - lag`, `lag <= max_lag` (the setting in force at the request): from
//!      `last_change + max_lag` on, even the stalest read is the latest truth.
//!    - the latest `visible_at` stored (`EventIndex::latest_visible_at`): each event's
//!      `created + lag + tail`, drawn under the settings in force when it was created, so
//!      not the settings now in force, which may have changed since.
//!    - the latest due time of a queued first attempt (`Delivery::latest_first_due`): the
//!      delivery delay and the reorder jitter decided when the delivery was scheduled, for
//!      a duplicate too. A delivery held for a disabled destination is not waited for.
//!
//!    Without any term there is nothing to wait for, and the clock stays where it is (an
//!    empty world settles at once). The values are read again each turn: a fill-in that
//!    runs writes the truth and may emit events, which add deliveries.
//! 3. The final pass (`delivery::settle_pass`): every delivery still pending (a retry due
//!    later, a delivery held for a disabled destination) is attempted once, now, in send
//!    order; one that fails is given up, logged `AttemptOutcome::AbandonedAtSettle` after its
//!    attempt; one delivered there ends the destination's run of failures for
//!    `disable_after`, as any delivery does, and a failure there counts toward nothing. A
//!    destination in an outage or disabled gets no request: its deliveries are given up the
//!    same way. Sends happen with the world lock released, as in `step`.
//!
//!    **A dead receiver.** From step 1 to the end of the settle, the first attempt to a
//!    destination that gets no answer (a connection failure, or no response within
//!    `response_timeout`), in the loop or in the pass, marks it dead for this settle. A
//!    receiver that answers, whatever the status (a 500 included), is alive and is sent every
//!    attempt. A dead destination's attempts falling due later in the loop are set aside
//!    unsent, and the pass gives them, and the rest of its deliveries, up without a request.
//!    So one settle spends at most one `connect_timeout` (or `response_timeout`) per dead
//!    destination in all. The mark ends with the settle (an interrupted settle queues the
//!    attempts set aside again).
//! 4. If the world is still quiet (a concurrent `update_faults` may have widened the stale
//!    window meanwhile), the clock is anchored where it ended (wall mode) and the mock is
//!    settled; otherwise the loop runs again.
//!
//! **Termination.** Activity off leaves fill-ins as the only work that runs, and a fill-in
//! queues nothing (spec 8.5; `World::queue_task` panics in debug builds if one does). So the
//! fill-ins pending when settle begins are all that can run. A turn moves either to the next
//! fill-in, which runs, or to the quiet time when it is earlier: such a move runs no fill-in,
//! but after it the quiet time is reached, so the next turn goes to a fill-in (whose run may
//! raise the quiet time again) or ends the loop. So with `n` fill-ins pending there are at
//! most `2n + 1` moves, and the last turn ends the loop. That bound holds when nothing
//! changes while the settle runs: a concurrent `update_faults` that widens the stale window
//! (allowed while settling, since settle releases the world lock to send) raises the quiet
//! time, and each such call can add a move to it. The window stays capped, so the settle
//! still ends once the calls stop.
//! The clock ends at most at the latest of: the last fill-in's due time (seconds after the
//! step that queued it), and the quiet time, whose terms are capped by validation (a stale
//! lag at most `MAX_STALE_LAG`, a visibility lag and a late tail each at most
//! `MAX_EVENT_DELAY`, a reorder jitter at most `MAX_REORDER_WINDOW` after a drawn
//! `delivery_delay` at most `MAX_DELIVERY_DELAY`). The test with 3,000 subscriptions renewing over a day checks this.
//!
//! **After `settle` returns** (each checked by `tests/settle.rs`):
//!
//! - (a) no fill-in is pending, and no task due before the settled time remains but frozen
//!   scheduled ones; the generator draws nothing;
//! - (b) every event is listed on both event APIs of its scope, if inside retention. Settle
//!   does not extend retention: it moves the clock at most the bound above (hours at the
//!   caps, seconds to minutes in practice), so only a retention shorter than that can expire
//!   an event on the way, and such an event stays unlisted, as at any other time;
//! - (c) every object read equals the truth, a stale read included (the stale-read fault
//!   still fires and is logged: reads use the same code as at any other time);
//! - (d) no delivery is pending or held: each was delivered, given up after its retries, or
//!   given up at settle;
//! - (e) the fault log and the delivery log are complete: every firing and attempt of the
//!   settle is logged before it returns.
//!
//! **States** (`SettleState`, behind the world lock):
//!
//! - `Running`: activity on. `resume` is `MockError::NotSettled`.
//! - `Settling`: a settle runs. `run`, `connect_account` and `disconnect_account` are
//!   `MockError::Settled` (refused, not queued); a second `settle`, `step`, `advance_to` and
//!   `resume` wait for the turn, so for the settle to end.
//! - `Settled`: as `Settling` for those three calls. `settle` again does nothing. A fault
//!   update that would make a read stale again (`stale_read` on with
//!   `last_change + max_lag > now`) is `MockError::Settled` and changes nothing; every other
//!   fault update, `update_rates` (applied from `resume`), the destination calls,
//!   `force_rate_limit` and HTTP reads are allowed and change no truth (a pagination write
//!   finds activity off and writes nothing; the generator, generated connections and
//!   disconnections included, is frozen). In wall mode the clock follows real time, and with
//!   nothing pending nothing changes as it does.
//! - `Paused`: a `step` or `advance_to` after a settle ends the settled state (`is_settled`
//!   is false) and leaves activity off: the clock moves, fill-ins and deliveries proceed,
//!   nothing is generated and scheduled tasks stay frozen; `run` and the account calls are
//!   allowed. A settle interrupted (its future dropped, or an error) leaves this state too.
//!   `resume` turns activity on from here as from `Settled`, so a step after a settle never
//!   strands the world with activity off; a mock never settled, or resumed already, is
//!   `Running` and `resume` is `NotSettled` there.
//!
//! `resume` turns activity on: the scheduled tasks that fell due meanwhile run at once, in
//! due order, at the current time, and the generator draws from now.

use std::time::Duration;

use ductkit_stripe_world::{SimTime, World};

use crate::MockError;
use crate::delivery::{self, AttemptOutcome};
use crate::faults::{Faults, StaleRead};
use crate::handle::{Shared, Sim};

/// Where the mock stands with respect to `settle` (module doc).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum SettleState {
    #[default]
    Running,
    Settling,
    Settled,
    Paused,
}

impl SettleState {
    /// `MockError::Settled` while a settle runs or the mock is settled: for the calls that
    /// would start activity (`run`, `connect_account`, `disconnect_account`).
    pub(crate) fn refuse_activity(self) -> Result<(), MockError> {
        match self {
            SettleState::Settling | SettleState::Settled => Err(MockError::Settled),
            SettleState::Running | SettleState::Paused => Ok(()),
        }
    }

    /// A handle's `step` or `advance_to`: a settled mock is paused from now on.
    pub(crate) fn end_by_step(&mut self) {
        if *self == SettleState::Settled {
            *self = SettleState::Paused;
        }
    }
}

/// What the last `settle` did: when it began and ended, what it waited for, and what its
/// final pass did. The delivery log has the details.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettleReport {
    /// The simulated time when it began.
    pub began: SimTime,
    /// The simulated time when it ended: where the clock stands while settled.
    pub ended: SimTime,
    /// The latest quiet time it computed (module doc of `settle`); `None` when there was
    /// nothing to wait for.
    pub quiet_at: Option<SimTime>,
    /// How many times it moved the clock.
    pub moves: u32,
    /// The attempts its final pass sent.
    pub sent: u64,
    /// The deliveries it gave up (`AttemptOutcome::AbandonedAtSettle`), sent or not.
    pub abandoned: u64,
}

/// The stored values one turn of the loop reads: the inputs of the quiet time and of where
/// to move next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Quiet {
    pub(crate) now: SimTime,
    /// The newest truth entry's time; `None` for an empty truth.
    pub(crate) last_change: Option<SimTime>,
    /// `stale_read.max_lag` in force; zero with the fault off.
    pub(crate) stale_lag: Duration,
    /// The latest stored `visible_at`.
    pub(crate) latest_visible: Option<SimTime>,
    /// The latest due time of a queued first attempt.
    pub(crate) latest_first_attempt: Option<SimTime>,
    /// The earliest pending fill-in's due time (activity off: no other task is runnable).
    pub(crate) next_fill_in: Option<SimTime>,
}

/// One millisecond past the last stored value waited for.
const MARGIN: Duration = Duration::from_millis(1);

impl Quiet {
    /// The values of the world now, the stale-read settings in force being `stale`.
    pub(crate) fn of(sim: &Sim, stale: &StaleRead) -> Quiet {
        let world = &sim.world;
        Quiet {
            now: world.now(),
            last_change: last_change(world),
            stale_lag: stale_lag(stale),
            latest_visible: sim.events.latest_visible_at(),
            latest_first_attempt: sim.delivery.latest_first_due(),
            next_fill_in: world.next_due(),
        }
    }

    /// The quiet time: `max(last_change + stale_lag, latest_visible, latest_first_attempt)
    /// + 1 ms`; `None` without any term, the stale term needing a change and a lag.
    pub(crate) fn quiet_at(&self) -> Option<SimTime> {
        let stale = self
            .last_change
            .filter(|_| !self.stale_lag.is_zero())
            .map(|t| t.plus(self.stale_lag));
        [stale, self.latest_visible, self.latest_first_attempt]
            .into_iter()
            .flatten()
            .max()
            .map(|t| t.plus(MARGIN))
    }

    /// Where the loop moves the clock next: the next fill-in or the quiet time, whichever is
    /// earlier, leaving out a quiet time already reached; `None` when no fill-in is pending
    /// and the quiet time is reached: the world is quiet.
    pub(crate) fn next_stop(&self) -> Option<SimTime> {
        let quiet = self.quiet_at().filter(|q| *q > self.now);
        [self.next_fill_in, quiet]
            .into_iter()
            .flatten()
            .min()
            .map(|t| t.max(self.now))
    }
}

fn last_change(world: &World) -> Option<SimTime> {
    (world.truth_len() > 0).then(|| world.last_change_at())
}

fn stale_lag(stale: &StaleRead) -> Duration {
    if stale.probability > 0.0 {
        stale.max_lag
    } else {
        Duration::ZERO
    }
}

/// Whether every read of `world` would still be its latest truth under the stale-read
/// settings `stale`: no stale read can reach before the last change.
pub(crate) fn reads_stay_current(world: &World, stale: &StaleRead) -> bool {
    let lag = stale_lag(stale);
    match last_change(world) {
        Some(t) if !lag.is_zero() => t.plus(lag) <= world.now(),
        _ => true,
    }
}

/// Brings the mock to the settled state (module doc). Returns `Ok` when settled, deliveries
/// given up included (the delivery log and `SettleReport` name them); `MockError::Driver`
/// if the wall-mode driver has died, a clock error if the clock cannot move that far.
pub(crate) async fn settle(shared: &Shared) -> Result<(), MockError> {
    shared.check_driver()?;
    let _turn = shared.stepping.lock().await;
    shared.check_driver()?;
    let (began, logged) = {
        let mut sim = shared.lock();
        if sim.settle == SettleState::Settled {
            return Ok(());
        }
        sim.world.set_activity(false);
        sim.delivery.begin_settle();
        sim.settle = SettleState::Settling;
        (sim.world.now(), sim.delivery.log().len())
    };
    let mut interrupted = Interrupted {
        shared,
        done: false,
    };
    let mut report = SettleReport {
        began,
        ended: began,
        quiet_at: None,
        moves: 0,
        sent: 0,
        abandoned: 0,
    };
    loop {
        loop {
            {
                // A fill-in due by now (queued with no delay) runs here: moving the clock to
                // where it is would not run it. Its events are stored when the lock is let go.
                let mut sim = shared.lock();
                let now = sim.world.now();
                sim.world.advance_to(now)?;
            }
            let stop = {
                let sim = shared.lock();
                let quiet = Quiet::of(&sim, &stale_settings(&shared.faults));
                report.quiet_at = report.quiet_at.max(quiet.quiet_at());
                quiet.next_stop()
            };
            let Some(t) = stop else { break };
            report.moves += 1;
            // In wall mode real time may have moved the clock past `t` meanwhile.
            delivery::advance_turn(shared, |now| t.max(now), false).await?;
        }
        report.sent += delivery::settle_pass(shared).await;
        let mut sim = shared.lock();
        let quiet = Quiet::of(&sim, &stale_settings(&shared.faults));
        if quiet.next_stop().is_some() || sim.delivery.pending() {
            continue;
        }
        let now = sim.world.now();
        sim.clock.anchor(now);
        report.ended = now;
        report.abandoned = sim.delivery.log()[logged..]
            .iter()
            .filter(|r| r.outcome == AttemptOutcome::AbandonedAtSettle)
            .count() as u64;
        sim.last_settle = Some(report);
        sim.delivery.end_settle();
        sim.settle = SettleState::Settled;
        interrupted.done = true;
        return Ok(());
    }
}

/// Turns activity on again after a settle (settled, or paused by a step since): the
/// scheduled tasks that fell due run at once. `MockError::NotSettled` when activity is on;
/// `MockError::Driver` once the wall-mode driver has died, as for `step`.
pub(crate) async fn resume(shared: &Shared) -> Result<(), MockError> {
    shared.check_driver()?;
    let _turn = shared.stepping.lock().await;
    shared.check_driver()?;
    {
        let mut sim = shared.lock();
        if sim.settle == SettleState::Running {
            return Err(MockError::NotSettled);
        }
        sim.settle = SettleState::Running;
        sim.world.set_activity(true);
    }
    shared.wake.notify_one();
    Ok(())
}

fn stale_settings(faults: &Faults) -> StaleRead {
    faults.config().api.stale_read
}

/// A settle that has not finished: dropped so (its future dropped, or an error returned), it
/// leaves the mock paused, activity off, so `resume` turns it on again.
struct Interrupted<'a> {
    shared: &'a Shared,
    done: bool,
}

impl Drop for Interrupted<'_> {
    /// Must not panic: it may run while a panic unwinds. On a poisoned world it does nothing.
    fn drop(&mut self) {
        if !self.done
            && let Some(mut sim) = self.shared.raw_if_sound()
            && sim.settle == SettleState::Settling
        {
            sim.delivery.end_settle();
            sim.settle = SettleState::Paused;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    const T: i64 = 1_767_225_600_000;

    fn at(ms: i64) -> SimTime {
        SimTime(T + ms)
    }

    fn quiet() -> Quiet {
        Quiet {
            now: at(0),
            last_change: Some(at(0)),
            stale_lag: Duration::ZERO,
            latest_visible: None,
            latest_first_attempt: None,
            next_fill_in: None,
        }
    }

    /// The quiet time is the latest stored value, plus a millisecond: the stale term counts
    /// only with a lag, and nothing at all means nothing to wait for.
    #[test]
    fn the_quiet_time_is_the_latest_stored_value_and_a_millisecond() {
        let q = quiet();
        assert_eq!(q.quiet_at(), None, "no change waits for no stale lag");
        assert_eq!(q.next_stop(), None);
        let q = Quiet {
            stale_lag: Duration::from_secs(5),
            ..quiet()
        };
        assert_eq!(q.quiet_at(), Some(at(5_001)));
        let q = Quiet {
            stale_lag: Duration::from_secs(5),
            latest_visible: Some(at(600_000)),
            latest_first_attempt: Some(at(9_000)),
            ..quiet()
        };
        assert_eq!(q.quiet_at(), Some(at(600_001)));
        let q = Quiet {
            last_change: None,
            stale_lag: Duration::from_secs(5),
            latest_first_attempt: Some(at(9_000)),
            ..quiet()
        };
        assert_eq!(q.quiet_at(), Some(at(9_001)));
    }

    /// The loop goes to the next fill-in or the quiet time, whichever is earlier; a quiet
    /// time reached leaves the fill-ins; with neither the world is quiet.
    #[test]
    fn the_next_stop_is_the_earlier_of_a_fill_in_and_the_quiet_time() {
        let q = Quiet {
            latest_visible: Some(at(10_000)),
            next_fill_in: Some(at(3_000)),
            ..quiet()
        };
        assert_eq!(q.next_stop(), Some(at(3_000)));
        let q = Quiet {
            now: at(10_001),
            ..q
        };
        assert_eq!(
            q.next_stop(),
            Some(at(10_001)),
            "an overdue fill-in runs now"
        );
        let q = Quiet {
            next_fill_in: Some(at(20_000)),
            ..q
        };
        assert_eq!(
            q.next_stop(),
            Some(at(20_000)),
            "a later fill-in is waited for"
        );
        let q = Quiet {
            next_fill_in: None,
            ..q
        };
        assert_eq!(q.next_stop(), None, "quiet");
        let q = Quiet {
            now: at(10_000),
            ..q
        };
        assert_eq!(q.next_stop(), Some(at(10_001)), "a millisecond short");
    }

    #[test]
    fn states_refuse_activity_while_settling_or_settled_and_a_step_pauses() {
        use SettleState::*;
        assert!(Running.refuse_activity().is_ok());
        assert!(Paused.refuse_activity().is_ok());
        assert!(matches!(
            Settling.refuse_activity(),
            Err(MockError::Settled)
        ));
        assert!(matches!(Settled.refuse_activity(), Err(MockError::Settled)));
        for (from, to) in [
            (Running, Running),
            (Settled, Paused),
            (Paused, Paused),
            (Settling, Settling),
        ] {
            let mut s = from;
            s.end_by_step();
            assert_eq!(s, to);
        }
    }
}
