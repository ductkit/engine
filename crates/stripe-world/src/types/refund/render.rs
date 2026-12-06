//! The refund's renderers: one per distinct shape. Fields the model does not carry render
//! as Stripe returns them for a card refund with no reason, receipt or Connect reversal
//! (values carried from v1). The refund's balance transaction is not modelled: `null`.
//! From dahlia a refund names its charge's customer and payment method.

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use ductkit_stripe_schema::support::Expandable;
use serde_json::Value;

use super::model::{Refund, RefundStatus};
use crate::registry::ObjectType;
use crate::render::{ExpandTree, link, link_opt, linked, to_value};
use crate::types::charge::Charge;
use crate::view::View;

pub(crate) fn render(view: &View, r: &Refund, expand: &ExpandTree) -> Value {
    match view.version {
        ApiVersion::Acacia => to_value(acacia(view, r, expand)),
        ApiVersion::Dahlia => to_value(dahlia(view, r, expand)),
        ApiVersion::Endive => to_value(endive(view, r, expand)),
    }
}

/// The refund's links, expanded as the request asks; the customer and payment method are
/// its charge's.
struct Links {
    charge: Expandable<Value>,
    payment_intent: Expandable<Value>,
    customer: Option<Expandable<Value>>,
    payment_method: Expandable<Value>,
}

impl Links {
    fn of(view: &View, r: &Refund, expand: &ExpandTree) -> Links {
        let charge = linked::<Charge>(view, &r.charge);
        Links {
            charge: link(view, expand, "charge", ObjectType::Charge, &r.charge),
            payment_intent: link(
                view,
                expand,
                "payment_intent",
                ObjectType::PaymentIntent,
                &r.payment_intent,
            ),
            customer: link_opt(
                view,
                expand,
                "customer",
                ObjectType::Customer,
                charge.customer.as_deref(),
            ),
            payment_method: link(
                view,
                expand,
                "payment_method",
                ObjectType::PaymentMethod,
                &charge.payment_method,
            ),
        }
    }
}

fn status(r: &Refund) -> &'static str {
    match r.status {
        RefundStatus::Succeeded => "succeeded",
    }
}

/// Where the refund goes: back to the card, its network reference `pending` until it
/// arrives (calibration A.14).
fn card_destination(r: &Refund) -> acacia::RefundDestinationDetailsCard {
    acacia::RefundDestinationDetailsCard {
        reference: r.reference.clone(),
        reference_status: Some(
            if r.reference.is_some() {
                "available"
            } else {
                "pending"
            }
            .into(),
        ),
        reference_type: Some("acquirer_reference_number".into()),
        type_: acacia::RefundDestinationDetailsCardType::Refund,
    }
}

pub(crate) fn acacia(view: &View, r: &Refund, expand: &ExpandTree) -> acacia::Refund {
    let l = Links::of(view, r, expand);
    acacia::Refund {
        amount: r.amount,
        balance_transaction: Some(None),
        charge: Some(Some(l.charge)),
        created: r.created.unix_seconds(),
        currency: r.currency.clone(),
        description: None,
        destination_details: Some(acacia_destination(r)),
        failure_balance_transaction: None,
        failure_reason: None,
        id: r.id.clone(),
        instructions_email: None,
        metadata: Some(Some(r.metadata.clone())),
        next_action: None,
        object: acacia::RefundObject::Refund,
        payment_intent: Some(Some(l.payment_intent)),
        reason: Some(None),
        receipt_number: Some(None),
        source_transfer_reversal: Some(None),
        status: Some(Some(status(r).into())),
        transfer_reversal: Some(None),
    }
}

pub(crate) fn dahlia(view: &View, r: &Refund, expand: &ExpandTree) -> dahlia::Refund {
    let l = Links::of(view, r, expand);
    dahlia::Refund {
        amount: r.amount,
        balance_transaction: Some(None),
        charge: Some(Some(l.charge)),
        created: r.created.unix_seconds(),
        currency: r.currency.clone(),
        customer: Some(l.customer),
        customer_account: Some(None),
        description: None,
        destination_details: Some(dahlia_destination(r)),
        failure_balance_transaction: None,
        failure_reason: None,
        id: r.id.clone(),
        instructions_email: None,
        metadata: Some(Some(r.metadata.clone())),
        next_action: None,
        object: dahlia::RefundObject::Refund,
        payment_intent: Some(Some(l.payment_intent)),
        payment_method: Some(Some(l.payment_method)),
        pending_reason: None,
        presentment_details: None,
        reason: Some(None),
        receipt_number: Some(None),
        source_transfer_reversal: Some(None),
        status: Some(Some(status(r).into())),
        transfer_reversal: Some(None),
    }
}

