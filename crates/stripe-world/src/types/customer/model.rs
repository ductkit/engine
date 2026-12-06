//! The internal customer.

use std::collections::BTreeMap;

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Customer {
    pub id: String,
    pub created: SimTime,
    pub email: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub address: Option<Address>,
    pub currency: Option<String>,
    /// The prefix of the customer's invoice numbers, unique per customer.
    pub invoice_prefix: String,
    pub delinquent: bool,
    /// In the minor unit of `currency`.
    pub balance: i64,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Address {
    pub line1: Option<String>,
    pub line2: Option<String>,
    pub city: Option<String>,
    pub state: Option<String>,
    pub postal_code: Option<String>,
    pub country: Option<String>,
}

impl From<Customer> for Object {
    fn from(c: Customer) -> Object {
        Object::Customer(c)
    }
}

impl Model for Customer {
    const TYPE: ObjectType = ObjectType::Customer;

    fn of(o: &Object) -> Option<&Customer> {
        match o {
            Object::Customer(c) => Some(c),
            _ => None,
        }
    }
}
