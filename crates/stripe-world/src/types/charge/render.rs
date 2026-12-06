//! The charge's renderers: one per distinct shape. What is refunded is summed over the
//! charge's live refunds, which are embedded only when `expand[]` names `refunds`. Fields
//! the model does not carry render as Stripe returns them for a card charge with automatic
//! capture, no Connect, receipt, shipping or dispute (values carried from v1). The card's
//! fingerprint and the network's transaction ID, which Stripe draws, are not modelled:
//! `null`.

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use ductkit_stripe_schema::support::{Expandable, List};
use serde_json::Value;

use super::model::{Charge, ChargeStatus};
use crate::registry::{Model, ObjectType, descriptor};
use crate::render::{ExpandTree, included_list, link, link_opt, linked, to_value};
use crate::types::payment_method::PaymentMethod;
use crate::types::payment_method::render::{
    CARD_COUNTRY, FUNDING, acacia_billing_details, billing_details,
};
use crate::types::refund::{self, Refund};
use crate::view::View;

/// The statement descriptor of the mock's account (carried from v1).
const STATEMENT_DESCRIPTOR: &str = "DUCTKIT MOCK";

pub(crate) fn render(view: &View, c: &Charge, expand: &ExpandTree) -> Value {
    let l = Links {
        customer: link_opt(
            view,
            expand,
            "customer",
            ObjectType::Customer,
            c.customer.as_deref(),
        ),
        payment_intent: link(
            view,
            expand,
            "payment_intent",
            ObjectType::PaymentIntent,
            &c.payment_intent,
        ),
        invoice: link_opt(
            view,
            expand,
            "invoice",
            ObjectType::Invoice,
            c.invoice.as_deref(),
        ),
    };
    match view.version {
        ApiVersion::Acacia => to_value(acacia(view, c, l, expand)),
        ApiVersion::Dahlia => to_value(dahlia(view, c, l, expand)),
        ApiVersion::Endive => to_value(endive(view, c, l, expand)),
    }
}

/// The charge's links, expanded as the request asks.
struct Links {
    customer: Option<Expandable<Value>>,
    payment_intent: Expandable<Value>,
    /// Acacia's only (spec 6.1).
    invoice: Option<Expandable<Value>>,
}

fn succeeded(c: &Charge) -> bool {
    c.status == ChargeStatus::Succeeded
}

/// A succeeded charge is captured in full; a failed one captures nothing.
fn amount_captured(c: &Charge) -> i64 {
    if succeeded(c) { c.amount } else { 0 }
}

/// The total of the charge's live refunds (not stored: spec 6.1).
pub(crate) fn amount_refunded(view: &View, c: &Charge) -> i64 {
    let e = refunds_list();
    view.members(ObjectType::Charge, &c.id, e.child, e.by)
        .iter()
        .filter_map(|o| Refund::of(o.state()))
        .map(|r| r.amount)
        .sum()
}

/// The charge's embedded `refunds`.
fn refunds_list() -> &'static crate::registry::Embedded {
    descriptor(ObjectType::Charge)
        .embedded
        .iter()
        .find(|e| e.field == "refunds")
        .expect("a charge embeds its refunds")
}

/// `refunds`, present only when the request expands it (calibration H.12), each refund
/// rendered by `refund` with the paths below the list.
fn included_refunds<T>(
    view: &View,
    c: &Charge,
    expand: &ExpandTree,
    refund: fn(&View, &Refund, &ExpandTree) -> T,
) -> Option<List<T>> {
    included_list(
        view,
        expand,
        ObjectType::Charge,
        &c.id,
        "refunds",
        |o, sub| refund(view, Refund::of(o).expect("a refund"), sub),
    )
}

/// The network's verdict: approved, or a generic decline (the only decline the mock
/// models).
fn outcome(c: &Charge) -> acacia::ChargeOutcome {
    let (network_status, reason, seller_message, type_) = match c.status {
        ChargeStatus::Succeeded => (
            "approved_by_network",
            None,
            "Payment complete.",
            "authorized",
        ),
        ChargeStatus::Failed => (
            "declined_by_network",
            Some("generic_decline".to_owned()),
            "The bank did not return any further details with this decline.",
            "issuer_declined",
        ),
    };
    acacia::ChargeOutcome {
        advice_code: Some(None),
        network_advice_code: Some(None),
        network_decline_code: Some(None),
        network_status: Some(Some(network_status.into())),
        reason: Some(reason),
        risk_level: Some("normal".into()),
        risk_score: None,
        rule: None,
        seller_message: Some(Some(seller_message.into())),
        type_: type_.into(),
    }
}

