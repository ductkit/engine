//! Which subscription item fields the default rendering carries (spec 13.2).

use ductkit_stripe_schema::ApiVersion;

use crate::render::Presence::{self, Absent, Null, Present};

pub(crate) fn field_presence(v: ApiVersion) -> &'static [(&'static str, Presence)] {
    match v {
        ApiVersion::Acacia => ACACIA,
        ApiVersion::Dahlia => DAHLIA,
        ApiVersion::Endive => ENDIVE,
    }
}

const ACACIA: &[(&str, Presence)] = &[
    ("billing_thresholds", Null),
    ("created", Present),
    ("discounts", Present),
    ("id", Present),
    ("metadata", Present),
    ("object", Present),
    ("price", Present),
    ("quantity", Present),
    ("subscription", Present),
    ("tax_rates", Present),
];

const DAHLIA: &[(&str, Presence)] = &[
    ("billed_until", Absent),
    ("billing_thresholds", Null),
    ("created", Present),
    ("current_period_end", Present),
    ("current_period_start", Present),
    ("discounts", Present),
    ("id", Present),
    ("metadata", Present),
    ("object", Present),
    ("price", Present),
    ("quantity", Present),
    ("subscription", Present),
    ("tax_rates", Present),
];

const ENDIVE: &[(&str, Presence)] = &[
    ("billed_until", Absent),
    ("billing_thresholds", Null),
    ("created", Present),
    ("current_period_end", Present),
    ("current_period_start", Present),
    ("current_trial", Null),
    ("discounts", Present),
    ("id", Present),
    ("metadata", Present),
    ("object", Present),
    ("price", Present),
    ("quantity", Present),
    ("subscription", Present),
    ("tax_rates", Present),
];
