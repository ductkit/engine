//! Stale reads (spec 10): a request reads the truth as it was a little while ago, as from a
//! lagging replica.
//!
//! - **Draw.** Per request, by its ticket: `Faults::fires` under the name `stale_read` at
//!   `api.stale_read.probability`; when it fires, the lag is drawn from its own stream,
//!   `stale_read_lag`, uniform in whole milliseconds from 1 ms to `max_lag`. Neither draw is
//!   shared with another fault, and probability 0 draws nothing.
//! - **`as_of`.** The last truth `seq` whose `at` is at or before `now - lag`, `now` being the
//!   world's simulated time under the handler's lock (the lock catches the wall clock up
//!   once, when it is taken, so the time is fixed while the handler reads). Truth `seq`s are
//!   global to the world, one log for every scope, so one `seq` cuts every scope at the
//!   same point. A lag reaching before the first entry gives `seq` 0, the empty world of the
//!   start. In virtual mode time moves only by `step`, so every stale read made within one
//!   instant sees the world before that instant's writes.
//! - **Scope.** The view stays the request's own scope; the scope itself is judged on the
//!   current world (a disconnected account is refused, stale or not). An account connected
//!   inside the lag window has no objects yet in the stale view, and its own
//!   `GET /v1/account` is `account_invalid`, as the stale view has no account object for it.
//! - **Log.** Each firing is recorded with the request's `Request-Id`, the lag and the `seq`
//!   (`as_of <seq>`), so a test can render the truth as of that `seq` and explain the body.
//! - Only simulated time: a stale read delays nothing, unlike `latency`.

use std::time::Duration;

use ductkit_stripe_world::World;

use crate::faults::{FaultKind, Faults, RequestFaults, StaleRead};

/// The fault's draw name: whether it fires.
const FAULT: &str = "stale_read";
/// The draw name of the lag.
const LAG: &str = "stale_read_lag";

/// The truth `seq` the request reads: the latest, or, when a stale read fires, the last at or
/// before `now - lag`. Records each firing.
pub(crate) fn as_of(faults: &Faults, world: &World, request: &RequestFaults) -> u64 {
    let latest = world.truth_len();
    let StaleRead {
        probability,
        max_lag,
    } = faults.state().config.api.stale_read.clone();
    if !faults.fires(FAULT, probability, &request.ticket) {
        return latest;
    }
    // Validation keeps `max_lag` at least 1 ms whenever the probability is above 0.
    let max = u64::try_from(max_lag.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let lag = faults.draw(LAG, &request.ticket).range(1..=max);
    let now = world.now();
    let cutoff = now.minus(Duration::from_millis(lag));
    // Truth entries are in `seq` order and their times never decrease.
    let as_of = world.entries(0..latest).partition_point(|e| e.at <= cutoff) as u64;
    faults.record(
        now,
        FaultKind::StaleRead,
        &request.request_id,
        format!(
            "lag {lag} ms: as_of {as_of}, the last truth seq at or before {}; the latest is {latest}",
            cutoff.rfc3339_millis()
        ),
    );
    as_of
}
