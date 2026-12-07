//! The delivery log (spec 9.5): one record per attempt, and one when a delivery is given up.

use ductkit_stripe_world::SimTime;

/// How an attempt ended, or why a delivery ended without one.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AttemptOutcome {
    /// A 2xx answer.
    Delivered { status: u16 },
    /// Any other answer (`status`), a connection failure or no answer within
    /// `response_timeout` (`status: None`), or an outage, which sends no request (`status:
    /// None`). `reason` is `status <n>`, `connection failed`, `timeout` or `outage`.
    Failed { status: Option<u16>, reason: String },
    /// Still failing when `settle` attempted it (spec 11.2). Not produced yet: `settle`
    /// arrives later.
    AbandonedAtSettle,
    /// The next retry would fall later than `max_retry_duration` after the first attempt was
    /// due. Recorded after the last failed attempt, with its number and times.
    AbandonedAfterRetries,
}

/// One entry of the delivery log.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DeliveryRecord {
    /// The destination's name.
    pub destination: String,
    /// The ID the body carries: the snapshot event's `evt_…`, or a thin notification's
    /// `evt_test_…`.
    pub event_id: String,
    /// From 1.
    pub attempt: u32,
    /// When the attempt was due, in simulated time.
    pub due: SimTime,
    /// The simulated time it was sent at: `due` unless the clock had passed it already
    /// (wall mode).
    pub sent_at: SimTime,
    pub outcome: AttemptOutcome,
    /// The truth `seq` the body shows its object as of: the event's `seq`.
    pub body_seq: u64,
    /// Whether the attempt belongs to a duplicate delivery (the fault
    /// `webhooks.duplicate_probability`): the second delivery of the same event to the same
    /// destination. The request itself does not say so.
    pub duplicate: bool,
}

/// Every record, in the order the outcomes were logged.
#[derive(Default)]
pub(crate) struct DeliveryLog(Vec<DeliveryRecord>);

impl DeliveryLog {
    pub(crate) fn push(&mut self, r: DeliveryRecord) {
        self.0.push(r);
    }

    pub(crate) fn records(&self) -> &[DeliveryRecord] {
        &self.0
    }
}
