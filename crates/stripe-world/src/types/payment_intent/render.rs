//! The payment intent's renderers: one per distinct shape. Fields the model does not carry
//! render as Stripe returns them for a card payment confirmed on creation, with automatic
//! capture and no Connect, shipping or receipt (values carried from v1). The client secret,
//! which Stripe draws, is not modelled: `null`.

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use ductkit_stripe_schema::support::{Expandable, List};
use serde_json::Value;

use super::model::{PaymentIntent, PiStatus};
use crate::registry::ObjectType;
use crate::render::{ExpandTree, empty_included_list, link_opt, linked, to_value};
use crate::time::SimTime;
use crate::types::payment_method::{self, PaymentMethod};
use crate::view::View;

pub(crate) fn render(view: &View, p: &PaymentIntent, expand: &ExpandTree) -> Value {
    let l = Links {
        customer: link_opt(
            view,
            expand,
            "customer",
            ObjectType::Customer,
            p.customer.as_deref(),
        ),
        payment_method: link_opt(
            view,
            expand,
            "payment_method",
            ObjectType::PaymentMethod,
            p.payment_method.as_deref(),
        ),
        latest_charge: link_opt(
            view,
            expand,
            "latest_charge",
            ObjectType::Charge,
            p.latest_charge.as_deref(),
        ),
        invoice: link_opt(
            view,
            expand,
            "invoice",
            ObjectType::Invoice,
            p.invoice.as_deref(),
        ),
        line_items: empty_included_list(
            expand,
            "amount_details.line_items",
            format!("/v1/payment_intents/{}/amount_details_line_items", p.id),
        ),
    };
    match view.version {
        ApiVersion::Acacia => to_value(acacia(view, p, l)),
        ApiVersion::Dahlia => to_value(dahlia(view, p, l)),
        ApiVersion::Endive => to_value(endive(view, p, l)),
    }
}

/// The intent's links, expanded as the request asks.
struct Links {
    customer: Option<Expandable<Value>>,
    payment_method: Option<Expandable<Value>>,
    latest_charge: Option<Expandable<Value>>,
    /// Acacia's only (spec 6.1).
    invoice: Option<Expandable<Value>>,
    /// `amount_details.line_items`, from dahlia: absent unless the request expands it.
    /// Acacia has no such field, so its renderer ignores this value.
    line_items: Option<List<dahlia::PaymentIntentAmountDetailsLineItem>>,
}

/// What the intent has collected: all of it once succeeded.
fn amount_received(p: &PaymentIntent) -> i64 {
    match p.status {
        PiStatus::Succeeded => p.amount,
        PiStatus::RequiresPaymentMethod | PiStatus::Canceled => 0,
    }
}

/// The status in the version module `$v`'s enum.
macro_rules! status {
    ($v:ident, $s:expr) => {
        match $s {
            PiStatus::RequiresPaymentMethod => $v::PaymentIntentStatus::RequiresPaymentMethod,
            PiStatus::Succeeded => $v::PaymentIntentStatus::Succeeded,
            PiStatus::Canceled => $v::PaymentIntentStatus::Canceled,
        }
    };
}

/// The latest charge's card error in the version module `$v`'s types, naming the declined
/// payment method as that version renders it, unexpanded.
macro_rules! last_payment_error {
    ($v:ident, $view:expr, $p:expr) => {
        $p.last_payment_error.as_ref().map(|e| {
            let pm = linked::<PaymentMethod>($view, &e.payment_method);
            let customer = pm.customer.clone().map(Expandable::Id);
            Box::new($v::ApiErrors {
                advice_code: None,
                charge: Some(e.charge.clone()),
                code: Some(e.code.clone()),
                decline_code: e.decline_code.clone(),
                doc_url: Some(doc_url(&e.code)),
                message: Some(e.message.clone()),
                network_advice_code: None,
                network_decline_code: None,
                param: None,
                payment_intent: None,
                payment_method: Some(payment_method::render::$v(pm, customer)),
                payment_method_type: Some("card".into()),
                request_log_url: None,
                setup_intent: None,
                source: None,
                type_: $v::ApiErrorsType::CardError,
            })
        })
    };
}

/// The documentation page of an error code (`card_declined` → `.../card-declined`).
fn doc_url(code: &str) -> String {
    format!(
        "https://docs.stripe.com/error-codes/{}",
        code.replace('_', "-")
    )
}

