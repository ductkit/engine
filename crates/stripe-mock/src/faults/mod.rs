//! Faults (spec 10): what a consumer sees go wrong, never a change to the truth.
//!
//! The framework every fault uses:
//!
//! - **Config.** `FaultsConfig`, one block per surface; every fault is off by default. It
//!   starts as the config's and is replaced, validated, by `MockStripe::update_faults`.
//! - **Ordinals.** Each request that passed the gate's checks takes a `Ticket`: its scope
//!   and its ordinal, its place among that scope's such requests, counted from 0
//!   (`Faults::ticket`). The gate takes it before any fault runs and puts it in the
//!   request's extensions, so a later fault in a handler draws by the same ticket. A
//!   request the gate refused takes none.
//! - **Draws.** A fault decides from its own draw, never from a shared random state, so one
//!   fault's setting cannot change another's draws. A per-request draw is `draw(fault,
//!   ticket)`: the world's named-stream mechanism (`RngStreams`: SHA-256 of the seed's 8
//!   little-endian bytes and the stream name, seeding ChaCha8) over the name
//!   `mock/faults/<fault>/<scope>/<ordinal>`, whose first value is the uniform draw. A
//!   probability of 0 draws nothing.
//! - **Reproducibility** holds for requests sent one after another within each scope:
//!   ordinals follow arrival order, so requests sent in parallel to one scope get faults
//!   that depend on scheduling. The same seed and the same per-scope request sequence get
//!   the same draws, whatever the wall clock, the world or other scopes do.
//! - **Log.** Every firing appends a `FaultRecord` (`log.rs`), stamped with the simulated
//!   time (`Shared::sim_now`: read without moving the world, though it waits for the world
//!   lock's holder, such as a `step` moving the world). The stamps never decrease in log
//!   order: a stamp older than the last record's is raised to it.
//!
//! The faults themselves: `transport.rs` (rate limits, 500 and 503, timeouts, resets,
//! latency), called by the gate after its checks; `pagination_write.rs` and `stale_read.rs`,
//! called by the object handlers through `reading`, which gives a handler the view its
//! request reads; `event_visibility.rs` (visibility lag, late tail, same-second shuffle,
//! retention), drawn per event rather than per request and read by the event handlers;
//! `delivery.rs` (duplicates, reorder window, outages, disabling, signature skew and invalid
//! signatures), drawn per delivery and per attempt and asked by webhook delivery.

pub(crate) mod delivery;
pub(crate) mod event_visibility;
mod log;
pub(crate) mod pagination_write;
pub(crate) mod stale_read;
pub(crate) mod transport;

pub use delivery::{
    ClockSkew, DestinationStatus, DisableAfter, MAX_CLOCK_SKEW, MAX_DISABLE_WITHIN,
    MAX_REORDER_WINDOW, MAX_SIGNATURE_TOLERANCE, WebhookFaults,
};
pub use event_visibility::{EventsConfig, LateTail, MAX_EVENT_DELAY};
pub use log::{FaultKind, FaultRecord};

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::{
    AccountId, Distribution, ObjectType, RngStreams, SimRng, SimTime, View, World,
};
use serde::Deserialize;

use crate::MockError;
use crate::api::error::ApiError;
use crate::api::gate::Served;
use crate::faults::log::FaultLog;
use crate::handle::Shared;

/// Every fault's settings (spec 12.3). In TOML the API faults sit in the `[api]` block, next
/// to `keys`, the event faults in `[events]`, and the webhook faults in `[webhooks]`, next to
/// the delivery settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FaultsConfig {
    pub api: ApiFaults,
    pub events: EventsConfig,
    pub webhooks: WebhookFaults,
}

/// The longest real-time wait a fault may add: the cap of `api.latency` and the most
/// `api.timeout_hold`. A fault exists to test a consumer's handling, not to hang it.
pub const MAX_FAULT_WAIT: Duration = Duration::from_secs(60);

/// The most `api.stale_read.max_lag`, in simulated time. A stale read models a lagging
/// replica, seconds behind; `settle` waits out the largest lag, so the bound keeps it short.
pub const MAX_STALE_LAG: Duration = Duration::from_secs(3600);

