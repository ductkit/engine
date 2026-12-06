//! The invoice line item's renderers: one per distinct shape. What the line billed is its
//! frozen copy; the price object acacia embeds is the price as it is now. Its subscription is
//! its invoice's. Fields the model does not carry render as Stripe returns them for a line
//! with no discount, tax or proration (values carried from v1).

use std::collections::BTreeMap;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia};
use ductkit_stripe_schema::support::Expandable;
use serde_json::Value;

use super::model::InvoiceLineItem;
use crate::registry::ObjectType;
use crate::render::{ExpandTree, link, linked, to_value};
use crate::types::invoice::Invoice;
use crate::types::price::{self, Price};
use crate::view::View;

pub(crate) fn render(view: &View, l: &InvoiceLineItem, expand: &ExpandTree) -> Value {
    match view.version {
        ApiVersion::Acacia => to_value(acacia_expanded(view, l, expand)),
        // Dahlia and endive share one shape.
        ApiVersion::Dahlia | ApiVersion::Endive => {
            to_value(dahlia_endive_expanded(view, l, expand))
        }
    }
}

/// As an invoice embeds it: nothing expanded.
pub(crate) fn acacia(view: &View, l: &InvoiceLineItem) -> acacia::LineItem {
    acacia_expanded(view, l, &ExpandTree::default())
}

/// As an invoice embeds it: nothing expanded.
pub(crate) fn dahlia_endive(view: &View, l: &InvoiceLineItem) -> dahlia::LineItem {
    dahlia_endive_expanded(view, l, &ExpandTree::default())
}

/// The subscription of the line's invoice.
fn subscription<'w>(view: &View<'w>, l: &InvoiceLineItem) -> Option<&'w str> {
    linked::<Invoice>(view, &l.invoice).subscription.as_deref()
}

fn quantity(l: &InvoiceLineItem) -> i64 {
    i64::try_from(l.quantity).expect("a quantity fits an i64")
}

fn acacia_expanded(view: &View, l: &InvoiceLineItem, expand: &ExpandTree) -> acacia::LineItem {
    use acacia::{InvoicesResourceLineItemsProrationDetails, LineItemObject, LineItemType};
    let sub = subscription(view, l);
    acacia::LineItem {
        amount: l.amount,
        amount_excluding_tax: Some(Some(l.amount)),
        currency: l.currency.clone(),
        description: Some(l.description.clone()),
        discount_amounts: Some(Some(Vec::new())),
        discountable: true,
        discounts: Vec::new(),
        id: l.id.clone(),
        invoice: Some(Some(l.invoice.clone())),
        // Not nullable: absent when the line bills no invoice item.
        invoice_item: l
            .invoice_item
            .as_deref()
            .map(|id| link(view, expand, "invoice_item", ObjectType::InvoiceItem, id)),
        livemode: false,
        metadata: BTreeMap::new(),
        object: LineItemObject::LineItem,
        period: period(l),
        pretax_credit_amounts: Some(Some(Vec::new())),
        price: Some(Some(price::render::acacia_embedded(linked::<Price>(
            view, &l.price,
        )))),
        proration: false,
        proration_details: Some(Some(InvoicesResourceLineItemsProrationDetails {
            credited_items: Some(None),
        })),
        quantity: Some(Some(quantity(l))),
        subscription: Some(
            sub.map(|id| link(view, expand, "subscription", ObjectType::Subscription, id)),
        ),
        subscription_item: l.subscription_item.as_deref().map(|id| {
            link(
                view,
                expand,
                "subscription_item",
                ObjectType::SubscriptionItem,
                id,
            )
        }),
        tax_amounts: Vec::new(),
        tax_rates: Vec::new(),
        // A subscription item's line, else an invoice item's (spec 7.3).
        type_: if l.subscription_item.is_some() {
            LineItemType::Subscription
        } else {
            LineItemType::Invoiceitem
        },
        unit_amount_excluding_tax: Some(Some(l.unit_amount.to_string())),
    }
}

fn dahlia_endive_expanded(
    view: &View,
    l: &InvoiceLineItem,
    expand: &ExpandTree,
) -> dahlia::LineItem {
    use dahlia::{
        BillingBillResourceInvoicingLinesCommonProrationDetails as ProrationDetails,
        BillingBillResourceInvoicingLinesParentsInvoiceLineItemInvoiceItemParent as ItemParent,
        BillingBillResourceInvoicingLinesParentsInvoiceLineItemParent as Parent,
        BillingBillResourceInvoicingLinesParentsInvoiceLineItemParentType as ParentType,
        BillingBillResourceInvoicingLinesParentsInvoiceLineItemSubscriptionItemParent as SubItemParent,
        BillingBillResourceInvoicingPricingPricing as Pricing,
        BillingBillResourceInvoicingPricingPricingPriceDetails as PriceDetails,
        BillingBillResourceInvoicingPricingPricingType as PricingType, LineItemObject,
    };
    let sub = subscription(view, l);
    let no_proration = || {
        Some(Some(ProrationDetails {
            credited_items: Some(None),
        }))
    };
    let parent = match (&l.subscription_item, &l.invoice_item) {
        (Some(si), ii) => Parent {
            invoice_item_details: Some(None),
            subscription_item_details: Some(Some(SubItemParent {
                invoice_item: Some(ii.clone()),
                proration: false,
                proration_details: no_proration(),
                subscription: Some(sub.map(str::to_owned)),
                subscription_item: si.clone(),
            })),
            type_: ParentType::SubscriptionItemDetails,
        },
        (None, Some(ii)) => Parent {
            invoice_item_details: Some(Some(ItemParent {
                invoice_item: ii.clone(),
                proration: false,
                proration_details: no_proration(),
                subscription: Some(sub.map(str::to_owned)),
            })),
            subscription_item_details: Some(None),
            type_: ParentType::InvoiceItemDetails,
        },
        (None, None) => panic!("line {} bills neither an item nor an invoice item", l.id),
    };
    let price = linked::<Price>(view, &l.price);
    dahlia::LineItem {
        amount: l.amount,
        currency: l.currency.clone(),
        description: Some(l.description.clone()),
        discount_amounts: Some(Some(Vec::new())),
        discountable: true,
        discounts: Vec::new(),
        id: l.id.clone(),
        invoice: Some(Some(l.invoice.clone())),
        livemode: false,
        metadata: BTreeMap::new(),
        object: LineItemObject::LineItem,
        parent: Some(Some(parent)),
        period: period(l),
        pretax_credit_amounts: Some(Some(Vec::new())),
        pricing: Some(Some(Pricing {
            price_details: Some(PriceDetails {
                price: Expandable::Id(l.price.clone()),
                product: price.product.clone(),
            }),
            type_: PricingType::PriceDetails,
            unit_amount_decimal: Some(Some(l.unit_amount.to_string())),
        })),
        quantity: Some(Some(quantity(l))),
        quantity_decimal: Some(Some(l.quantity.to_string())),
        subscription: Some(
            sub.map(|id| link(view, expand, "subscription", ObjectType::Subscription, id)),
        ),
        subtotal: l.amount,
        taxes: Some(Some(Vec::new())),
    }
}

/// Shared by every version.
fn period(l: &InvoiceLineItem) -> acacia::InvoiceLineItemPeriod {
    acacia::InvoiceLineItemPeriod {
        end: l.period_end.unix_seconds(),
        start: l.period_start.unix_seconds(),
    }
}