/// The card's options in the version module `$v`'s types: 3D Secure when required, as
/// Stripe defaults it. `$extra` names the version's further fields, all absent.
macro_rules! card_options {
    ($v:ident $(, $extra:ident)*) => {
        $v::PaymentIntentPaymentMethodOptionsCard {
            capture_method: None,
            installments: Some(None),
            mandate_options: Some(None),
            network: Some(None),
            request_extended_authorization: None,
            request_incremental_authorization: None,
            request_multicapture: None,
            request_overcapture: None,
            request_three_d_secure: Some(Some(
                $v::PaymentIntentPaymentMethodOptionsCardRequestThreeDSecure::Automatic,
            )),
            require_cvc_recollection: None,
            setup_future_usage: None,
            statement_descriptor_suffix_kana: None,
            statement_descriptor_suffix_kanji: None,
            $($extra: None,)*
        }
    };
}

/// Acacia's amount details: no tip.
fn acacia_amount_details() -> acacia::PaymentFlowsAmountDetails {
    acacia::PaymentFlowsAmountDetails {
        tip: Some(acacia::PaymentFlowsAmountDetailsClientResourceTip { amount: None }),
    }
}

/// Dahlia's and endive's amount details: no tip. `line_items` is absent unless the request
/// expands it. The mock has no line items, so the list is empty.
fn amount_details(
    line_items: Option<List<dahlia::PaymentIntentAmountDetailsLineItem>>,
) -> dahlia::PaymentFlowsAmountDetails {
    dahlia::PaymentFlowsAmountDetails {
        discount_amount: None,
        error: None,
        line_items,
        shipping: None,
        tax: None,
        tip: Some(acacia::PaymentFlowsAmountDetailsClientResourceTip { amount: None }),
    }
}

fn acacia(view: &View, p: &PaymentIntent, l: Links) -> acacia::PaymentIntent {
    acacia::PaymentIntent {
        amount: p.amount,
        amount_capturable: Some(0),
        amount_details: Some(
            acacia::PaymentIntentAmountDetailsUnion::PaymentFlowsAmountDetails(
                acacia_amount_details(),
            ),
        ),
        amount_received: Some(amount_received(p)),
        application: Some(None),
        application_fee_amount: Some(None),
        automatic_payment_methods: Some(None),
        canceled_at: Some(p.canceled_at.map(SimTime::unix_seconds)),
        cancellation_reason: Some(
            p.cancellation_reason
                .map(|_| acacia::PaymentIntentCancellationReason::VoidInvoice),
        ),
        capture_method: acacia::PaymentIntentCaptureMethod::Automatic,
        client_secret: Some(None),
        confirmation_method: acacia::PaymentIntentConfirmationMethod::Automatic,
        created: p.created.unix_seconds(),
        currency: p.currency.clone(),
        customer: Some(l.customer),
        description: Some(None),
        id: p.id.clone(),
        invoice: Some(l.invoice),
        last_payment_error: Some(last_payment_error!(acacia, view, p)),
        latest_charge: Some(l.latest_charge),
        livemode: false,
        metadata: Some(p.metadata.clone()),
        next_action: Some(None),
        object: acacia::PaymentIntentObject::PaymentIntent,
        on_behalf_of: Some(None),
        payment_method: Some(l.payment_method),
        payment_method_configuration_details: Some(None),
        payment_method_options: Some(Some(acacia_options())),
        payment_method_types: vec!["card".into()],
        processing: Some(None),
        receipt_email: Some(None),
        review: Some(None),
        setup_future_usage: Some(None),
        shipping: Some(None),
        statement_descriptor: Some(None),
        statement_descriptor_suffix: Some(None),
        status: status!(acacia, p.status),
        transfer_data: Some(None),
        transfer_group: Some(None),
    }
}

fn dahlia(view: &View, p: &PaymentIntent, l: Links) -> dahlia::PaymentIntent {
    dahlia::PaymentIntent {
        allowed_payment_method_types: Some(None),
        amount: Some(p.amount),
        amount_capturable: Some(0),
        amount_details: Some(
            dahlia::PaymentIntentAmountDetailsUnion::PaymentFlowsAmountDetails(amount_details(
                l.line_items,
            )),
        ),
        amount_received: Some(amount_received(p)),
        application: Some(None),
        application_fee_amount: Some(None),
        automatic_payment_methods: Some(None),
        canceled_at: Some(p.canceled_at.map(SimTime::unix_seconds)),
        cancellation_reason: Some(
            p.cancellation_reason
                .map(|_| dahlia::PaymentIntentCancellationReason::VoidInvoice),
        ),
        capture_method: Some(dahlia::PaymentIntentCaptureMethod::Automatic),
        client_secret: Some(None),
        confirmation_method: Some(dahlia::PaymentIntentConfirmationMethod::Automatic),
        created: p.created.unix_seconds(),
        currency: Some(p.currency.clone()),
        customer: Some(l.customer),
        customer_account: Some(None),
        description: Some(None),
        excluded_payment_method_types: Some(None),
        hooks: None,
        id: p.id.clone(),
        last_payment_error: Some(last_payment_error!(dahlia, view, p)),
        latest_charge: Some(l.latest_charge),
        livemode: false,
        managed_payments: Some(None),
        metadata: Some(p.metadata.clone()),
        next_action: Some(None),
        object: dahlia::PaymentIntentObject::PaymentIntent,
        on_behalf_of: Some(None),
        payment_details: None,
        payment_method: Some(l.payment_method),
        payment_method_configuration_details: Some(None),
        payment_method_options: Some(Some(dahlia_options())),
        payment_method_types: Some(vec!["card".into()]),
        presentment_details: None,
        processing: Some(None),
        receipt_email: Some(None),
        review: Some(None),
        setup_future_usage: Some(None),
        shipping: Some(None),
        statement_descriptor: Some(None),
        statement_descriptor_suffix: Some(None),
        status: status!(dahlia, p.status),
        transfer_data: Some(None),
        transfer_group: Some(None),
    }
}

