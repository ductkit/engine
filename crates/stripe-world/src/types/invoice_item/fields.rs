//! Which invoice item fields the default rendering carries (spec 13.2).
//!
//! Convention: a field the model may leave unset (`description`, `invoice`) is
//! `Present`, as for an invoice item with every model field set. `Null` fields are null for every one.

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
    ("amount", Present),
    ("currency", Present),
    ("customer", Present),
    ("date", Present),
    ("description", Present),
    ("discountable", Present),
    ("discounts", Present),
    ("id", Present),
    ("invoice", Present),
    ("livemode", Present),
    ("metadata", Present),
    ("object", Present),
    ("period", Present),
    ("price", Present),
    ("proration", Present),
    ("quantity", Present),
    ("subscription", Null),
    // Not nullable; the mock makes no invoice item of a subscription item.
    ("subscription_item", Absent),
    ("tax_rates", Present),
    ("test_clock", Null),
    ("unit_amount", Present),
    ("unit_amount_decimal", Present),
];

const DAHLIA: &[(&str, Presence)] = &[
    ("amount", Present),
    ("currency", Present),
    ("customer", Present),
    ("customer_account", Null),
    ("date", Present),
    ("description", Present),
    ("discountable", Present),
    ("discounts", Present),
    ("frozen_fields", Present),
    ("id", Present),
    ("invoice", Present),
    ("livemode", Present),
    ("metadata", Present),
    // Documented as null for a discountable item, but not nullable: absent.
    ("net_amount", Absent),
    ("object", Present),
    ("parent", Null),
    ("period", Present),
    ("pricing", Present),
    ("proration", Present),
    // Absent on an item that is no proration (T.1, T.3 fixtures).
    ("proration_details", Absent),
    ("quantity", Present),
    ("quantity_decimal", Present),
    ("tax_rates", Present),
    ("test_clock", Null),
];

const ENDIVE: &[(&str, Presence)] = &[
    ("amount", Present),
    ("currency", Present),
    ("customer", Present),
    ("customer_account", Null),
    ("date", Present),
    ("description", Present),
    ("discountable", Present),
    ("discounts", Present),
    ("frozen_fields", Present),
    ("id", Present),
    ("invoice", Present),
    ("invoicing_rules", Present),
    ("livemode", Present),
    ("metadata", Present),
    // Documented as null for a discountable item, but not nullable: absent.
    ("net_amount", Absent),
    ("object", Present),
    ("parent", Null),
    ("period", Present),
    ("pricing", Present),
    ("proration", Present),
    // Absent on an item that is no proration (T.1, T.3 fixtures).
    ("proration_details", Absent),
    ("quantity", Present),
    ("quantity_decimal", Present),
    ("tax_rates", Present),
    ("test_clock", Null),
];
