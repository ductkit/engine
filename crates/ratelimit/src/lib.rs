//! A generic rate limiter: a scheduling tree that decides which waiting request goes next, and
//! named limits (token buckets and concurrency limits) that decide when it can go. It adapts its
//! rates to the outcomes that the caller reports, and it has circuit breakers, node backoffs and
//! retry budgets. It knows nothing about Stripe. The design is
//! `docs/2026-12-12-rate-limiter-design.md`.

pub mod config;
mod event;
mod limit;
mod limiter;
mod policy;
mod recovery;
mod state;
mod tree;

pub use config::{
    AdaptConfig, BackoffConfig, BreakerConfig, ConcurrencyConfig, ConfigError, ConfigProblem,
    LimitConfig, LimiterConfig, NodeConfig, Policy, RateConfig, RetryBudgetConfig,
};
pub use event::{BackoffIgnoredReason, EventSink, LimiterEvent};
pub use limit::LimitKey;
pub use limiter::{
    AcquireError, BreakerSnapshot, Effect, Health, LimitSnapshot, Limiter, NodeSnapshot, Outcome,
    Permit, Request, Snapshot,
};
pub use recovery::full_jitter;
pub use tree::NodePath;
