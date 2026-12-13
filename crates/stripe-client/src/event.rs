//! The events of the client (design section 10).

use std::sync::Arc;
use std::time::Duration;

use ductkit_ratelimit::LimiterEvent;

use crate::config::ConfigError;
use crate::scope::{AccountId, Scope};

/// An event that the client sends, so that the host can log it.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    /// An event of the rate limiter.
    Limiter(LimiterEvent),
    /// A request failed, and the client sends it again after `delay`. `attempt` is the number
    /// of the next attempt: 1 for the first retry.
    Retry {
        scope: Scope,
        route: String,
        attempt: u32,
        delay: Duration,
        error: String,
    },
    /// A request failed after one retry or more. `attempts` counts the first attempt too.
    GaveUp {
        scope: Scope,
        route: String,
        attempts: u32,
        error: String,
    },
    /// Stripe answered 401, and it is not `account_invalid` on a connected scope.
    Unauthorized { scope: Scope },
    /// Stripe answered 401 or 403 with the code `account_invalid` for a connected account
    /// (design section 8.1).
    AccountInvalid { account: AccountId },
    /// The `url` of a sub-list matched no known route (design section 6.3).
    UnknownRoute { url: String },
    /// A 429 had a `Stripe-Rate-Limited-Reason` that the client does not know. The client
    /// treats it as a 429 with no reason (design section 8.1). It sends this event once for
    /// each value.
    UnknownRateLimitReason { reason: String },
    /// The client applied a new configuration.
    ConfigApplied,
    /// The client kept the old configuration, because the new one is not valid.
    ConfigRejected { error: ConfigError },
}

/// Receives the events. It must not block.
pub type ClientEventSink = Arc<dyn Fn(ClientEvent) + Send + Sync>;
