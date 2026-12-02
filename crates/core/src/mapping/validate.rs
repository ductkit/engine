//! Validation of a mapping against the Stripe schema index.

use std::collections::HashSet;

use ductkit_stripe_schema::{FieldKind, Lookup, lookup};
use serde::Serialize;

use super::{ColumnType, DeleteMode, Mapping};
use crate::ids::EntityType;
use crate::registry;

/// `Serialize` only: `EmptyName::what` is `&'static str`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum MappingProblem {
    /// A table, column or path that is empty; `what` names which.
    EmptyName {
        what: &'static str,
    },
    /// A column name used twice across mapped and reserved columns (ASCII case-insensitive).
    DuplicateColumn {
        column: String,
    },
    UnsupportedVersion {
        version: String,
    },
    UnknownField {
        column: String,
        path: String,
        at: String,
    },
    ThroughExpandable {
        column: String,
        path: String,
        at: String,
    },
    ThroughScalar {
        column: String,
        path: String,
        at: String,
    },
    TypeMismatch {
        column: String,
        path: String,
        field: FieldKind,
        column_type: ColumnType,
    },
}

fn allowed(field: FieldKind, column_type: ColumnType) -> bool {
    use ColumnType as C;
    use FieldKind as F;
    match field {
        F::String => matches!(column_type, C::Text | C::Json),
        F::Integer => matches!(column_type, C::BigInt | C::Double | C::Json),
        F::UnixTime => matches!(column_type, C::Timestamp | C::BigInt | C::Json),
        F::Number => matches!(column_type, C::Double | C::Json),
        F::Boolean => matches!(column_type, C::Boolean | C::Json),
        F::Object | F::Array | F::Mixed => column_type == C::Json,
        F::Expandable => matches!(column_type, C::Text | C::Json),
    }
}

/// Checks `mapping` for `kind`; an empty result means the mapping is valid.
///
/// Structural problems come first, then an unsupported version (which skips the per-column
/// schema checks), then per-column schema problems in column order.
pub fn validate(kind: EntityType, mapping: &Mapping) -> Vec<MappingProblem> {
    let mut problems = Vec::new();

    let mut reserved: Vec<(&'static str, &str)> = vec![
        ("account_column", &mapping.account_column),
        ("id_column", &mapping.id_column),
        ("fetched_at_column", &mapping.fetched_at_column),
        ("generation_column", &mapping.generation_column),
        ("snapshot_column", &mapping.snapshot_column),
    ];
    if let Some(c) = &mapping.changed_at_column {
        reserved.push(("changed_at_column", c));
    }
    if let DeleteMode::Soft { deleted_at_column } = &mapping.delete {
        reserved.push(("deleted_at_column", deleted_at_column));
    }

    if mapping.table.is_empty() {
        problems.push(MappingProblem::EmptyName { what: "table" });
    }
    let mut seen = HashSet::new();
    for (what, name) in reserved {
        if name.is_empty() {
            problems.push(MappingProblem::EmptyName { what });
        } else if !seen.insert(name.to_ascii_lowercase()) {
            problems.push(MappingProblem::DuplicateColumn {
                column: name.to_string(),
            });
        }
    }
    for c in &mapping.columns {
        if c.column.is_empty() {
            problems.push(MappingProblem::EmptyName { what: "column" });
        } else if !seen.insert(c.column.to_ascii_lowercase()) {
            problems.push(MappingProblem::DuplicateColumn {
                column: c.column.clone(),
            });
        }
        if c.path.is_empty() {
            problems.push(MappingProblem::EmptyName { what: "path" });
        }
    }

    let version = mapping.api_version.0.as_str();
    let object = registry::info(kind).object;
    if lookup(version, object, "id") == Lookup::UnknownVersion {
        problems.push(MappingProblem::UnsupportedVersion {
            version: version.to_string(),
        });
        return problems;
    }

    for c in mapping.columns.iter().filter(|c| !c.path.is_empty()) {
        let (column, path) = (c.column.clone(), c.path.clone());
        match lookup(version, object, &c.path) {
            Lookup::Found(shape) if !allowed(shape.kind, c.ty) => {
                problems.push(MappingProblem::TypeMismatch {
                    column,
                    path,
                    field: shape.kind,
                    column_type: c.ty,
                })
            }
            Lookup::Found(_) => {}
            Lookup::UnknownField { at } => {
                problems.push(MappingProblem::UnknownField { column, path, at })
            }
            Lookup::ThroughExpandable { at } => {
                problems.push(MappingProblem::ThroughExpandable { column, path, at })
            }
            Lookup::ThroughScalar { at } => {
                problems.push(MappingProblem::ThroughScalar { column, path, at })
            }
            // The version was checked above and the registry names only indexed objects, so
            // neither can occur; report the field as unknown rather than panic.
            Lookup::UnknownVersion | Lookup::UnknownObject => {
                problems.push(MappingProblem::UnknownField {
                    column,
                    at: path.clone(),
                    path,
                })
            }
        }
    }
    problems
}
