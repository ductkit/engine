//! Which charge fields the default rendering carries (spec 13.2).
//!
//! Convention: a field the model may leave unset (the customer, balance transaction,
//! invoice and failure) is `Present`, as for a charge with every model field set. `Null`
//! fields are null for every one.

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
    ("amount_captured", Present),
    ("amount_refunded", Present),
    ("application", Null),
    ("application_fee", Null),
    ("application_fee_amount", Null),
    ("balance_transaction", Present),
    ("billing_details", Present),
    ("calculated_statement_descriptor", Present),
    ("captured", Present),
    ("created", Present),
    ("currency", Present),
    ("customer", Present),
    ("description", Null),
    ("disputed", Present),
    ("failure_balance_transaction", Null),
    ("failure_code", Present),
    ("failure_message", Present),
    ("fraud_details", Present),
    ("id", Present),
    // Acacia only (spec 6.1).
    ("invoice", Present),
    ("livemode", Present),
    ("metadata", Present),
    ("object", Present),
    ("on_behalf_of", Null),
    ("outcome", Present),
    ("paid", Present),
    ("payment_intent", Present),
    ("payment_method", Present),
    ("payment_method_details", Present),
    // Only with a Radar session, which the mock does not model.
    ("radar_options", Absent),
    ("receipt_email", Null),
    ("receipt_number", Null),
    ("receipt_url", Null),
    ("refunded", Present),
    // Includable only (calibration H.12).
    ("refunds", Absent),
    ("review", Null),
    ("shipping", Null),
    ("source_transfer", Null),
    ("statement_descriptor", Null),
    ("statement_descriptor_suffix", Null),
    ("status", Present),
    // Only for a destination charge, which the mock does not model.
    ("transfer", Absent),
    ("transfer_data", Null),
    ("transfer_group", Null),
];

const DAHLIA: &[(&str, Presence)] = &[
    ("amount", Present),
    ("amount_captured", Present),
    ("amount_refunded", Present),
    ("application", Null),
    ("application_fee", Null),
    ("application_fee_amount", Null),
    ("balance_transaction", Present),
    ("billing_details", Present),
    ("calculated_statement_descriptor", Present),
    ("captured", Present),
    ("created", Present),
    ("currency", Present),
    ("customer", Present),
    ("description", Null),
    ("disputed", Present),
    ("failure_balance_transaction", Null),
    ("failure_code", Present),
    ("failure_message", Present),
    ("fraud_details", Present),
    ("id", Present),
    ("livemode", Present),
    ("metadata", Present),
    ("object", Present),
    ("on_behalf_of", Null),
    ("outcome", Present),
    ("paid", Present),
    ("payment_intent", Present),
    ("payment_method", Present),
    ("payment_method_details", Present),
    // Only for a payment presented in another currency.
    ("presentment_details", Absent),
    // Only with a Radar session, which the mock does not model.
    ("radar_options", Absent),
    ("receipt_email", Null),
    ("receipt_number", Null),
    ("receipt_url", Null),
    ("refunded", Present),
    // Includable only (calibration H.12).
    ("refunds", Absent),
    ("review", Null),
    ("shipping", Null),
    ("source_transfer", Null),
    ("statement_descriptor", Null),
    ("statement_descriptor_suffix", Null),
    ("status", Present),
    // Only for a destination charge, which the mock does not model.
    ("transfer", Absent),
    ("transfer_data", Null),
    ("transfer_group", Null),
];

const ENDIVE: &[(&str, Presence)] = &[
    ("amount", Present),
    ("amount_captured", Present),
    ("amount_refunded", Present),
    ("application", Null),
    ("application_fee", Null),
    ("application_fee_amount", Null),
    ("balance_transaction", Present),
    ("billing_details", Present),
    ("calculated_statement_descriptor", Present),
    ("captured", Present),
    ("created", Present),
    ("currency", Present),
    ("customer", Present),
    ("description", Null),
    ("disputed", Present),
    ("failure_balance_transaction", Null),
    ("failure_code", Present),
    ("failure_message", Present),
    ("fraud_details", Present),
    ("id", Present),
    ("livemode", Present),
    ("metadata", Present),
    ("object", Present),
    ("on_behalf_of", Null),
    ("outcome", Present),
    ("paid", Present),
    ("payment_intent", Present),
    ("payment_method", Present),
    ("payment_method_details", Present),
    // Only for a payment presented in another currency.
    ("presentment_details", Absent),
    // Only with a Radar session, which the mock does not model.
    ("radar_options", Absent),
    ("receipt_email", Null),
    ("receipt_number", Null),
    ("receipt_url", Null),
    ("refunded", Present),
    // Includable only (calibration H.12).
    ("refunds", Absent),
    ("review", Null),
    ("shipping", Null),
    ("source_transfer", Null),
    ("statement_descriptor", Null),
    ("statement_descriptor_suffix", Null),
    ("status", Present),
    // Only for a destination charge, which the mock does not model.
    ("transfer", Absent),
    ("transfer_data", Null),
    ("transfer_group", Null),
];