/// The status in the version module `$v`'s enum.
macro_rules! status {
    ($v:ident, $s:expr) => {
        match $s {
            ChargeStatus::Succeeded => $v::ChargeStatus::Succeeded,
            ChargeStatus::Failed => $v::ChargeStatus::Failed,
        }
    };
}

/// The charged card in the version module `$v`'s types, read from its payment method.
/// `$extra` sets the version's further fields.
macro_rules! card_details {
    ($v:ident, $view:expr, $c:expr $(, $extra:ident: $value:expr)*) => {{
        let c: &Charge = $c;
        let pm = linked::<PaymentMethod>($view, &c.payment_method);
        $v::PaymentMethodDetailsCard {
            amount_authorized: Some(succeeded(c).then_some(c.amount)),
            authorization_code: Some(None),
            brand: Some(Some(pm.brand.clone())),
            capture_before: None,
            checks: Some(Some($v::PaymentMethodDetailsCardChecks {
                address_line1_check: Some(None),
                address_postal_code_check: Some(None),
                cvc_check: Some(Some("pass".into())),
            })),
            country: Some(Some(CARD_COUNTRY.into())),
            exp_month: i64::from(pm.exp_month),
            exp_year: i64::from(pm.exp_year),
            extended_authorization: None,
            fingerprint: Some(None),
            funding: Some(Some(FUNDING.into())),
            incremental_authorization: None,
            installments: Some(None),
            last4: Some(Some(pm.last4.clone())),
            mandate: Some(None),
            multicapture: None,
            network: Some(Some(pm.brand.clone())),
            network_token: Some(Some($v::PaymentMethodDetailsCardNetworkToken { used: false })),
            network_transaction_id: Some(None),
            overcapture: None,
            regulated_status: Some(Some($v::PaymentMethodDetailsCardRegulatedStatus::Unregulated)),
            three_d_secure: Some(None),
            wallet: Some(None),
            $($extra: $value,)*
        }
    }};
}

fn acacia(view: &View, c: &Charge, l: Links, expand: &ExpandTree) -> acacia::Charge {
    let refunded = amount_refunded(view, c);
    acacia::Charge {
        amount: c.amount,
        amount_captured: amount_captured(c),
        amount_refunded: refunded,
        application: Some(None),
        application_fee: Some(None),
        application_fee_amount: Some(None),
        balance_transaction: Some(c.balance_transaction.clone()),
        billing_details: acacia_billing_details(),
        calculated_statement_descriptor: Some(Some(STATEMENT_DESCRIPTOR.into())),
        captured: succeeded(c),
        created: c.created.unix_seconds(),
        currency: c.currency.clone(),
        customer: Some(l.customer),
        description: Some(None),
        disputed: false,
        failure_balance_transaction: Some(None),
        failure_code: Some(c.failure_code.clone()),
        failure_message: Some(c.failure_message.clone()),
        fraud_details: Some(Some(acacia::ChargeFraudDetails {
            stripe_report: None,
            user_report: None,
        })),
        id: c.id.clone(),
        invoice: Some(l.invoice),
        livemode: false,
        metadata: c.metadata.clone(),
        object: acacia::ChargeObject::Charge,
        on_behalf_of: Some(None),
        outcome: Some(Some(outcome(c))),
        paid: succeeded(c),
        payment_intent: Some(Some(l.payment_intent)),
        payment_method: Some(Some(c.payment_method.clone())),
        payment_method_details: Some(Some(acacia_details(view, c))),
        radar_options: None,
        receipt_email: Some(None),
        receipt_number: Some(None),
        receipt_url: Some(None),
        refunded: refunded == c.amount,
        refunds: included_refunds(view, c, expand, refund::render::acacia).map(Some),
        review: Some(None),
        shipping: Some(None),
        source_transfer: Some(None),
        statement_descriptor: Some(None),
        statement_descriptor_suffix: Some(None),
        status: status!(acacia, c.status),
        transfer: None,
        transfer_data: Some(None),
        transfer_group: Some(None),
    }
}

