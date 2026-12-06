//! Which invoice payment fields the default rendering carries (spec 13.2).
//!
//! Convention: `amount_paid`, unset until paid, is `Present`, as for a paid one. Acacia has
//! no such type.

use ductkit_stripe_schema::ApiVersion;

use crate::render::Presence::{self, Present};

pub(crate) fn field_presence(v: ApiVersion) -> &'static [(&'static str, Presence)] {
    match v {
        ApiVersion::Acacia => &[],
        ApiVersion::Dahlia | ApiVersion::Endive => FIELDS,
    }
}

const FIELDS: &[(&str, Presence)] = &[
    ("amount_paid", Present),
    ("amount_requested", Present),
    ("created", Present),
    ("currency", Present),
    ("id", Present),
    ("invoice", Present),
    ("is_default", Present),
    ("livemode", Present),
    ("object", Present),
    ("payment", Present),
    ("status", Present),
    ("status_transitions", Present),
];
