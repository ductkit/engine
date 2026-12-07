//! The Checkout session's renderers: one per version, as the shapes differ in fields and in
//! `ui_mode`'s values (`hosted` at acacia, `hosted_page` from dahlia on). Fields the model
//! does not carry render as Stripe returns them for a hosted card session for an existing
//! customer, with no tax, discounts, shipping, consent or custom fields (values carried from
//! v1). The client secret, which Stripe draws, is not modelled: `null`.
//!
//! Absent where Stripe left them out (calibration M.1): `optional_items` and
//! `tax_id_collection`. Absent as optional and not nullable, in situations the mock does not
//! model: `excluded_payment_method_types`, `name_collection`, `presentment_details`,
//! `redirect_on_completion` and `return_url` (embedded and Elements sessions). `line_items`
//! is includable only, and the mock does not serve it.

use std::collections::BTreeMap;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use ductkit_stripe_schema::support::Expandable;
use serde_json::{Value, json};

use super::model::{CheckoutMode, CheckoutSession, CsPaymentStatus, CsStatus};
use crate::registry::ObjectType;
use crate::render::{ExpandTree, link, link_opt, to_value};
use crate::types::customer::render::address;
use crate::view::View;

/// Where a completed session sends the customer: a hosted session needs one.
const SUCCESS_URL: &str = "https://example.com/checkout/success";

pub(crate) fn render(view: &View, s: &CheckoutSession, expand: &ExpandTree) -> Value {
    let l = Links {
        customer: link(view, expand, "customer", ObjectType::Customer, &s.customer),
        payment_intent: link_opt(
            view,
            expand,
            "payment_intent",
            ObjectType::PaymentIntent,
            s.payment_intent.as_deref(),
        ),
        subscription: link_opt(
            view,
            expand,
            "subscription",
            ObjectType::Subscription,
            s.subscription.as_deref(),
        ),
        invoice: link_opt(
            view,
            expand,
            "invoice",
            ObjectType::Invoice,
            s.invoice.as_deref(),
        ),
    };
    match view.version {
        ApiVersion::Acacia => to_value(acacia(s, l)),
        ApiVersion::Dahlia => to_value(dahlia(s, l)),
        ApiVersion::Endive => to_value(endive(s, l)),
    }
}

/// The session's links, expanded as the request asks.
struct Links {
    customer: Expandable<Value>,
    payment_intent: Option<Expandable<Value>>,
    subscription: Option<Expandable<Value>>,
    invoice: Option<Expandable<Value>>,
}

/// The hosted page of an open session; a session that completed or expired has none (A.15,
/// L.5).
fn url(s: &CheckoutSession) -> Option<String> {
    (s.status == CsStatus::Open).then(|| format!("https://checkout.stripe.com/c/pay/{}", s.id))
}

/// A generated shape from JSON: for the shapes with many optional fields, of which the
/// session sets one or two.
fn from_json<T: serde::de::DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).expect("a shape the session renders deserializes")
}

/// The fields every version shares, in the version module `$v`'s types: `$s` the session,
/// `$l` its links, then the version's own fields.
macro_rules! session {
    ($v:ident, $s:expr, $l:expr, { $($extra:tt)* }) => {{
        let s: &CheckoutSession = $s;
        let l: Links = $l;
        let subscription_mode = s.mode == CheckoutMode::Subscription;
        $v::CheckoutSession {
            adaptive_pricing: Some(Some($v::PaymentPagesCheckoutSessionAdaptivePricing {
                enabled: false,
            })),
            after_expiration: Some(None),
            allow_promotion_codes: Some(None),
            amount_subtotal: Some(Some(s.amount_total)),
            amount_total: Some(Some(s.amount_total)),
            billing_address_collection: Some(None),
            cancel_url: Some(None),
            client_reference_id: Some(None),
            client_secret: Some(None),
            collected_information: Some(None),
            consent: Some(None),
            consent_collection: Some(None),
            created: s.created.unix_seconds(),
            currency: Some(Some(s.currency.clone())),
            currency_conversion: Some(None),
            custom_fields: Vec::new(),
            custom_text: $v::PaymentPagesCheckoutSessionCustomText {
                after_submit: Some(None),
                shipping_address: Some(None),
                submit: Some(None),
                terms_of_service_acceptance: Some(None),
            },
            customer: Some(Some(l.customer)),
            // A session for an existing customer creates none.
            customer_creation: Some(None),
            customer_email: Some(None),
            discounts: Some(Some(Vec::new())),
            expires_at: s.expires_at.unix_seconds(),
            id: s.id.clone(),
            invoice: Some(l.invoice),
            // Payment mode can create an invoice after payment, off by default; a subscription
            // has invoices of its own.
            invoice_creation: Some((!subscription_mode).then(|| from_json(json!({
                "enabled": false,
                "invoice_data": {
                    "account_tax_ids": null,
                    "custom_fields": null,
                    "description": null,
                    "footer": null,
                    "issuer": null,
                    "metadata": {},
                    "rendering_options": null,
                },
            })))),
            line_items: None,
            livemode: false,
            locale: Some(None),
            metadata: Some(Some(BTreeMap::new())),
            mode: match s.mode {
                CheckoutMode::Payment => $v::CheckoutSessionMode::Payment,
                CheckoutMode::Subscription => $v::CheckoutSessionMode::Subscription,
            },
            object: $v::CheckoutSessionObject::CheckoutSession,
            payment_intent: Some(l.payment_intent),
            payment_link: Some(None),
            payment_method_collection: Some(Some(if subscription_mode {
                $v::CheckoutSessionPaymentMethodCollection::Always
            } else {
                $v::CheckoutSessionPaymentMethodCollection::IfRequired
            })),
            payment_method_configuration_details: Some(None),
            payment_method_options: Some(Some(from_json(json!({
                "card": { "request_three_d_secure": "automatic" },
            })))),
            payment_method_types: vec!["card".to_owned()],
            payment_status: match s.payment_status {
                CsPaymentStatus::Unpaid => $v::CheckoutSessionPaymentStatus::Unpaid,
                CsPaymentStatus::Paid => $v::CheckoutSessionPaymentStatus::Paid,
            },
            phone_number_collection: Some($v::PaymentPagesCheckoutSessionPhoneNumberCollection {
                enabled: false,
            }),
            recovered_from: Some(None),
            redirect_on_completion: None,
            return_url: None,
            saved_payment_method_options: Some(Some(from_json(json!({
                "allow_redisplay_filters": ["always"],
                "payment_method_remove": "disabled",
                "payment_method_save": null,
            })))),
            setup_intent: Some(None),
            shipping_address_collection: Some(None),
            shipping_cost: Some(None),
            shipping_options: Vec::new(),
            status: Some(Some(match s.status {
                CsStatus::Open => $v::CheckoutSessionStatus::Open,
                CsStatus::Complete => $v::CheckoutSessionStatus::Complete,
                CsStatus::Expired => $v::CheckoutSessionStatus::Expired,
            })),
            submit_type: Some(None),
            subscription: Some(l.subscription),
            success_url: Some(Some(SUCCESS_URL.to_owned())),
            // Stripe did not return it (calibration M.1).
            tax_id_collection: None,
            total_details: Some(Some($v::PaymentPagesCheckoutSessionTotalDetails {
                amount_discount: 0,
                amount_shipping: Some(Some(0)),
                amount_tax: 0,
                breakdown: None,
            })),
            url: Some(url(s)),
            $($extra)*
        }
    }};
}

