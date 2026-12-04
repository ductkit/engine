//! Mappings: which fields of a Stripe entity go into which columns of the user's table.

use serde::{Deserialize, Serialize};

use crate::ids::ApiVersion;

mod project;
mod validate;

pub use project::{ColumnValue, ProjectError, project_row};
pub use validate::{MappingProblem, validate};

/// How one entity type is written to one user table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    pub table: String,
    pub api_version: ApiVersion,
    pub columns: Vec<ColumnMap>,
    pub account_column: String,
    pub id_column: String,
    pub fetched_at_column: String,
    pub changed_at_column: Option<String>,
    pub generation_column: String,
    pub snapshot_column: String,
    pub deleted_at_column: String,
    pub delete_confirmed_column: String,
}

/// One mapped column: the dotted entity path it reads and the column it fills.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnMap {
    pub path: String,
    pub column: String,
    #[serde(rename = "type")]
    pub ty: ColumnType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    Text,
    BigInt,
    Double,
    Boolean,
    Timestamp,
    Json,
}

/// What a change of mapping means for the data already written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingChange {
    None,
    ColumnsRemovedOnly,
    NewGeneration,
}

/// Classifies the change from `old` to `new`.
pub fn classify_change(old: &Mapping, new: &Mapping) -> MappingChange {
    if old == new {
        return MappingChange::None;
    }
    let same_apart_from_columns = Mapping {
        columns: old.columns.clone(),
        ..new.clone()
    } == *old;
    if same_apart_from_columns && is_subsequence(&new.columns, &old.columns) {
        MappingChange::ColumnsRemovedOnly
    } else {
        MappingChange::NewGeneration
    }
}

