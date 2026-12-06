//! The payment method's renderers: one per distinct shape. A card with no billing details,
//! its checks and network as Stripe returns them for a test card (values carried from v1).
//! The fingerprint, which Stripe draws per card number, is not modelled: `null`.

use std::collections::BTreeMap;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use ductkit_stripe_schema::support::Expandable;
use serde_json::Value;

use super::model::PaymentMethod;
use crate::registry::ObjectType;
use crate::render::{ExpandTree, link_live, to_value};
use crate::view::View;

/// Every card the mock models is a US credit card.
pub(crate) const CARD_COUNTRY: &str = "US";
pub(crate) const FUNDING: &str = "credit";

pub(crate) fn render(view: &View, p: &PaymentMethod, expand: &ExpandTree) -> Value {
    // The schema expands `customer` to a live customer only: a deleted one stays its ID.
    let customer = p
        .customer
        .as_deref()
        .map(|id| link_live(view, expand, "customer", ObjectType::Customer, id));
    match view.version {
        ApiVersion::Acacia => to_value(acacia(p, customer)),
        ApiVersion::Dahlia => to_value(dahlia(p, customer)),
        ApiVersion::Endive => to_value(endive(p, customer)),
    }
}

/// The name Stripe displays for a brand.
pub(crate) fn display_brand(brand: &str) -> &str {
    match brand {
        "amex" => "american_express",
        other => other,
    }
}

/// The card of a payment method, in the version module `$v`'s types: the shape is the same
/// in every version, but its type is not.
macro_rules! card {
    ($v:ident, $p:expr) => {{
        let p: &PaymentMethod = $p;
        $v::PaymentMethodCard {
            brand: p.brand.clone(),
            checks: Some(Some($v::PaymentMethodCardChecks {
                address_line1_check: Some(None),
                address_postal_code_check: Some(None),
                cvc_check: Some(Some("pass".into())),
            })),
            country: Some(Some(CARD_COUNTRY.into())),
            display_brand: Some(Some(display_brand(&p.brand).into())),
            exp_month: i64::from(p.exp_month),
            exp_year: i64::from(p.exp_year),
            fingerprint: Some(None),
            funding: FUNDING.into(),
            generated_from: Some(None),
            last4: p.last4.clone(),
            networks: Some(Some($v::Networks {
                available: vec![p.brand.clone()],
                preferred: Some(None),
            })),
            regulated_status: Some(Some($v::PaymentMethodCardRegulatedStatus::Unregulated)),
            three_d_secure_usage: Some(Some($v::ThreeDSecureUsage { supported: true })),
            wallet: Some(None),
        }
    }};
}

/// An address with every part `null`.
fn empty_address() -> acacia::Address {
    acacia::Address {
        city: Some(None),
        country: Some(None),
        line1: Some(None),
        line2: Some(None),
        postal_code: Some(None),
        state: Some(None),
    }
}

/// Acacia's billing details: none given.
pub(crate) fn acacia_billing_details() -> acacia::BillingDetails {
    acacia::BillingDetails {
        address: Some(Some(empty_address())),
        email: Some(None),
        name: Some(None),
        phone: Some(None),
    }
}

/// Dahlia's and endive's billing details: none given.
pub(crate) fn billing_details() -> dahlia::BillingDetails {
    dahlia::BillingDetails {
        address: Some(Some(empty_address())),
        email: Some(None),
        name: Some(None),
        phone: Some(None),
        tax_id: Some(None),
    }
}

pub(crate) fn acacia(
    p: &PaymentMethod,
    customer: Option<Expandable<Value>>,
) -> acacia::PaymentMethod {
    acacia::PaymentMethod {
        acss_debit: None,
        affirm: None,
        afterpay_clearpay: None,
        alipay: None,
        allow_redisplay: Some(acacia::PaymentMethodAllowRedisplay::Unspecified),
        alma: None,
        amazon_pay: None,
        au_becs_debit: None,
        bacs_debit: None,
        bancontact: None,
        billing_details: acacia_billing_details(),
        blik: None,
        boleto: None,
        card: Some(card!(acacia, p)),
        card_present: None,
        cashapp: None,
        created: p.created.unix_seconds(),
        customer: Some(customer),
        customer_balance: None,
        eps: None,
        fpx: None,
        giropay: None,
        grabpay: None,
        id: p.id.clone(),
        ideal: None,
        interac_present: None,
        kakao_pay: None,
        klarna: None,
        konbini: None,
        kr_card: None,
        link: None,
        livemode: false,
        metadata: Some(Some(BTreeMap::new())),
        mobilepay: None,
        multibanco: None,
        naver_pay: None,
        object: acacia::PaymentMethodObject::PaymentMethod,
        oxxo: None,
        p24: None,
        pay_by_bank: None,
        payco: None,
        paynow: None,
        paypal: None,
        pix: None,
        promptpay: None,
        radar_options: None,
        revolut_pay: None,
        samsung_pay: None,
        sepa_debit: None,
        sofort: None,
        swish: None,
        twint: None,
        type_: acacia::PaymentMethodType::Card,
        us_bank_account: None,
        wechat_pay: None,
        zip: None,
    }
}