/// The faults of the REST API.
#[derive(Clone, Debug, PartialEq)]
pub struct ApiFaults {
    /// A real-time sleep, drawn per request, added to every response sent after the gate's
    /// checks (a fault's 429, 500 or 503 included; a dropped connection gets none); `None`
    /// adds none. Its cap is at most `MAX_FAULT_WAIT`.
    pub latency: Option<Distribution>,
    /// A token bucket per scope, refilled in real time; `None` limits nothing.
    pub rate_limit: Option<RateLimit>,
    /// Per-request probabilities of a drawn error.
    pub errors: ApiErrors,
    /// How long a timed-out request holds its connection before dropping it, in real time;
    /// longer than 0 and at most `MAX_FAULT_WAIT`.
    pub timeout_hold: Duration,
    /// Stale reads (`stale_read.rs`): a request's objects read from an older truth `seq`.
    pub stale_read: StaleRead,
    /// The probability that a list request with a cursor runs one flow of the listed type
    /// before its page (`pagination_write.rs`); in 0..=1. TOML:
    /// `[api.pagination_writes] probability`.
    pub pagination_writes: f64,
}

impl Default for ApiFaults {
    fn default() -> ApiFaults {
        ApiFaults {
            latency: None,
            rate_limit: None,
            errors: ApiErrors::default(),
            timeout_hold: Duration::from_secs(2),
            stale_read: StaleRead::default(),
            pagination_writes: 0.0,
        }
    }
}

/// A token bucket: `burst` tokens, refilled at `requests_per_second`; a request takes one,
/// and a request finding none is 429.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    pub requests_per_second: f64,
    pub burst: u32,
}

/// Per-request probabilities of the drawn errors, whose sum is at most 1. Each has its own
/// draw; when several fire for one request, precedence decides which applies: reset, then
/// timeout, then 503, then 500. So the share of requests that see an error is its
/// probability times the complements of those before it: a 500 is seen with probability
/// `p500 * (1 - p503) * (1 - timeout) * (1 - reset)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiErrors {
    /// 500 `api_error`.
    pub p500: f64,
    /// 503 `api_error`.
    pub p503: f64,
    /// The connection is held for `timeout_hold`, then dropped without a response.
    pub timeout: f64,
    /// The connection is dropped at once, without a response.
    pub reset: f64,
}

/// Stale reads (spec 10): with `probability`, drawn per request, the request reads the
/// world as it was `lag` ago in simulated time, `lag` uniform in whole milliseconds from 1 ms
/// to `max_lag`. Unlike `latency`, `max_lag` is simulated time: it delays nothing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StaleRead {
    /// In 0..=1.
    pub probability: f64,
    /// At least 1 ms when `probability` is above 0; at most `MAX_STALE_LAG`.
    pub max_lag: Duration,
}

