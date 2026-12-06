//! Which product fields the default rendering carries (spec 13.2).

use ductkit_stripe_schema::ApiVersion;

use crate::render::Presence::{self, Null, Present};

pub(crate) fn field_presence(v: ApiVersion) -> &'static [(&'static str, Presence)] {
    match v {
        // Acacia and dahlia share one renderer.
        ApiVersion::Acacia | ApiVersion::Dahlia => ACACIA_DAHLIA,
        ApiVersion::Endive => ENDIVE,
    }
}

const ACACIA_DAHLIA: &[(&str, Presence)] = &[
    ("active", Present),
    ("created", Present),
    ("default_price", Null),
    ("description", Null),
    ("id", Present),
    ("images", Present),
    ("livemode", Present),
    ("marketing_features", Present),
    ("metadata", Present),
    ("name", Present),
    ("object", Present),
    ("package_dimensions", Null),
    ("shippable", Null),
    ("statement_descriptor", Null),
    ("tax_code", Null),
    ("unit_label", Null),
    ("updated", Present),
    ("url", Null),
];

const ENDIVE: &[(&str, Presence)] = &[
    ("active", Present),
    ("created", Present),
    ("default_price", Null),
    ("description", Null),
    ("id", Present),
    ("images", Present),
    ("livemode", Present),
    ("marketing_features", Present),
    ("metadata", Present),
    ("name", Present),
    ("object", Present),
    ("package_dimensions", Null),
    ("shippable", Null),
    ("statement_descriptor", Null),
    ("tax_code", Null),
    ("tax_details", Null),
    ("unit_label", Null),
    ("updated", Present),
    ("url", Null),
];
