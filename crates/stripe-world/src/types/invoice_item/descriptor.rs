//! The invoice item's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::InvoiceItem;
use crate::registry::{
    DeleteStyle, ExpandPath, ListEndpoint, Model, Object, ObjectType, TypeDescriptor,
};
use crate::types::{created_matches, parse_bool};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::InvoiceItem,
    object: "invoiceitem",
    prefix: "ii_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/invoiceitems/{id}"),
    // The schema has no `created`: the list's `created` is a filter on `date`.
    list: Some(ListEndpoint {
        path: "/v1/invoiceitems",
        required: &[],
        created: false,
        lookups: &[],
        deep: &[],
    }),
    sublists: &[],
    filters: &["customer", "invoice", "pending", "created"],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: false,
    embedded: &[],
    expand: &[
        ExpandPath {
            path: "customer",
            target: Some(ObjectType::Customer),
        },
        ExpandPath {
            path: "invoice",
            target: Some(ObjectType::Invoice),
        },
        // Acacia's; the mock makes no subscription items' invoice items (prorations) and
        // does not model test clocks: always null.
        ExpandPath {
            path: "subscription",
            target: None,
        },
        // The mock models no discounts: always empty, so expanding it is a no-op
        // (calibration T.12 for an invoice's).
        ExpandPath {
            path: "discounts",
            target: None,
        },
        ExpandPath {
            path: "test_clock",
            target: None,
        },
    ],
    // A deleted invoice item answers 404 (calibration I.2).
    delete: DeleteStyle::NotFound,
    events: &["invoiceitem.created", "invoiceitem.deleted"],
    scope_object: false,
};

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        "pending" => parse_bool(value).is_some(),
        // IDs: free text.
        "customer" | "invoice" => !value.is_empty(),
        p if p == "created" || p.starts_with("created[") => {
            created_matches(p, value, crate::time::SimTime(0)).is_some()
        }
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let i = InvoiceItem::of(o).expect("invoice item filter applied to another type");
    if !filter_value(param, value) {
        return None;
    }
    match param {
        "customer" => Some(i.customer == value),
        "invoice" => Some(i.invoice.as_deref() == Some(value)),
        // Pending: on no invoice yet.
        "pending" => parse_bool(value).map(|p| i.invoice.is_none() == p),
        // `created` reads `date` (calibration H.7 tried `created` on other lists only).
        p => created_matches(p, value, i.date),
    }
}
