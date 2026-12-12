//! The invoice payment's descriptor.

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::dahlia::InvoicesPaymentsInvoicePaymentAssociatedPaymentType;

use super::model::InvoicePayment;
use crate::registry::{
    CursorRule, CursorScope, DeepFilter, DeleteStyle, ExpandPath, ListEndpoint, Lookup, Model,
    Object, ObjectType, Parent, TypeDescriptor,
};
use crate::view::View;

pub(crate) static DESCRIPTOR: TypeDescriptor = TypeDescriptor {
    ty: ObjectType::InvoicePayment,
    object: "invoice_payment",
    prefix: "inpay_",
    parent: Some(Parent {
        ty: ObjectType::Invoice,
        link: |o| &payment(o).invoice,
        field: "invoice",
    }),
    // Acacia has no invoice payments (spec 6.1).
    since: ApiVersion::Dahlia,
    retrieve: Some("/v1/invoice_payments/{id}"),
    // No filter is required (calibration H.8).
    list: Some(ListEndpoint {
        path: "/v1/invoice_payments",
        required: &[],
        created: true,
        // An unknown `invoice` is 400 (calibration T.21, T.25); `payment[...]` naming nothing lists
        // nothing (T.21).
        lookups: &[Lookup {
            param: "invoice",
            ty: ObjectType::Invoice,
            error_param: "invoice",
            not_found: false,
            deleted_missing: false,
        }],
        // The specs require `type` inside `payment` (assumed: not calibrated).
        parent_first: false,
        // Its unknown cursor is 404 on `invoice_payment` (calibration T.24, T.25).
        cursor: CursorRule {
            param: Some("invoice_payment"),
            not_found: true,
            scope: CursorScope::Any,
        },
        deep: &[DeepFilter {
            name: "payment",
            keys: &["type", "payment_intent", "payment_record"],
            required: &["type"],
        }],
    }),
    sublists: &[],
    // `payment` is a deep object: `payment[type]`, `payment[payment_intent]`,
    // `payment[payment_record]`.
    filters: &["invoice", "payment"],
    filter,
    filter_value,
    default_visible: |_| true,
    default_unless: &[],
    has_created: true,
    embedded: &[],
    expand: &[
        ExpandPath {
            path: "invoice",
            target: Some(ObjectType::Invoice),
        },
        ExpandPath {
            path: "payment.payment_intent",
            target: Some(ObjectType::PaymentIntent),
        },
        // Set only for a charge without an intent, which the mock does not make.
        ExpandPath {
            path: "payment.charge",
            target: None,
        },
    ],
    // Never deleted: spec 5.1 gives the type no deletion, and the one invoice that can be
    // deleted, a draft, has no payment yet (it is made at finalization). No flow deletes
    // one; were one deleted, a retrieve would answer 404.
    delete: DeleteStyle::NotFound,
    events: &["invoice_payment.paid"],
    scope_object: false,
};

fn payment(o: &Object) -> &InvoicePayment {
    InvoicePayment::of(o).expect("invoice payment descriptor applied to another type")
}

fn filter_value(param: &str, value: &str) -> bool {
    match param {
        "payment[type]" => serde_json::from_value::<
            InvoicesPaymentsInvoicePaymentAssociatedPaymentType,
        >(value.into())
        .is_ok_and(|t| t != InvoicesPaymentsInvoicePaymentAssociatedPaymentType::Charge),
        // IDs: free text.
        "invoice" | "payment[payment_intent]" | "payment[payment_record]" => !value.is_empty(),
        _ => false,
    }
}

fn filter(_view: &View, o: &Object, param: &str, value: &str) -> Option<bool> {
    let p = payment(o);
    if !filter_value(param, value) {
        return None;
    }
    match param {
        "invoice" => Some(p.invoice == value),
        // Every invoice payment the mock makes is paid by an intent.
        "payment[type]" => Some(value == "payment_intent"),
        "payment[payment_intent]" => Some(p.payment_intent == value),
        "payment[payment_record]" => Some(false),
        _ => panic!("invoice payment has no list filter {param:?}"),
    }
}
