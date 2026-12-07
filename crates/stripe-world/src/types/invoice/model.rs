//! The internal invoice. Its lines are children that name it; its amounts are not stored but
//! summed over its live lines when rendered (spec 6.1).

use std::collections::BTreeMap;

use crate::registry::{Model, Object, ObjectType};
use crate::time::SimTime;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Invoice {
    pub id: String,
    pub created: SimTime,
    /// The customer's ID: a link.
    pub customer: String,
    /// The subscription that generated it.
    pub subscription: Option<String>,
    pub status: InvStatus,
    /// Set at finalization: the customer's invoice prefix and a sequence number.
    pub number: Option<String>,
    /// Lowercase ISO code.
    pub currency: String,
    pub collection_method: CollectionMethod,
    pub auto_advance: bool,
    pub automatically_finalizes_at: Option<SimTime>,
    pub finalized_at: Option<SimTime>,
    pub paid_at: Option<SimTime>,
    pub voided_at: Option<SimTime>,
    pub marked_uncollectible_at: Option<SimTime>,
    pub webhooks_delivered_at: Option<SimTime>,
    pub attempt_count: u32,
    /// When the next automatic payment attempt is due: set when a declined attempt queues a
    /// retry (A.6, A.7), cleared when it is paid or dunning ends.
    pub next_payment_attempt: Option<SimTime>,
    pub period_start: SimTime,
    pub period_end: SimTime,
    pub billing_reason: BillingReason,
    pub metadata: BTreeMap<String, String>,
    /// Copies of the customer's, taken when the invoice leaves `draft` (finalized, or marked
    /// uncollectible from a draft) and frozen from then on (spec 6.1):
    /// a later change to the customer does not show. `None` while a draft, which renders
    /// its customer's current values instead (T.11 for the name).
    pub customer_email: Option<String>,
    pub customer_name: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InvStatus {
    Draft,
    Open,
    Paid,
    Void,
    Uncollectible,
}

/// Why the invoice exists (the reasons v1 generated).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BillingReason {
    SubscriptionCreate,
    SubscriptionCycle,
    Manual,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CollectionMethod {
    ChargeAutomatically,
    SendInvoice,
}

impl InvStatus {
    /// The status's name in the API and in the `status` list filter.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            InvStatus::Draft => "draft",
            InvStatus::Open => "open",
            InvStatus::Paid => "paid",
            InvStatus::Void => "void",
            InvStatus::Uncollectible => "uncollectible",
        }
    }
}

impl From<Invoice> for Object {
    fn from(i: Invoice) -> Object {
        Object::Invoice(i)
    }
}

impl Model for Invoice {
    const TYPE: ObjectType = ObjectType::Invoice;

    fn of(o: &Object) -> Option<&Invoice> {
        match o {
            Object::Invoice(i) => Some(i),
            _ => None,
        }
    }
}
