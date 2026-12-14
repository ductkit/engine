//! The webhook faults (spec 10): duplicates, the reorder window, outages, automatic disabling,
//! signature skew and invalid signatures. They change what a destination receives and when,
//! never the truth, and never a delivery's body.
//!
//! - **Draws.** Each fault draws from its own stream, through the world's named-stream
//!   mechanism (`RngStreams`), named by the fault, the event's scope, its place among that
//!   scope's events (from 1, as `event_visibility.rs` counts it) and the destination's name:
//!   `mock/webhook-faults/<fault>/<scope>/<n>/<destination>`, and for a per-attempt draw
//!   `mock/webhook-faults/<fault>/<scope>/<n>/<copy>/<attempt>/<destination>`, `copy` being 0
//!   for the delivery and 1 for its duplicate. The destination comes last, so any name parses
//!   back unambiguously. So one fault's setting never changes another's draws, a destination
//!   never changes another's, a scope's activity never changes another scope's, and the
//!   prefix is neither the request faults' `mock/faults/` nor the event faults'
//!   `mock/events/`. A probability of 0, or a zero window, draws nothing.
//! - **When decided.** The duplicate, the jitter and the signature probabilities are decided
//!   when the delivery is scheduled (when the event is matched to the destination), under the
//!   settings then in force, and kept with the job: a later `update_faults` applies to
//!   deliveries scheduled after it. The signature faults are then drawn per attempt (keyed by
//!   the attempt's number), so a refused attempt can be followed by a clean retry.
//! - **Destination state.** An outage and a disabled destination are per destination,
//!   behind the world lock with the queue (`DestinationState`); disabling follows the
//!   `disable_after` in force when an attempt's outcome is recorded.

use std::collections::VecDeque;
use std::time::Duration;

use ductkit_stripe_world::{AccountId, Distribution, RngStreams, SimRng, SimTime};

/// The most `webhooks.reorder_window`, in simulated time. Deliveries swap within seconds
/// (F.5); `settle` must wait the window out, so the bound keeps it short.
pub const MAX_REORDER_WINDOW: Duration = Duration::from_secs(3600);

/// The most `webhooks.disable_after.within`, in simulated time: longer than the 3 days of
/// retries, so a rule can span them.
pub const MAX_DISABLE_WITHIN: Duration = Duration::from_secs(30 * 86_400);

/// The most `webhooks.clock_skew.max`: how far into the past a skewed `t` may go.
pub const MAX_CLOCK_SKEW: Duration = Duration::from_secs(86_400);

/// The most `webhooks.signature_tolerance`; it is at least 1 s.
pub const MAX_SIGNATURE_TOLERANCE: Duration = Duration::from_secs(3600);

/// The webhook faults' settings (spec 12.3: in TOML, keys of the `[webhooks]` block). Every
/// fault is off by default.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WebhookFaults {
    /// The probability, per delivery, of a second delivery of the same event to the same
    /// destination; in 0..=1.
    pub duplicate_probability: f64,
    /// Each delivery's first attempt is due a further jitter uniform in whole milliseconds
    /// from 0 to this; at most `MAX_REORDER_WINDOW`.
    pub reorder_window: Duration,
    /// Disables a destination after consecutive failed attempts; `None` never does.
    pub disable_after: Option<DisableAfter>,
    /// Signs an attempt with a `t` outside the tolerance.
    pub clock_skew: ClockSkew,
    /// The probability, per attempt, that every `v1` of the signature is wrong; in 0..=1.
    pub invalid_signature_probability: f64,
}

/// A destination is disabled when its last `failures` attempts all failed, the first of them
/// sent at most `within` (simulated) before the last. TOML: `disable_after = { failures,
/// within }`, both keys required.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisableAfter {
    /// At least 1.
    pub failures: u32,
    /// Longer than 0, at most `MAX_DISABLE_WITHIN`.
    pub within: Duration,
}

/// With `probability`, per attempt, the signature's `t` is shifted into the past by a whole
/// number of seconds drawn uniformly from just past `signature_tolerance` to `max`, and
/// signed with the shifted `t`: the signature is valid, for a time a verifying consumer
/// refuses as too old. TOML: `clock_skew = { probability, max }`, both keys required.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ClockSkew {
    /// In 0..=1.
    pub probability: f64,
    /// At most `MAX_CLOCK_SKEW`; when `probability` is above 0, more than
    /// `signature_tolerance` in whole seconds, so every shift falls outside it.
    pub max: Duration,
}

/// What a destination's state is now, as `MockStripe::destination_status` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DestinationStatus {
    /// Disabled after repeated failures, until `enable_destination`.
    pub disabled: bool,
    /// In an outage, between `start_outage` and `end_outage`.
    pub outage: bool,
}

