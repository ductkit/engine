//! The mapping of the sync engine: which table holds each Stripe object type, and which column
//! holds each field. The crate parses and checks the mapping, checks the database against it, and
//! generates DDL. It does no I/O. The design is `docs/2026-12-11-sync-mapping-design.md`.

mod catalog;
mod check;
pub mod ddl;
mod finding;
mod mapping;
mod path;
pub mod pg_type;

pub use catalog::{
    CATALOG_QUERY, Catalog, CatalogColumn, CatalogError, CatalogIndex, CatalogTable, Constraint,
    OtherTable, Privileges,
};
pub use check::{
    CheckOptions, MappingCheck, ResolvedColumn, ResolvedMapping, ResolvedTable, Source,
    SystemColumn, check_mapping,
};
pub use finding::{Code, Finding, Fix, FixCode, Level, Report};
pub use mapping::{ColumnMapping, Mapping, TableMapping};
pub use path::{ResolvedPath, Segment};
