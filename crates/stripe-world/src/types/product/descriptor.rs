//! The product's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::Product;
use crate::registry::{
    CursorRule, DeleteStyle, ExpandPath, ListEndpoint, Model, Object, ObjectType, TypeDescriptor,
};
use crate::types::parse_bool;
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::Product,
    object: "product",
    prefix: "prod_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/products/{id}"),
    list: Some(ListEndpoint {
        path: "/v1/products",
        required: &[],
        created: true,
        lookups: &[],
        parent_first: false,
        cursor: CursorRule::ANY,
        deep: &[],
    }),
    sublists: &[],
    filters: &["active"],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[],
    expand: &[
        // The mock has no default-price link and does not model tax codes: both fields are
        // always null.
        ExpandPath {
            path: "default_price",
            target: None,
        },
        ExpandPath {
            path: "tax_code",
            target: None,
        },
    ],
    // A retrieve after the delete answers 404 (calibration T.2).
    delete: DeleteStyle::NotFound,
    events: &["product.created", "product.updated", "product.deleted"],
    scope_object: false,
};

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        "active" => parse_bool(value).is_some(),
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let p = Product::of(o).expect("product filter applied to another type");
    match param {
        "active" => parse_bool(value).map(|v| p.active == v),
        _ => panic!("product has no list filter {param:?}"),
    }
}
