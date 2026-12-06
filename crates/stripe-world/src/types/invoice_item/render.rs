//! The invoice item's renderers: one per distinct shape. Fields the model does not carry
//! render as Stripe returns them for a discountable item with no tax rate (values carried
//! from v1).

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use ductkit_stripe_schema::support::Expandable;
use serde_json::Value;

use super::model::InvoiceItem;
use crate::registry::ObjectType;
use crate::render::{ExpandTree, link, linked, to_value};
use crate::types::price::{self, Price};
use crate::view::View;

pub(crate) fn render(view: &View, i: &InvoiceItem, expand: &ExpandTree) -> Value {
    let links = Links {
        customer: link(view, expand, "customer", ObjectType::Customer, &i.customer),
        invoice: i
            .invoice
            .as_deref()
            .map(|id| link(view, expand, "invoice", ObjectType::Invoice, id)),
    };
    match view.version {
        ApiVersion::Acacia => to_value(acacia(view, i, links)),
        ApiVersion::Dahlia => to_value(dahlia(view, i, links)),
        ApiVersion::Endive => to_value(endive(view, i, links)),
    }
}

struct Links {
    customer: Expandable<Value>,
    invoice: Option<Expandable<Value>>,
}

fn quantity(i: &InvoiceItem) -> i64 {
    i64::try_from(i.quantity).expect("a quantity fits an i64")
}

fn acacia(view: &View, i: &InvoiceItem, l: Links) -> acacia::Invoiceitem {
    acacia::Invoiceitem {
        amount: i.amount,
        currency: i.currency.clone(),
        customer: l.customer,
        date: i.date.unix_seconds(),
        description: Some(i.description.clone()),
        discountable: true,
        discounts: Some(Some(Vec::new())),
        id: i.id.clone(),
        invoice: Some(l.invoice),
        livemode: false,
        metadata: Some(Some(i.metadata.clone())),
        object: acacia::InvoiceitemObject::Invoiceitem,
        period: period(i),
        price: Some(Some(price::render::acacia_embedded(linked::<Price>(
            view, &i.price,
        )))),
        proration: false,
        quantity: quantity(i),
        subscription: Some(None),
        // Not nullable; the mock makes no invoice item of a subscription item.
        subscription_item: None,
        tax_rates: Some(Some(Vec::new())),
        test_clock: Some(None),
        unit_amount: Some(Some(i.unit_amount)),
        unit_amount_decimal: Some(Some(i.unit_amount.to_string())),
    }
}

fn dahlia(view: &View, i: &InvoiceItem, l: Links) -> dahlia::Invoiceitem {
    dahlia::Invoiceitem {
        amount: i.amount,
        currency: i.currency.clone(),
        customer: l.customer,
        customer_account: Some(None),
        date: i.date.unix_seconds(),
        description: Some(i.description.clone()),
        discountable: true,
        discounts: Some(Some(Vec::new())),
        frozen_fields: Some(Vec::new()),
        id: i.id.clone(),
        invoice: Some(l.invoice),
        livemode: false,
        metadata: Some(Some(i.metadata.clone())),
        // Documented as null for a discountable item, but not nullable: absent.
        net_amount: None,
        object: dahlia::InvoiceitemObject::Invoiceitem,
        // No subscription or proration makes an invoice item.
        parent: Some(None),
        period: period(i),
        pricing: Some(Some(pricing(view, i))),
        proration: false,
        proration_details: Some(proration_details()),
        quantity: quantity(i),
        quantity_decimal: i.quantity.to_string(),
        tax_rates: Some(Some(Vec::new())),
        test_clock: Some(None),
    }
}

fn endive(view: &View, i: &InvoiceItem, l: Links) -> endive::Invoiceitem {
    endive::Invoiceitem {
        amount: i.amount,
        currency: i.currency.clone(),
        customer: l.customer,
        customer_account: Some(None),
        date: i.date.unix_seconds(),
        description: Some(i.description.clone()),
        discountable: true,
        discounts: Some(Some(Vec::new())),
        frozen_fields: Some(Vec::new()),
        id: i.id.clone(),
        invoice: Some(l.invoice),
        invoicing_rules: Some(Vec::new()),
        livemode: false,
        metadata: Some(Some(i.metadata.clone())),
        net_amount: None,
        object: endive::InvoiceitemObject::Invoiceitem,
        parent: Some(None),
        period: period(i),
        pricing: Some(Some(pricing(view, i))),
        proration: false,
        proration_details: Some(proration_details()),
        quantity: quantity(i),
        quantity_decimal: i.quantity.to_string(),
        tax_rates: Some(Some(Vec::new())),
        test_clock: Some(None),
    }
}

/// Shared by every version.
fn period(i: &InvoiceItem) -> acacia::InvoiceLineItemPeriod {
    acacia::InvoiceLineItemPeriod {
        end: i.period_end.unix_seconds(),
        start: i.period_start.unix_seconds(),
    }
}

/// Shared by dahlia and endive.
fn pricing(view: &View, i: &InvoiceItem) -> dahlia::BillingBillResourceInvoicingPricingPricing {
    use dahlia::{
        BillingBillResourceInvoicingPricingPricing as Pricing,
        BillingBillResourceInvoicingPricingPricingPriceDetails as PriceDetails,
        BillingBillResourceInvoicingPricingPricingType as PricingType,
    };
    Pricing {
        price_details: Some(PriceDetails {
            price: Expandable::Id(i.price.clone()),
            product: linked::<Price>(view, &i.price).product.clone(),
        }),
        type_: PricingType::PriceDetails,
        unit_amount_decimal: Some(Some(i.unit_amount.to_string())),
    }
}

/// Shared by dahlia and endive.
fn proration_details() -> dahlia::ProrationDetails {
    dahlia::ProrationDetails {
        credited_items: Some(None),
        discount_amounts: Vec::new(),
    }
}
