//! The Checkout session's renderers: one per version, as the shapes differ in fields and in
//! `ui_mode`'s values (`hosted` at acacia, `hosted_page` from dahlia on). Fields the model
//! does not carry render as Stripe returns them for a hosted card session for an existing
//! customer, with no tax, discounts, shipping, consent or custom fields (values carried from
//! v1). The client secret, which Stripe draws, is not modelled: `null`.
//!
//! Absent where Stripe left them out (calibration M.1): `optional_items` and
//! `tax_id_collection`. Absent as optional and not nullable, in situations the mock does not
//! model: `excluded_payment_method_types`, `name_collection`, `presentment_details`,
//! `redirect_on_completion` and `return_url` (embedded and Elements sessions).
//!
//! `line_items` is includable: it is present only when `expand[]` names it. Then it is a
//! list of the first `nested_list_page_size` lines (10 by default) in the order of the
//! lines, with `has_more` and the url of the sub-list (no `total_count`, calibration T.28),
//! `/v1/checkout/sessions/{id}/line_items`, which serves every line (`line_items`). The
//! `discounts` and `taxes` of an item are includable too. The mock has no discounts and no
//! tax, so each is an empty list when `expand[]` names it.

use std::collections::BTreeMap;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use ductkit_stripe_schema::support::{Expandable, List};
use serde_json::{Value, json};

use super::model::{CheckoutLine, CheckoutMode, CheckoutSession, CsPaymentStatus, CsStatus};
use crate::registry::ObjectType;
use crate::render::{ExpandTree, link, link_opt, linked, to_value};
use crate::types::customer::render::address;
use crate::types::price::{Price, render as price};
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
        ApiVersion::Acacia => to_value(acacia(view, s, l, expand)),
        ApiVersion::Dahlia => to_value(dahlia(view, s, l, expand)),
        ApiVersion::Endive => to_value(endive(view, s, l, expand)),
    }
}

/// The expand path of an item's price, below the session's `line_items`. Its subtree
/// holds the paths below the price (`product`).
const LINE_ITEMS_PRICE: &str = "line_items.data.price";
/// The expand paths of an item's includable `discounts` and `taxes`.
const LINE_ITEMS_DISCOUNTS: &str = "line_items.data.discounts";
const LINE_ITEMS_TAXES: &str = "line_items.data.taxes";

/// What a request expands on each line item of a Checkout session.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct LineItemExpand {
    /// A tree for a price (`ExpandTree::parse` with `ObjectType::Price`): it expands the
    /// links of the item's price. The price itself is always whole.
    pub price: ExpandTree,
    /// `true`: the item has `discounts`, an empty list. `false`: the field is absent.
    pub discounts: bool,
    /// `true`: the item has `taxes`, an empty list. `false`: the field is absent.
    pub taxes: bool,
}

impl LineItemExpand {
    /// What the session's tree `expand` asks for on each item. `None` unless it names
    /// `line_items` or a path below it.
    fn of_session(expand: &ExpandTree) -> Option<LineItemExpand> {
        let price = expand.child(LINE_ITEMS_PRICE);
        let discounts = expand.child(LINE_ITEMS_DISCOUNTS).is_some();
        let taxes = expand.child(LINE_ITEMS_TAXES).is_some();
        if expand.child("line_items").is_none() && price.is_none() && !discounts && !taxes {
            return None;
        }
        Some(LineItemExpand {
            price: price.cloned().unwrap_or_default(),
            discounts,
            taxes,
        })
    }
}

/// Every line of the session as the sub-list `/v1/checkout/sessions/{id}/line_items`
/// serves it, in the order of the lines, each item expanded as `price` says.
pub(crate) fn line_items(view: &View, s: &CheckoutSession, price: &LineItemExpand) -> Vec<Value> {
    s.line_items
        .iter()
        .map(|line| match view.version {
            ApiVersion::Acacia => to_value(acacia_item(view, s, line, price)),
            ApiVersion::Dahlia => to_value(dahlia_item(view, s, line, price)),
            ApiVersion::Endive => to_value(endive_item(view, s, line, price)),
        })
        .collect()
}

