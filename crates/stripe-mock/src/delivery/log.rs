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
    /// Given up by `settle`'s final pass (spec 11.2): its attempt there failed (recorded
    /// after that attempt, with its number and times), or it got no request, its destination
    /// being in an outage, disabled, or dead (an earlier attempt of the pass got no answer).
    /// Without a request, `attempt` is the number of the last attempt made (0 if none was),
    /// `due` the due time of the attempt it would have made, and `sent_at` when it was given
    /// up.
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
    /// The simulated time it was sent at: `due`, or later when the clock had passed it
    /// already (wall mode), or earlier for a retry that `settle`'s final pass sent before it
    /// fell due (`sent_at < due`).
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
