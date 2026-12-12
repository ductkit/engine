//! The token bucket, the concurrency limit and AIMD (design section 5).

use std::time::Duration;

use tokio::time::Instant;

use crate::config::{AdaptConfig, ConcurrencyConfig, LimitConfig, RateConfig};
use crate::event::LimiterEvent;

/// The key of a limit, for example `account` or `endpoint:/v1/search`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LimitKey(String);

impl LimitKey {
    pub fn new(s: impl Into<String>) -> Self {
        LimitKey(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for LimitKey {
    fn from(s: &str) -> Self {
        LimitKey(s.to_owned())
    }
}

impl From<String> for LimitKey {
    fn from(s: String) -> Self {
        LimitKey(s)
    }
}

impl From<&LimitKey> for LimitKey {
    fn from(s: &LimitKey) -> Self {
        s.clone()
    }
}

impl std::fmt::Display for LimitKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A small tolerance for the float arithmetic of the tokens.
const EPSILON: f64 = 1e-9;

/// The state of one limit.
#[derive(Debug)]
pub(crate) struct Limit {
    pub cfg: LimitConfig,
    /// The prefix of the template that made this limit, if a template made it.
    pub template: Option<String>,
    pub bucket: Option<Bucket>,
    pub concurrency: Option<Concurrency>,
    /// The permits in flight that use this limit.
    pub in_flight: u32,
    pub last_used: Instant,
}

/// The AIMD state of an adaptive rate or concurrency limit (design sections 5.1 and 5.2).
#[derive(Debug)]
pub(crate) struct Aimd {
    pub cfg: AdaptConfig,
    /// The number of the first grant after the last decrease. A grant with a lower number
    /// does not decrease again: one burst of errors counts once.
    mark: u64,
    /// The start of the current increase interval.
    start: Instant,
    /// The current interval has a success.
    success: bool,
}

impl Aimd {
    fn new(cfg: AdaptConfig, now: Instant) -> Aimd {
        Aimd {
            cfg,
            mark: 0,
            start: now,
            success: false,
        }
    }

    fn interval(&self) -> Duration {
        Duration::from_millis(self.cfg.increase_interval_ms)
    }

    /// The end of the current interval, if it is at or before `now`.
    fn ended(&self, now: Instant) -> Option<Instant> {
        let end = self.start + self.interval();
        (end <= now).then_some(end)
    }

    /// Closes the interval that ended at `end`. Returns true if it had a success. The intervals
    /// after it, up to `now`, had no success, so it goes to the interval that holds `now`.
    fn close(&mut self, end: Instant, now: Instant) -> bool {
        let success = self.success;
        self.success = false;
        let interval = self.interval().as_nanos();
        let skipped = (now - end).as_nanos() / interval;
        self.start =
            end + Duration::from_nanos((skipped * interval).min(u128::from(u64::MAX)) as u64);
        success
    }

    /// Applies a decrease if the grant is from after the last decrease.
    fn decrease(&mut self, seq: u64, now: Instant, next_seq: u64) -> bool {
        if seq < self.mark {
            return false;
        }
        self.mark = next_seq;
        self.restart(now);
        true
    }

    /// Starts a new interval with no success.
    fn restart(&mut self, now: Instant) {
        self.start = now;
        self.success = false;
    }
}

/// A token bucket. The tokens are a float, so a rate below 1 each second is possible.
#[derive(Debug)]
pub(crate) struct Bucket {
    /// The configured rate. With AIMD, the ceiling of the current rate.
    pub ceiling: f64,
    /// The current rate, in tokens each second.
    pub rate: f64,
    pub burst: f64,
    pub tokens: f64,
    /// The time of the last refill.
    pub last: Instant,
    pub aimd: Option<Aimd>,
}

/// A concurrency limit.
#[derive(Debug)]
pub(crate) struct Concurrency {
    /// The configured maximum. With AIMD, the ceiling of the current limit.
    pub max: u32,
    /// The current limit. A float, so that an adaptive increase can be less than 1.
    pub current: f64,
    pub aimd: Option<Aimd>,
}

impl Concurrency {
    fn new(cfg: &ConcurrencyConfig, now: Instant) -> Concurrency {
        Concurrency {
            max: cfg.max,
            current: f64::from(cfg.max),
            aimd: cfg.adapt.clone().map(|a| Aimd::new(a, now)),
        }
    }

    /// The current limit as an integer, at least 1.
    pub fn limit(&self) -> u32 {
        (self.current.floor() as u32).clamp(1, self.max.max(1))
    }

    /// Applies the increases of the ended intervals. Returns the new limit if it reached the
    /// ceiling.
    fn advance(&mut self, now: Instant) -> Option<u32> {
        let a = self.aimd.as_mut()?;
        let mut reached = None;
        while let Some(end) = a.ended(now) {
            let ceiling = f64::from(self.max);
            if a.close(end, now) && self.current < ceiling {
                self.current = (self.current + a.cfg.increase).min(ceiling);
                if self.current >= ceiling {
                    reached = Some(self.max);
                }
            }
        }
        reached
    }
}

impl Bucket {
    fn new(cfg: &RateConfig, now: Instant) -> Bucket {
        Bucket {
            ceiling: cfg.rate,
            rate: cfg.rate,
            burst: cfg.burst,
            tokens: cfg.burst,
            last: now,
            aimd: cfg.adapt.clone().map(|a| Aimd::new(a, now)),
        }
    }

    fn refill(&mut self, now: Instant) {
        if now > self.last {
            let dt = (now - self.last).as_secs_f64();
            self.tokens = (self.tokens + self.rate * dt).min(self.burst);
            self.last = now;
        }
    }

    /// Adds the tokens up to `now`, at the rate of each interval, and applies the increases of
    /// the ended intervals. Returns the new rate if it reached the ceiling.
    fn advance(&mut self, now: Instant) -> Option<f64> {
        let mut reached = None;
        if let Some(mut a) = self.aimd.take() {
            while let Some(end) = a.ended(now) {
                self.refill(end);
                if a.close(end, now) && self.rate < self.ceiling {
                    self.rate = (self.rate + a.cfg.increase).min(self.ceiling);
                    if self.rate >= self.ceiling {
                        reached = Some(self.rate);
                    }
                }
            }
            self.aimd = Some(a);
        }
        self.refill(now);
        reached
    }
}

impl Limit {
    pub fn new(cfg: LimitConfig, template: Option<String>, now: Instant) -> Limit {
        let bucket = cfg.rate.as_ref().map(|r| Bucket::new(r, now));
        let concurrency = cfg.concurrency.as_ref().map(|c| Concurrency::new(c, now));
        Limit {
            cfg,
            template,
            bucket,
            concurrency,
            in_flight: 0,
            last_used: now,
        }
    }

    /// Adds the tokens of the time since the last refill, and applies the AIMD increases.
    /// Sends an event when an increase reaches the ceiling.
    pub fn advance(&mut self, now: Instant, key: &str, events: &mut Vec<LimiterEvent>) {
        if let Some(rate) = self.bucket.as_mut().and_then(|b| b.advance(now)) {
            events.push(LimiterEvent::RateChanged {
                limit: LimitKey::new(key),
                rate,
            });
        }
        if let Some(max) = self.concurrency.as_mut().and_then(|c| c.advance(now)) {
            events.push(LimiterEvent::ConcurrencyChanged {
                limit: LimitKey::new(key),
                max,
            });
        }
    }

    /// Applies a new configuration and keeps the state (design section 10.2). Call `advance`
    /// first.
    pub fn reconfigure(&mut self, cfg: LimitConfig, template: Option<String>, now: Instant) {
        self.bucket = match (self.bucket.take(), &cfg.rate) {
            (_, None) => None,
            (None, Some(r)) => Some(Bucket::new(r, now)),
            (Some(mut b), Some(r)) => {
                match &r.adapt {
                    None => {
                        b.rate = r.rate;
                        b.aimd = None;
                    }
                    Some(a) => {
                        // A rate at the old ceiling goes to the new ceiling. A rate that AIMD
                        // decreased stays, but not above the new ceiling.
                        let rate = if b.rate >= b.ceiling {
                            r.rate
                        } else {
                            b.rate.min(r.rate)
                        };
                        b.rate = rate.max(a.min).min(r.rate);
                        match &mut b.aimd {
                            Some(x) => x.cfg = a.clone(),
                            None => b.aimd = Some(Aimd::new(a.clone(), now)),
                        }
                    }
                }
                b.ceiling = r.rate;
                b.burst = r.burst;
                b.tokens = b.tokens.min(r.burst);
                Some(b)
            }
        };
        self.concurrency = match (self.concurrency.take(), &cfg.concurrency) {
            (_, None) => None,
            (None, Some(c)) => Some(Concurrency::new(c, now)),
            (Some(mut s), Some(c)) => {
                let max = f64::from(c.max);
                match &c.adapt {
                    None => {
                        s.current = max;
                        s.aimd = None;
                    }
                    Some(a) => {
                        let current = if s.current >= f64::from(s.max) {
                            max
                        } else {
                            s.current.min(max)
                        };
                        s.current = current.max(a.min).min(max);
                        match &mut s.aimd {
                            Some(x) => x.cfg = a.clone(),
                            None => s.aimd = Some(Aimd::new(a.clone(), now)),
                        }
                    }
                }
                s.max = c.max;
                Some(s)
            }
        };
        self.cfg = cfg;
        self.template = template;
    }

    /// The end of the current AIMD interval, if that end can increase the rate or the
    /// concurrency limit: the interval has a success, and the value is below its ceiling.
    pub fn next_increase(&self) -> Option<Instant> {
        let rate = self.bucket.as_ref().and_then(|b| {
            let a = b.aimd.as_ref()?;
            (a.success && b.rate < b.ceiling).then(|| a.start + a.interval())
        });
        let slots = self.concurrency.as_ref().and_then(|c| {
            let a = c.aimd.as_ref()?;
            (a.success && c.current < f64::from(c.max)).then(|| a.start + a.interval())
        });
        rate.into_iter().chain(slots).min()
    }

    /// The burst of the bucket, if the limit has one.
    pub fn burst(&self) -> Option<f64> {
        self.bucket.as_ref().map(|b| b.burst)
    }

    /// True if the limit has capacity for a request with this cost. Call `advance` first.
    pub fn has(&self, cost: u32) -> bool {
        let tokens = self
            .bucket
            .as_ref()
            .is_none_or(|b| b.tokens + EPSILON >= f64::from(cost));
        let slots = self
            .concurrency
            .as_ref()
            .is_none_or(|c| self.in_flight < c.limit());
        tokens && slots
    }

    /// The time when the bucket has the tokens for this cost, if it does not have them now.
    /// Call `advance` first.
    pub fn tokens_at(&self, cost: u32) -> Option<Instant> {
        let b = self.bucket.as_ref()?;
        let need = f64::from(cost) - b.tokens;
        if need <= EPSILON {
            return None;
        }
        let nanos = (need / b.rate * 1e9).ceil();
        Some(b.last + Duration::from_nanos(nanos.min(u64::MAX as f64) as u64))
    }

    /// Takes the tokens and one slot.
    pub fn take(&mut self, cost: u32, now: Instant) {
        if let Some(b) = &mut self.bucket {
            b.tokens -= f64::from(cost);
        }
        self.in_flight += 1;
        self.last_used = now;
    }

    /// Gives back the slot of a permit.
    pub fn release(&mut self, now: Instant) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.last_used = now;
    }

    /// Gives back the tokens of a grant that the caller did not receive, up to the burst.
    pub fn return_tokens(&mut self, cost: u32) {
        if let Some(b) = &mut self.bucket {
            b.tokens = (b.tokens + f64::from(cost)).min(b.burst);
        }
    }

    /// A success of a request that used this limit counts toward the AIMD increase.
    /// Call `advance` first, so that the success counts in the current interval.
    pub fn success(&mut self) {
        if let Some(a) = self.bucket.as_mut().and_then(|b| b.aimd.as_mut()) {
            a.success = true;
        }
        if let Some(a) = self.concurrency.as_mut().and_then(|c| c.aimd.as_mut()) {
            a.success = true;
        }
    }

    /// Decreases the current rate after a rate-limit error, once for each burst of errors.
    /// Returns the new rate if it changed. Call `advance` first.
    pub fn rate_exceeded(&mut self, seq: u64, now: Instant, next_seq: u64) -> Option<f64> {
        let b = self.bucket.as_mut()?;
        let a = b.aimd.as_mut()?;
        if !a.decrease(seq, now, next_seq) {
            return None;
        }
        let old = b.rate;
        b.rate = (b.rate * a.cfg.decrease).max(a.cfg.min);
        (b.rate != old).then_some(b.rate)
    }

    /// Decreases the current concurrency limit, once for each burst of errors. Returns the new
    /// limit if it changed. Call `advance` first.
    pub fn concurrency_exceeded(&mut self, seq: u64, now: Instant, next_seq: u64) -> Option<u32> {
        let c = self.concurrency.as_mut()?;
        let old = c.limit();
        let a = c.aimd.as_mut()?;
        if !a.decrease(seq, now, next_seq) {
            return None;
        }
        c.current = (c.current * a.cfg.decrease).max(a.cfg.min);
        (c.limit() != old).then_some(c.limit())
    }

    /// Sets the current rate to a fraction of the ceiling, after a breaker closes (slow start).
    /// Returns the new rate. Call `advance` first.
    pub fn slow_start(&mut self, fraction: f64, now: Instant) -> Option<f64> {
        let b = self.bucket.as_mut()?;
        let a = b.aimd.as_mut()?;
        b.rate = (b.ceiling * fraction).max(a.cfg.min);
        a.restart(now);
        Some(b.rate)
    }
}
