//! The mapping types (design section 4.1). They keep the raw strings that the user wrote; stage 1
//! parses them.

use serde::{Deserialize, Serialize};

/// Where the sync engine puts each Stripe object type and each field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    /// The Stripe API version, for example "2026-11-18.endive".
    pub api_version: String,
    pub tables: Vec<TableMapping>,
}

/// The table of one Stripe object type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableMapping {
    /// The Stripe object type, as in the field `object`: "customer", "checkout.session".
    pub object: String,
    /// "schema.table", or "table" for the schema `public`.
    pub table: String,
    /// "platform" or "connected": the account of the objects in the table (design section 4.6).
    /// If it is absent, the table holds the objects of the platform account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounts: Option<String>,
    pub columns: Vec<ColumnMapping>,
}

/// One column and its source.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnMapping {
    pub column: String,
    /// A field path (design section 4.3). Exactly one of `field` and `system`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// A system column (design section 4.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// The Postgres type, for example "timestamptz" or "varchar(255)". If it is absent, the check
    /// uses the recommended type of the source.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub pg_type: Option<String>,
    /// If it is absent, the column accepts null when the source can be null, and is NOT NULL
    /// when the source always has a value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nullable: Option<bool>,
}
