//! The internal invoice payment: one payment intent's attempt to pay an invoice. A child of
//! its invoice, which embeds its payments from dahlia (spec 6.1); acacia has no such type,
//! and names the intent and charge on the invoice itself.
//!
//! Invariants the flows keep: `amount_paid` and `paid_at` are set exactly when the status
//! is `paid`.

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InvoicePayment {
    pub id: String,
    pub created: SimTime,
    /// The parent invoice's ID.
    pub invoice: String,
    /// The intent that pays it.
    pub payment_intent: String,
    /// In the minor unit of `currency`.
    pub amount_requested: i64,
    pub amount_paid: Option<i64>,
    /// Lowercase ISO code: the invoice's.
    pub currency: String,
    pub status: InpayStatus,
    pub paid_at: Option<SimTime>,
}

/// Open while its intent is unpaid; paid once it succeeds. The mock does not cancel one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InpayStatus {
    Open,
    Paid,
}

impl InpayStatus {
    /// Whether a payment in this status may move to `next`: an open one is paid; `paid` is
    /// final.
    pub fn can_become(self, next: InpayStatus) -> bool {
        matches!((self, next), (InpayStatus::Open, InpayStatus::Paid))
    }
}

impl From<InvoicePayment> for Object {
    fn from(p: InvoicePayment) -> Object {
        Object::InvoicePayment(p)
    }
}

impl Model for InvoicePayment {
    const TYPE: ObjectType = ObjectType::InvoicePayment;

    fn of(o: &Object) -> Option<&InvoicePayment> {
        match o {
            Object::InvoicePayment(p) => Some(p),
            _ => None,
        }
    }
}
