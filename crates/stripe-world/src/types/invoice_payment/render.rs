//! The invoice payment's renderer: one shape, dahlia's and endive's. Acacia has no invoice
//! payment type.

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::dahlia;
use serde_json::Value;

use super::model::{InpayStatus, InvoicePayment};
use crate::registry::ObjectType;
use crate::render::{ExpandTree, link, to_value};
use crate::time::SimTime;
use crate::view::View;

pub(crate) fn render(view: &View, p: &InvoicePayment, expand: &ExpandTree) -> Value {
    match view.version {
        ApiVersion::Acacia => unreachable!("acacia has no invoice payments"),
        ApiVersion::Dahlia | ApiVersion::Endive => to_value(shape(view, p, expand)),
    }
}

/// The payment in dahlia's (and endive's) types.
pub(crate) fn shape(
    view: &View,
    p: &InvoicePayment,
    expand: &ExpandTree,
) -> dahlia::InvoicePayment {
    dahlia::InvoicePayment {
        amount_paid: Some(p.amount_paid),
        amount_requested: p.amount_requested,
        created: p.created.unix_seconds(),
        currency: p.currency.clone(),
        id: p.id.clone(),
        invoice: link(view, expand, "invoice", ObjectType::Invoice, &p.invoice),
        is_default: is_default(view, p),
        livemode: false,
        object: dahlia::InvoicePaymentObject::InvoicePayment,
        payment: dahlia::InvoicesPaymentsInvoicePaymentAssociatedPayment {
            charge: None,
            payment_intent: Some(link(
                view,
                expand,
                "payment.payment_intent",
                ObjectType::PaymentIntent,
                &p.payment_intent,
            )),
            payment_record: None,
            type_: dahlia::InvoicesPaymentsInvoicePaymentAssociatedPaymentType::PaymentIntent,
        },
        status: status(p.status).into(),
        status_transitions: dahlia::InvoicesPaymentsInvoicePaymentStatusTransitions {
            canceled_at: Some(None),
            paid_at: Some(p.paid_at.map(SimTime::unix_seconds)),
        },
    }
}

fn status(s: InpayStatus) -> &'static str {
    match s {
        InpayStatus::Open => "open",
        InpayStatus::Paid => "paid",
    }
}

/// Whether this is its invoice's default payment: the first one made (assumed: the mock
/// makes at most one per invoice).
fn is_default(view: &View, p: &InvoicePayment) -> bool {
    let first = view
        .children(ObjectType::Invoice, &p.invoice, ObjectType::InvoicePayment)
        .into_iter()
        .next();
    first.is_some_and(|o| o.key().id == p.id)
}
