//! Which price fields the default rendering carries (spec 13.2).
//!
//! Convention: a field the model may leave unset (`nickname`, `recurring`) is `Present`, as
//! for a recurring price with a nickname. `Null` fields are null for every price.

use ductkit_stripe_schema::ApiVersion;

use crate::render::Presence::{self, Absent, Null, Present};

pub(crate) fn field_presence(v: ApiVersion) -> &'static [(&'static str, Presence)] {
    match v {
        // The acacia shape differs only inside `recurring`, so every version carries the
        // same top-level fields.
        ApiVersion::Acacia | ApiVersion::Dahlia | ApiVersion::Endive => ALL,
    }
}

const ALL: &[(&str, Presence)] = &[
    ("active", Present),
    ("billing_scheme", Present),
    ("created", Present),
    ("currency", Present),
    // Includable only.
    ("currency_options", Absent),
    ("custom_unit_amount", Null),
    ("id", Present),
    ("livemode", Present),
    ("lookup_key", Null),
    ("metadata", Present),
    ("nickname", Present),
    ("object", Present),
    ("product", Present),
    ("recurring", Present),
    ("tax_behavior", Present),
    // Includable only.
    ("tiers", Absent),
    ("tiers_mode", Null),
    ("transform_quantity", Null),
    ("type", Present),
    ("unit_amount", Present),
    ("unit_amount_decimal", Present),
];