fn dahlia(view: &View, c: &Charge, l: Links, expand: &ExpandTree) -> dahlia::Charge {
    let refunded = amount_refunded(view, c);
    dahlia::Charge {
        amount: c.amount,
        amount_captured: amount_captured(c),
        amount_refunded: refunded,
        application: Some(None),
        application_fee: Some(None),
        application_fee_amount: Some(None),
        balance_transaction: Some(c.balance_transaction.clone()),
        billing_details: billing_details(),
        calculated_statement_descriptor: Some(Some(STATEMENT_DESCRIPTOR.into())),
        captured: succeeded(c),
        created: c.created.unix_seconds(),
        currency: c.currency.clone(),
        customer: Some(l.customer),
        description: Some(None),
        disputed: false,
        failure_balance_transaction: Some(None),
        failure_code: Some(c.failure_code.clone()),
        failure_message: Some(c.failure_message.clone()),
        fraud_details: Some(Some(acacia::ChargeFraudDetails {
            stripe_report: None,
            user_report: None,
        })),
        id: c.id.clone(),
        livemode: false,
        metadata: c.metadata.clone(),
        object: dahlia::ChargeObject::Charge,
        on_behalf_of: Some(None),
        outcome: Some(Some(outcome(c))),
        paid: succeeded(c),
        payment_intent: Some(Some(l.payment_intent)),
        payment_method: Some(Some(c.payment_method.clone())),
        payment_method_details: Some(Some(dahlia_details(view, c))),
        presentment_details: None,
        radar_options: None,
        receipt_email: Some(None),
        receipt_number: Some(None),
        receipt_url: Some(None),
        refunded: refunded == c.amount,
        refunds: included_refunds(view, c, expand, refund::render::dahlia).map(Some),
        review: Some(None),
        shipping: Some(None),
        source_transfer: Some(None),
        statement_descriptor: Some(None),
        statement_descriptor_suffix: Some(None),
        status: status!(dahlia, c.status),
        transfer: None,
        transfer_data: Some(None),
        transfer_group: Some(None),
    }
}

fn endive(view: &View, c: &Charge, l: Links, expand: &ExpandTree) -> endive::Charge {
    let refunded = amount_refunded(view, c);
    endive::Charge {
        amount: c.amount,
        amount_captured: amount_captured(c),
        amount_refunded: refunded,
        application: Some(None),
        application_fee: Some(None),
        application_fee_amount: Some(None),
        balance_transaction: Some(c.balance_transaction.clone()),
        billing_details: billing_details(),
        calculated_statement_descriptor: Some(Some(STATEMENT_DESCRIPTOR.into())),
        captured: succeeded(c),
        created: c.created.unix_seconds(),
        currency: c.currency.clone(),
        customer: Some(l.customer),
        description: Some(None),
        disputed: false,
        failure_balance_transaction: Some(None),
        failure_code: Some(c.failure_code.clone()),
        failure_message: Some(c.failure_message.clone()),
        fraud_details: Some(Some(acacia::ChargeFraudDetails {
            stripe_report: None,
            user_report: None,
        })),
        id: c.id.clone(),
        livemode: false,
        metadata: c.metadata.clone(),
        object: endive::ChargeObject::Charge,
        on_behalf_of: Some(None),
        outcome: Some(Some(outcome(c))),
        paid: succeeded(c),
        payment_intent: Some(Some(l.payment_intent)),
        payment_method: Some(Some(c.payment_method.clone())),
        payment_method_details: Some(Some(endive_details(view, c))),
        presentment_details: None,
        radar_options: None,
        receipt_email: Some(None),
        receipt_number: Some(None),
        receipt_url: Some(None),
        refunded: refunded == c.amount,
        refunds: included_refunds(view, c, expand, refund::render::endive).map(Some),
        review: Some(None),
        shipping: Some(None),
        source_transfer: Some(None),
        statement_descriptor: Some(None),
        statement_descriptor_suffix: Some(None),
        status: status!(endive, c.status),
        transfer: None,
        transfer_data: Some(None),
        transfer_group: Some(None),
    }
}

