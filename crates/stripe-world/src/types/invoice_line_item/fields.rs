//! Which invoice line item fields the default rendering carries (spec 13.2).
//!
//! Convention: a field the model may leave unset (`description`, either source,
//! the invoice's subscription) is `Present`, as for a line with every model field set. `Null` fields are null for every one.

use ductkit_stripe_schema::ApiVersion;

use crate::render::Presence::{self, Present};

pub(crate) fn field_presence(v: ApiVersion) -> &'static [(&'static str, Presence)] {
    match v {
        ApiVersion::Acacia => ACACIA,
        ApiVersion::Dahlia | ApiVersion::Endive => DAHLIA_ENDIVE,
    }
}

const ACACIA: &[(&str, Presence)] = &[
    ("amount", Present),
    ("amount_excluding_tax", Present),
    ("currency", Present),
    ("description", Present),
    ("discount_amounts", Present),
    ("discountable", Present),
    ("discounts", Present),
    ("id", Present),
    ("invoice", Present),
    ("invoice_item", Present),
    ("livemode", Present),
    ("metadata", Present),
    ("object", Present),
    ("period", Present),
    ("pretax_credit_amounts", Present),
    ("price", Present),
    ("proration", Present),
    ("proration_details", Present),
    ("quantity", Present),
    ("subscription", Present),
    ("subscription_item", Present),
    ("tax_amounts", Present),
    ("tax_rates", Present),
    ("type", Present),
    ("unit_amount_excluding_tax", Present),
];

const DAHLIA_ENDIVE: &[(&str, Presence)] = &[
    ("amount", Present),
    ("currency", Present),
    ("description", Present),
    ("discount_amounts", Present),
    ("discountable", Present),
    ("discounts", Present),
    ("id", Present),
    ("invoice", Present),
    ("livemode", Present),
    ("metadata", Present),
    ("object", Present),
    ("parent", Present),
    ("period", Present),
    ("pretax_credit_amounts", Present),
    ("pricing", Present),
    ("quantity", Present),
    ("quantity_decimal", Present),
    ("subscription", Present),
    ("subtotal", Present),
    ("taxes", Present),
];
