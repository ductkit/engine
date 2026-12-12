//! The price's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::Price;
use crate::registry::{
    CursorRule, DeleteStyle, ExpandPath, ListEndpoint, Lookup, Model, Object, ObjectType,
    TypeDescriptor,
};
use crate::types::parse_bool;
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::Price,
    object: "price",
    prefix: "price_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/prices/{id}"),
    list: Some(ListEndpoint {
        path: "/v1/prices",
        required: &[],
        created: true,
        // An unknown `product` is 400 (calibration T.21, T.25). A deleted product is assumed to filter
        // as usual, as a deleted customer does on most lists (T.22).
        lookups: &[Lookup {
            param: "product",
            ty: ObjectType::Product,
            error_param: "product",
            not_found: false,
            deleted_missing: false,
        }],
        parent_first: false,
        cursor: CursorRule::ANY,
        deep: &[],
    }),
    sublists: &[],
    filters: &["active", "product", "type", "currency"],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[],
    expand: &[ExpandPath {
        path: "product",
        target: Some(ObjectType::Product),
    }],
    delete: DeleteStyle::Never,
    events: &["price.created", "price.updated"],
    scope_object: false,
};

/// The `type` filter's value: whether it asks for recurring prices.
fn recurring(value: &str) -> Option<bool> {
    match value {
        "one_time" => Some(false),
        "recurring" => Some(true),
        _ => None,
    }
}

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        "active" => parse_bool(value).is_some(),
        "type" => recurring(value).is_some(),
        // Free text.
        "product" | "currency" => !value.is_empty(),
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let p = Price::of(o).expect("price filter applied to another type");
    if !filter_value(param, value) {
        return None;
    }
    match param {
        "active" => parse_bool(value).map(|v| p.active == v),
        "product" => Some(p.product == value),
        "type" => recurring(value).map(|r| p.recurring.is_some() == r),
        "currency" => Some(p.currency == value),
        _ => panic!("price has no list filter {param:?}"),
    }
}