impl WebhookFaults {
    /// Checks the values against the `signature_tolerance` in force; the error is the TOML
    /// key path and a message.
    pub(crate) fn check(&self, tolerance: Duration) -> Result<(), (String, String)> {
        let fail = |key: &str, message: String| Err((key.to_string(), message));
        let WebhookFaults {
            duplicate_probability,
            reorder_window,
            disable_after,
            clock_skew,
            invalid_signature_probability,
        } = self;
        for (key, p) in [
            ("webhooks.duplicate_probability", *duplicate_probability),
            ("webhooks.clock_skew.probability", clock_skew.probability),
            (
                "webhooks.invalid_signature_probability",
                *invalid_signature_probability,
            ),
        ] {
            if !(0.0..=1.0).contains(&p) {
                return fail(key, format!("must be between 0 and 1, got {p}"));
            }
        }
        if *reorder_window > MAX_REORDER_WINDOW {
            return fail(
                "webhooks.reorder_window",
                format!(
                    "must be at most {MAX_REORDER_WINDOW:?} of simulated time, got {reorder_window:?}"
                ),
            );
        }
        if let Some(DisableAfter { failures, within }) = disable_after {
            if *failures == 0 {
                return fail(
                    "webhooks.disable_after.failures",
                    "must be at least 1".to_string(),
                );
            }
            if within.is_zero() || *within > MAX_DISABLE_WITHIN {
                return fail(
                    "webhooks.disable_after.within",
                    format!(
                        "must be longer than 0 and at most {MAX_DISABLE_WITHIN:?}, got {within:?}"
                    ),
                );
            }
        }
        if clock_skew.max > MAX_CLOCK_SKEW {
            return fail(
                "webhooks.clock_skew.max",
                format!(
                    "must be at most {MAX_CLOCK_SKEW:?}, got {:?}",
                    clock_skew.max
                ),
            );
        }
        if clock_skew.probability > 0.0 && clock_skew.max.as_secs() <= tolerance.as_secs() {
            return fail(
                "webhooks.clock_skew.max",
                format!(
                    "must exceed webhooks.signature_tolerance ({tolerance:?}) by at least 1s, so \
                     every skew falls outside it; got {:?}",
                    clock_skew.max
                ),
            );
        }
        Ok(())
    }
}

/// Checks `webhooks.signature_tolerance`: at least 1 s, at most `MAX_SIGNATURE_TOLERANCE`.
pub(crate) fn check_tolerance(tolerance: Duration) -> Result<(), String> {
    if tolerance < Duration::from_secs(1) || tolerance > MAX_SIGNATURE_TOLERANCE {
        return Err(format!(
            "must be at least 1s and at most {MAX_SIGNATURE_TOLERANCE:?}, got {tolerance:?}"
        ));
    }
    Ok(())
}

/// A delivery's place for its draws: the event's scope and its place there (from 1), and
/// the destination's name.
pub(crate) struct DeliveryKey<'a> {
    pub(crate) scope: &'a AccountId,
    pub(crate) n: u64,
    pub(crate) destination: &'a str,
}

/// The draw names.
const DUPLICATE: &str = "duplicate";
const DUPLICATE_DELAY: &str = "duplicate_delay";
const REORDER: &str = "reorder";
const CLOCK_SKEW: &str = "clock_skew";
const CLOCK_SKEW_SHIFT: &str = "clock_skew_shift";
const INVALID_SIGNATURE: &str = "invalid_signature";

/// The stream of `fault`'s draw for the delivery of `key`.
fn draw(streams: &RngStreams, fault: &str, key: &DeliveryKey) -> SimRng {
    streams.stream(&format!(
        "mock/webhook-faults/{fault}/{}/{}/{}",
        key.scope.as_str(),
        key.n,
        key.destination
    ))
}

/// The stream of `fault`'s draw for attempt `attempt` (from 1) of the delivery `copy` (0 the
/// delivery, 1 its duplicate) of `key`.
fn draw_attempt(
    streams: &RngStreams,
    fault: &str,
    key: &DeliveryKey,
    copy: u8,
    attempt: u32,
) -> SimRng {
    streams.stream(&format!(
        "mock/webhook-faults/{fault}/{}/{}/{copy}/{attempt}/{}",
        key.scope.as_str(),
        key.n,
        key.destination
    ))
}

/// The signature faults' settings a delivery was scheduled under, kept with its job (and its
/// duplicate's).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SignatureOdds {
    skew: ClockSkew,
    invalid: f64,
}