impl FaultsConfig {
    /// Checks the values, `signature_tolerance` being the config's
    /// `webhooks.signature_tolerance`; the error is the TOML key path, such as
    /// `api.errors.p500`, and a message.
    pub(crate) fn check(&self, signature_tolerance: Duration) -> Result<(), (String, String)> {
        let fail = |key: &str, message: String| Err((key.to_string(), message));
        let ApiFaults {
            latency,
            rate_limit,
            errors,
            timeout_hold,
            stale_read,
            pagination_writes,
        } = &self.api;
        if let Some(RateLimit {
            requests_per_second,
            burst,
        }) = *rate_limit
        {
            if !requests_per_second.is_finite() || requests_per_second <= 0.0 {
                return fail(
                    "api.rate_limit.requests_per_second",
                    format!("must be a finite number > 0, got {requests_per_second}"),
                );
            }
            if burst == 0 {
                return fail("api.rate_limit.burst", "must be at least 1".to_string());
            }
        }
        let ApiErrors {
            p500,
            p503,
            timeout,
            reset,
        } = *errors;
        let drawn = [
            ("p500", p500),
            ("p503", p503),
            ("timeout", timeout),
            ("reset", reset),
        ];
        for (name, p) in drawn {
            if !(0.0..=1.0).contains(&p) {
                return fail(
                    &format!("api.errors.{name}"),
                    format!("must be between 0 and 1, got {p}"),
                );
            }
        }
        let sum: f64 = drawn.iter().map(|(_, p)| p).sum();
        if sum > 1.0 {
            return fail(
                "api.errors",
                format!("p500, p503, timeout and reset must sum to at most 1, got {sum}"),
            );
        }
        if timeout_hold.is_zero() || *timeout_hold > MAX_FAULT_WAIT {
            return fail(
                "api.timeout_hold",
                format!(
                    "must be longer than 0 and at most {MAX_FAULT_WAIT:?}, got {timeout_hold:?}"
                ),
            );
        }
        if let Some(latency) = latency
            && latency.cap() > MAX_FAULT_WAIT
        {
            return fail(
                "api.latency",
                format!(
                    "its cap must be at most {MAX_FAULT_WAIT:?}, got {:?}",
                    latency.cap()
                ),
            );
        }
        let StaleRead {
            probability,
            max_lag,
        } = *stale_read;
        if !(0.0..=1.0).contains(&probability) {
            return fail(
                "api.stale_read.probability",
                format!("must be between 0 and 1, got {probability}"),
            );
        }
        if probability > 0.0 && max_lag < Duration::from_millis(1) {
            return fail(
                "api.stale_read.max_lag",
                format!("must be at least 1ms when the probability is above 0, got {max_lag:?}"),
            );
        }
        if max_lag > MAX_STALE_LAG {
            return fail(
                "api.stale_read.max_lag",
                format!("must be at most {MAX_STALE_LAG:?}, got {max_lag:?}"),
            );
        }
        if !(0.0..=1.0).contains(pagination_writes) {
            return fail(
                "api.pagination_writes.probability",
                format!("must be between 0 and 1, got {pagination_writes}"),
            );
        }
        self.events.check()?;
        self.webhooks.check(signature_tolerance)
    }
}

/// A handler's request as its faults see it: its ticket, and the `Request-Id` its response
/// carries, which names the request in the fault log.
#[derive(Clone, Debug)]
pub(crate) struct RequestFaults {
    pub(crate) ticket: Ticket,
    pub(crate) request_id: String,
}

/// What an object handler reads (spec 9.1): one view's world, scope, version and truth
/// `seq`, so a whole response (the object, its embedded lists, expansions, list membership,
/// cursors, filters) reads one point of the truth.
pub(crate) struct Reading<'w> {
    pub(crate) world: &'w World,
    /// The request's scope, judged under the lock the handler reads with.
    pub(crate) scope: AccountId,
    pub(crate) version: ApiVersion,
    /// The truth `seq` the response reads: the latest, or an older one when a stale read
    /// fired.
    pub(crate) as_of: u64,
}

impl<'w> Reading<'w> {
    /// The view of the request's scope.
    pub(crate) fn view(&self) -> View<'w> {
        self.view_of(self.scope.clone())
    }

    /// The view of `scope` at the same version and `seq`: the platform's, for an account
    /// object (accounts live in the platform's scope).
    pub(crate) fn view_of(&self, scope: AccountId) -> View<'w> {
        self.world.view(scope, self.version, self.as_of)
    }
}

/// The view an object request reads, in `world` as its handler holds it under its one lock:
///
/// 1. the scope, judged again (`Scope::resolve`): a scope disconnected since the gate is
///    `account_invalid`, and no fault fires;
/// 2. with `listed` (a list request carrying a cursor, and the type its write is of), a
///    pagination write, if drawn (`pagination_write.rs`);
/// 3. the `seq` to read: the latest, or, if a stale read is drawn, an older one
///    (`stale_read.rs`).
///
/// So on one request the write comes first and the stale view is taken after it; a lag of
/// at least 1 ms puts the view before the write, which ran at the current time. Never called
/// by the events APIs or the destination views, which are never stale and never write.
pub(crate) fn reading<'w>(
    shared: &Shared,
    world: &'w mut World,
    served: &Served,
    request: &RequestFaults,
    listed: Option<ObjectType>,
) -> Result<Reading<'w>, ApiError> {
    let scope = served.scope.resolve(world)?;
    if let Some(ty) = listed {
        pagination_write::apply(shared, world, &scope, ty, request);
    }
    let world: &'w World = world;
    let as_of = stale_read::as_of(&shared.faults, world, request, &scope, served.version);
    Ok(Reading {
        world,
        scope,
        version: served.version,
        as_of,
    })
}

