//! Faults (spec 10): what a consumer sees go wrong, never a change to the truth.
//!
//! The framework every fault uses:
//!
//! - **Config.** `FaultsConfig`, one block per surface; every fault is off by default. It
//!   starts as the config's and is replaced, validated, by `MockStripe::update_faults`.
//! - **Draws.** A fault decides from its own draw, never from a shared random state, so one
//!   fault's setting cannot change another's draws. A per-request draw is `draw(fault, scope,
//!   ordinal)`: the world's named-stream mechanism (`RngStreams`: SHA-256 of the seed's 8
//!   little-endian bytes and the stream name, seeding ChaCha8) over the name
//!   `mock/faults/<fault>/<scope>/<ordinal>`, whose first value is the uniform draw. The
//!   ordinal is the request's place among its scope's requests that passed the gate's
//!   checks, counted from 0 (`transport.rs`). So the same seed and request sequence get the
//!   same draws, whatever the wall clock, the world or other scopes do. A probability of 0
//!   draws nothing.
//! - **Log.** Every firing appends a `FaultRecord` (`log.rs`).
//!
//! The faults themselves: `transport.rs` (rate limits, 500 and 503, timeouts, resets,
//! latency), called by the gate after its checks.

mod log;
pub(crate) mod transport;

pub use log::{FaultKind, FaultRecord};

use std::sync::Mutex;
use std::time::Duration;

use ductkit_stripe_world::{AccountId, Distribution, RngStreams, SimRng, SimTime};
use serde::Deserialize;

use crate::MockError;
use crate::faults::log::FaultLog;

/// Every fault's settings (spec 12.3). In TOML the API faults sit in the `[api]` block, next
/// to `keys`; the events and webhook blocks arrive with their faults.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FaultsConfig {
    pub api: ApiFaults,
    pub events: EventsConfig,
    pub webhooks: WebhookFaults,
}

/// The faults of the REST API.
#[derive(Clone, Debug, PartialEq)]
pub struct ApiFaults {
    /// A real-time sleep before the handler, drawn per request; `None` adds none.
    pub latency: Option<Distribution>,
    /// A token bucket per scope, refilled in real time; `None` limits nothing.
    pub rate_limit: Option<RateLimit>,
    /// Per-request probabilities of a drawn error.
    pub errors: ApiErrors,
    /// How long a timed-out request holds its connection before dropping it, in real time.
    pub timeout_hold: Duration,
    /// Not built yet: stale reads arrive in task 23. Must stay at its default.
    pub stale_read: StaleRead,
    /// Not built yet: pagination writes arrive in task 23. Must stay 0.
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

/// Per-request probabilities, each drawn on its own. Their sum is at most 1.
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

/// Stale reads (spec 10): built by task 23.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StaleRead {
    pub probability: f64,
    pub max_lag: Duration,
}

/// The event faults (visibility lag, late tail, same-second shuffle, retention): task 24
/// fills this block. Empty until then.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EventsConfig {}

/// The webhook faults (duplicates, reorder window, disabling, outages, signature skew): task
/// 25 fills this block. Empty until then; the delivery settings that exist are in
/// `WebhooksConfig`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WebhookFaults {}

impl FaultsConfig {
    /// Checks the values; the error is the TOML key path, such as `api.errors.p500`, and a
    /// message.
    pub(crate) fn check(&self) -> Result<(), (String, String)> {
        let fail = |key: &str, message: String| Err((key.to_string(), message));
        let ApiFaults {
            latency: _,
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
        if timeout_hold.is_zero() {
            return fail("api.timeout_hold", "must be longer than 0".to_string());
        }
        if *stale_read != StaleRead::default() {
            return fail(
                "api.stale_read",
                "stale reads are not built yet; leave the default".to_string(),
            );
        }
        if *pagination_writes != 0.0 {
            return fail(
                "api.pagination_writes",
                "pagination writes are not built yet; leave 0".to_string(),
            );
        }
        Ok(())
    }
}

/// The fault state the handle and the server share: its own locks, never the world's, so a
/// fault decision never waits on the world.
pub(crate) struct Faults {
    streams: RngStreams,
    state: Mutex<State>,
    log: Mutex<FaultLog>,
}

pub(crate) struct State {
    pub(crate) config: FaultsConfig,
    pub(crate) transport: transport::State,
}

impl Faults {
    /// The faults of a valid config, at its seed.
    pub(crate) fn new(seed: u64, config: FaultsConfig) -> Faults {
        Faults {
            streams: RngStreams::new(seed),
            state: Mutex::new(State {
                config,
                transport: transport::State::default(),
            }),
            log: Mutex::new(FaultLog::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        // Nothing panics while it is held; a poisoned lock's state is whole.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Applies `f` to a copy of the settings and, if the result is valid, puts it in place
    /// at once; an invalid result changes nothing.
    pub(crate) fn update(&self, f: impl FnOnce(&mut FaultsConfig)) -> Result<(), MockError> {
        let mut state = self.state();
        let mut config = state.config.clone();
        f(&mut config);
        config
            .check()
            .map_err(|(key, message)| MockError::Config { key, message })?;
        let rate_limit_changed = config.api.rate_limit != state.config.api.rate_limit;
        state.config = config;
        if rate_limit_changed {
            state.transport.reset_buckets();
        }
        Ok(())
    }

    /// The stream of `fault`'s draw for the request with `ordinal` in `scope`.
    pub(crate) fn draw(&self, fault: &str, scope: &AccountId, ordinal: u64) -> SimRng {
        self.streams
            .stream(&format!("mock/faults/{fault}/{}/{ordinal}", scope.as_str()))
    }

    /// Whether `fault`, at probability `p`, fires for the request with `ordinal` in `scope`.
    /// Draws nothing when `p <= 0`.
    pub(crate) fn fires(&self, fault: &str, p: f64, scope: &AccountId, ordinal: u64) -> bool {
        p > 0.0 && self.draw(fault, scope, ordinal).chance(p)
    }

    /// Appends a firing to the log.
    pub(crate) fn record(&self, at: SimTime, kind: FaultKind, subject: &str, detail: String) {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(FaultRecord {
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
    use super::*;

    /// The draw is the world's named-stream hash, pinned: a change of the hash would move
    /// every test's failing requests.
    #[test]
    fn a_draw_is_pinned_by_seed_scope_ordinal_and_name() {
        let faults = Faults::new(7, FaultsConfig::default());
        let scope = AccountId::parse("acct_1PlatformMock000").unwrap();
        let u = faults.draw("error500", &scope, 3).uniform();
        let same = RngStreams::new(7)
            .stream("mock/faults/error500/acct_1PlatformMock000/3")
            .uniform();
        assert_eq!(u, same);
        assert_eq!(u, 0.8628080323420397);
        assert_ne!(u, faults.draw("error503", &scope, 3).uniform());
        assert_ne!(u, faults.draw("error500", &scope, 4).uniform());
        // Probability 0 never fires, 1 always does.
        assert!(!faults.fires("error500", 0.0, &scope, 3));
        assert!(faults.fires("error500", 1.0, &scope, 3));
    }
}
