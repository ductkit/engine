//! The breaker, the node backoff, the retry budget and `full_jitter` (design section 7).

use std::collections::VecDeque;
use std::time::Duration;

use rand::{Rng, RngExt};
use tokio::time::Instant;

use crate::config::{BackoffConfig, BreakerConfig, RetryBudgetConfig};
use crate::limiter::Health;

/// The delay of a retry with full jitter: a random duration in `[0, min(cap, base × 2^attempt)]`.
pub fn full_jitter(base: Duration, cap: Duration, attempt: u32, rng: &mut impl Rng) -> Duration {
    let factor = 1u128.checked_shl(attempt).unwrap_or(u128::MAX);
    let bound = base
        .as_nanos()
        .saturating_mul(factor)
        .min(cap.as_nanos())
        .min(u128::from(u64::MAX)) as u64;
    Duration::from_nanos(rng.random_range(0..=bound))
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The state of a breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BreakerState {
    Closed,
    Open {
        until: Instant,
    },
    /// `probe` is the number of the grant of the probe, while the probe is in flight.
    HalfOpen {
        probe: Option<u64>,
    },
}

/// What an outcome did to a breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transition {
    Opened(Instant),
    Closed,
}

/// A circuit breaker (design section 7.1).
#[derive(Debug)]
pub(crate) struct Breaker {
    pub state: BreakerState,
    /// The recent outcomes while closed: true for a fault.
    window: VecDeque<bool>,
    /// The number of times that the breaker opened in a row.
    opened: u32,
    /// The breaker ignores the outcomes of grants with a lower number: they are from before
    /// the last close.
    counts_from: u64,
}

impl Breaker {
    pub fn new(next_seq: u64) -> Breaker {
        Breaker {
            state: BreakerState::Closed,
            window: VecDeque::new(),
            opened: 0,
            counts_from: next_seq,
        }
    }

    /// True if the breaker lets a request through: it is closed, or it is half-open with no
    /// probe in flight.
    pub fn eligible(&self) -> bool {
        match self.state {
            BreakerState::Closed => true,
            BreakerState::Open { .. } => false,
            BreakerState::HalfOpen { probe } => probe.is_none(),
        }
    }

    /// Goes to half-open when the open time has passed. Returns true if it did.
    pub fn tick(&mut self, now: Instant) -> bool {
        match self.state {
            BreakerState::Open { until } if until <= now => {
                self.state = BreakerState::HalfOpen { probe: None };
                true
            }
            _ => false,
        }
    }

    /// The end of the open state, if the breaker is open.
    pub fn open_until(&self) -> Option<Instant> {
        match self.state {
            BreakerState::Open { until } => Some(until),
            _ => None,
        }
    }

    /// A grant went through the breaker. If the breaker is half-open, the grant is the probe.
    pub fn on_grant(&mut self, seq: u64) {
        if self.state == (BreakerState::HalfOpen { probe: None }) {
            self.state = BreakerState::HalfOpen { probe: Some(seq) };
        }
    }

    /// The grant has no outcome: the caller dropped its permit, or never received the grant.
    /// If it was the probe, the next grant is a new probe.
    pub fn on_lost(&mut self, seq: u64) {
        if self.state == (BreakerState::HalfOpen { probe: Some(seq) }) {
            self.state = BreakerState::HalfOpen { probe: None };
        }
    }

    /// Counts an outcome. While the breaker is open or half-open, only the probe's outcome counts.
    pub fn on_outcome(
        &mut self,
        cfg: &BreakerConfig,
        seq: u64,
        health: Health,
        now: Instant,
        next_seq: u64,
        rng: &mut impl Rng,
    ) -> Option<Transition> {
        match self.state {
            BreakerState::HalfOpen { probe: Some(p) } if p == seq => match health {
                Health::Success => {
                    self.state = BreakerState::Closed;
                    self.opened = 0;
                    self.window.clear();
                    self.counts_from = next_seq;
                    Some(Transition::Closed)
                }
                Health::Fault => {
                    self.opened += 1;
                    Some(self.open(cfg, now, rng))
                }
                Health::Neutral => {
                    self.state = BreakerState::HalfOpen { probe: None };
                    None
                }
            },
            BreakerState::Closed if seq >= self.counts_from && health != Health::Neutral => {
                self.window.push_back(health == Health::Fault);
                while self.window.len() > cfg.window as usize {
                    self.window.pop_front();
                }
                let faults = self.window.iter().filter(|f| **f).count();
                let ratio = faults as f64 / self.window.len() as f64;
                if faults >= cfg.min_failures as usize && ratio >= cfg.failure_ratio {
                    Some(self.open(cfg, now, rng))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn open(&mut self, cfg: &BreakerConfig, now: Instant, rng: &mut impl Rng) -> Transition {
        let until = now + full_jitter(ms(cfg.base_ms), ms(cfg.cap_ms), self.opened, rng);
        self.state = BreakerState::Open { until };
        self.window.clear();
        Transition::Opened(until)
    }
}

/// The backoff of a node (design section 7.2).
#[derive(Debug, Default)]
pub(crate) struct Backoff {
    /// The end of the last backoff.
    pub until: Option<Instant>,
    /// The number of backoffs since the last success.
    k: u32,
    /// The number of the first grant after the start of the last backoff.
    mark: Option<u64>,
}

impl Backoff {
    /// True if no backoff is active.
    pub fn eligible(&self, now: Instant) -> bool {
        self.until.is_none_or(|u| u <= now)
    }

    /// The end of the backoff, if it is active.
    pub fn active(&self, now: Instant) -> Option<Instant> {
        self.until.filter(|u| *u > now)
    }

    /// Starts or extends a backoff because of a grant. A grant from before the start of the
    /// last backoff does nothing: one burst of errors counts once. Returns the end of the
    /// backoff if it changed.
    pub fn start(
        &mut self,
        cfg: &BackoffConfig,
        seq: u64,
        now: Instant,
        next_seq: u64,
        rng: &mut impl Rng,
    ) -> Option<Instant> {
        if self.mark.is_some_and(|m| seq < m) {
            return None;
        }
        let until = now + full_jitter(ms(cfg.base_ms), ms(cfg.cap_ms), self.k, rng);
        self.k = self.k.saturating_add(1);
        self.mark = Some(next_seq);
        let until = self.until.map_or(until, |u| u.max(until));
        self.until = Some(until);
        Some(until)
    }

    /// A success resets the count, if its grant is from after the start of the last backoff.
    pub fn on_success(&mut self, seq: u64) {
        if self.mark.is_none_or(|m| seq >= m) {
            self.k = 0;
        }
    }
}

/// A retry budget (design section 7.3).
#[derive(Debug)]
pub(crate) struct RetryBudget {
    pub tokens: f64,
    last: Instant,
}

impl RetryBudget {
    pub fn new(cfg: &RetryBudgetConfig, now: Instant) -> RetryBudget {
        RetryBudget {
            tokens: cfg.max,
            last: now,
        }
    }

    /// Adds `min_per_second` for each second since the last refill, up to `max`.
    pub fn refill(&mut self, cfg: &RetryBudgetConfig, now: Instant) {
        if now > self.last {
            let dt = (now - self.last).as_secs_f64();
            self.tokens = (self.tokens + cfg.min_per_second * dt).min(cfg.max);
            self.last = now;
        }
    }

    /// Adds an amount, up to `max`. Returns the amount that it added.
    pub fn add(&mut self, cfg: &RetryBudgetConfig, amount: f64) -> f64 {
        let old = self.tokens;
        self.tokens = (self.tokens + amount).min(cfg.max).max(old);
        self.tokens - old
    }
}
