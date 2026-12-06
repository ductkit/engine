//! The internal payment method: a card, attached to a customer or not. Detaching it clears
//! `customer`; it is never deleted (spec 5.1).

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

// No flow creates a payment method yet (Task 17); only this crate's tests do.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PaymentMethod {
    pub id: String,
    pub created: SimTime,
    /// The customer's ID while attached: a link. A deleted customer's payment methods keep
    /// its ID (spec 8.4, `delete_customer`).
    pub customer: Option<String>,
    /// The card brand as the API names it: `visa`, `mastercard`, `amex`.
    pub brand: String,
    pub last4: String,
    pub exp_month: u32,
    pub exp_year: u32,
}

impl From<PaymentMethod> for Object {
    fn from(p: PaymentMethod) -> Object {
        Object::PaymentMethod(p)
    }
}

impl Model for PaymentMethod {
    const TYPE: ObjectType = ObjectType::PaymentMethod;

    fn of(o: &Object) -> Option<&PaymentMethod> {
        match o {
            Object::PaymentMethod(p) => Some(p),
            _ => None,
        }
    }
}
