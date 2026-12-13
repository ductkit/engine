//! The payment intent's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::PaymentIntent;
use crate::registry::{
    CursorRule, DeleteStyle, ExpandPath, ListEndpoint, Lookup, Model, Object, ObjectType,
    TypeDescriptor,
};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::PaymentIntent,
    object: "payment_intent",
    prefix: "pi_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/payment_intents/{id}"),
    list: Some(ListEndpoint {
        path: "/v1/payment_intents",
        required: &[],
        created: true,
        // An unknown `customer` is 400 (calibration T.21, T.25).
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
    filters: &["customer"],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[],
    expand: &[
        ExpandPath {
            path: "customer",
            target: Some(ObjectType::Customer),
        },
        ExpandPath {
            path: "payment_method",
            target: Some(ObjectType::PaymentMethod),
        },
        ExpandPath {
            path: "latest_charge",
            target: Some(ObjectType::Charge),
        },
        // Acacia only (spec 6.1).
        ExpandPath {
            path: "invoice",
            target: Some(ObjectType::Invoice),
        },
        // From dahlia. The mock has no line items: when expanded, the list is empty
        // (assumed). At acacia the path is accepted and expands nothing.
        ExpandPath {
            path: "amount_details.line_items",
            target: None,
        },
        // The mock does not model Connect applications, reviews or payment records, and
        // never sets `on_behalf_of`: always null.
        ExpandPath {
            path: "application",
            target: None,
        },
        ExpandPath {
            path: "on_behalf_of",
            target: None,
        },
        ExpandPath {
            path: "payment_record",
            target: None,
        },
        ExpandPath {
            path: "review",
            target: None,
        },
    ],
    // Ends `canceled` or `succeeded` and stays retrievable (spec 5.1).
    delete: DeleteStyle::Never,
    events: &[
        "payment_intent.created",
        "payment_intent.succeeded",
        "payment_intent.payment_failed",
        "payment_intent.canceled",
    ],
    scope_object: false,
};

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        // An ID: free text.
        "customer" => !value.is_empty(),
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let p = PaymentIntent::of(o).expect("payment intent filter applied to another type");
    if !filter_value(param, value) {
        return None;
    }
    match param {
        "customer" => Some(p.customer.as_deref() == Some(value)),
        _ => panic!("payment intent has no list filter {param:?}"),
    }
}
