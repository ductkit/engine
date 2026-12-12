//! The invoice's descriptor.

use ductkit_stripe_schema::ApiVersion;

use super::model::{InvStatus, Invoice};
use crate::registry::{
    CursorRule, DeleteStyle, Embedded, ExpandPath, ListEndpoint, Lookup, Model, Object, ObjectType,
    Order, TypeDescriptor,
};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::Invoice,
    object: "invoice",
    prefix: "in_",
    parent: None,
    since: ApiVersion::Acacia,
    retrieve: Some("/v1/invoices/{id}"),
    list: Some(ListEndpoint {
        path: "/v1/invoices",
        required: &[],
        created: true,
        // An unknown `customer` is 400; an unknown `subscription` is 404 and names `id`
        // (calibration T.21, T.25).
        lookups: &[
            Lookup {
                param: "customer",
                ty: ObjectType::Customer,
                error_param: "customer",
                not_found: false,
                deleted_missing: false,
            },
            Lookup {
                param: "subscription",
                ty: ObjectType::Subscription,
                error_param: "id",
                not_found: true,
                deleted_missing: false,
            },
        ],
        parent_first: false,
        cursor: CursorRule::ANY,
        deep: &[],
    }),
    sublists: &[],
    filters: &["customer", "subscription", "status"],
    filter,
    filter_value,
    // Invoices are not hidden by status (calibration H.3).
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[
        Embedded {
            field: "lines",
            child: ObjectType::InvoiceLineItem,
            // Newest first, embedded and in the sub-list (calibration H.11).
            order: Order::NewestFirst,
            includable: false,
            by: None,
            // Cut at the page, in a retrieve and in event payloads (calibration T.17).
            paged: true,
        },
        Embedded {
            field: "payments",
            child: ObjectType::InvoicePayment,
            // Oldest first: assumed, as the default payment is the first. Its url,
            // `/v1/invoice_payments?invoice=`, lists in the same order (`list_order`).
            order: Order::CreationAsc,
            // From dahlia, absent unless expanded (calibration H.12).
            includable: true,
            by: None,
            // Assumed: cut at the page, as the lines (T.17); not observed past a page.
            paged: true,
        },
    ],
    expand: &[
        ExpandPath {
            path: "customer",
            target: Some(ObjectType::Customer),
        },
        // Acacia only; the newer versions name the subscription under `parent`.
        ExpandPath {
            path: "subscription",
            target: Some(ObjectType::Subscription),
        },
        // Acacia only: the first invoice payment's intent and its latest charge (spec 6.1).
        ExpandPath {
            path: "payment_intent",
            target: Some(ObjectType::PaymentIntent),
        },
        ExpandPath {
            path: "charge",
            target: Some(ObjectType::Charge),
        },
        // From dahlia.
        ExpandPath {
            path: "payments",
            target: Some(ObjectType::InvoicePayment),
        },
        // The mock's invoices are paid with the customer's or the subscription's payment
        // method and never set their own: always null, but paths below it are checked
        // against a payment method's.
        ExpandPath {
            path: "default_payment_method",
            target: Some(ObjectType::PaymentMethod),
        },
        // The mock does not model Connect applications, sources, revisions, quotes or test
        // clocks, and never sets `on_behalf_of`: always null.
        ExpandPath {
            path: "application",
            target: None,
        },
        ExpandPath {
            path: "default_source",
            target: None,
        },
        ExpandPath {
            path: "latest_revision",
            target: None,
        },
        ExpandPath {
            path: "on_behalf_of",
            target: None,
        },
        // The mock models no discounts: always empty, so expanding it is a no-op
        // (calibration T.12 for an invoice's).
        ExpandPath {
            path: "discounts",
            target: None,
        },
        // The mock sets no account tax IDs: always null (calibration T.12).
        ExpandPath {
            path: "account_tax_ids",
            target: None,
        },
        ExpandPath {
            path: "quote",
            target: None,
        },
        ExpandPath {
            path: "test_clock",
            target: None,
        },
    ],
    // A deleted draft answers 404 (calibration I.2); other invoices are never deleted.
    delete: DeleteStyle::NotFound,
    events: &[
        "invoice.created",
        "invoice.updated",
        "invoice.finalized",
        "invoice.paid",
        "invoice.payment_succeeded",
        "invoice.payment_failed",
        "invoice.voided",
        "invoice.marked_uncollectible",
        "invoice.deleted",
        "invoice.upcoming",
    ],
    scope_object: false,
};

const STATUSES: &[InvStatus] = &[
    InvStatus::Draft,
    InvStatus::Open,
    InvStatus::Paid,
    InvStatus::Void,
    InvStatus::Uncollectible,
];

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        "status" => STATUSES.iter().any(|s| s.as_str() == value),
        // IDs: free text.
        "customer" | "subscription" => !value.is_empty(),
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let i = Invoice::of(o).expect("invoice filter applied to another type");
    if !filter_value(param, value) {
        return None;
    }
    match param {
        "customer" => Some(i.customer == value),
        "subscription" => Some(i.subscription.as_deref() == Some(value)),
        "status" => Some(i.status.as_str() == value),
        _ => panic!("invoice has no list filter {param:?}"),
    }
}