/// What was decided for a delivery when it was scheduled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Scheduled {
    /// Added to the first attempt's due time.
    pub(crate) jitter: Duration,
    /// A duplicate delivery, its first attempt due this long after the delivery's.
    pub(crate) duplicate: Option<Duration>,
    pub(crate) odds: SignatureOdds,
}

/// The decisions for the delivery of `key`, under `cfg`; the duplicate's delay drawn from
/// `delay` (the config's `delivery_delay`) on its own stream.
pub(crate) fn schedule(
    cfg: &WebhookFaults,
    delay: &Distribution,
    streams: &RngStreams,
    key: &DeliveryKey,
) -> Scheduled {
    let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    let jitter = if cfg.reorder_window.is_zero() {
        Duration::ZERO
    } else {
        let w = ms(cfg.reorder_window);
        Duration::from_millis(draw(streams, REORDER, key).range(0..=w))
    };
    let p = cfg.duplicate_probability;
    let duplicate = (p > 0.0 && draw(streams, DUPLICATE, key).chance(p))
        .then(|| delay.sample(&mut draw(streams, DUPLICATE_DELAY, key)));
    Scheduled {
        jitter,
        duplicate,
        odds: SignatureOdds {
            skew: cfg.clock_skew,
            invalid: cfg.invalid_signature_probability,
        },
    }
}

/// What is wrong with one attempt's signature.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignatureFault {
    /// `t` is this many seconds before the real time.
    pub(crate) skew_secs: Option<u64>,
    /// Every `v1` is wrong; `t` is as it would be.
    pub(crate) invalid: bool,
}

/// The signature faults of attempt `attempt` of the delivery `copy` of `key`, under the odds
/// it was scheduled with. A skew is a whole number of seconds from just past `tolerance` to
/// the skew's `max`, always into the past: Stripe's libraries refuse only an old `t` (a `t`
/// in the future passes, as `verify_signature` does), so a forward shift would fail no
/// verification.
pub(crate) fn signature(
    odds: &SignatureOdds,
    tolerance: Duration,
    streams: &RngStreams,
    key: &DeliveryKey,
    copy: u8,
    attempt: u32,
) -> SignatureFault {
    let fires =
        |fault, p: f64| p > 0.0 && draw_attempt(streams, fault, key, copy, attempt).chance(p);
    let skew_secs = fires(CLOCK_SKEW, odds.skew.probability).then(|| {
        let low = tolerance.as_secs() + 1;
        let high = odds.skew.max.as_secs().max(low);
        draw_attempt(streams, CLOCK_SKEW_SHIFT, key, copy, attempt).range(low..=high)
    });
    SignatureFault {
        skew_secs,
        invalid: fires(INVALID_SIGNATURE, odds.invalid),
    }
}

/// One destination's outage and disabled state, and its current run of failed attempts.
#[derive(Default)]
pub(crate) struct DestinationState {
    pub(crate) outage: bool,
    pub(crate) disabled: bool,
    /// The send times of the latest consecutive failed attempts, at most `failures` of them,
    /// counted while a `disable_after` is in force.
    failures: VecDeque<SimTime>,
}

impl DestinationState {
    pub(crate) fn status(&self) -> DestinationStatus {
        DestinationStatus {
            disabled: self.disabled,
            outage: self.outage,
        }
    }

    /// Notes an attempt's outcome, sent at `at`, under the rule in force: whether this
    /// failure disables the destination. A success ends the run; with no rule, nothing is
    /// counted.
    pub(crate) fn note(&mut self, failed: bool, at: SimTime, rule: Option<DisableAfter>) -> bool {
        let Some(rule) = rule.filter(|_| failed) else {
            self.failures.clear();
            return false;
        };
        self.failures.push_back(at);
        while self.failures.len() > rule.failures as usize {
            self.failures.pop_front();
        }
        let first = *self.failures.front().expect("just pushed");
        let disables = self.failures.len() == rule.failures as usize
            && at.0.saturating_sub(first.0)
                <= i64::try_from(rule.within.as_millis()).unwrap_or(i64::MAX);
        if disables {
            self.disabled = true;
            self.failures.clear();
        }
        disables
    }

    /// Enabled again, with a new run.
    pub(crate) fn enable(&mut self) {
        self.disabled = false;
        self.failures.clear();
    }
}

