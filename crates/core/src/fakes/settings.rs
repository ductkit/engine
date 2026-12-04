//! Settings builders for tests.

use serde_json::json;

use crate::ids::EntityType;
use crate::settings::Settings;

/// Valid settings (defaults elsewhere, v1 polling on, webhooks off) whose `mappings`
/// hold exactly `kinds`, each with an `id` column and a table named after the type.
/// A child type is valid only together with its parent.
pub fn with_mappings(kinds: &[EntityType]) -> Settings {
    let mappings: serde_json::Map<String, serde_json::Value> = kinds
        .iter()
        .map(|kind| {
            let name = kind.as_str();
            (
                name.to_string(),
                json!({
                        "table": name,
                        "api_version": "2026-11-18.endive",
                        "columns": [{ "path": "id", "column": "stripe_id", "type": "text" }],
                        "account_column": "account",
                        "id_column": "id",
                        "fetched_at_column": "fetched_at",
                        "changed_at_column": null,
                        "generation_column": "generation",
                        "snapshot_column": "snapshot",
                        "deleted_at_column": "deleted_at",
                "delete_confirmed_column": "delete_confirmed",
                    }),
            )
        })
        .collect();
    serde_json::from_value(json!({
        "stripe": {
            "key": "env:STRIPE_KEY",
            "sources": { "webhooks": false, "poll_v1": true, "poll_v2": false },
        },
        "mappings": mappings,
    }))
    .expect("the test settings deserialize")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_settings_are_valid_and_hold_the_given_types() {
        let s = with_mappings(&[
            EntityType::Customer,
            EntityType::Invoice,
            EntityType::InvoiceLineItem,
        ]);
        assert!(s.validate().is_empty(), "{:?}", s.validate());
        assert_eq!(
            s.mappings.keys().copied().collect::<Vec<_>>(),
            [
                EntityType::Customer,
                EntityType::Invoice,
                EntityType::InvoiceLineItem
            ]
        );
        assert!(with_mappings(&[]).mappings.is_empty());
    }
}
