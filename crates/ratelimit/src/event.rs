//! The events of the limiter (design section 12.1).

use std::sync::Arc;

use tokio::time::Instant;

use crate::config::ConfigError;
use crate::limit::LimitKey;
use crate::tree::NodePath;

/// An event that the limiter sends, so that the host can log it.
#[derive(Debug, Clone, PartialEq)]
pub enum LimiterEvent {
    /// The current rate of an adaptive limit changed: after a decrease, after a slow start,
    /// or when an increase reaches the ceiling.
    RateChanged {
        limit: LimitKey,
        rate: f64,
    },
    /// The current concurrency limit of an adaptive limit changed: after a decrease, or when an
    /// increase reaches the ceiling.
    ConcurrencyChanged {
        limit: LimitKey,
        max: u32,
    },
    BreakerOpened {
        node: NodePath,
        until: Instant,
    },
    BreakerHalfOpen {
        node: NodePath,
    },
    BreakerClosed {
        node: NodePath,
    },
    NodeBackedOff {
        node: NodePath,
        until: Instant,
    },
    /// An `Effect::Backoff` did nothing.
    BackoffIgnored {
        node: NodePath,
        reason: BackoffIgnoredReason,
    },
    ConfigApplied,
    ConfigRejected {
        error: ConfigError,
    },
}

/// Why an `Effect::Backoff` did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackoffIgnoredReason {
    /// The node has no `backoff` setting.
    NotConfigured,
    /// No node has the path of the effect.
    NoSuchNode,
}

/// Receives the events. The limiter calls it outside its lock. It must not block.
pub type EventSink = Arc<dyn Fn(LimiterEvent) + Send + Sync>;