/// The session's `line_items`: `None` unless the request expands `line_items` or a path
/// below it. Then the first `nested_list_page_size` lines in the order of the lines, each
/// rendered by `item` as the paths below `line_items` ask.
fn included_items<T>(
    view: &View,
    s: &CheckoutSession,
    expand: &ExpandTree,
    item: impl Fn(&CheckoutLine, &LineItemExpand) -> T,
) -> Option<List<T>> {
    let price = LineItemExpand::of_session(expand)?;
    let total = s.line_items.len();
    let shown = view.page_size();
    Some(List {
        data: s
            .line_items
            .iter()
            .take(shown)
            .map(|line| item(line, &price))
            .collect(),
        has_more: total > shown,
        url: format!("/v1/checkout/sessions/{}/line_items", s.id),
        // Stripe sends no total_count on this list (calibration T.28).
        total_count: None,
    })
}

/// The fields of an `item` that every version shares, in the version module `$v`'s types:
/// `$s` the session, `$line` the line, `$price` the rendered price, then the version's own
/// fields. The mock has no tax and no discounts: the amounts are the unit amount times the
/// quantity. `discounts` and `taxes` are includable: an empty list when `$expand` names
/// them, otherwise absent.
macro_rules! item {
    ($v:ident, $s:expr, $line:expr, $expand:expr, $price:expr, { $($extra:tt)* }) => {{
        let expand: &LineItemExpand = $expand;
        let s: &CheckoutSession = $s;
        let line: &CheckoutLine = $line;
        let amount = line.unit_amount * i64::from(line.quantity);
        $v::Item {
            amount_discount: 0,
            amount_subtotal: amount,
            amount_tax: 0,
            amount_total: amount,
            currency: s.currency.clone(),
            description: Some(Some(line.description.clone())),
            discounts: expand.discounts.then(Vec::new),
            id: line.id.clone(),
            object: $v::ItemObject::Item,
            price: Some(Some($price)),
            quantity: Some(Some(i64::from(line.quantity))),
            taxes: expand.taxes.then(Vec::new),
            $($extra)*
        }
    }};
}

fn acacia_item(
    view: &View,
    s: &CheckoutSession,
    line: &CheckoutLine,
    expand: &LineItemExpand,
) -> acacia::Item {
    let p = linked::<Price>(view, &line.price);
    item!(
        acacia,
        s,
        line,
        expand,
        price::acacia_expanded(view, p, &expand.price),
        {}
    )
}

/// Dahlia added `adjustable_quantity` (null: the customer cannot change the quantity) and
/// `metadata` (empty).
fn dahlia_item(
    view: &View,
    s: &CheckoutSession,
    line: &CheckoutLine,
    expand: &LineItemExpand,
) -> dahlia::Item {
    let p = linked::<Price>(view, &line.price);
    item!(dahlia, s, line, expand, price::dahlia_endive_expanded(view, p, &expand.price), {
        adjustable_quantity: Some(None),
        metadata: Some(Some(BTreeMap::new())),
    })
}

/// As `dahlia_item`.
fn endive_item(
    view: &View,
    s: &CheckoutSession,
    line: &CheckoutLine,
    expand: &LineItemExpand,
) -> endive::Item {
    let p = linked::<Price>(view, &line.price);
    item!(endive, s, line, expand, price::dahlia_endive_expanded(view, p, &expand.price), {
        adjustable_quantity: Some(None),
        metadata: Some(Some(BTreeMap::new())),
    })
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

fn acacia(
    view: &View,
    s: &CheckoutSession,
    l: Links,
    expand: &ExpandTree,
) -> acacia::CheckoutSession {
    session!(acacia, s, l, {
        line_items: included_items(view, s, expand, |line, price| {
            acacia_item(view, s, line, price)
        }),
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

fn dahlia(
    view: &View,
    s: &CheckoutSession,
    l: Links,
    expand: &ExpandTree,
) -> dahlia::CheckoutSession {
    session!(dahlia, s, l, {
        line_items: included_items(view, s, expand, |line, price| {
            dahlia_item(view, s, line, price)
        }),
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

fn endive(
    view: &View,
    s: &CheckoutSession,
    l: Links,
    expand: &ExpandTree,
) -> endive::CheckoutSession {
    session!(endive, s, l, {
        line_items: included_items(view, s, expand, |line, price| {
            endive_item(view, s, line, price)
        }),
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
