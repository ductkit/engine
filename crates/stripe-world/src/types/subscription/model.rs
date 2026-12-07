//! The internal subscription. Its items are children that name it; it holds none of them.

use std::collections::BTreeMap;

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

// No flow creates a subscription yet (Task 19); only this crate's tests do.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Subscription {
    pub id: String,
    pub created: SimTime,
    /// The customer's ID: a link.
    pub customer: String,
    /// Lowercase ISO code, fixed at creation: that of its prices.
    pub currency: String,
    pub status: SubStatus,
    pub cancel_at_period_end: bool,
    pub canceled_at: Option<SimTime>,
    /// `cancellation_details.reason`: `cancellation_requested`, `payment_disputed` or
    /// `payment_failed`.
    pub cancellation_reason: Option<String>,
    pub billing_cycle_anchor: SimTime,
    /// The ID of the newest invoice the subscription generated.
    pub latest_invoice: Option<String>,
    /// A payment method's ID.
    pub default_payment_method: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub start_date: SimTime,
    pub ended_at: Option<SimTime>,
}

/// The statuses the mock's flows give a subscription.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SubStatus {
    Incomplete,
    IncompleteExpired,
    Active,
    PastDue,
    Canceled,
}

impl SubStatus {
    /// Whether a subscription in this status may move to `next`: an incomplete one becomes
    /// active or expires, an active one falls past due and recovers, and an active or past
    /// due one is canceled. `canceled` and `incomplete_expired` are final.
    // No flow changes a status yet (Task 19).
    #[cfg_attr(not(feature = "testing"), allow(dead_code))]
    pub fn can_become(self, next: SubStatus) -> bool {
        use SubStatus::*;
        matches!(
            (self, next),
            (Incomplete, Active | IncompleteExpired)
                | (Active, PastDue)
                | (PastDue, Active)
                | (Active | PastDue, Canceled)
        )
    }

    /// Whether the subscription has ended: `status=ended` lists these.
    pub(crate) fn ended(self) -> bool {
        matches!(self, SubStatus::Canceled | SubStatus::IncompleteExpired)
    }
}

impl From<Subscription> for Object {
    fn from(s: Subscription) -> Object {
        Object::Subscription(s)
    }
}

impl Model for Subscription {
    const TYPE: ObjectType = ObjectType::Subscription;

    fn of(o: &Object) -> Option<&Subscription> {
        match o {
            Object::Subscription(s) => Some(s),
            _ => None,
        }
    }
}
