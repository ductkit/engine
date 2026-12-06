//! The internal charge: one attempt to collect a payment intent's amount. Its refunds name
//! it; what is refunded is not stored but summed over them when rendered (spec 6.1).

use std::collections::BTreeMap;

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

// No flow creates a charge yet (Task 17); only this crate's tests do.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Charge {
    pub id: String,
    pub created: SimTime,
    /// The customer's ID: a link. `None` for a one-off payment without a customer.
    pub customer: Option<String>,
    /// The intent it collects for.
    pub payment_intent: String,
    /// The card charged.
    pub payment_method: String,
    /// In the minor unit of `currency`.
    pub amount: i64,
    /// Lowercase ISO code.
    pub currency: String,
    pub status: ChargeStatus,
    /// Set exactly when the status is `failed`.
    pub failure_code: Option<String>,
    pub failure_message: Option<String>,
    /// A `txn_` ID no endpoint serves, filled in about 3 s after the charge succeeds (spec
    /// 5.1, calibration B.6).
    pub balance_transaction: Option<String>,
    /// The invoice it pays. Only acacia renders it (spec 6.1).
    pub invoice: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

/// A charge is created in its final status; the mock skips `pending` (calibration C.6).
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChargeStatus {
    Succeeded,
    Failed,
}

impl From<Charge> for Object {
    fn from(c: Charge) -> Object {
        Object::Charge(c)
    }
}

impl Model for Charge {
    const TYPE: ObjectType = ObjectType::Charge;

    fn of(o: &Object) -> Option<&Charge> {
        match o {
            Object::Charge(c) => Some(c),
            _ => None,
        }
    }
}
