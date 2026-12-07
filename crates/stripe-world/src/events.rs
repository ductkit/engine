//! The event timeline. An event is stored as a reference into the truth (spec 8.2) and
//! rendered later.

use crate::id::AccountId;
use crate::registry::ObjectKey;
use crate::time::SimTime;
use crate::truth::Origin;

/// The snapshot event types with no `v1.` thin twin (spec 5.4).
pub const SNAPSHOT_ONLY: &[&str] = &[
    "invoice.upcoming",
    "account.application.authorized",
    "account.application.deauthorized",
];

/// Whether the snapshot event type `ty` has a thin twin.
pub fn has_thin_twin(ty: &str) -> bool {
    !SNAPSHOT_ONLY.contains(&ty)
}

/// What an event's `data.object` is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Subject {
    Object(ObjectKey),
    /// `invoice.upcoming`: the subscription's next invoice, which is no object of its own.
    UpcomingInvoice {
        subscription: String,
    },
    /// The platform's application (`account.application.*`).
    Application,
}

/// One event in the timeline.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct EventRecord {
    /// Position in the timeline, from 1.
    pub ordinal: u64,
    /// The snapshot event's ID: `evt_` and 24 alphanumerics, drawn when the event is
    /// emitted from the stream `"{scope}/ids/event"`.
    pub id: String,
    pub ty: &'static str,
    pub scope: AccountId,
    pub created: SimTime,
    pub subject: Subject,
    /// The write that emitted the event; `None` for an event with no write.
    pub write_seq: Option<u64>,
    /// The last truth `seq` of the emitting step: the payload shows the object as of it.
    pub seq: u64,
    /// The last truth `seq` before the emitting step: `previous_attributes` show the object
    /// as of it, so an earlier write of the step (to the object, or to what it is derived
    /// from) counts as changed.
    pub before_seq: u64,
    pub origin: Origin,
    /// The request that caused the event: `req_` and 14 alphanumerics, one per
    /// request-caused step of a run, from a stream keyed by the run and step. `None` for an
    /// event time caused.
    pub request_id: Option<String>,
    /// Whether the event has a thin twin.
    pub thin: bool,
    /// The thin twin's ID: `evt_test_` and 46 alphanumerics (55 characters), drawn when the
    /// event is emitted from the stream `"{scope}/ids/thin_event"`. `Some` exactly when
    /// `thin` is true.
    pub thin_id: Option<String>,
}
