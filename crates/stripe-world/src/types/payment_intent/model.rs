//! The internal payment intent. Its charges name it; it names its latest.
//!
//! Invariants the flows keep: `canceled_at` is set exactly when the status is `canceled`;
//! `last_payment_error` describes the latest charge when it failed, and is cleared when a
//! charge succeeds.

use std::collections::BTreeMap;

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

// No flow creates a payment intent yet (Task 17); only this crate's tests do.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PaymentIntent {
    pub id: String,
    pub created: SimTime,
    /// The customer's ID: a link. `None` for a one-off payment without a customer.
    pub customer: Option<String>,
    /// In the minor unit of `currency`.
    pub amount: i64,
    /// Lowercase ISO code.
    pub currency: String,
    pub status: PiStatus,
    /// The payment method's ID.
    pub payment_method: Option<String>,
    /// The ID of the newest charge.
    pub latest_charge: Option<String>,
    /// The invoice it pays. Only acacia renders it (spec 6.1).
    pub invoice: Option<String>,
    pub last_payment_error: Option<PaymentError>,
    pub canceled_at: Option<SimTime>,
    pub metadata: BTreeMap<String, String>,
}

/// The statuses the mock's flows give an intent: created and confirmed in one call it is
/// `requires_payment_method` until a charge succeeds (calibration L.1).
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PiStatus {
    RequiresPaymentMethod,
    Succeeded,
    Canceled,
}

/// Why the latest charge failed: a card error.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PaymentError {
    /// The failed charge's ID.
    pub charge: String,
    /// The declined payment method's ID.
    pub payment_method: String,
    /// E.g. `card_declined`.
    pub code: String,
    /// E.g. `generic_decline`.
    pub decline_code: Option<String>,
    pub message: String,
}

impl PiStatus {
    /// Whether an intent in this status may move to `next`: one that requires a payment
    /// method succeeds or is canceled; `succeeded` and `canceled` are final.
    // No flow changes a status yet (Task 17).
    #[cfg_attr(not(feature = "testing"), allow(dead_code))]
    pub fn can_become(self, next: PiStatus) -> bool {
        use PiStatus::*;
        matches!((self, next), (RequiresPaymentMethod, Succeeded | Canceled))
    }
}

impl From<PaymentIntent> for Object {
    fn from(p: PaymentIntent) -> Object {
        Object::PaymentIntent(p)
    }
}

impl Model for PaymentIntent {
    const TYPE: ObjectType = ObjectType::PaymentIntent;

    fn of(o: &Object) -> Option<&PaymentIntent> {
        match o {
            Object::PaymentIntent(p) => Some(p),
            _ => None,
        }
    }
}
