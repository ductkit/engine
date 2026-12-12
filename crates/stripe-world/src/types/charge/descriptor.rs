//! The charge's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::Charge;
use crate::registry::{
    CursorRule, DeleteStyle, Embedded, ExpandPath, ListEndpoint, Lookup, Model, Object, ObjectType,
    Order, TypeDescriptor,
};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::Charge,
    object: "charge",
    prefix: "ch_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/charges/{id}"),
    list: Some(ListEndpoint {
        path: "/v1/charges",
        required: &[],
        created: true,
        // `customer` naming no customer is 400 (calibration T.21, T.25); an unknown `payment_intent`
        // lists nothing (T.21).
        lookups: &[Lookup {
            param: "customer",
            ty: ObjectType::Customer,
            error_param: "customer",
            not_found: false,
            deleted_missing: false,
        }],
        parent_first: false,
        cursor: CursorRule::ANY,
        deep: &[],
    }),
    sublists: &[],
    filters: &["customer", "payment_intent"],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[Embedded {
        field: "refunds",
        child: ObjectType::Refund,
        // Assumed: newest first, as the refunds list. Its url is the sub-list
        // `/v1/charges/{id}/refunds` (in the specs).
        order: Order::NewestFirst,
        // Absent unless expanded (calibration H.12).
        includable: true,
        by: Some("charge"),
        // Assumed: cut at the page, as an invoice's lines (T.17); not observed past a page.
        paged: true,
    }],
    expand: &[
        ExpandPath {
            path: "customer",
            target: Some(ObjectType::Customer),
        },
        ExpandPath {
            path: "payment_intent",
            target: Some(ObjectType::PaymentIntent),
        },
        ExpandPath {
            path: "refunds",
            target: Some(ObjectType::Refund),
        },
        // Acacia only (spec 6.1).
        ExpandPath {
            path: "invoice",
            target: Some(ObjectType::Invoice),
        },
        // Accepted, never expanded: Connect applications and their fees, reviews and
        // transfers are not modelled (always null). The balance transaction is not declared:
        // it is a `txn_` ID no endpoint serves, so expanding it is refused (spec 5.1).
        never_set("application"),
        never_set("application_fee"),
        never_set("failure_balance_transaction"),
        never_set("on_behalf_of"),
        never_set("review"),
        never_set("source_transfer"),
        never_set("transfer"),
    ],
    // A charge is never removed (spec 5.1).
    delete: DeleteStyle::Never,
    events: &[
        "charge.succeeded",
        "charge.failed",
        "charge.updated",
        "charge.refunded",
    ],
    scope_object: false,
};

/// An expand path Stripe accepts on a field the mock never expands.
const fn never_set(path: &'static str) -> ExpandPath {
    ExpandPath { path, target: None }
}

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        // IDs: free text.
        "customer" | "payment_intent" => !value.is_empty(),
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let c = Charge::of(o).expect("charge filter applied to another type");
    if !filter_value(param, value) {
        return None;
    }
    match param {
        "customer" => Some(c.customer.as_deref() == Some(value)),
        "payment_intent" => Some(c.payment_intent == value),
        _ => panic!("charge has no list filter {param:?}"),
    }
}