/// The fault state the handle and the server share: its own locks, never the world's. The
/// transport faults decide without the world lock, so they never wait on the world; stale
/// reads and pagination writes decide inside a handler, under the world lock it reads with
/// (`reading`), taking these locks briefly within it. Lock order is always the world, then
/// these, never the reverse: code holding `state` or `log` never takes the world lock.
pub(crate) struct Faults {
    streams: RngStreams,
    /// `webhooks.signature_tolerance`, fixed at start: a clock skew must fall outside it.
    signature_tolerance: Duration,
    state: Mutex<State>,
    log: Mutex<FaultLog>,
}

pub(crate) struct State {
    pub(crate) config: FaultsConfig,
    /// The next ordinal of each scope.
    ordinals: HashMap<AccountId, u64>,
    pub(crate) transport: transport::State,
}

/// A request's place for its fault draws: its scope and its ordinal within it. In the
/// request's extensions from the gate on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ticket {
    pub(crate) scope: AccountId,
    pub(crate) ordinal: u64,
}

impl Faults {
    /// The faults of a valid config, at its seed, with its `webhooks.signature_tolerance`.
    pub(crate) fn new(seed: u64, config: FaultsConfig, signature_tolerance: Duration) -> Faults {
        Faults {
            streams: RngStreams::new(seed),
            signature_tolerance,
            state: Mutex::new(State {
                config,
                ordinals: HashMap::new(),
                transport: transport::State::default(),
            }),
            log: Mutex::new(FaultLog::default()),
        }
    }

    /// The state, held only briefly by code that cannot panic while holding it and never
    /// calls out: a poisoned lock's state is still whole.
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The settings now.
    pub(crate) fn config(&self) -> FaultsConfig {
        self.state().config.clone()
    }

    /// The event faults' settings now.
    pub(crate) fn events_config(&self) -> EventsConfig {
        self.state().config.events.clone()
    }

    /// The webhook faults' settings now.
    pub(crate) fn webhooks_config(&self) -> WebhookFaults {
        self.state().config.webhooks.clone()
    }

    /// Applies `f` to a copy of the settings, outside every lock (so `f` may call the handle,
    /// and requests are not held up), and checks the result; an invalid result is the
    /// `Config` error naming its key. `install` puts it in place.
    pub(crate) fn prepare(
        &self,
        f: impl FnOnce(&mut FaultsConfig),
    ) -> Result<FaultsConfig, MockError> {
        let mut config = self.config();
        f(&mut config);
        config
            .check(self.signature_tolerance)
            .map_err(|(key, message)| MockError::Config { key, message })?;
        Ok(config)
    }

    /// Puts checked settings in place at once. Of two updates running at once, the later
    /// swap wins whole. The caller holds the world lock, so that every event created so far
    /// has been stored under the settings it replaces (`EventIndex`).
    pub(crate) fn install(&self, config: FaultsConfig) {
        let mut state = self.state();
        let rate_limit_changed = config.api.rate_limit != state.config.api.rate_limit;
        state.config = config;
        if rate_limit_changed {
            state.transport.reset_buckets();
        }
    }

    /// The ticket of a request in `scope` that passed the gate: the scope's next ordinal.
    pub(crate) fn ticket(&self, scope: &AccountId) -> Ticket {
        let mut state = self.state();
        let next = state.ordinals.entry(scope.clone()).or_insert(0);
        let ordinal = *next;
        *next += 1;
        Ticket {
            scope: scope.clone(),
            ordinal,
        }
    }

    /// How many tickets `scope` has handed out.
    #[cfg(test)]
    pub(crate) fn tickets_taken(&self, scope: &AccountId) -> u64 {
        self.state().ordinals.get(scope).copied().unwrap_or(0)
    }

