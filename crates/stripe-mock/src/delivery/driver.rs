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
/// logged. One advance runs at a time: it takes the stepping turn, which `settle` and
/// `resume` take too. `by_handle`: a handle's `step` or `advance_to`, which ends a settled
/// state (`crate::settle`) once its target is valid, and maps real time to where the clock
/// ended (wall mode; the step jumped it ahead); the wall-mode driver does neither.
pub(crate) async fn advance(
    shared: &Shared,
    target: impl FnOnce(SimTime) -> SimTime,
    by_handle: bool,
) -> Result<(), MockError> {
    shared.check_driver()?;
    let _turn = shared.stepping.lock().await;
    // The driver may have died while this call waited for its turn.
    shared.check_driver()?;
    advance_turn(shared, target, by_handle).await
}

/// `advance`, for a caller that holds the stepping turn already (`settle`).
pub(crate) async fn advance_turn(
    shared: &Shared,
    target: impl FnOnce(SimTime) -> SimTime,
    by_handle: bool,
) -> Result<(), MockError> {
    let t = {
        let mut sim = shared.lock();
        let now = sim.world.now();
        let t = target(now);
        if t < now {
            return Err(ClockError::InThePast { now, target: t }.into());
        }
        if t > sim.world.time_limit() {
            return Err(ClockError::TooFar { now, target: t }.into());
        }
        if by_handle {
            sim.settle.end_by_step();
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
                if let Some(a) = delivery.prepare(world, now, &shared.faults) {
                    break Some(a);
                }
                if now >= t {
                    if by_handle {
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
                delivery.scan(world, &shared.faults);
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

/// `settle`'s final pass (module doc of `delivery`): sends every pending delivery's next
/// attempt now, one at a time with the world lock released, until nothing is pending; a
/// failure gives the delivery up. A destination found dead in the settle (an attempt got no
/// answer, here or earlier in it) is sent nothing: its deliveries are given up without a
/// request. The caller holds the stepping turn, between `begin_settle` and `end_settle`.
/// Returns the number of attempts sent.
pub(crate) async fn settle_pass(shared: &Shared) -> u64 {
    let mut sent = 0;
    loop {
        let attempt = {
            let mut guard = shared.lock();
            let Sim {
                world, delivery, ..
            } = &mut *guard;
            let now = world.now();
            delivery.settle_next(world, now)
        };
        let Some(attempt) = attempt else {
            return sent;
        };
        let out = OutAttempt {
            shared,
            attempt: Some(attempt),
        };
        let attempt = out.attempt.as_ref().expect("just set");
        validate(shared, attempt);
        let outcome = sender::send(&shared.client, attempt).await;
        sent += 1;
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
        let shared = self.shared;
        shared
            .lock()
            .delivery
            .record(attempt, outcome, &shared.faults);
    }
}

impl Drop for OutAttempt<'_> {
    /// Must not panic: it may run while a panic unwinds (a payload refused by validation,
    /// say), and a second panic would abort the process. So it takes the bare world lock and
    /// only puts the attempt back: no catch-up, scan or publish. On a poisoned world the
    /// attempt is not put back; nothing can read that world any more.
    fn drop(&mut self) {
        if let Some(a) = self.attempt.take()
            && let Some(mut sim) = self.shared.raw_if_sound()
        {
            sim.delivery.unsend(&a);
        }
    }
}

/// Wall mode: a task that sleeps until the next due moment (a world task or an attempt, in
/// real time through `speed`), or until woken by a handle call, then advances to the
/// clock's current time. It shares `advance`'s turn with `step` and `advance_to`, so never
/// overlaps them. It ends when `stop` fires or is dropped.
///
/// If it panics, the panic hook prints the panic as for any task, and a watcher keeps the
/// message in `Shared::driver_failure`: from then on `step` and `advance_to` return
/// `MockError::Driver` rather than run as if attempts still went out in the background.
pub(crate) fn spawn_wall_driver(shared: Arc<Shared>, speed: f64, stop: oneshot::Receiver<()>) {
    #[expect(
        clippy::disallowed_methods,
        reason = "not in the supervision tree yet: a test fixture"
    )]
    let driver = tokio::spawn(drive(shared.clone(), speed, stop));
    #[expect(
        clippy::disallowed_methods,
        reason = "not in the supervision tree yet: a test fixture"
    )]
    tokio::spawn(async move {
        if let Err(e) = driver.await
            && e.is_panic()
        {
            let message = panic_message(e.into_panic());
            *shared
                .driver_failure
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(message);
        }
    });
}