fn acacia_details(view: &View, c: &Charge) -> acacia::PaymentMethodDetails {
    acacia::PaymentMethodDetails {
        ach_credit_transfer: None,
        ach_debit: None,
        acss_debit: None,
        affirm: None,
        afterpay_clearpay: None,
        alipay: None,
        alma: None,
        amazon_pay: None,
        au_becs_debit: None,
        bacs_debit: None,
        bancontact: None,
        blik: None,
        boleto: None,
        card: Some(card_details!(acacia, view, c)),
        card_present: None,
        cashapp: None,
        customer_balance: None,
        eps: None,
        fpx: None,
        giropay: None,
        grabpay: None,
        ideal: None,
        interac_present: None,
        kakao_pay: None,
        klarna: None,
        konbini: None,
        kr_card: None,
        link: None,
        mobilepay: None,
        multibanco: None,
        naver_pay: None,
        oxxo: None,
        p24: None,
        pay_by_bank: None,
        payco: None,
        paynow: None,
        paypal: None,
        pix: None,
        promptpay: None,
        revolut_pay: None,
        samsung_pay: None,
        sepa_debit: None,
        sofort: None,
        stripe_account: None,
        swish: None,
        twint: None,
        type_: "card".into(),
        us_bank_account: None,
        wechat: None,
        wechat_pay: None,
        zip: None,
    }
}

fn dahlia_details(view: &View, c: &Charge) -> dahlia::PaymentMethodDetails {
    dahlia::PaymentMethodDetails {
        ach_credit_transfer: None,
        ach_debit: None,
        acss_debit: None,
        affirm: None,
        afterpay_clearpay: None,
        alipay: None,
        alma: None,
        amazon_pay: None,
        au_becs_debit: None,
        bacs_debit: None,
        bancontact: None,
        billie: None,
        bizum: None,
        blik: None,
        boleto: None,
        card: Some(card_details!(dahlia, view, c, transaction_link_id: Some(None))),
        card_present: None,
        cashapp: None,
        crypto: None,
        customer_balance: None,
        eps: None,
        fpx: None,
        giropay: None,
        grabpay: None,
        ideal: None,
        interac_present: None,
        kakao_pay: None,
        klarna: None,
        konbini: None,
        kr_card: None,
        link: None,
        mb_way: None,
        mobilepay: None,
        multibanco: None,
        naver_pay: None,
        nz_bank_account: None,
        oxxo: None,
        p24: None,
        pay_by_bank: None,
        payco: None,
        paynow: None,
        paypal: None,
        payto: None,
        pix: None,
        promptpay: None,
        revolut_pay: None,
        samsung_pay: None,
        satispay: None,
        scalapay: None,
        sepa_debit: None,
        sequra: None,
        sofort: None,
        stripe_account: None,
        sunbit: None,
        swish: None,
        twint: None,
        type_: "card".into(),
        upi: None,
        us_bank_account: None,
        wechat: None,
        wechat_pay: None,
        zip: None,
    }
}

fn endive_details(view: &View, c: &Charge) -> endive::PaymentMethodDetails {
    endive::PaymentMethodDetails {
        ach_credit_transfer: None,
        ach_debit: None,
        acss_debit: None,
        affirm: None,
        afterpay_clearpay: None,
        alipay: None,
        alma: None,
        amazon_pay: None,
        au_becs_debit: None,
        bacs_debit: None,
        bancontact: None,
        billie: None,
        bizum: None,
        blik: None,
        boleto: None,
        card: Some(
            card_details!(endive, view, c, electronic_commerce_indicator: Some(None), setup_credential_usage: None, stored_credential_usage: None, transaction_link_id: Some(None)),
        ),
        card_present: None,
        cashapp: None,
        crypto: None,
        customer_balance: None,
        eps: None,
        fpx: None,
        giropay: None,
        grabpay: None,
        ideal: None,
        interac_present: None,
        kakao_pay: None,
        klarna: None,
        konbini: None,
        kr_card: None,
        link: None,
        mb_way: None,
        mobilepay: None,
        multibanco: None,
        naver_pay: None,
        nz_bank_account: None,
        oxxo: None,
        p24: None,
        pay_by_bank: None,
        payco: None,
        paynow: None,
        paypal: None,
        paypay: None,
        payto: None,
        pix: None,
        promptpay: None,
        revolut_pay: None,
        samsung_pay: None,
        satispay: None,
        scalapay: None,
        sepa_debit: None,
        sequra: None,
        sofort: None,
        stripe_account: None,
        sunbit: None,
        swish: None,
        twint: None,
        type_: "card".into(),
        upi: None,
        us_bank_account: None,
        wechat: None,
        wechat_pay: None,
        zip: None,
    }
}