pub(crate) fn dahlia(
    p: &PaymentMethod,
    customer: Option<Expandable<Value>>,
) -> dahlia::PaymentMethod {
    dahlia::PaymentMethod {
        acss_debit: None,
        affirm: None,
        afterpay_clearpay: None,
        alipay: None,
        allow_redisplay: Some(dahlia::PaymentMethodAllowRedisplay::Unspecified),
        alma: None,
        amazon_pay: None,
        au_becs_debit: None,
        bacs_debit: None,
        bancontact: None,
        billie: None,
        billing_details: billing_details(),
        bizum: None,
        blik: None,
        boleto: None,
        card: Some(card!(dahlia, p)),
        card_present: None,
        cashapp: None,
        created: p.created.unix_seconds(),
        crypto: None,
        custom: None,
        customer: Some(customer),
        customer_account: Some(None),
        customer_balance: None,
        eps: None,
        fpx: None,
        giropay: None,
        grabpay: None,
        id: p.id.clone(),
        ideal: None,
        interac_present: None,
        kakao_pay: None,
        klarna: None,
        konbini: None,
        kr_card: None,
        link: None,
        livemode: false,
        mb_way: None,
        metadata: Some(Some(BTreeMap::new())),
        mobilepay: None,
        multibanco: None,
        naver_pay: None,
        nz_bank_account: None,
        object: dahlia::PaymentMethodObject::PaymentMethod,
        oxxo: None,
        p24: None,
        pay_by_bank: None,
        payco: None,
        paynow: None,
        paypal: None,
        payto: None,
        pix: None,
        promptpay: None,
        radar_options: None,
        revolut_pay: None,
        samsung_pay: None,
        satispay: None,
        scalapay: None,
        sepa_debit: None,
        sequra: None,
        sofort: None,
        sunbit: None,
        swish: None,
        twint: None,
        type_: dahlia::PaymentMethodType::Card,
        upi: None,
        us_bank_account: None,
        wechat_pay: None,
        zip: None,
    }
}

pub(crate) fn endive(
    p: &PaymentMethod,
    customer: Option<Expandable<Value>>,
) -> endive::PaymentMethod {
    endive::PaymentMethod {
        acss_debit: None,
        affirm: None,
        afterpay_clearpay: None,
        alipay: None,
        allow_redisplay: Some(endive::PaymentMethodAllowRedisplay::Unspecified),
        alma: None,
        amazon_pay: None,
        au_becs_debit: None,
        bacs_debit: None,
        bancontact: None,
        billie: None,
        billing_details: billing_details(),
        bizum: None,
        blik: None,
        boleto: None,
        card: Some(card!(endive, p)),
        card_present: None,
        cashapp: None,
        created: p.created.unix_seconds(),
        crypto: None,
        custom: None,
        customer: Some(customer),
        customer_account: Some(None),
        customer_balance: None,
        eps: None,
        fpx: None,
        giropay: None,
        grabpay: None,
        id: p.id.clone(),
        ideal: None,
        interac_present: None,
        kakao_pay: None,
        klarna: None,
        konbini: None,
        kr_card: None,
        link: None,
        livemode: false,
        mb_way: None,
        metadata: Some(Some(BTreeMap::new())),
        mobilepay: None,
        multibanco: None,
        naver_pay: None,
        nz_bank_account: None,
        object: endive::PaymentMethodObject::PaymentMethod,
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
        radar_options: None,
        revolut_pay: None,
        samsung_pay: None,
        satispay: None,
        scalapay: None,
        sepa_debit: None,
        sequra: None,
        sofort: None,
        sunbit: None,
        swish: None,
        twint: None,
        type_: endive::PaymentMethodType::Card,
        upi: None,
        us_bank_account: None,
        wechat_pay: None,
        zip: None,
    }
}