    /// The stream of `fault`'s draw for the request of `ticket`.
    pub(crate) fn draw(&self, fault: &str, ticket: &Ticket) -> SimRng {
        self.streams.stream(&format!(
            "mock/faults/{fault}/{}/{}",
            ticket.scope.as_str(),
            ticket.ordinal
        ))
    }

    /// Whether `fault`, at probability `p`, fires for the request of `ticket`. Draws nothing
    /// when `p <= 0`.
    pub(crate) fn fires(&self, fault: &str, p: f64, ticket: &Ticket) -> bool {
        p > 0.0 && self.draw(fault, ticket).chance(p)
    }

    /// Appends a firing to the log, stamped `at`, or the last record's stamp if that is
    /// later: stamps never decrease in log order.
    pub(crate) fn record(&self, at: SimTime, kind: FaultKind, subject: &str, detail: String) {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let at = log.records().last().map_or(at, |last| last.at.max(at));
        log.push(FaultRecord {
            at,
            kind,
            subject: subject.to_string(),
            detail,
        });
    }

    /// Every firing so far, in firing order.
    pub(crate) fn log(&self) -> Vec<FaultRecord> {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .records()
            .to_vec()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    fn platform() -> AccountId {
        AccountId::parse("acct_1PlatformMock000").unwrap()
    }

    /// The draw is the world's named-stream hash, pinned: a change of the hash would move
    /// every test's failing requests.
    #[test]
    fn a_draw_is_pinned_by_seed_scope_ordinal_and_name() {
        let faults = Faults::new(7, FaultsConfig::default(), Duration::from_secs(300));
        let ticket = |ordinal| Ticket {
            scope: platform(),
            ordinal,
        };
        let u = faults.draw("error500", &ticket(3)).uniform();
        let same = RngStreams::new(7)
            .stream("mock/faults/error500/acct_1PlatformMock000/3")
            .uniform();
        assert_eq!(u, same);
        assert_eq!(u, 0.8628080323420397);
        assert_ne!(u, faults.draw("error503", &ticket(3)).uniform());
        assert_ne!(u, faults.draw("error500", &ticket(4)).uniform());
        // Probability 0 never fires, 1 always does.
        assert!(!faults.fires("error500", 0.0, &ticket(3)));
        assert!(faults.fires("error500", 1.0, &ticket(3)));
    }

    /// A later fault draws by the tickets the framework hands out, under its own name,
    /// with no change to the transport faults.
    #[test]
    fn a_new_fault_draws_by_ticket_under_its_own_name() {
        let faults = Faults::new(7, FaultsConfig::default(), Duration::from_secs(300));
        let other = AccountId::parse("acct_1Connected000001").unwrap();
        let a = faults.ticket(&platform());
        let b = faults.ticket(&other);
        let c = faults.ticket(&platform());
        assert_eq!((a.ordinal, b.ordinal, c.ordinal), (0, 0, 1));
        let made_up = |t: &Ticket| faults.draw("made-up-fault", t).uniform();
        let name = |t: &Ticket| {
            RngStreams::new(7)
                .stream(&format!(
                    "mock/faults/made-up-fault/{}/{}",
                    t.scope.as_str(),
                    t.ordinal
                ))
                .uniform()
        };
        assert_eq!(made_up(&c), name(&c));
        assert_ne!(made_up(&a), made_up(&c));
        assert_ne!(made_up(&a), made_up(&b));
        assert_ne!(made_up(&c), faults.draw("error500", &c).uniform());
    }

    #[test]
    fn log_stamps_never_decrease() {
        let faults = Faults::new(7, FaultsConfig::default(), Duration::from_secs(300));
        faults.record(
            SimTime(2_000),
            FaultKind::Error500,
            "req_a",
            "a".to_string(),
        );
        faults.record(
            SimTime(1_000),
            FaultKind::Error500,
            "req_b",
            "b".to_string(),
        );
        faults.record(
            SimTime(3_000),
            FaultKind::Error500,
            "req_c",
            "c".to_string(),
        );
        let at: Vec<i64> = faults.log().iter().map(|r| r.at.0).collect();
        assert_eq!(at, [2_000, 2_000, 3_000]);
    }
}
