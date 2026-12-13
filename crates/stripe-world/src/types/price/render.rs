//! The price's renderers: one per distinct shape. Fields the internal model does not carry
//! render as Stripe returns them for a plain per-unit price (values carried from v1).

use std::collections::BTreeMap;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia};
use ductkit_stripe_schema::support::Expandable;
use serde::Serialize;
use serde_json::Value;

use super::model::{Interval, Price};
use crate::registry::ObjectType;
use crate::render::{self, ExpandTree};
use crate::view::{Found, View};

pub(crate) fn render(view: &View, p: &Price, expand: &ExpandTree) -> Value {
    let product = product(view, p, expand);
    match view.version {
        ApiVersion::Acacia => to_value(acacia(p, product)),
        // Dahlia and endive share one shape.
        ApiVersion::Dahlia | ApiVersion::Endive => to_value(dahlia_endive(p, product)),
    }
}

/// The price as an acacia object embeds it (a subscription item, a line, an invoice item):
/// whole, its product an ID.
pub(crate) fn acacia_embedded(p: &Price) -> acacia::Price {
    acacia(p, Expandable::Id(p.product.clone()))
}

/// The price as an acacia Checkout line item embeds it: whole, its product expanded as
/// `expand` asks.
pub(crate) fn acacia_expanded(view: &View, p: &Price, expand: &ExpandTree) -> acacia::Price {
    acacia(p, product(view, p, expand))
}

/// The price as a dahlia or endive Checkout line item embeds it: whole, its product
/// expanded as `expand` asks.
pub(crate) fn dahlia_endive_expanded(view: &View, p: &Price, expand: &ExpandTree) -> dahlia::Price {
    dahlia_endive(p, product(view, p, expand))
}

/// The price as a dahlia or endive subscription item embeds it: whole, its product an ID.
pub(crate) fn dahlia_endive_embedded(p: &Price) -> dahlia::Price {
    dahlia_endive(p, Expandable::Id(p.product.clone()))
}

fn to_value(shape: impl Serialize) -> Value {
    serde_json::to_value(shape).expect("a generated shape serializes")
}

/// The price's product: its ID, or the product rendered by its own renderer when expanded.
fn product(view: &View, p: &Price, expand: &ExpandTree) -> Expandable<Value> {
    let Some(sub) = expand.child("product") else {
        return Expandable::Id(p.product.clone());
    };
    match view.find(ObjectType::Product, &p.product) {
        Some(Found::Live(obj)) => Expandable::Object(Box::new(render::render(view, &obj, sub))),
        // `delete_product` refuses a product any price names.
        _ => panic!(
            "price {} names product {}, which is not live",
            p.id, p.product
        ),
    }
}

fn acacia(p: &Price, product: Expandable<Value>) -> acacia::Price {
    use acacia::{
        PriceBillingScheme, PriceObject, PriceTaxBehavior, PriceType, Recurring, RecurringInterval,
        RecurringUsageType,
    };
    let recurring = p.recurring.map(|r| Recurring {
        aggregate_usage: Some(None),
        interval: match r.interval {
            Interval::Day => RecurringInterval::Day,
            Interval::Week => RecurringInterval::Week,
            Interval::Month => RecurringInterval::Month,
            Interval::Year => RecurringInterval::Year,
        },
        interval_count: i64::from(r.interval_count),
        meter: Some(None),
        usage_type: RecurringUsageType::Licensed,
    });
    acacia::Price {
        active: p.active,
        billing_scheme: PriceBillingScheme::PerUnit,
        created: p.created.unix_seconds(),
        currency: p.currency.clone(),
        currency_options: None,
        custom_unit_amount: Some(None),
        id: p.id.clone(),
        livemode: false,
        lookup_key: Some(None),
        metadata: BTreeMap::new(),
        nickname: Some(p.nickname.clone()),
        object: PriceObject::Price,
        product,
        type_: if recurring.is_some() {
            PriceType::Recurring
        } else {
            PriceType::OneTime
        },
        recurring: Some(recurring),
        tax_behavior: Some(Some(PriceTaxBehavior::Unspecified)),
        tiers: None,
        tiers_mode: Some(None),
        transform_quantity: Some(None),
        unit_amount: Some(Some(p.unit_amount)),
        unit_amount_decimal: Some(Some(p.unit_amount.to_string())),
    }
}

fn dahlia_endive(p: &Price, product: Expandable<Value>) -> dahlia::Price {
    use dahlia::{
        PriceBillingScheme, PriceObject, PriceTaxBehavior, PriceType, Recurring, RecurringInterval,
        RecurringUsageType,
    };
    let recurring = p.recurring.map(|r| Recurring {
        interval: match r.interval {
            Interval::Day => RecurringInterval::Day,
            Interval::Week => RecurringInterval::Week,
            Interval::Month => RecurringInterval::Month,
            Interval::Year => RecurringInterval::Year,
        },
        interval_count: i64::from(r.interval_count),
        meter: Some(None),
        usage_type: RecurringUsageType::Licensed,
    });
    dahlia::Price {
        active: p.active,
        billing_scheme: PriceBillingScheme::PerUnit,
        created: p.created.unix_seconds(),
        currency: p.currency.clone(),
        currency_options: None,
        custom_unit_amount: Some(None),
        id: p.id.clone(),
        livemode: false,
        lookup_key: Some(None),
        metadata: BTreeMap::new(),
        nickname: Some(p.nickname.clone()),
        object: PriceObject::Price,
        product,
        type_: if recurring.is_some() {
            PriceType::Recurring
        } else {
            PriceType::OneTime
        },
        recurring: Some(recurring),
        tax_behavior: Some(Some(PriceTaxBehavior::Unspecified)),
        tiers: None,
        tiers_mode: Some(None),
        transform_quantity: Some(None),
        unit_amount: Some(Some(p.unit_amount)),
        unit_amount_decimal: Some(Some(p.unit_amount.to_string())),
    }
}
