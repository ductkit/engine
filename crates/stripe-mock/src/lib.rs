//! A mock of the Stripe API for tests: configuration, the handle a test holds, and a
//! read-only HTTP server that serves the simulated world of `ductkit-stripe-world`, and truth
//! reads of that world rendered per API version, and its events rendered when served and
//! delivered to webhook destinations.

mod api;
pub mod claims;
mod clock;
mod config;
mod delivery;
mod events;
mod faults;
mod handle;
mod settle;
mod truth;

use std::fmt;

pub use config::{
    ApiConfig, ClockConfig, ClockMode, Config, DestinationConfig, MAX_CLOCK_START,
    MAX_DELIVERY_DELAY, MAX_DUNNING_DELAY, MAX_HISTORY_DURATION, MAX_HISTORY_SCALE,
    MAX_HTTP_TIMEOUT, MAX_INITIAL_ACCOUNTS, MAX_RATE, MAX_SPEED, MAX_WEBHOOK_RETRY_DELAY,
    MIN_CLOCK_START, PayloadFormat, PayloadsConfig, WebhooksConfig,
};
pub use delivery::{AttemptOutcome, DeliveryRecord, verify_signature};
pub use ductkit_stripe_schema::ApiVersion;
pub use ductkit_stripe_world::{
    AccountId, AccountsConfig, Cause, ChangeKind, CheckoutMode, Claim, ClockError, CustomerChange,
    Distribution, Flow, FlowError, FlowRun, HistoryConfig, Interval, InvoiceOutcome, ObjectKey,
    ObjectType, Origin, Rates, Recurring, SimTime, StepRecord, Tag,
};
pub use events::{EventInfo, thin_event_types};
pub use faults::{
    ApiErrors, ApiFaults, ClockSkew, DestinationStatus, DisableAfter, EventsConfig, FaultKind,
    FaultRecord, FaultsConfig, LateTail, MAX_CLOCK_SKEW, MAX_DISABLE_WITHIN, MAX_EVENT_DELAY,
    MAX_FAULT_WAIT, MAX_REORDER_WINDOW, MAX_SIGNATURE_TOLERANCE, MAX_STALE_LAG, RateLimit,
    StaleRead, WebhookFaults,
};
pub use handle::{AccountInfo, MockStripe};
pub use settle::SettleReport;
pub use truth::{SubscribeFilter, SubscriptionItem, TruthEntry, TruthState};

/// Errors of the mock's Rust API.
#[derive(Debug)]
pub enum MockError {
    /// The configuration is invalid; `key` is the TOML key path, such as `clock.speed`.
    Config {
        key: String,
        message: String,
    },
    /// The flow did not run.
    Flow(FlowError),
    /// The clock did not move.
    Clock(ClockError),
    /// The world is not settled; `resume` needs a settled world.
    NotSettled,
    /// The world is settled; the operation needs it running.
    Settled,
    /// The wall-mode delivery driver panicked (its message): webhook attempts no longer go
    /// out in the background, so `step` and `advance_to` refuse to run.
    Driver(String),
    Io(std::io::Error),
}

impl fmt::Display for MockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MockError::Config { key, message } if key.is_empty() => {
                write!(f, "invalid config: {message}")
            }
            MockError::Config { key, message } => write!(f, "invalid config: {key}: {message}"),
            MockError::Flow(e) => write!(f, "flow error: {e}"),
            MockError::Clock(e) => write!(f, "clock error: {e}"),
            MockError::NotSettled => f.write_str("the mock is not settled"),
            MockError::Settled => f.write_str("the mock is settled"),
            MockError::Driver(m) => write!(f, "the wall-mode delivery driver panicked: {m}"),
            MockError::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for MockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MockError::Flow(e) => Some(e),
            MockError::Clock(e) => Some(e),
            MockError::Io(e) => Some(e),
            MockError::Config { .. }
            | MockError::NotSettled
            | MockError::Settled
            | MockError::Driver(_) => None,
        }
    }
}

impl From<FlowError> for MockError {
    fn from(e: FlowError) -> MockError {
        MockError::Flow(e)
    }
}

impl From<ClockError> for MockError {
    fn from(e: ClockError) -> MockError {
        MockError::Clock(e)
    }
}

impl From<std::io::Error> for MockError {
    fn from(e: std::io::Error) -> MockError {
        MockError::Io(e)
    }
}