pub(crate) fn endive(view: &View, r: &Refund, expand: &ExpandTree) -> endive::Refund {
    let l = Links::of(view, r, expand);
    endive::Refund {
        amount: r.amount,
        application: Some(None),
        balance_transaction: Some(None),
        charge: Some(Some(l.charge)),
        created: r.created.unix_seconds(),
        currency: r.currency.clone(),
        customer: Some(l.customer),
        customer_account: Some(None),
        description: None,
        destination_details: Some(endive_destination(r)),
        failure_balance_transaction: None,
        failure_reason: None,
        id: r.id.clone(),
        instructions_email: None,
        metadata: Some(Some(r.metadata.clone())),
        next_action: None,
        object: endive::RefundObject::Refund,
        payment_intent: Some(Some(l.payment_intent)),
        payment_method: Some(Some(l.payment_method)),
        pending_reason: None,
        presentment_details: None,
        reason: Some(None),
        receipt_number: Some(None),
        source_transfer_reversal: Some(None),
        status: Some(Some(status(r).into())),
        transfer_reversal: Some(None),
    }
}

fn acacia_destination(r: &Refund) -> acacia::RefundDestinationDetails {
    acacia::RefundDestinationDetails {
        affirm: None,
        afterpay_clearpay: None,
        alipay: None,
        alma: None,
        amazon_pay: None,
        au_bank_transfer: None,
        blik: None,
        br_bank_transfer: None,
        card: Some(card_destination(r)),
        cashapp: None,
        customer_cash_balance: None,
        eps: None,
        eu_bank_transfer: None,
        gb_bank_transfer: None,
        giropay: None,
        grabpay: None,
        jp_bank_transfer: None,
        klarna: None,
        multibanco: None,
        mx_bank_transfer: None,
        p24: None,
        paynow: None,
        paypal: None,
        pix: None,
        revolut: None,
        sofort: None,
        swish: None,
        th_bank_transfer: None,
        type_: "card".into(),
        us_bank_transfer: None,
        wechat_pay: None,
        zip: None,
    }
}

fn dahlia_destination(r: &Refund) -> dahlia::RefundDestinationDetails {
    dahlia::RefundDestinationDetails {
        affirm: None,
        afterpay_clearpay: None,
        alipay: None,
        alma: None,
        amazon_pay: None,
        au_bank_transfer: None,
        blik: None,
        br_bank_transfer: None,
        card: Some(card_destination(r)),
        cashapp: None,
        crypto: None,
        customer_cash_balance: None,
        eps: None,
        eu_bank_transfer: None,
        gb_bank_transfer: None,
        giropay: None,
        grabpay: None,
        jp_bank_transfer: None,
        klarna: None,
        mb_way: None,
        multibanco: None,
        mx_bank_transfer: None,
        nz_bank_transfer: None,
        p24: None,
        paynow: None,
        paypal: None,
        pix: None,
        revolut: None,
        scalapay: None,
        sofort: None,
        swish: None,
        th_bank_transfer: None,
        twint: None,
        type_: "card".into(),
        us_bank_transfer: None,
        wechat_pay: None,
        zip: None,
    }
}

fn endive_destination(r: &Refund) -> endive::RefundDestinationDetails {
    endive::RefundDestinationDetails {
        affirm: None,
        afterpay_clearpay: None,
        alipay: None,
        alma: None,
        amazon_pay: None,
        au_bank_transfer: None,
        bizum: None,
        blik: None,
        br_bank_transfer: None,
        card: Some(card_destination(r)),
        cashapp: None,
        crypto: None,
        customer_cash_balance: None,
        eps: None,
        eu_bank_transfer: None,
        gb_bank_transfer: None,
        giropay: None,
        grabpay: None,
        jp_bank_transfer: None,
        klarna: None,
        mb_way: None,
        multibanco: None,
        mx_bank_transfer: None,
        nz_bank_transfer: None,
        p24: None,
        paynow: None,
        paypal: None,
        pix: None,
        revolut: None,
        scalapay: None,
        sofort: None,
        swish: None,
        th_bank_transfer: None,
        twint: None,
        type_: "card".into(),
        upi: None,
        us_bank_transfer: None,
        wechat_pay: None,
        zip: None,
    }
}
