//! The internal subscription item: a price billed on a subscription, and the period it is
//! billed for.

use std::collections::BTreeMap;

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

// No flow creates an item yet (Task 19); only this crate's tests do.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SubscriptionItem {
    pub id: String,
    pub created: SimTime,
    /// The parent subscription's ID.
    pub subscription: String,
    /// The price's ID: a link; the price is rendered as it is now.
    pub price: String,
    pub quantity: u64,
    /// The current period. Acacia shows it on the subscription (spec 7.3).
    pub period_start: SimTime,
    pub period_end: SimTime,
    pub metadata: BTreeMap<String, String>,
}

impl From<SubscriptionItem> for Object {
    fn from(s: SubscriptionItem) -> Object {
        Object::SubscriptionItem(s)
    }
}

impl Model for SubscriptionItem {
    const TYPE: ObjectType = ObjectType::SubscriptionItem;

    fn of(o: &Object) -> Option<&SubscriptionItem> {
        match o {
            Object::SubscriptionItem(s) => Some(s),
            _ => None,
        }
    }
}