/// The customer's details in the version module `$v`'s types, `$extra` naming the version's
/// further fields, all null.
macro_rules! customer_details {
    ($v:ident, $s:expr $(, $extra:ident)*) => {
        Some($s.customer_details.as_ref().map(|d| {
            $v::PaymentPagesCheckoutSessionCustomerDetails {
                address: Some(d.address.as_ref().map(address)),
                email: Some(d.email.clone()),
                name: Some(d.name.clone()),
                phone: Some(None),
                tax_exempt: Some(Some(
                    $v::PaymentPagesCheckoutSessionCustomerDetailsTaxExempt::None,
                )),
                tax_ids: Some(Some(Vec::new())),
                $($extra: Some(None),)*
            }
        }))
    };
}

/// The page's branding, as the sandbox's defaults render it (carried from v1).
fn branding_settings() -> dahlia::PaymentPagesCheckoutSessionBrandingSettings {
    dahlia::PaymentPagesCheckoutSessionBrandingSettings {
        background_color: "#ffffff".to_owned(),
        border_style: dahlia::PaymentPagesCheckoutSessionBrandingSettingsBorderStyle::Rounded,
        button_color: "#0074d4".to_owned(),
        display_name: "DUCTKIT MOCK".to_owned(),
        font_family: "default".to_owned(),
        icon: Some(None),
        logo: Some(None),
    }
}

fn acacia(s: &CheckoutSession, l: Links) -> acacia::CheckoutSession {
    session!(acacia, s, l, {
        automatic_tax: acacia::PaymentPagesCheckoutSessionAutomaticTax {
            enabled: false,
            liability: Some(None),
            status: Some(None),
        },
        customer_details: customer_details!(acacia, s),
        shipping_details: Some(None),
        ui_mode: Some(Some(acacia::CheckoutSessionUiMode::Hosted)),
    })
}

fn dahlia(s: &CheckoutSession, l: Links) -> dahlia::CheckoutSession {
    session!(dahlia, s, l, {
        automatic_tax: dahlia::PaymentPagesCheckoutSessionAutomaticTax {
            enabled: false,
            liability: Some(None),
            provider: Some(None),
            status: Some(None),
        },
        branding_settings: Some(branding_settings()),
        customer_account: Some(None),
        customer_details: customer_details!(dahlia, s, business_name, individual_name),
        excluded_payment_method_types: None,
        integration_identifier: Some(None),
        managed_payments: Some(None),
        name_collection: None,
        // Stripe did not return it (calibration M.1).
        optional_items: None,
        origin_context: Some(None),
        permissions: Some(None),
        presentment_details: None,
        ui_mode: Some(Some(dahlia::CheckoutSessionUiMode::HostedPage)),
        wallet_options: Some(None),
    })
}

fn endive(s: &CheckoutSession, l: Links) -> endive::CheckoutSession {
    session!(endive, s, l, {
        allowed_payment_method_types: Some(None),
        automatic_tax: endive::PaymentPagesCheckoutSessionAutomaticTax {
            address_collection_precision: Some(None),
            enabled: false,
            liability: Some(None),
            provider: Some(None),
            status: Some(None),
        },
        branding_settings: Some(branding_settings()),
        customer_account: Some(None),
        customer_details: customer_details!(endive, s, business_name, individual_name),
        excluded_payment_method_types: None,
        integration_identifier: Some(None),
        managed_payments: Some(None),
        name_collection: None,
        // Stripe did not return it (calibration M.1).
        optional_items: None,
        origin_context: Some(None),
        permissions: Some(None),
        presentment_details: None,
        ui_mode: Some(Some(endive::CheckoutSessionUiMode::HostedPage)),
        wallet_options: Some(None),
    })
}
