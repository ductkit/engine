//! The internal price.

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

/// A per-unit price. `unit_amount`, `currency` and `recurring` are fixed at creation.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Price {
    pub id: String,
    pub created: SimTime,
    /// The ID of the price's product: a link, never a copy.
    pub product: String,
    /// `false` once archived; an archived price stays listed.
    pub active: bool,
    /// Lowercase ISO code.
    pub currency: String,
    /// In the minor unit of `currency`.
    pub unit_amount: i64,
    /// `None` for a one-time price.
    pub recurring: Option<Recurring>,
    pub nickname: Option<String>,
}

/// How often a recurring price bills.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Recurring {
    pub interval: Interval,
    pub interval_count: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Interval {
    Day,
    Week,
    Month,
    Year,
}

impl From<Price> for Object {
    fn from(p: Price) -> Object {
        Object::Price(p)
    }
}

impl Model for Price {
    const TYPE: ObjectType = ObjectType::Price;

    fn of(o: &Object) -> Option<&Price> {
        match o {
            Object::Price(p) => Some(p),
            _ => None,
        }
    }
}
