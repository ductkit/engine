//! The internal Checkout session: a hosted card page for an existing customer, in payment or
//! subscription mode, opened silently and then completed or expired (calibration A.15).
//!
//! Invariants the flows keep: an `open` session is `unpaid` and links nothing; a `complete`
//! one is `paid` and links its payment intent (payment mode) or its subscription and first
//! invoice (subscription mode), and has `customer_details`; an `expired` one is `unpaid` and
//! links nothing. `amount_total` is the sum of `line_items`, fixed when the session opened.

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;
use crate::types::customer::Address;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CheckoutSession {
    pub id: String,
    pub created: SimTime,
    /// The customer's ID: a link. Every session the mock opens is for an existing customer.
    pub customer: String,
    pub mode: CheckoutMode,
    pub status: CsStatus,
    pub payment_status: CsPaymentStatus,
    /// In the minor unit of `currency`: the line items' total.
    pub amount_total: i64,
    /// Lowercase ISO code: the prices'.
    pub currency: String,
    /// 24 hours after `created` (A.15).
    pub expires_at: SimTime,
    /// Payment mode, once complete.
    pub payment_intent: Option<String>,
    /// Subscription mode, once complete.
    pub subscription: Option<String>,
    /// The subscription's first invoice: subscription mode, once complete.
    pub invoice: Option<String>,
    /// What the session sells, fixed when it opened.
    pub line_items: Vec<CheckoutLine>,
    /// The customer's details as the page collected them: copied from the customer when the
    /// session completes (calibration L.5); `None` before.
    pub customer_details: Option<CustomerDetails>,
}

/// One line of a session: a price, its quantity, and its unit amount when the session opened.
/// The session's `line_items` renders each line as an `item`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CheckoutLine {
    /// The item's ID: `li_` and 14 letters or digits.
    pub id: String,
    pub price: String,
    pub quantity: u32,
    pub unit_amount: i64,
    /// The name of the price's product when the session opened (Stripe's default).
    pub description: String,
}

/// The details a completed session collected.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CustomerDetails {
    pub email: Option<String>,
    pub name: Option<String>,
    pub address: Option<Address>,
}

/// What a session sells: a one-time payment, or a subscription.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CheckoutMode {
    Payment,
    Subscription,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CsStatus {
    Open,
    Complete,
    Expired,
}

/// A completed session is `paid`, a zero total too (calibration A.15, L.5): the mock never
/// renders `no_payment_required`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CsPaymentStatus {
    Unpaid,
    Paid,
}

impl From<CheckoutSession> for Object {
    fn from(s: CheckoutSession) -> Object {
        Object::CheckoutSession(s)
    }
}

impl Model for CheckoutSession {
    const TYPE: ObjectType = ObjectType::CheckoutSession;

    fn of(o: &Object) -> Option<&CheckoutSession> {
        match o {
            Object::CheckoutSession(s) => Some(s),
            _ => None,
        }
    }
}
