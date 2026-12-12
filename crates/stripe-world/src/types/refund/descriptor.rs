//! The refund's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::Refund;
use crate::registry::{
    CursorRule, CursorScope, DeleteStyle, ExpandPath, ListEndpoint, Lookup, Model, Object,
    ObjectType, Order, SubList, TypeDescriptor,
};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::Refund,
    object: "refund",
    prefix: "re_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/refunds/{id}"),
    list: Some(ListEndpoint {
        path: "/v1/refunds",
        required: &[],
        created: true,
        // An unknown `charge` is 400, an unknown `payment_intent` 404 (calibration H.8, T.21,
        // T.25).
        lookups: &[
            Lookup {
                param: "charge",
                ty: ObjectType::Charge,
                error_param: "charge",
                not_found: false,
                deleted_missing: false,
            },
            Lookup {
                param: "payment_intent",
                ty: ObjectType::PaymentIntent,
                error_param: "payment_intent",
                not_found: true,
                deleted_missing: false,
            },
        ],
        parent_first: false,
        cursor: CursorRule::ANY,
        deep: &[],
    }),
    // A charge's refunds: the url of its embedded `refunds`.
    sublists: &[SubList {
        path: "/v1/charges/{id}/refunds",
        parent: ObjectType::Charge,
        // The charge first, and a refund of another charge is refused (calibration T.19,
        // T.20, T.23).
        missing_param: "charge",
        parent_first: true,
        cursor: CursorRule {
            scope: CursorScope::Members,
            ..CursorRule::ANY
        },
        child_order: Order::NewestFirst,
        by: Some("charge"),
        // The specs give it paging parameters only.
        filters: &[],
    }],
    filters: &["charge", "payment_intent"],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[],
    expand: &[
        ExpandPath {
            path: "charge",
            target: Some(ObjectType::Charge),
        },
        ExpandPath {
            path: "payment_intent",
            target: Some(ObjectType::PaymentIntent),
        },
        // From dahlia: the charge's customer and payment method.
        ExpandPath {
            path: "customer",
            target: Some(ObjectType::Customer),
        },
        ExpandPath {
            path: "payment_method",
            target: Some(ObjectType::PaymentMethod),
        },
        // Accepted, never expanded: Connect applications, reversals and the refund's
        // balance transactions are not modelled (always null).
        never_set("application"),
        never_set("balance_transaction"),
        never_set("failure_balance_transaction"),
        never_set("source_transfer_reversal"),
        never_set("transfer_reversal"),
    ],
    // A refund is never removed (spec 5.1).
    delete: DeleteStyle::Never,
    events: &["refund.created", "refund.updated", "charge.refund.updated"],
    scope_object: false,
};

/// An expand path Stripe accepts on a field the mock never expands.
const fn never_set(path: &'static str) -> ExpandPath {
    ExpandPath { path, target: None }
}

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        // IDs: free text.
        "charge" | "payment_intent" => !value.is_empty(),
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let r = Refund::of(o).expect("refund filter applied to another type");
    if !filter_value(param, value) {
        return None;
    }
    match param {
        "charge" => Some(r.charge == value),
        "payment_intent" => Some(r.payment_intent == value),
        _ => panic!("refund has no list filter {param:?}"),
    }
}
