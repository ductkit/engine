//! Which customer fields the default rendering carries (spec 13.2).
//!
//! Convention: a field the model may leave unset (`email`, `address`, ...) is `Present`, as
//! for a customer with every model field set. `Null` fields are null for every customer.

use ductkit_stripe_schema::ApiVersion;

use crate::render::Presence::{self, Absent, Null, Present};

pub(crate) fn field_presence(v: ApiVersion) -> &'static [(&'static str, Presence)] {
    match v {
        ApiVersion::Acacia => ACACIA,
        // The dahlia and endive renderers carry the same fields.
        ApiVersion::Dahlia | ApiVersion::Endive => DAHLIA_ENDIVE,
    }
}

const ACACIA: &[(&str, Presence)] = &[
    ("address", Present),
    ("balance", Present),
    ("cash_balance", Absent),
    ("created", Present),
    ("currency", Present),
    ("default_source", Null),
    ("delinquent", Present),
    ("description", Present),
    ("discount", Null),
    ("email", Present),
    ("id", Present),
    ("invoice_credit_balance", Absent),
    ("invoice_prefix", Present),
    ("invoice_settings", Present),
    ("livemode", Present),
    ("metadata", Present),
    ("name", Present),
    ("next_invoice_sequence", Absent),
    ("object", Present),
    ("phone", Null),
    ("preferred_locales", Present),
    ("shipping", Null),
    ("sources", Absent),
    ("subscriptions", Absent),
    ("tax", Absent),
    ("tax_exempt", Present),
    ("tax_ids", Absent),
    ("test_clock", Null),
];

const DAHLIA_ENDIVE: &[(&str, Presence)] = &[
    ("address", Present),
    ("balance", Present),
    ("business_name", Absent),
    ("cash_balance", Absent),
    ("created", Present),
    ("currency", Present),
    ("customer_account", Null),
    ("default_source", Null),
    ("delinquent", Present),
    ("description", Present),
    ("discount", Null),
    ("email", Present),
    ("id", Present),
    ("individual_name", Absent),
    ("invoice_credit_balance", Absent),
    ("invoice_prefix", Present),
    ("invoice_settings", Present),
    ("livemode", Present),
    ("metadata", Present),
    ("name", Present),
    ("next_invoice_sequence", Absent),
    ("object", Present),
    ("phone", Null),
    ("preferred_locales", Present),
    ("shipping", Null),
    ("sources", Absent),
    ("subscriptions", Absent),
    ("tax", Absent),
    ("tax_exempt", Present),
    ("tax_ids", Absent),
    ("test_clock", Null),
];
