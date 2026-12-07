//! The fault log (spec 10): one record per firing, in firing order, readable from the handle
//! (`MockStripe::fault_log`). Unbounded, as the world's truth log is: a test reads all of it.

use ductkit_stripe_world::SimTime;

/// Which fault fired.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FaultKind {
    /// A 429, from the rate-limit bucket or a forced storm.
    RateLimit,
    Error500,
    Error503,
    /// The connection was held, then dropped without a response.
    Timeout,
    /// The connection was dropped at once, without a response.
    Reset,
    /// A real-time sleep before the handler.
    Latency,
    StaleRead,
    PaginationWrite,
    VisibilityLag,
    LateTail,
    Shuffle,
    Duplicate,
    Reorder,
    SignatureSkew,
    InvalidSignature,
    Outage,
    Disabled,
}

/// One firing of a fault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FaultRecord {
    /// The simulated time it fired at.
    pub at: SimTime,
    pub kind: FaultKind,
    /// What it hit: a request's `Request-Id` (for a dropped connection, the one its response
    /// would have carried), or an event ID.
    pub subject: String,
    /// What it did, for a person reading the log.
    pub detail: String,
}

/// Every firing so far, in firing order.
#[derive(Default)]
pub(crate) struct FaultLog {
    records: Vec<FaultRecord>,
}

impl FaultLog {
    pub(crate) fn push(&mut self, record: FaultRecord) {
        self.records.push(record);
    }

    pub(crate) fn records(&self) -> &[FaultRecord] {
        &self.records
    }
}
