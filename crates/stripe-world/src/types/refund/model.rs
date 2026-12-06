//! The internal refund of part or all of a charge. It names its charge, which sums its
//! refunds (spec 6.1).

use std::collections::BTreeMap;

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

// No flow creates a refund yet (Task 17); only this crate's tests do.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Refund {
    pub id: String,
    pub created: SimTime,
    /// The refunded charge's ID: a link.
    pub charge: String,
    /// The charge's intent.
    pub payment_intent: String,
    /// In the minor unit of `currency`.
    pub amount: i64,
    /// Lowercase ISO code: the charge's.
    pub currency: String,
    pub status: RefundStatus,
    /// The card network's reference for the refund, which arrives with `refund.updated`
    /// about a second after it is created (calibration A.14); `None` until then.
    pub reference: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

/// A card refund is created `succeeded` and stays so (calibration A.14).
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RefundStatus {
    Succeeded,
}

impl From<Refund> for Object {
    fn from(r: Refund) -> Object {
        Object::Refund(r)
    }
}

impl Model for Refund {
    const TYPE: ObjectType = ObjectType::Refund;

    fn of(o: &Object) -> Option<&Refund> {
        match o {
            Object::Refund(r) => Some(r),
            _ => None,
        }
    }
}
