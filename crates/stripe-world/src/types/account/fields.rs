//! Which account fields the default rendering carries (spec 13.2). The three versions have
//! the same top-level fields.
//!
//! `company` and `individual` are absent: the mock's accounts have no `business_type`
//! (assumed; calibration M.1 saw Stripe return both for a Standard account, which the mock
//! does not model). `groups` is absent, as Stripe returned it (M.1).

use ductkit_stripe_schema::ApiVersion;

use crate::render::Presence::{self, Absent, Null, Present};

pub(crate) fn field_presence(v: ApiVersion) -> &'static [(&'static str, Presence)] {
    match v {
        ApiVersion::Acacia | ApiVersion::Dahlia | ApiVersion::Endive => ALL,
    }
}

const ALL: &[(&str, Presence)] = &[
    ("business_profile", Present),
    ("business_type", Null),
    ("capabilities", Present),
    ("charges_enabled", Present),
    ("company", Absent),
    ("controller", Present),
    ("country", Present),
    ("created", Present),
    ("default_currency", Present),
    ("details_submitted", Present),
    ("email", Present),
    ("external_accounts", Present),
    ("future_requirements", Present),
    ("groups", Absent),
    ("id", Present),
    ("individual", Absent),
    ("metadata", Present),
    ("object", Present),
    ("payouts_enabled", Present),
    ("requirements", Present),
    ("settings", Present),
    ("tos_acceptance", Present),
    ("type", Present),
];
