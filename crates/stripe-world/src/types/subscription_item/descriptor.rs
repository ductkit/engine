//! The subscription item's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::SubscriptionItem;
use crate::registry::{
    CursorRule, CursorScope, DeleteStyle, ExpandPath, ListEndpoint, Model, Object, ObjectType,
    Parent, TypeDescriptor,
};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::SubscriptionItem,
    object: "subscription_item",
    prefix: "si_",
    parent: Some(Parent {
        ty: ObjectType::Subscription,
        link: |o| &item(o).subscription,
        field: "subscription",
    }),
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/subscription_items/{id}"),
    // The list requires `subscription` (calibration H.9) and takes no `created`.
    list: Some(ListEndpoint {
        path: "/v1/subscription_items",
        required: &["subscription"],
        created: false,
        lookups: &[],
        parent_first: true,
        // Calibration T.19.
        cursor: CursorRule {
            scope: CursorScope::MembersOr(
                "Subscription {parent} does not have a subscription item with ID {id}",
            ),
            ..CursorRule::ANY
        },
        deep: &[],
    }),
    sublists: &[],
    filters: &["subscription"],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[],
    expand: &[
        // The mock models no discounts: always empty, so expanding it is a no-op
        // (calibration T.12 for an invoice's).
        ExpandPath {
            path: "discounts",
            target: None,
        },
    ],
    // Assumed: I.2 did not run a deleted subscription item's retrieve.
    delete: DeleteStyle::NotFound,
    // None of its own: its subscription's events announce it (calibration B.8).
    events: &[],
    scope_object: false,
};

fn item(o: &Object) -> &SubscriptionItem {
    SubscriptionItem::of(o).expect("subscription item descriptor applied to another type")
}

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        // An ID: free text.
        "subscription" => !value.is_empty(),
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let i = item(o);
    if !filter_value(param, value) {
        return None;
    }
    match param {
        "subscription" => Some(i.subscription == value),
        _ => panic!("subscription item has no list filter {param:?}"),
    }
}