/// How a record names a delivery: `destination <name>`, then `, duplicate delivery` for a
/// duplicate, then `, attempt <n>` for an attempt.
pub(crate) fn who(destination: &str, copy: u8, attempt: Option<u32>) -> String {
    let mut s = format!("destination {destination}");
    if copy == 1 {
        s.push_str(", duplicate delivery");
    }
    if let Some(n) = attempt {
        s.push_str(&format!(", attempt {n}"));
    }
    s
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    fn platform() -> AccountId {
        AccountId::parse("acct_1PlatformMock000").unwrap()
    }

    fn key<'a>(scope: &'a AccountId, n: u64, destination: &'a str) -> DeliveryKey<'a> {
        DeliveryKey {
            scope,
            n,
            destination,
        }
    }

    /// The draws are pinned to their stream names; each fault, destination, event and
    /// attempt has its own.
    #[test]
    fn draws_are_named_by_fault_scope_event_and_destination() {
        let streams = RngStreams::new(7);
        let p = platform();
        let cfg = WebhookFaults {
            reorder_window: Duration::from_secs(5),
            ..WebhookFaults::default()
        };
        let none = Distribution::Fixed { ms: 0 };
        let jitter = schedule(&cfg, &none, &streams, &key(&p, 3, "a")).jitter;
        let want = RngStreams::new(7)
            .stream("mock/webhook-faults/reorder/acct_1PlatformMock000/3/a")
            .range(0..=5_000);
        assert_eq!(jitter, Duration::from_millis(want));
        let other = |n, d| schedule(&cfg, &none, &streams, &key(&p, n, d)).jitter;
        assert_ne!(jitter, other(3, "b"));
        assert_ne!(jitter, other(4, "a"));
        // Defaults draw nothing and decide nothing.
        let off = schedule(&WebhookFaults::default(), &none, &streams, &key(&p, 3, "a"));
        assert_eq!(off.jitter, Duration::ZERO);
        assert_eq!(off.duplicate, None);
        assert_eq!(
            signature(
                &off.odds,
                Duration::from_secs(300),
                &streams,
                &key(&p, 3, "a"),
                0,
                1
            ),
            SignatureFault::default()
        );
    }

    #[test]
    fn a_skew_falls_outside_the_tolerance_and_attempts_draw_apart() {
        let streams = RngStreams::new(7);
        let p = platform();
        let odds = SignatureOdds {
            skew: ClockSkew {
                probability: 1.0,
                max: Duration::from_secs(301),
            },
            invalid: 0.0,
        };
        let tolerance = Duration::from_secs(300);
        for attempt in 1..20 {
            let s = signature(&odds, tolerance, &streams, &key(&p, 1, "a"), 0, attempt);
            assert_eq!(s.skew_secs, Some(301));
            assert!(!s.invalid);
        }
        let half = SignatureOdds {
            skew: ClockSkew {
                probability: 0.5,
                max: Duration::from_secs(3600),
            },
            invalid: 0.5,
        };
        let draws: Vec<SignatureFault> = (1..40)
            .map(|a| signature(&half, tolerance, &streams, &key(&p, 1, "a"), 0, a))
            .collect();
        assert!(draws.iter().any(|s| s.skew_secs.is_some()));
        assert!(draws.iter().any(|s| s.skew_secs.is_none()));
        assert!(draws.iter().any(|s| s.invalid) && draws.iter().any(|s| !s.invalid));
        let dup: Vec<SignatureFault> = (1..40)
            .map(|a| signature(&half, tolerance, &streams, &key(&p, 1, "a"), 1, a))
            .collect();
        assert_ne!(draws, dup, "a duplicate's attempts draw on their own");
    }

    #[test]
    fn consecutive_failures_within_the_window_disable() {
        let rule = Some(DisableAfter {
            failures: 3,
            within: Duration::from_secs(60),
        });
        let s = |secs: i64| SimTime(secs * 1000);
        let mut d = DestinationState::default();
        assert!(!d.note(true, s(0), rule));
        assert!(!d.note(true, s(10), rule));
        // A success ends the run.
        assert!(!d.note(false, s(20), rule));
        assert!(!d.note(true, s(30), rule));
        assert!(!d.note(true, s(40), rule));
        assert!(d.note(true, s(90), rule), "30 s to 90 s is within 60 s");
        assert!(d.disabled);
        d.enable();
        assert!(!d.disabled);
        // Too slow: the oldest of the last three is more than 60 s before the newest.
        assert!(!d.note(true, s(100), rule));
        assert!(!d.note(true, s(140), rule));
        assert!(!d.note(true, s(161), rule));
        assert!(d.note(true, s(162), rule), "140 s to 162 s");
        // Without a rule nothing is counted.
        let mut d = DestinationState::default();
        for i in 0..10 {
            assert!(!d.note(true, s(i), None));
        }
        assert!(!d.note(true, s(10), rule));
    }
}