/// The text of a panic payload.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(s) => *s,
        Err(payload) => match payload.downcast::<&'static str>() {
            Ok(s) => s.to_string(),
            Err(_) => "a panic with a payload that is not text".to_string(),
        },
    }
}

/// The wall-mode driver's loop.
async fn drive(shared: Arc<Shared>, speed: f64, mut stop: oneshot::Receiver<()>) {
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

/// With `validate-payloads`: checks a body when it is first sent (the first attempt sent of
/// a delivery or its duplicate, an outage's attempts sending none), a snapshot event against
/// `event` (and its `data.object` against its own schema) at its version, a thin
/// notification against `v2.core.event`. A violation is recorded and panics, as a served
/// body's does.
#[cfg(feature = "validate-payloads")]
fn validate(shared: &Shared, a: &Attempt) {
    use ductkit_stripe_schema::spec::newest_with;
    use ductkit_stripe_schema::validator::validate_schema;
    if !a.fresh_body {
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

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use std::panic::{AssertUnwindSafe, catch_unwind};

    use ductkit_stripe_schema::ApiVersion;

    use super::*;
    use crate::config::{ClockMode, DestinationConfig, PayloadFormat};
    use crate::{Config, Flow};

    /// A world with one destination and one event, its attempt due now.
    fn config() -> Config {
        let mut config = Config::new(7, ApiVersion::Endive);
        config.destinations.push(DestinationConfig {
            name: "a".to_string(),
            url: "http://127.0.0.1:9/a".to_string(),
            payload: PayloadFormat::Snapshot,
            enabled_events: vec!["*".to_string()],
            secret: "whsec_test".to_string(),
            api_version: None,
            connect: false,
            events_from: Vec::new(),
        });
        config
    }

    /// An attempt out when the world lock is poisoned: dropping it must not panic, as the
    /// drop may run while a panic unwinds, and a second panic aborts the process.
    #[test]
    fn an_out_attempt_dropped_on_a_poisoned_world_does_not_panic() {
        let shared = Shared::new(&config());
        {
            let mut sim = shared.lock();
            let scope = sim.world.platform().clone();
            let flow = Flow::CreateCustomer {
                email: None,
                name: None,
            };
            sim.world.run(&scope, flow).unwrap();
        }
        let attempt = {
            // Locking again matches the new event to the destination.
            let mut sim = shared.lock();
            let Sim {
                world, delivery, ..
            } = &mut *sim;
            let now = world.now();
            delivery
                .prepare(world, now, &shared.faults)
                .expect("an attempt is due")
        };
        shared.poison();
        let out = OutAttempt {
            shared: &shared,
            attempt: Some(attempt),
        };
        let dropped = catch_unwind(AssertUnwindSafe(|| drop(out)));
        assert!(dropped.is_ok(), "dropping the attempt panicked");
    }

    /// The wall driver dies on a panic (here the poisoned world it locks): the failure is
    /// kept, and the next advance reports it instead of running without a driver.
    #[tokio::test]
    async fn a_panicked_wall_driver_is_reported_by_the_next_advance() {
        let mut config = config();
        config.clock.mode = ClockMode::Wall;
        let shared = Arc::new(Shared::new(&config));
        shared.poison();
        let (_stop, stopped) = oneshot::channel();
        spawn_wall_driver(shared.clone(), 1.0, stopped);
        let start = std::time::Instant::now();
        while shared.driver_failure().is_none() && start.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let failure = shared.driver_failure().expect("the driver's panic is kept");
        assert!(failure.contains("poisoned"), "{failure}");
        let err = advance(&shared, |now| now, true).await.unwrap_err();
        assert!(
            matches!(&err, MockError::Driver(m) if m == &failure),
            "{err:?}"
        );
    }
}
