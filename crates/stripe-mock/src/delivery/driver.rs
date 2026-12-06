//! Driving delivery: `advance` moves the clock and sends what falls due on the way (for
//! `step` and `advance_to`), and in wall mode a background task runs it as real time
//! reaches each due moment.
//!
//! An attempt is taken from the queue under the world lock, sent with no lock held, and its
//! outcome recorded under the lock again. If the future is dropped while the attempt is out
//! (a caller's timeout, a `select!`), a guard puts the attempt back as due, with its number
//! and body, and logs nothing for it: the next advance sends it again.

use std::sync::Arc;
use std::time::Duration;

use ductkit_stripe_world::{ClockError, SimTime};
use tokio::sync::oneshot;

use crate::MockError;
use crate::delivery::log::AttemptOutcome;
use crate::delivery::sender::{self, Attempt};
use crate::handle::{Shared, Sim};

/// The longest the wall-mode driver sleeps without looking again: a safety net for changes
/// that do not wake it, such as events a request's clock catch-up created.
const MAX_WAIT: Duration = Duration::from_secs(1);
/// The shortest it sleeps, so that a due time it cannot move past never spins it.
const MIN_WAIT: Duration = Duration::from_millis(1);

/// Moves the clock to `target(now)`, interleaving the world's activity with the attempts
/// that fall due on the way; returns once every attempt due by then has been sent and
/// logged. One advance runs at a time. `anchor`: map real time to where the clock ended
/// (wall mode; a `step` jumped it ahead).
pub(crate) async fn advance(
    shared: &Shared,
    target: impl FnOnce(SimTime) -> SimTime,
    anchor: bool,
) -> Result<(), MockError> {
    let _turn = shared.stepping.lock().await;
    let t = {
        let sim = shared.lock();
        let now = sim.world.now();
        let t = target(now);
        if t < now {
            return Err(ClockError::InThePast { now, target: t }.into());
        }
        if t > sim.world.time_limit() {
            return Err(ClockError::TooFar { now, target: t }.into());
        }
        t
    };
    loop {
        let attempt = {
            let mut guard = shared.lock();
            let Sim {
                world,
                clock,
                delivery,
                ..
            } = &mut *guard;
            loop {
                let now = world.now();
                if let Some(a) = delivery.prepare(world, now) {
                    break Some(a);
                }
                if now >= t {
                    if anchor {
                        clock.anchor(now);
                    }
                    break None;
                }
                // Nothing is due by `now`, so each candidate is later than it.
                let next = [delivery.next_due(), world.next_due()]
                    .into_iter()
                    .flatten()
                    .filter(|at| *at > now)
                    .fold(t, SimTime::min);
                world.advance_to(next)?;
                delivery.scan(world);
            }
        };
        let Some(attempt) = attempt else {
            return Ok(());
        };
        let out = OutAttempt {
            shared,
            attempt: Some(attempt),
        };
        let attempt = out.attempt.as_ref().expect("just set");
        validate(shared, attempt);
        let outcome = sender::send(&shared.client, attempt).await;
        out.record(outcome);
    }
}

/// An attempt taken from the queue and not yet recorded. Dropped unrecorded, it puts the
/// attempt back.
struct OutAttempt<'a> {
    shared: &'a Shared,
    attempt: Option<Attempt>,
}

impl OutAttempt<'_> {
    fn record(mut self, outcome: AttemptOutcome) {
        let attempt = self.attempt.take().expect("recorded once");
        self.shared.lock().delivery.record(attempt, outcome);
    }
}

impl Drop for OutAttempt<'_> {
    fn drop(&mut self) {
        if let Some(a) = self.attempt.take() {
            self.shared.lock().delivery.unsend(&a);
        }
    }
}

/// Wall mode: a task that sleeps until the next due moment (a world task or an attempt, in
/// real time through `speed`), or until woken by a handle call, then advances to the
/// clock's current time. It shares `advance`'s turn with `step` and `advance_to`, so never
/// overlaps them. It ends when `stop` fires or is dropped.
pub(crate) fn spawn_wall_driver(shared: Arc<Shared>, speed: f64, mut stop: oneshot::Receiver<()>) {
    tokio::spawn(async move {
        loop {
            let wait = next_wait(&shared, speed);
            tokio::select! {
                _ = &mut stop => return,
                _ = shared.wake.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
            tokio::select! {
                _ = &mut stop => return,
                // To now: only the time limit can refuse it, and then there is nothing to do.
                _ = advance(&shared, |now| now, false) => {}
            }
        }
    });
}

/// The real time until the next due world task or attempt, at `speed` simulated seconds per
/// real second, between `MIN_WAIT` and `MAX_WAIT`.
fn next_wait(shared: &Shared, speed: f64) -> Duration {
    let sim = shared.lock();
    let now = sim.world.now();
    let next = [sim.delivery.next_due(), sim.world.next_due()]
        .into_iter()
        .flatten()
        .min();
    match next {
        None => MAX_WAIT,
        Some(at) => {
            let sim_ms = at.0.saturating_sub(now.0).max(0) as f64;
            Duration::try_from_secs_f64(sim_ms / 1000.0 / speed)
                .unwrap_or(MAX_WAIT)
                .clamp(MIN_WAIT, MAX_WAIT)
        }
    }
}

/// With `validate-payloads`: checks a first attempt's body, a snapshot event against
/// `event` (and its `data.object` against its own schema) at its version, a thin
/// notification against `v2.core.event`. A violation is recorded and panics, as a served
/// body's does.
#[cfg(feature = "validate-payloads")]
fn validate(shared: &Shared, a: &Attempt) {
    use ductkit_stripe_schema::spec::newest_with;
    use ductkit_stripe_schema::validator::validate_schema;
    if a.attempt != 1 {
        return;
    }
    let body: serde_json::Value = serde_json::from_slice(&a.body).expect("a JSON body");
    let (version, result) = match a.version {
        Some(v) => (v, crate::api::validate_event(v, &body)),
        None => {
            let v = newest_with("v2.core.event").expect("a vendored spec has v2.core.event");
            (v, validate_schema(v, "v2.core.event", &body))
        }
    };
    if let Err(violations) = result {
        let failure = format!(
            "delivery to {} at {}: {violations:?}\n{body:#}",
            a.destination,
            version.as_str()
        );
        shared
            .failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(failure.clone());
        panic!("the mock delivered a payload its spec refuses: {failure}");
    }
}

#[cfg(not(feature = "validate-payloads"))]
fn validate(_: &Shared, _: &Attempt) {}
