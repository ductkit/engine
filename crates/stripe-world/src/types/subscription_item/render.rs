//! The subscription item's renderers: one per distinct shape. The price is embedded whole, as
//! it is now. Fields the model does not carry render as Stripe returns them for a plain
//! licensed item (values carried from v1).

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, dahlia, endive};
use serde_json::Value;

use super::model::SubscriptionItem;
use crate::render::{ExpandTree, linked, to_value};
use crate::types::price::{self, Price};
use crate::view::View;

pub(crate) fn render(view: &View, i: &SubscriptionItem, _expand: &ExpandTree) -> Value {
    match view.version {
        ApiVersion::Acacia => to_value(acacia(view, i)),
        ApiVersion::Dahlia => to_value(dahlia(view, i)),
        ApiVersion::Endive => to_value(endive(view, i)),
    }
}

/// Acacia has the period on the subscription, not on the item (spec 7.3).
pub(crate) fn acacia(view: &View, i: &SubscriptionItem) -> acacia::SubscriptionItem {
    acacia::SubscriptionItem {
        billing_thresholds: Some(None),
        created: i.created.unix_seconds(),
        discounts: Vec::new(),
        id: i.id.clone(),
        metadata: i.metadata.clone(),
        object: acacia::SubscriptionItemObject::SubscriptionItem,
        price: price::render::acacia_embedded(linked::<Price>(view, &i.price)),
        quantity: Some(quantity(i)),
        subscription: i.subscription.clone(),
        tax_rates: Some(Some(Vec::new())),
    }
}

pub(crate) fn dahlia(view: &View, i: &SubscriptionItem) -> dahlia::SubscriptionItem {
    dahlia::SubscriptionItem {
        // Optional and not nullable: absent unless billed ahead.
        billed_until: None,
        billing_thresholds: Some(None),
        created: i.created.unix_seconds(),
        current_period_end: i.period_end.unix_seconds(),
        current_period_start: i.period_start.unix_seconds(),
        discounts: Vec::new(),
        id: i.id.clone(),
        metadata: i.metadata.clone(),
        object: dahlia::SubscriptionItemObject::SubscriptionItem,
        price: price::render::dahlia_endive_embedded(linked::<Price>(view, &i.price)),
        quantity: Some(quantity(i)),
        subscription: i.subscription.clone(),
        tax_rates: Some(Some(Vec::new())),
    }
}

pub(crate) fn endive(view: &View, i: &SubscriptionItem) -> endive::SubscriptionItem {
    endive::SubscriptionItem {
        billed_until: None,
        billing_thresholds: Some(None),
        created: i.created.unix_seconds(),
        current_period_end: i.period_end.unix_seconds(),
        current_period_start: i.period_start.unix_seconds(),
        current_trial: Some(None),
        discounts: Vec::new(),
        id: i.id.clone(),
        metadata: i.metadata.clone(),
        object: endive::SubscriptionItemObject::SubscriptionItem,
        price: price::render::dahlia_endive_embedded(linked::<Price>(view, &i.price)),
        quantity: Some(quantity(i)),
        subscription: i.subscription.clone(),
        tax_rates: Some(Some(Vec::new())),
    }
}

fn quantity(i: &SubscriptionItem) -> i64 {
    i64::try_from(i.quantity).expect("a quantity fits an i64")
}
