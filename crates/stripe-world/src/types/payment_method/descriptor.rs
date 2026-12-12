//! The payment method's descriptor.

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::endive;

use super::model::PaymentMethod;
use crate::registry::{
    CursorRule, DeleteStyle, ExpandPath, ListEndpoint, Lookup, Model, Object, ObjectType, Order,
    SubList, TypeDescriptor,
};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::PaymentMethod,
    object: "payment_method",
    prefix: "pm_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/payment_methods/{id}"),
    // `customer` is not required (calibration H.9). The list takes no `created`, although
    // payment methods have one.
    list: Some(ListEndpoint {
        path: "/v1/payment_methods",
        required: &[],
        created: false,
        // `customer` naming no customer, or a deleted one, is 400 (calibration T.21, T.22).
        lookups: &[Lookup {
            param: "customer",
            ty: ObjectType::Customer,
            error_param: "customer",
            not_found: false,
            deleted_missing: true,
        }],
        parent_first: false,
        cursor: CursorRule::ANY,
        deep: &[],
    }),
    sublists: &[SubList {
        path: "/v1/customers/{id}/payment_methods",
        parent: ObjectType::Customer,
        // Assumed: newest first, as the type's own list.
        // A missing customer names `id`, and a cursor is judged first (calibration T.20, T.23).
        missing_param: "id",
        parent_first: false,
        cursor: CursorRule::ANY,
        child_order: Order::NewestFirst,
        by: Some("customer"),
        filters: &["type"],
    }],
    filters: &["customer", "type"],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[],
    expand: &[ExpandPath {
        path: "customer",
        target: Some(ObjectType::Customer),
    }],
    // Detached, not deleted (spec 5.1).
    delete: DeleteStyle::Never,
    events: &["payment_method.attached", "payment_method.detached"],
    scope_object: false,
};

fn pm(o: &Object) -> &PaymentMethod {
    PaymentMethod::of(o).expect("payment method descriptor applied to another type")
}

/// Whether `value` names a payment method type: one of the newest spec's (assumed: the
/// older specs list fewer, and Stripe's own check is not calibrated).
fn is_type(value: &str) -> bool {
    serde_json::from_value::<endive::PaymentMethodType>(value.into()).is_ok()
}

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        "type" => is_type(value),
        // An ID: free text.
        "customer" => !value.is_empty(),
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let p = pm(o);
    if !filter_value(param, value) {
        return None;
    }
    match param {
        // A detached card names no customer and leaves the customer's lists (A.17).
        "customer" => Some(p.customer.as_deref() == Some(value)),
        // Every payment method the mock models is a card.
        "type" => Some(value == "card"),
        _ => panic!("payment method has no list filter {param:?}"),
    }
}
