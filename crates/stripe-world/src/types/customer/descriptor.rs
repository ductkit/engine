//! The customer's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::Customer;
use crate::registry::{
    CursorRule, DeleteStyle, ExpandPath, ListEndpoint, Model, Object, ObjectType, TypeDescriptor,
};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::Customer,
    object: "customer",
    prefix: "cus_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/customers/{id}"),
    list: Some(ListEndpoint {
        path: "/v1/customers",
        required: &[],
        created: true,
        lookups: &[],
        parent_first: false,
        cursor: CursorRule::ANY,
        deep: &[],
    }),
    sublists: &[],
    filters: &["email"],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[],
    expand: &[
        // The mock does not model sources or test clocks: both fields are always null.
        ExpandPath {
            path: "default_source",
            target: None,
        },
        ExpandPath {
            path: "test_clock",
            target: None,
        },
        // The mock has no tax IDs: when expanded, the list is empty (assumed).
        ExpandPath {
            path: "tax_ids",
            target: None,
        },
    ],
    delete: DeleteStyle::Stub,
    events: &["customer.created", "customer.updated", "customer.deleted"],
    scope_object: false,
};

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        // Free text.
        "email" => !value.is_empty(),
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let c = Customer::of(o).expect("customer filter applied to another type");
    if !filter_value(param, value) {
        return None;
    }
    match param {
        "email" => Some(c.email.as_deref() == Some(value)),
        _ => panic!("customer has no list filter {param:?}"),
    }
}
