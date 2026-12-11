//! The DDL generator (design section 9). The engine never runs this SQL.

use crate::check::{ResolvedColumn, ResolvedMapping, ResolvedTable};

/// The words that Postgres reserves. A column or table with one of these names needs quotes.
const RESERVED: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "binary",
    "both",
    "case",
    "cast",
    "check",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "false",
    "fetch",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "group",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "intersect",
    "into",
    "is",
    "isnull",
    "join",
    "lateral",
    "leading",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "natural",
    "not",
    "notnull",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "outer",
    "overlaps",
    "placing",
    "primary",
    "references",
    "returning",
    "right",
    "select",
    "session_user",
    "similar",
    "some",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "to",
    "trailing",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
];

/// Quotes an identifier, but only when Postgres needs it.
pub fn quote_ident(name: &str) -> String {
    let mut chars = name.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$')
        && !RESERVED.contains(&name);
    if plain {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// A string literal.
pub(crate) fn quote_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A string literal on indented lines of at most about 70 characters. Postgres joins string
/// constants that only white space with a line break separates.
fn wrapped_literal(text: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_inclusive(' ') {
        if !current.is_empty() && current.len() + word.len() > 64 {
            parts.push(std::mem::take(&mut current));
        }
        current.push_str(word);
    }
    parts.push(current);
    parts
        .iter()
        .map(|p| format!("    {}", quote_literal(p)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// "schema.table", quoted where needed.
pub(crate) fn table_ref(t: &ResolvedTable) -> String {
    format!("{}.{}", quote_ident(&t.schema), quote_ident(&t.name))
}

/// "text NOT NULL".
fn column_def(c: &ResolvedColumn) -> String {
    let not_null = if c.nullable { "" } else { " NOT NULL" };
    format!("{} {}{not_null}", quote_ident(&c.name), c.pg_type.name())
}

/// The CREATE TABLE statement of a table, with a comment on each column.
pub(crate) fn create_table(t: &ResolvedTable) -> String {
    let table = table_ref(t);
    let mut lines: Vec<String> = t
        .columns
        .iter()
        .map(|c| format!("    {}", column_def(c)))
        .collect();
    let key: Vec<String> = t.upsert_key().iter().map(|c| quote_ident(c)).collect();
    lines.push(format!("    PRIMARY KEY ({})", key.join(", ")));
    let mut out = format!("CREATE TABLE {table} (\n{}\n);\n", lines.join(",\n"));
    for c in &t.columns {
        out.push_str(&format!(
            "COMMENT ON COLUMN {table}.{} IS\n{};\n",
            quote_ident(&c.name),
            wrapped_literal(&c.source_words(&t.object))
        ));
    }
    out.trim_end().to_string()
}

pub(crate) fn add_column(t: &ResolvedTable, c: &ResolvedColumn) -> String {
    format!("ALTER TABLE {} ADD COLUMN {};", table_ref(t), column_def(c))
}

/// The name of the unique index on the upsert key: "customers_id_key", at most 63 bytes.
fn index_name(t: &ResolvedTable) -> String {
    let mut name = format!("{}_{}_key", t.name, t.upsert_key().join("_"));
    while name.len() > 63 {
        name.pop();
    }
    name
}

pub(crate) fn create_unique_index(t: &ResolvedTable) -> String {
    let key: Vec<String> = t.upsert_key().iter().map(|c| quote_ident(c)).collect();
    format!(
        "CREATE UNIQUE INDEX {} ON {} ({});",
        quote_ident(&index_name(t)),
        table_ref(t),
        key.join(", ")
    )
}

pub(crate) fn alter_type(t: &ResolvedTable, column: &str, ty: &str) -> String {
    let c = quote_ident(column);
    format!("ALTER TABLE {} ALTER COLUMN {c} TYPE {ty};", table_ref(t))
}

pub(crate) fn alter_type_using_text(t: &ResolvedTable, column: &str) -> String {
    let c = quote_ident(column);
    format!(
        "ALTER TABLE {} ALTER COLUMN {c} TYPE text USING {c}::text;",
        table_ref(t)
    )
}

pub(crate) fn drop_not_null(t: &ResolvedTable, column: &str) -> String {
    format!(
        "ALTER TABLE {} ALTER COLUMN {} DROP NOT NULL;",
        table_ref(t),
        quote_ident(column)
    )
}

pub(crate) fn set_default(t: &ResolvedTable, column: &str) -> String {
    format!(
        "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT '<value>';",
        table_ref(t),
        quote_ident(column)
    )
}

pub(crate) fn drop_identity(t: &ResolvedTable, column: &str) -> String {
    format!(
        "ALTER TABLE {} ALTER COLUMN {} DROP IDENTITY;",
        table_ref(t),
        quote_ident(column)
    )
}

pub(crate) fn drop_expression(t: &ResolvedTable, column: &str) -> String {
    format!(
        "ALTER TABLE {} ALTER COLUMN {} DROP EXPRESSION;",
        table_ref(t),
        quote_ident(column)
    )
}

pub(crate) fn grant(t: &ResolvedTable, privileges: &[&str], role: &str) -> String {
    format!(
        "GRANT {} ON {} TO {};",
        privileges.join(", "),
        table_ref(t),
        quote_ident(role)
    )
}

impl ResolvedMapping {
    /// The DDL of all the resolved tables. The engine never runs it.
    pub fn ddl(&self) -> String {
        let version = self.api_version.map(|v| v.as_str()).unwrap_or("unknown");
        let mut out = format!(
            "-- Generated by ductkit-sync-mapping for the Stripe API version {version}.\n\
             -- The engine never runs this SQL. Read it, then run it yourself.\n"
        );
        for t in &self.tables {
            out.push('\n');
            out.push_str(&create_table(t));
            out.push('\n');
        }
        out
    }
}
