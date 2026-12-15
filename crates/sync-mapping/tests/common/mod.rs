//! Helpers for the tests of stage 1.
#![allow(dead_code)]

use ductkit_sync_mapping::pg_type::PgType;

use ductkit_sync_mapping::{
    Catalog, CatalogColumn, CatalogIndex, CatalogTable, Code, Finding, Mapping, MappingCheck,
    Privileges, Report, ResolvedMapping, check_mapping,
};

/// The columns of a valid customer table, in TOML.
pub const CUSTOMER_COLUMNS: &str = r#"
  { column = "id",         system = "id" },
  { column = "data",       system = "snapshot" },
  { column = "fetched_at", system = "fetched_at" },
  { column = "deleted_at", system = "deleted_at" },
  { column = "cus_seq",    system = "seq" },
  { column = "created_at", field = "created" },
  { column = "email",      field = "email" },
  { column = "order_id",   field = "metadata[\"order_id\"]" },
  { column = "default_pm", field = "invoice_settings.default_payment_method" },
"#;

/// A mapping with one table, from TOML. "{columns}" in the text is replaced with extra columns.
pub fn one_table(object: &str, table: &str, columns: &str) -> Mapping {
    let text = format!(
        "api_version = \"2026-11-18.endive\"\n\n[[tables]]\nobject = \"{object}\"\ntable = \"{table}\"\ncolumns = [\n{columns}\n]\n"
    );
    toml::from_str(&text).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

/// The customer table with the base columns and more columns.
pub fn customers(extra: &str) -> Mapping {
    one_table(
        "customer",
        "billing.customers",
        &format!("{CUSTOMER_COLUMNS}{extra}"),
    )
}

/// The mapping with each table for the connected accounts.
pub fn connected(mut mapping: Mapping) -> Mapping {
    for t in &mut mapping.tables {
        t.accounts = Some("connected".into());
    }
    mapping
}

pub fn check(mapping: &Mapping) -> MappingCheck {
    check_mapping(mapping)
}

/// The only finding with the code; panics with the full report otherwise.
pub fn only(check: &MappingCheck, code: Code) -> Finding {
    let found: Vec<&Finding> = check
        .report
        .findings
        .iter()
        .filter(|f| f.code == code)
        .collect();
    assert_eq!(
        found.len(),
        1,
        "expected one {code}, got:\n{}",
        check.report
    );
    found[0].clone()
}

/// Compares the text form with the expected text, and shows both on a difference.
pub fn assert_text(finding: &Finding, expected: &str) {
    let actual = finding.to_string();
    assert!(
        actual == expected,
        "the text differs.\n--- actual ---\n{actual}\n--- expected ---\n{expected}\n"
    );
    for line in actual.lines() {
        assert!(line.chars().count() <= 100, "line wider than 100: {line}");
    }
}

/// The name that format_type gives for a type.
pub fn format_type(t: &PgType) -> String {
    match t {
        PgType::Timestamptz => "timestamp with time zone".into(),
        PgType::Timestamp => "timestamp without time zone".into(),
        PgType::Varchar(Some(n)) => format!("character varying({n})"),
        PgType::Varchar(None) => "character varying".into(),
        PgType::Char(n) => format!("character({n})"),
        PgType::Numeric {
            precision: Some(p),
            scale,
        } => format!("numeric({p},{})", scale.unwrap_or(0)),
        other => other.name(),
    }
}

/// A catalog in which each resolved table exists exactly as the DDL creates it.
pub fn perfect_catalog(resolved: &ResolvedMapping) -> Catalog {
    Catalog {
        role: "engine".into(),
        tables: resolved
            .tables
            .iter()
            .map(|t| CatalogTable {
                schema: t.schema.clone(),
                name: t.name.clone(),
                kind: "r".into(),
                privileges: Privileges {
                    select: true,
                    insert: true,
                    update: true,
                    delete: true,
                },
                columns: t
                    .columns
                    .iter()
                    .map(|c| CatalogColumn {
                        name: c.name.clone(),
                        type_name: format_type(&c.pg_type),
                        type_kind: "b".into(),
                        not_null: !c.nullable,
                        ..CatalogColumn::default()
                    })
                    .collect(),
                indexes: vec![CatalogIndex {
                    name: format!("{}_pkey", t.name),
                    columns: t.upsert_key().iter().map(|s| s.to_string()).collect(),
                    unique: true,
                    primary: true,
                    immediate: true,
                    ..CatalogIndex::default()
                }],
                ..CatalogTable::default()
            })
            .collect(),
        others: vec![],
    }
}

/// The resolved customer table of the stage 1 tests, with more columns.
pub fn resolved_customers(extra: &str) -> ResolvedMapping {
    let c = check(&customers(extra));
    assert!(!c.report.has_errors(), "{}", c.report);
    c.resolved
}

pub fn column<'a>(catalog: &'a mut Catalog, name: &str) -> &'a mut CatalogColumn {
    catalog.tables[0]
        .columns
        .iter_mut()
        .find(|c| c.name == name)
        .unwrap()
}

/// The only finding of a report with the code.
pub fn only_in(report: &Report, code: Code) -> Finding {
    let found: Vec<&Finding> = report.findings.iter().filter(|f| f.code == code).collect();
    assert_eq!(found.len(), 1, "expected one {code}, got:\n{report}");
    found[0].clone()
}
