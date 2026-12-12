//! The invoice line item's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::InvoiceLineItem;
use crate::registry::{
    CursorRule, CursorScope, DeleteStyle, ExpandPath, Model, Object, ObjectType, Order, Parent,
    SubList, TypeDescriptor,
};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::InvoiceLineItem,
    object: "line_item",
    prefix: "il_",
    parent: Some(Parent {
        ty: ObjectType::Invoice,
        link: |o| &line(o).invoice,
        field: "invoice",
    }),
    since: ApiVersion::Acacia,
    // Served only in its invoice and the invoice's sub-list.
    retrieve: None,
    list: None,
    sublists: &[SubList {
        path: "/v1/invoices/{id}/lines",
        parent: ObjectType::Invoice,
        // Newest first (calibration H.11).
        // A missing invoice names `invoice` and is judged before a cursor (calibration T.8, T.23).
        missing_param: "invoice",
        parent_first: true,
        // Calibration T.19.
        cursor: CursorRule {
            scope: CursorScope::MembersOr("Invoice {parent} does not have a line item {id}"),
            ..CursorRule::ANY
        },
        child_order: Order::NewestFirst,
        by: None,
        filters: &[],
    }],
    filters: &[],
    filter,
    filter_value: |_, _| false,
    default_visible: |_| true,
    default_unless: &[],
    has_created: false,
    embedded: &[],
    expand: &[
        // Acacia only, as are `invoice_item` and `subscription_item`.
        ExpandPath {
            path: "subscription",
            target: Some(ObjectType::Subscription),
        },
        ExpandPath {
            path: "invoice_item",
            target: Some(ObjectType::InvoiceItem),
        },
        ExpandPath {
            path: "subscription_item",
            target: Some(ObjectType::SubscriptionItem),
        },
        // The mock models no discounts: always empty, so expanding it is a no-op
        // (calibration T.12 for an invoice's).
        ExpandPath {
            path: "discounts",
            target: None,
        },
    ],
    // It goes with its draft or its invoice item; there is nothing to retrieve.
    delete: DeleteStyle::NotFound,
    // None of its own: its invoice's events announce it (calibration B.9).
    events: &[],
    scope_object: false,
};

fn line(o: &Object) -> &InvoiceLineItem {
    InvoiceLineItem::of(o).expect("line item descriptor applied to another type")
}

fn filter(_view: &View, _o: &Object, param: &str, _value: &str) -> Option<bool> {
    panic!("line item has no list filter {param:?}")
}
