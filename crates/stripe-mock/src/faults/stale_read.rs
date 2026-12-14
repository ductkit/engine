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
//!   current world (a disconnected account is refused, stale or not). In a connected
//!   account's scope, `as_of` never reaches before the account's connection: it is raised to
//!   the `seq` of the entry that created its account object, so the account the gate has
//!   just authorized exists in the view (its `GET /v1/account` answers, never
//!   `account_invalid`), while its objects written after that entry are simply absent. The
//!   record says when it was raised. The platform's scope is never raised: its view of an
//!   account connected inside the window has no such account.
//! - **Log.** Each firing is recorded with the request's `Request-Id`, the lag and the `seq`
//!   (`as_of <seq>`), so a test can render the truth as of that `seq` and explain the body.
//! - Only simulated time: a stale read delays nothing, unlike `latency`.

use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::{AccountId, Found, ObjectType, World};

use crate::faults::{FaultKind, Faults, RequestFaults, StaleRead};

/// The fault's draw name: whether it fires.
const FAULT: &str = "stale_read";
/// The draw name of the lag.
const LAG: &str = "stale_read_lag";

/// The truth `seq` the request in `scope` reads: the latest, or, when a stale read fires, the
/// last at or before `now - lag`, raised in a connected scope to its connection's entry.
/// Records each firing.
pub(crate) fn as_of(
    faults: &Faults,
    world: &World,
    request: &RequestFaults,
    scope: &AccountId,
    version: ApiVersion,
) -> u64 {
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
    let cut = world.entries(0..latest).partition_point(|e| e.at <= cutoff) as u64;
    let (as_of, raised) = match connection(world, scope, version, latest) {
        Some(connected) if connected > cut => (
            connected,
            format!("; raised from {cut} to the scope's connection, seq {connected}"),
        ),
        _ => (cut, String::new()),
    };
    faults.record(
        now,
        FaultKind::StaleRead,
        &request.request_id,
        format!(
            "lag {lag} ms: as_of {as_of}, the last truth seq at or before {}{raised}; the \
             latest is {latest}",
            cutoff.rfc3339_millis()
        ),
    );
    as_of
}

/// The `seq` that created the account object of the connected scope `scope`, as of `latest`;
/// `None` for the platform.
fn connection(world: &World, scope: &AccountId, version: ApiVersion, latest: u64) -> Option<u64> {
    if scope == world.platform() {
        return None;
    }
    let view = world.view(world.platform().clone(), version, latest);
    match view.find(ObjectType::Account, scope.as_str())? {
        Found::Live(obj) | Found::Deleted(obj) => Some(obj.created_ordinal()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use std::time::Duration;

    use ductkit_stripe_world::{Flow, SimTime};

    use super::*;
    use crate::Config;
    use crate::handle::Shared;

    /// An entry at exactly `now - lag` is included; one a millisecond later is not.
    #[test]
    fn an_entry_at_exactly_now_minus_lag_is_included() {
        let mut config = Config::new(7, ApiVersion::Endive);
        config.api.faults.stale_read = StaleRead {
            probability: 1.0,
            // The lag is then always 1 ms.
            max_lag: Duration::from_millis(1),
        };
        let shared = Shared::new(&config);
        let mut sim = shared.lock();
        let world = &mut sim.world;
        let platform = world.platform().clone();
        let create = |world: &mut World| {
            world
                .run(
                    &platform,
                    Flow::CreateCustomer {
                        email: None,
                        name: None,
                    },
                )
                .unwrap();
        };
        let t = world.now();
        create(world);
        world.advance_to(t.plus(Duration::from_millis(1))).unwrap();
        create(world);
        let request = |shared: &Shared| RequestFaults {
            ticket: shared.faults.ticket(&platform),
            request_id: "req_test".to_string(),
        };
        // Now is t + 1 ms: the entry at t is at `now - lag`, the one at t + 1 ms after it.
        let read = as_of(
            &shared.faults,
            world,
            &request(&shared),
            &platform,
            ApiVersion::Endive,
        );
        assert_eq!(read, 1);
        assert_eq!(world.entries(0..1)[0].at, SimTime(t.0));
        assert_eq!(world.truth_len(), 2);
        let log = shared.faults.log();
        assert_eq!(log.len(), 1);
        assert!(log[0].detail.starts_with("lag 1 ms: as_of 1,"), "{log:?}");
    }
}
