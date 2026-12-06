//! Which refund fields the default rendering carries (spec 13.2).
//!
//! Convention: `customer`, which a guest charge leaves unset, is `Present`. `Null` fields
//! are null for every refund.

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
    ("balance_transaction", Null),
    ("charge", Present),
    ("created", Present),
    ("currency", Present),
    // Only for a refund to a card no longer valid.
    ("description", Absent),
    ("destination_details", Present),
    ("failure_balance_transaction", Absent),
    // Only for a failed refund.
    ("failure_reason", Absent),
    ("id", Present),
    // Only for a refund needing the customer's instructions.
    ("instructions_email", Absent),
    ("metadata", Present),
    // Only for a refund needing the customer's action.
    ("next_action", Absent),
    ("object", Present),
    ("payment_intent", Present),
    ("reason", Null),
    ("receipt_number", Null),
    ("source_transfer_reversal", Null),
    ("status", Present),
    ("transfer_reversal", Null),
];

const DAHLIA: &[(&str, Presence)] = &[
    ("amount", Present),
    ("balance_transaction", Null),
    ("charge", Present),
    ("created", Present),
    ("currency", Present),
    ("customer", Present),
    ("customer_account", Null),
    // Only for a refund to a card no longer valid.
    ("description", Absent),
    ("destination_details", Present),
    ("failure_balance_transaction", Absent),
    // Only for a failed refund.
    ("failure_reason", Absent),
    ("id", Present),
    // Only for a refund needing the customer's instructions.
    ("instructions_email", Absent),
    ("metadata", Present),
    // Only for a refund needing the customer's action.
    ("next_action", Absent),
    ("object", Present),
    ("payment_intent", Present),
    ("payment_method", Present),
    // Only for a pending refund.
    ("pending_reason", Absent),
    // Only for a payment presented in another currency.
    ("presentment_details", Absent),
    ("reason", Null),
    ("receipt_number", Null),
    ("source_transfer_reversal", Null),
    ("status", Present),
    ("transfer_reversal", Null),
];

const ENDIVE: &[(&str, Presence)] = &[
    ("amount", Present),
    ("application", Null),
    ("balance_transaction", Null),
    ("charge", Present),
    ("created", Present),
    ("currency", Present),
    ("customer", Present),
    ("customer_account", Null),
    // Only for a refund to a card no longer valid.
    ("description", Absent),
    ("destination_details", Present),
    ("failure_balance_transaction", Absent),
    // Only for a failed refund.
    ("failure_reason", Absent),
    ("id", Present),
    // Only for a refund needing the customer's instructions.
    ("instructions_email", Absent),
    ("metadata", Present),
    // Only for a refund needing the customer's action.
    ("next_action", Absent),
    ("object", Present),
    ("payment_intent", Present),
    ("payment_method", Present),
    // Only for a pending refund.
    ("pending_reason", Absent),
    // Only for a payment presented in another currency.
    ("presentment_details", Absent),
    ("reason", Null),
    ("receipt_number", Null),
    ("source_transfer_reversal", Null),
    ("status", Present),
    ("transfer_reversal", Null),
];