/// True when `sub` is `full` with some entries removed (order kept).
fn is_subsequence(sub: &[ColumnMap], full: &[ColumnMap]) -> bool {
    let mut rest = full.iter();
    sub.iter().all(|c| rest.any(|f| f == c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::EntityType;
    use chrono::DateTime;
    use ductkit_stripe_schema::FieldKind;
    use serde_json::json;

    fn col(path: &str, column: &str, ty: ColumnType) -> ColumnMap {
        ColumnMap {
            path: path.into(),
            column: column.into(),
            ty,
        }
    }

    fn customer_mapping() -> Mapping {
        Mapping {
            table: "customers".into(),
            api_version: ApiVersion("2026-11-18.endive".into()),
            columns: vec![
                col("email", "email", ColumnType::Text),
                col("created", "created", ColumnType::Timestamp),
            ],
            account_column: "account".into(),
            id_column: "id".into(),
            fetched_at_column: "fetched_at".into(),
            changed_at_column: None,
            generation_column: "generation".into(),
            snapshot_column: "snapshot".into(),
            deleted_at_column: "deleted_at".into(),
            delete_confirmed_column: "delete_confirmed".into(),
        }
    }

    #[test]
    fn a_valid_mapping_has_no_problems() {
        assert!(validate(EntityType::Customer, &customer_mapping()).is_empty());
    }

    #[test]
    fn problems_are_reported_together() {
        let mut m = customer_mapping();
        m.api_version = ApiVersion("1999-01-01".into());
        assert_eq!(
            validate(EntityType::Customer, &m),
            vec![MappingProblem::UnsupportedVersion {
                version: "1999-01-01".into()
            }]
        );
        let mut m = customer_mapping();
        m.columns.push(col("nope", "c1", ColumnType::Text));
        m.columns.push(col("created", "c2", ColumnType::Boolean));
        m.columns.push(col("balance", "EMAIL", ColumnType::BigInt));
        let p = validate(EntityType::Customer, &m);
        assert!(p.contains(&MappingProblem::UnknownField {
            column: "c1".into(),
            path: "nope".into(),
            at: "nope".into()
        }));
        assert!(p.contains(&MappingProblem::TypeMismatch {
            column: "c2".into(),
            path: "created".into(),
            field: FieldKind::UnixTime,
            column_type: ColumnType::Boolean
        }));
        assert!(p.contains(&MappingProblem::DuplicateColumn {
            column: "EMAIL".into()
        }));
    }

    #[test]
    fn a_mapped_column_may_not_reuse_a_reserved_column() {
        let mut m = customer_mapping();
        m.columns
            .push(col("balance", "fetched_at", ColumnType::BigInt));
        assert!(
            validate(EntityType::Customer, &m).contains(&MappingProblem::DuplicateColumn {
                column: "fetched_at".into()
            })
        );
    }

    #[test]
    fn a_path_through_an_expandable_field_is_rejected() {
        let mut m = customer_mapping();
        m.table = "invoices".into();
        m.columns = vec![
            col("customer.email", "customer_email", ColumnType::Text),
            col("customer", "customer_id", ColumnType::Text),
        ];
        assert_eq!(
            validate(EntityType::Invoice, &m),
            vec![MappingProblem::ThroughExpandable {
                column: "customer_email".into(),
                path: "customer.email".into(),
                at: "customer".into()
            }]
        );
    }

    #[test]
    fn change_classification() {
        let old = {
            let mut m = customer_mapping();
            m.columns
                .push(col("balance", "balance", ColumnType::BigInt));
            m
        };
        assert_eq!(classify_change(&old, &old), MappingChange::None);
        assert_eq!(
            classify_change(&old, &customer_mapping()),
            MappingChange::ColumnsRemovedOnly
        );
        assert_eq!(
            classify_change(&customer_mapping(), &old),
            MappingChange::NewGeneration
        );
        let mut renamed = old.clone();
        renamed.columns[2].column = "bal".into();
        assert_eq!(
            classify_change(&old, &renamed),
            MappingChange::NewGeneration
        );
        let mut version = old.clone();
        version.api_version = ApiVersion("x".into());
        assert_eq!(
            classify_change(&old, &version),
            MappingChange::NewGeneration
        );
        let mut removed_and_table = customer_mapping();
        removed_and_table.table = "c2".into();
        assert_eq!(
            classify_change(&old, &removed_and_table),
            MappingChange::NewGeneration
        );
    }

    #[test]
    fn projection_converts_by_column_type() {
        let e = json!({ "id": "cus_1", "email": null, "created": 1_700_000_000, "metadata": { "order.id": "42" },
                        "default_source": { "id": "card_1", "object": "card" } });
        let mut m = customer_mapping();
        m.columns
            .push(col("metadata.order.id", "order_id", ColumnType::Text));
        m.columns
            .push(col("default_source", "source", ColumnType::Text));
        m.columns.push(col("name", "name", ColumnType::Text));
        let row = project_row(&m, &e).unwrap();
        assert_eq!(row[0], ("email".into(), ColumnValue::Null));
        assert_eq!(
            row[1],
            (
                "created".into(),
                ColumnValue::Timestamp(DateTime::from_timestamp(1_700_000_000, 0).unwrap())
            )
        );
        assert_eq!(row[2], ("order_id".into(), ColumnValue::Text("42".into())));
        assert_eq!(
            row[3],
            ("source".into(), ColumnValue::Text("card_1".into()))
        );
        assert_eq!(row[4], ("name".into(), ColumnValue::Null));
    }

    #[test]
    fn a_value_that_does_not_fit_is_an_error_naming_the_column() {
        let mut m = customer_mapping();
        m.columns = vec![col("balance", "balance", ColumnType::BigInt)];
        let err = project_row(&m, &json!({ "balance": "12" })).unwrap_err();
        assert_eq!(
            (err.column.as_str(), err.expected, err.found),
            ("balance", ColumnType::BigInt, "string")
        );
        assert!(project_row(&m, &json!({ "balance": 18446744073709551615u64 })).is_err());
        assert!(project_row(&m, &json!({ "balance": 1.5 })).is_err());
    }

    #[test]
    fn a_misspelt_key_is_a_deserialize_error() {
        let mut m = customer_mapping();
        m.changed_at_column = Some("changed_at".into());
        let good = serde_json::to_value(&m).unwrap();
        assert_eq!(serde_json::from_value::<Mapping>(good.clone()).unwrap(), m);

        let mut bad = good.clone();
        let v = bad
            .as_object_mut()
            .unwrap()
            .remove("changed_at_column")
            .unwrap();
        bad["changed_at_colum"] = v;
        let err = serde_json::from_value::<Mapping>(bad).unwrap_err();
        assert!(err.to_string().contains("changed_at_colum"), "{err}");

        let mut bad = good;
        bad["columns"][0]["colum"] = json!("x");
        assert!(serde_json::from_value::<Mapping>(bad).is_err());
    }

    #[test]
    fn the_delete_columns_are_reserved_and_required() {
        let mut m = customer_mapping();
        m.delete_confirmed_column = String::new();
        assert!(
            validate(EntityType::Customer, &m).contains(&MappingProblem::EmptyName {
                what: "delete_confirmed_column"
            })
        );
        let mut m = customer_mapping();
        m.deleted_at_column = "email".into();
        assert!(
            validate(EntityType::Customer, &m).contains(&MappingProblem::DuplicateColumn {
                column: "email".into()
            })
        );
    }

    #[test]
    fn renaming_a_delete_column_is_a_new_generation() {
        let old = customer_mapping();
        let mut new = old.clone();
        new.delete_confirmed_column = "gone_for_good".into();
        assert_eq!(classify_change(&old, &new), MappingChange::NewGeneration);
    }

    #[test]
    fn a_mapping_with_a_delete_mode_is_a_deserialize_error() {
        let mut v = serde_json::to_value(customer_mapping()).unwrap();
        v["delete"] = json!("soft");
        assert!(serde_json::from_value::<Mapping>(v).is_err());
    }

    #[test]
    fn a_mapping_round_trips_through_serde() {
        let m = customer_mapping();
        assert_eq!(
            serde_json::from_value::<Mapping>(serde_json::to_value(&m).unwrap()).unwrap(),
            m
        );
    }
}