fn endive(view: &View, p: &PaymentIntent, l: Links) -> endive::PaymentIntent {
    endive::PaymentIntent {
        allowed_payment_method_types: Some(None),
        amount: Some(p.amount),
        amount_capturable: Some(0),
        amount_details: Some(
            endive::PaymentIntentAmountDetailsUnion::PaymentFlowsAmountDetails(amount_details(
                l.line_items,
            )),
        ),
        amount_received: Some(amount_received(p)),
        application: Some(None),
        application_fee_amount: Some(None),
        automatic_payment_methods: Some(None),
        canceled_at: Some(p.canceled_at.map(SimTime::unix_seconds)),
        cancellation_reason: Some(
            p.cancellation_reason
                .map(|_| endive::PaymentIntentCancellationReason::VoidInvoice),
        ),
        capture_method: Some(endive::PaymentIntentCaptureMethod::Automatic),
        client_secret: Some(None),
        confirmation_method: Some(endive::PaymentIntentConfirmationMethod::Automatic),
        created: p.created.unix_seconds(),
        currency: Some(p.currency.clone()),
        customer: Some(l.customer),
        customer_account: Some(None),
        description: Some(None),
        excluded_payment_method_types: Some(None),
        hooks: None,
        id: p.id.clone(),
        last_payment_error: Some(last_payment_error!(endive, view, p)),
        latest_charge: Some(l.latest_charge),
        livemode: false,
        managed_payments: Some(None),
        metadata: Some(p.metadata.clone()),
        next_action: Some(None),
        object: endive::PaymentIntentObject::PaymentIntent,
        on_behalf_of: Some(None),
        payment_details: None,
        payment_method: Some(l.payment_method),
        payment_method_configuration_details: Some(None),
        payment_method_options: Some(Some(endive_options())),
        payment_method_types: Some(vec!["card".into()]),
        payment_record: Some(None),
        presentment_details: None,
        processing: Some(None),
        receipt_email: Some(None),
        review: Some(None),
        setup_future_usage: Some(None),
        shipping: Some(None),
        statement_descriptor: Some(None),
        statement_descriptor_suffix: Some(None),
        status: status!(endive, p.status),
        transfer_data: Some(None),
        transfer_group: Some(None),
    }
}

fn acacia_options() -> acacia::PaymentIntentPaymentMethodOptions {
    acacia::PaymentIntentPaymentMethodOptions {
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
        card: Some(acacia::PaymentIntentPaymentMethodOptionsCardUnion::PaymentIntentPaymentMethodOptionsCard(card_options!(acacia))),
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
        swish: None,
        twint: None,
        us_bank_account: None,
        wechat_pay: None,
        zip: None,
    }
}

fn dahlia_options() -> dahlia::PaymentIntentPaymentMethodOptions {
    dahlia::PaymentIntentPaymentMethodOptions {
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
        card: Some(dahlia::PaymentIntentPaymentMethodOptionsCardUnion::PaymentIntentPaymentMethodOptionsCard(card_options!(dahlia))),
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
        sunbit: None,
        swish: None,
        twint: None,
        upi: None,
        us_bank_account: None,
        wechat_pay: None,
        zip: None,
    }
}

fn endive_options() -> endive::PaymentIntentPaymentMethodOptions {
    endive::PaymentIntentPaymentMethodOptions {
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
        card: Some(endive::PaymentIntentPaymentMethodOptionsCardUnion::PaymentIntentPaymentMethodOptionsCard(card_options!(endive, setup_credential_usage, stored_credential_usage))),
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
        sunbit: None,
        swish: None,
        twint: None,
        upi: None,
        us_bank_account: None,
        wechat_pay: None,
        zip: None,
    }
}
