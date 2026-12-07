//! The customer flows.

use std::collections::BTreeMap;

use super::subscriptions::{end_with_customer, to_end_with};
use super::{Ev, FlowDecl, FlowError, Outcome, Request, Run, StepDecl};
use crate::registry::ObjectType;
use crate::rng::SimRng;
use crate::tags::Tag;
use crate::truth::Origin;
use crate::types::customer::Customer;
use crate::write::Announce;

pub(crate) static CREATE_CUSTOMER: FlowDecl = FlowDecl {
    name: "create_customer",
    steps: &[StepDecl {
        name: "create",
        origin: Origin::Request,
        request: Request::Own,
        events: &[Ev::One("customer.created")],
        tag: Tag::Calibrated("A.1"),
        otherwise: &[],
    }],
};

/// A change that leaves the customer as it was emits nothing.
pub(crate) static UPDATE_CUSTOMER: FlowDecl = FlowDecl {
    name: "update_customer",
    steps: &[StepDecl {
        name: "update",
        origin: Origin::Request,
        request: Request::Own,
        events: &[Ev::Opt("customer.updated")],
        tag: Tag::Calibrated("A.2"),
        otherwise: &[],
    }],
};

/// A.3: `customer.deleted`, then, in the same request, one step per subscription that has
/// not ended: its drafts become uncollectible and it is canceled, or, incomplete, expires.
/// Its open invoices, its one-off drafts, its pending invoice items (T.1) and its payment
/// methods are left as they are.
pub(crate) static DELETE_CUSTOMER: FlowDecl = FlowDecl {
    name: "delete_customer",
    steps: &[
        StepDecl {
            name: "delete",
            origin: Origin::Request,
            request: Request::Own,
            events: &[Ev::One("customer.deleted")],
            tag: Tag::Calibrated("A.3"),
            otherwise: &[],
        },
        StepDecl {
            name: "cancel a subscription",
            origin: Origin::Request,
            request: Request::SameAsPrevious,
            events: &[
                Ev::Each("invoice.updated"),
                Ev::Each("invoice.marked_uncollectible"),
                Ev::One("customer.subscription.deleted"),
            ],
            tag: Tag::Calibrated("A.3"),
            otherwise: &[Outcome {
                name: "expire an incomplete subscription",
                events: &[
                    Ev::Each("invoice.updated"),
                    Ev::Each("invoice.marked_uncollectible"),
                    Ev::One("customer.subscription.updated"),
                ],
                tag: Tag::Assumed(
                    "A.3 deleted a customer with an active subscription only; an incomplete \
                     one expiring is assumed",
                ),
            }],
        },
    ],
};

const CREATED: Announce = Announce::Events(&["customer.created"]);
const UPDATED: Announce = Announce::Events(&["customer.updated"]);
const DELETED: Announce = Announce::Events(&["customer.deleted"]);

/// Replacements for a customer's fields; `None` leaves a field unchanged. `Some(None)`
/// clears a nullable field.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct CustomerChange {
    pub email: Option<Option<String>>,
    pub name: Option<Option<String>>,
    pub description: Option<Option<String>>,
    /// Replaces the whole map.
    pub metadata: Option<BTreeMap<String, String>>,
}

impl CustomerChange {
    fn apply(self, c: &mut Customer) {
        if let Some(email) = self.email {
            c.email = email;
        }
        if let Some(name) = self.name {
            c.name = name;
        }
        if let Some(description) = self.description {
            c.description = description;
        }
        if let Some(metadata) = self.metadata {
            c.metadata = metadata;
        }
    }
}

pub(crate) fn create(
    run: &mut Run,
    email: Option<String>,
    name: Option<String>,
) -> Result<(), FlowError> {
    let id = run.new_id(ObjectType::Customer);
    let invoice_prefix = invoice_prefix(run.rng("invoice_prefix"));
    let customer = Customer {
        id: id.clone(),
        created: run.now(),
        email,
        name,
        description: None,
        metadata: BTreeMap::new(),
        address: None,
        currency: None,
        invoice_prefix,
        delinquent: false,
        balance: 0,
    };
    run.step(1, |s| s.create(id, customer, CREATED));
    Ok(())
}

pub(crate) fn update(run: &mut Run, id: &str, change: CustomerChange) -> Result<(), FlowError> {
    run.live::<Customer>(id)?;
    run.step(1, |s| {
        s.update::<Customer>(id, |c| change.apply(c), UPDATED)
    });
    Ok(())
}

pub(crate) fn delete(run: &mut Run, id: &str) -> Result<(), FlowError> {
    run.live::<Customer>(id)?;
    let subscriptions = to_end_with(run, id);
    run.step(1, |s| s.delete(ObjectType::Customer, id, DELETED));
    for sub in &subscriptions {
        run.step(2, |s| end_with_customer(s, sub));
    }
    Ok(())
}

/// Eight characters from `[A-Z0-9]`.
fn invoice_prefix(rng: &mut SimRng) -> String {
    const CHARS: &[u8; 36] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    (0..8)
        .map(|_| CHARS[rng.below(36) as usize] as char)
        .collect()
}
