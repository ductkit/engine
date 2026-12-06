//! The product's renderers: one per distinct shape. Fields the internal model does not carry
//! render as Stripe returns them for a plain product (values carried from v1).

use std::collections::BTreeMap;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::{acacia, endive};
use serde::Serialize;
use serde_json::Value;

use super::model::Product;
use crate::render::ExpandTree;
use crate::view::View;

pub(crate) fn render(view: &View, p: &Product, _expand: &ExpandTree) -> Value {
    match view.version {
        // Acacia and dahlia share one shape.
        ApiVersion::Acacia | ApiVersion::Dahlia => to_value(acacia_dahlia(p)),
        ApiVersion::Endive => to_value(endive(p)),
    }
}

fn to_value(shape: impl Serialize) -> Value {
    serde_json::to_value(shape).expect("a generated shape serializes")
}

fn acacia_dahlia(p: &Product) -> acacia::Product {
    acacia::Product {
        active: p.active,
        created: p.created.unix_seconds(),
        default_price: Some(None),
        description: Some(None),
        id: p.id.clone(),
        images: Vec::new(),
        livemode: false,
        marketing_features: Vec::new(),
        metadata: BTreeMap::new(),
        name: p.name.clone(),
        object: acacia::ProductObject::Product,
        package_dimensions: Some(None),
        shippable: Some(None),
        statement_descriptor: Some(None),
        tax_code: Some(None),
        unit_label: Some(None),
        updated: p.updated.unix_seconds(),
        url: Some(None),
    }
}

fn endive(p: &Product) -> endive::Product {
    endive::Product {
        active: p.active,
        created: p.created.unix_seconds(),
        default_price: Some(None),
        description: Some(None),
        id: p.id.clone(),
        images: Vec::new(),
        livemode: false,
        marketing_features: Vec::new(),
        metadata: BTreeMap::new(),
        name: p.name.clone(),
        object: endive::ProductObject::Product,
        package_dimensions: Some(None),
        shippable: Some(None),
        statement_descriptor: Some(None),
        tax_code: Some(None),
        tax_details: Some(None),
        unit_label: Some(None),
        updated: p.updated.unix_seconds(),
        url: Some(None),
    }
}
