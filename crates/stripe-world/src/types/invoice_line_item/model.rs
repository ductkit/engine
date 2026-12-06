//! The internal invoice line item. What it billed is frozen: the price's ID and the unit
//! amount and currency it was billed at, whatever the price says later (spec 6.1).

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

// No flow creates a line yet (Task 18); only this crate's tests do.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InvoiceLineItem {
    pub id: String,
    /// The parent invoice's ID.
    pub invoice: String,
    /// `unit_amount * quantity`, in the minor unit of `currency`.
    pub amount: i64,
    pub currency: String,
    pub description: Option<String>,
    pub quantity: u64,
    /// Frozen at creation.
    pub unit_amount: i64,
    /// The billed price's ID, frozen at creation.
    pub price: String,
    /// The subscription item billed, for a subscription's line.
    pub subscription_item: Option<String>,
    /// The invoice item billed: every line of a one-off invoice, and a pending item's line.
    pub invoice_item: Option<String>,
    pub period_start: SimTime,
    pub period_end: SimTime,
}

impl From<InvoiceLineItem> for Object {
    fn from(l: InvoiceLineItem) -> Object {
        Object::InvoiceLineItem(l)
    }
}

impl Model for InvoiceLineItem {
    const TYPE: ObjectType = ObjectType::InvoiceLineItem;

    fn of(o: &Object) -> Option<&InvoiceLineItem> {
        match o {
            Object::InvoiceLineItem(l) => Some(l),
            _ => None,
        }
    }
}
