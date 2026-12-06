//! The price's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::Price;
use crate::registry::{
    DeleteStyle, ExpandPath, ListEndpoint, Model, Object, ObjectType, TypeDescriptor,
};
use crate::types::parse_bool;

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
    }),
    sublists: &[],
    filters: &["active", "product", "type", "currency"],
    filter,
    default_visible: |_| true,
    has_created: true,
    embedded: &[],
    expand: &[ExpandPath {
        path: "product",
        target: ObjectType::Product,
    }],
    delete: DeleteStyle::Never,
    events: &["price.created", "price.updated"],
    scope_object: false,
};

fn filter(o: &Object, param: &str, value: &str) -> Option<bool> {
    let p = Price::of(o).expect("price filter applied to another type");
    match param {
        "active" => parse_bool(value).map(|v| p.active == v),
        "product" => Some(p.product == value),
        "type" => match value {
            "one_time" => Some(p.recurring.is_none()),
            "recurring" => Some(p.recurring.is_some()),
            _ => None,
        },
        "currency" => Some(p.currency == value),
        _ => panic!("price has no list filter {param:?}"),
    }
}
