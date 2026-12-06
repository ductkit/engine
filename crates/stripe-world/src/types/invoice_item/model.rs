//! The internal invoice item: pending until it joins an invoice.

use std::collections::BTreeMap;

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

// No flow creates an invoice item yet (Task 19); only this crate's tests do.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InvoiceItem {
    pub id: String,
    /// When it was created; the schema calls it `date` and has no `created`.
    pub date: SimTime,
    /// The customer's ID: a link.
    pub customer: String,
    /// The invoice it joined; `None` while pending.
    pub invoice: Option<String>,
    /// `unit_amount * quantity`, in the minor unit of `currency`.
    pub amount: i64,
    pub currency: String,
    pub description: Option<String>,
    pub quantity: u64,
    /// The price's ID.
    pub price: String,
    pub unit_amount: i64,
    pub period_start: SimTime,
    pub period_end: SimTime,
    pub metadata: BTreeMap<String, String>,
}

impl From<InvoiceItem> for Object {
    fn from(i: InvoiceItem) -> Object {
        Object::InvoiceItem(i)
    }
}

impl Model for InvoiceItem {
    const TYPE: ObjectType = ObjectType::InvoiceItem;

    fn of(o: &Object) -> Option<&InvoiceItem> {
        match o {
            Object::InvoiceItem(i) => Some(i),
            _ => None,
        }
    }
}
