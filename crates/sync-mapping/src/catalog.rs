//! Stage 2: the database and the mapping (design section 8).

use serde::Deserialize;

use crate::check::{
    ResolvedColumn, ResolvedMapping, ResolvedTable, Source, column_type_words, source_fact,
    source_words,
};
use crate::ddl;
use crate::finding::{Code, Finding, Fix, Report, did_you_mean, similar, with_note};
use crate::pg_type::{self, PgType, Verdict};

/// The SQL that reads the catalog. It takes the tables of the mapping as "schema.table" in
/// $1 (text[]), and returns one row with one jsonb value. Catalog::from_json parses it.
pub const CATALOG_QUERY: &str = r#"WITH wanted AS (
    SELECT c.oid, n.nspname, c.relname, c.relkind
    FROM pg_catalog.pg_class c
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname || '.' || c.relname = ANY ($1::text[])
      AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
)
SELECT jsonb_build_object(
    'role', current_user::text,
    'tables', COALESCE((
        SELECT jsonb_agg(jsonb_build_object(
            'schema', w.nspname::text,
            'name', w.relname::text,
            'kind', w.relkind::text,
            'privileges', jsonb_build_object(
                'select', has_table_privilege(w.oid, 'SELECT'),
                'insert', has_table_privilege(w.oid, 'INSERT'),
                'update', has_table_privilege(w.oid, 'UPDATE'),
                'delete', has_table_privilege(w.oid, 'DELETE')),
            'columns', COALESCE((
                SELECT jsonb_agg(jsonb_build_object(
                    'name', a.attname::text,
                    'type_name', pg_catalog.format_type(a.atttypid, a.atttypmod),
                    'type_kind', t.typtype::text,
                    'base_type', CASE WHEN t.typtype = 'd'
                        THEN pg_catalog.format_type(t.typbasetype, t.typtypmod) END,
                    'base_type_kind', bt.typtype::text,
                    'not_null', a.attnotnull,
                    'has_default', a.atthasdef,
                    'generated', a.attgenerated <> '',
                    'identity', a.attidentity::text,
                    'domain_not_null', COALESCE(t.typtype = 'd' AND t.typnotnull, false),
                    'domain_has_check', EXISTS (
                        SELECT 1 FROM pg_catalog.pg_constraint dc
                        WHERE dc.contypid = t.oid AND dc.contype = 'c'))
                    ORDER BY a.attnum)
                FROM pg_catalog.pg_attribute a
                JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
                LEFT JOIN pg_catalog.pg_type bt ON t.typtype = 'd' AND bt.oid = t.typbasetype
                WHERE a.attrelid = w.oid AND a.attnum > 0 AND NOT a.attisdropped), '[]'::jsonb),
            'indexes', COALESCE((
                SELECT jsonb_agg(jsonb_build_object(
                    'name', ic.relname::text,
                    'columns', COALESCE((
                        SELECT jsonb_agg(ia.attname::text ORDER BY k.ord)
                        FROM unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord)
                        JOIN pg_catalog.pg_attribute ia
                          ON ia.attrelid = w.oid AND ia.attnum = k.attnum
                        WHERE k.attnum > 0), '[]'::jsonb),
                    'unique', i.indisunique,
                    'primary', i.indisprimary,
                    'partial', i.indpred IS NOT NULL,
                    'expression', i.indexprs IS NOT NULL,
                    'immediate', i.indimmediate)
                    ORDER BY ic.relname)
                FROM pg_catalog.pg_index i
                JOIN pg_catalog.pg_class ic ON ic.oid = i.indexrelid
                WHERE i.indrelid = w.oid), '[]'::jsonb),
            'checks', COALESCE((
                SELECT jsonb_agg(jsonb_build_object(
                    'name', co.conname::text,
                    'columns', COALESCE((
                        SELECT jsonb_agg(ca.attname::text ORDER BY k.ord)
                        FROM unnest(co.conkey) WITH ORDINALITY AS k(attnum, ord)
                        JOIN pg_catalog.pg_attribute ca
                          ON ca.attrelid = w.oid AND ca.attnum = k.attnum), '[]'::jsonb))
                    ORDER BY co.conname)
                FROM pg_catalog.pg_constraint co
                WHERE co.conrelid = w.oid AND co.contype = 'c'), '[]'::jsonb),
            'foreign_keys', COALESCE((
                SELECT jsonb_agg(jsonb_build_object(
                    'name', co.conname::text,
                    'columns', COALESCE((
                        SELECT jsonb_agg(ca.attname::text ORDER BY k.ord)
                        FROM unnest(co.conkey) WITH ORDINALITY AS k(attnum, ord)
                        JOIN pg_catalog.pg_attribute ca
                          ON ca.attrelid = w.oid AND ca.attnum = k.attnum), '[]'::jsonb))
                    ORDER BY co.conname)
                FROM pg_catalog.pg_constraint co
                WHERE co.conrelid = w.oid AND co.contype = 'f'), '[]'::jsonb),
            'triggers', COALESCE((
                SELECT jsonb_agg(tg.tgname::text ORDER BY tg.tgname)
                FROM pg_catalog.pg_trigger tg
                WHERE tg.tgrelid = w.oid AND NOT tg.tgisinternal), '[]'::jsonb))
            ORDER BY w.nspname, w.relname)
        FROM wanted w), '[]'::jsonb),
    'others', COALESCE((
        SELECT jsonb_agg(jsonb_build_object('schema', n.nspname::text, 'name', c.relname::text)
            ORDER BY n.nspname, c.relname)
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
          AND c.relname IN (SELECT split_part(x, '.', 2) FROM unnest($1::text[]) AS x)
          AND NOT (n.nspname || '.' || c.relname = ANY ($1::text[]))), '[]'::jsonb))"#;

/// The part of the database catalog that stage 2 needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Catalog {
    /// The role of the engine (current_user).
    pub role: String,
    /// The tables of the mapping that exist.
    pub tables: Vec<CatalogTable>,
    /// Tables with the name of a mapped table, in another schema.
    pub others: Vec<OtherTable>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct OtherTable {
    pub schema: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct CatalogTable {
    pub schema: String,
    pub name: String,
    /// The relkind: "r" table, "p" partitioned table, "v" view, "m" materialized view,
    /// "f" foreign table.
    pub kind: String,
    pub privileges: Privileges,
    pub columns: Vec<CatalogColumn>,
    pub indexes: Vec<CatalogIndex>,
    pub checks: Vec<Constraint>,
    pub foreign_keys: Vec<Constraint>,
    pub triggers: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Privileges {
    pub select: bool,
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct CatalogColumn {
    pub name: String,
    /// The type, as format_type gives it: "character varying(255)".
    pub type_name: String,
    /// The typtype: "b" base, "e" enum, "d" domain, "c" composite, "r" range, "m" multirange.
    pub type_kind: String,
    /// For a domain: the base type and its typtype.
    pub base_type: Option<String>,
    pub base_type_kind: Option<String>,
    pub not_null: bool,
    pub has_default: bool,
    pub generated: bool,
    /// "" for none, "a" for GENERATED ALWAYS, "d" for GENERATED BY DEFAULT.
    pub identity: String,
    pub domain_not_null: bool,
    pub domain_has_check: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct CatalogIndex {
    pub name: String,
    /// The columns of the index; an expression has no column here.
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
    pub partial: bool,
    pub expression: bool,
    /// False for a deferrable unique constraint.
    pub immediate: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Constraint {
    pub name: String,
    pub columns: Vec<String>,
}

/// The result of CATALOG_QUERY could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogError(pub String);

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the result of the catalog query is not valid: {}",
            self.0
        )
    }
}

impl std::error::Error for CatalogError {}

impl Catalog {
    /// Parses the result of CATALOG_QUERY.
    pub fn from_json(json: &str) -> Result<Catalog, CatalogError> {
        serde_json::from_str(json).map_err(|e| CatalogError(e.to_string()))
    }
}

impl CatalogColumn {
    fn db_not_null(&self) -> bool {
        self.not_null || self.domain_not_null
    }

    /// The type that holds the values: the base type of a domain, or the type itself.
    fn value_type(&self) -> (&str, &str) {
        match (&self.base_type, &self.base_type_kind) {
            (Some(t), Some(k)) if self.type_kind == "d" => (t, k),
            _ => (&self.type_name, &self.type_kind),
        }
    }

    fn words(&self) -> String {
        let mut words = column_type_words(&self.type_name, !self.db_not_null());
        if !self.has_default && self.identity.is_empty() && !self.generated {
            if self.db_not_null() {
                words.push_str(", no default");
            }
        } else if self.has_default {
            words.push_str(", has a default");
        }
        words
    }
}

impl ResolvedMapping {
    /// The tables of the mapping, as "schema.table", for the parameter of CATALOG_QUERY.
    pub fn catalog_tables(&self) -> Vec<String> {
        self.tables.iter().map(ResolvedTable::qualified).collect()
    }

    /// Checks the database against the resolved tables.
    pub fn check_database(&self, catalog: &Catalog) -> Report {
        let mut report = Report {
            tables: self.catalog_tables(),
            findings: Vec::new(),
        };
        for t in &self.tables {
            let mut findings = Vec::new();
            match catalog
                .tables
                .iter()
                .find(|c| c.schema == t.schema && c.name == t.name)
            {
                None => findings.push(d001(t, catalog)),
                Some(ct) => self.check_table(t, ct, &catalog.role, &mut findings),
            }
            for mut f in findings {
                f.table = Some(t.qualified());
                f.order.0 = t.position;
                report.findings.push(f);
            }
        }
        report.sort();
        report
    }

    fn check_table(
        &self,
        t: &ResolvedTable,
        ct: &CatalogTable,
        role: &str,
        findings: &mut Vec<Finding>,
    ) {
        if let Some(f) = d402(t, ct) {
            findings.push(f);
        }
        if let Some(f) = d002(t, ct, role) {
            findings.push(f);
        }
        let mapped: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
        let unmapped: Vec<String> = ct
            .columns
            .iter()
            .filter(|c| !mapped.contains(&c.name.as_str()))
            .map(|c| c.name.clone())
            .collect();
        let mut domain_checks = Vec::new();
        for (ci, c) in t.columns.iter().enumerate() {
            let mut col_findings = Vec::new();
            match ct.columns.iter().find(|d| d.name == c.name) {
                None => col_findings.push(d101(t, c, &unmapped)),
                Some(d) => {
                    if d.domain_has_check {
                        domain_checks.push(format!(
                            "the domain \"{}\" of the column \"{}\" has a CHECK constraint",
                            d.type_name, d.name
                        ));
                    }
                    self.check_column(t, c, d, &mut col_findings);
                }
            }
            for mut f in col_findings {
                f.column = Some(c.name.clone());
                f.order.1 = ci + 1;
                findings.push(f);
            }
        }
        for (i, d) in ct
            .columns
            .iter()
            .filter(|d| !mapped.contains(&d.name.as_str()))
            .enumerate()
        {
            if d.db_not_null() && !d.has_default && !d.generated && d.identity.is_empty() {
                let mut f = d201(t, d);
                f.column = Some(d.name.clone());
                f.order.1 = t.columns.len() + 1 + i;
                findings.push(f);
            }
        }
        let key = t.upsert_key();
        if key.iter().all(|k| ct.columns.iter().any(|d| d.name == *k)) {
            let mut sorted_key: Vec<&str> = key.clone();
            sorted_key.sort();
            let on_key = |i: &&CatalogIndex| {
                let mut cols: Vec<&str> = i.columns.iter().map(String::as_str).collect();
                cols.sort();
                i.unique && cols == sorted_key
            };
            let good = ct
                .indexes
                .iter()
                .filter(on_key)
                .any(|i| !i.partial && !i.expression && i.immediate);
            if !good {
                let near: Vec<&CatalogIndex> = ct.indexes.iter().filter(on_key).collect();
                findings.push(d301(t, &near));
            }
        }
        if let Some(f) = d401(t, ct, &mapped, domain_checks) {
            findings.push(f);
        }
    }

    fn check_column(
        &self,
        t: &ResolvedTable,
        c: &ResolvedColumn,
        d: &CatalogColumn,
        findings: &mut Vec<Finding>,
    ) {
        if d.generated || d.identity == "a" {
            findings.push(d106(t, c, d));
            return;
        }
        let (value_type, value_kind) = d.value_type();
        if value_kind == "e" {
            findings.push(d302(t, c, d, self));
        } else {
            let parsed =
                pg_type::parse(value_type).unwrap_or(PgType::Other(value_type.to_string()));
            let verdict = match &parsed {
                PgType::Other(_) => Verdict::Error(format!(
                    "The check does not know the type \"{value_type}\", so it cannot tell if the \
                     type holds the value."
                )),
                _ => pg_type::judge(&c.kind(), &parsed),
            };
            match verdict {
                Verdict::Error(why) => findings.push(d102(t, c, d, self, &why)),
                Verdict::Warning(why) => findings.push(d104(t, c, d, self, &why)),
                Verdict::Ok | Verdict::Unknown => {
                    if c.type_stated && !same_type(&c.pg_type, &parsed, &d.type_name) {
                        findings.push(d103(t, c, d, self));
                    }
                }
            }
        }
        if d.db_not_null()
            && !c.source_can_be_null()
            && c.source_may_be_absent()
            && c.nullable
            && let Source::Field(p) = &c.source
        {
            findings.push(d107(t, c, d, self, p));
        }
        if d.db_not_null() && c.source_can_be_null() {
            findings.push(d105(t, c, d, self));
        }
    }
}

/// Whether the type of the mapping is the type of the database.
fn same_type(mapping: &PgType, value_type: &PgType, db_name: &str) -> bool {
    match mapping {
        PgType::Other(name) => {
            let last = |s: &str| {
                s.rsplit('.')
                    .next()
                    .unwrap_or(s)
                    .trim_matches('"')
                    .to_lowercase()
            };
            last(name) == last(db_name)
        }
        _ => mapping == value_type,
    }
}

fn table_fact(t: &ResolvedTable) -> String {
    with_note(
        &t.qualified(),
        &crate::check::object_note(&t.object, Some(t.accounts)),
    )
}

fn base(code: Code, level_error: bool, title: String, t: &ResolvedTable) -> Finding {
    let f = if level_error {
        Finding::error(code, title)
    } else {
        Finding::warning(code, title)
    };
    f.fact("table", table_fact(t))
}

fn column_facts(f: Finding, c: &ResolvedColumn, d: &CatalogColumn, m: &ResolvedMapping) -> Finding {
    let (label, value) = source_fact(c, m.api_version);
    f.fact("column", with_note(&c.name, &d.words()))
        .fact(&label, value)
}

fn d001(t: &ResolvedTable, catalog: &Catalog) -> Finding {
    let mut f = base(
        Code::D001,
        true,
        format!("the table \"{}\" does not exist", t.qualified()),
        t,
    )
    .explain("The engine writes to this table, but the database has no table with this name.");
    let others: Vec<String> = catalog
        .others
        .iter()
        .filter(|o| o.name == t.name)
        .map(|o| format!("\"{}.{}\"", o.schema, o.name))
        .collect();
    if !others.is_empty() {
        f = f.explain(format!(
            "The database has a table with the same name in another schema: {}. If you mean that \
             table, change the name of the table in the mapping.",
            others.join(", ")
        ));
    }
    f.fix(Fix::sql(
        "Create the table. Run this SQL:",
        ddl::create_table(t),
    ))
}

fn d002(t: &ResolvedTable, ct: &CatalogTable, role: &str) -> Option<Finding> {
    let p = &ct.privileges;
    let mut missing = Vec::new();
    for (name, has) in [
        ("SELECT", p.select),
        ("INSERT", p.insert),
        ("UPDATE", p.update),
    ] {
        if !has {
            missing.push(name);
        }
    }
    if !t.soft_deletes() && !p.delete {
        missing.push("DELETE");
    }
    if missing.is_empty() {
        return None;
    }
    let delete = if t.soft_deletes() {
        String::new()
    } else {
        " It also needs DELETE, because the table has hard deletes: it does not map the system \
         column \"deleted_at\"."
            .to_string()
    };
    Some(
        base(
            Code::D002,
            true,
            format!(
                "the role \"{role}\" cannot write the table \"{}\"",
                t.qualified()
            ),
            t,
        )
        .fact("role", role)
        .fact("missing", missing.join(", "))
        .explain(format!(
            "The engine needs SELECT, INSERT and UPDATE on the table.{delete} Without them, each \
             write fails."
        ))
        .fix(Fix::sql(
            "Run this SQL as the owner of the table:",
            ddl::grant(t, &missing, role),
        )),
    )
}

fn d402(t: &ResolvedTable, ct: &CatalogTable) -> Option<Finding> {
    let (what, why) = match ct.kind.as_str() {
        "p" => (
            "a partitioned table",
            "Postgres can write to it with \"INSERT ... ON CONFLICT\" only if each unique index \
             includes the partition key. The upsert key of the engine must then include the \
             partition key.",
        ),
        "v" => (
            "a view",
            "Postgres can write to a view only in some cases, and \"INSERT ... ON CONFLICT\" \
             does not work on most views.",
        ),
        "m" => (
            "a materialized view",
            "Postgres cannot write rows to a materialized view.",
        ),
        "f" => (
            "a foreign table",
            "The server of the foreign table must accept \"INSERT ... ON CONFLICT\".",
        ),
        _ => return None,
    };
    Some(
        base(
            Code::D402,
            false,
            format!("the table \"{}\" is {what}", t.qualified()),
            t,
        )
        .explain(format!(
            "{why} The check cannot tell if the writes of the engine work."
        ))
        .fix(Fix::text(
            "Map the object type to a plain table, if the writes fail.",
        )),
    )
}

fn d101(t: &ResolvedTable, c: &ResolvedColumn, unmapped: &[String]) -> Finding {
    let mut f = base(
        Code::D101,
        true,
        format!("the column \"{}\" does not exist", c.name),
        t,
    )
    .fact(
        "column",
        with_note(&c.name, &column_type_words(&c.pg_type.name(), c.nullable)),
    )
    .explain(format!(
        "The mapping writes {} to this column, but the table has no column with this name.",
        source_words(c)
    ));
    if !similar(&c.name, unmapped).is_empty() {
        f = f.explain(did_you_mean(&c.name, unmapped, "the columns of the table"));
    }
    f.fix(Fix::sql(
        "Add the column. Run this SQL:",
        ddl::add_column(t, c),
    ))
}

fn type_sql_fixes(t: &ResolvedTable, c: &ResolvedColumn) -> Vec<Fix> {
    c.kind()
        .allowed()
        .into_iter()
        .enumerate()
        .map(|(i, (ty, note))| {
            let rec = if i == 0 { " (recommended)" } else { "" };
            let text = if note.is_empty() {
                format!("Change the type to \"{ty}\"{rec}:")
            } else {
                format!("Change the type to \"{ty}\"{rec}. {note}")
            };
            Fix::sql(text, ddl::alter_type(t, &c.name, &ty))
        })
        .collect()
}

fn d102(
    t: &ResolvedTable,
    c: &ResolvedColumn,
    d: &CatalogColumn,
    m: &ResolvedMapping,
    why: &str,
) -> Finding {
    let mut f = column_facts(
        base(
            Code::D102,
            true,
            format!("the column \"{}\" cannot hold {}", c.name, source_words(c)),
            t,
        ),
        c,
        d,
        m,
    )
    .explain(why);
    if !why.contains("fails") {
        f = f.explain("Each write to this table fails, or the value changes.");
    }
    f = f.explain(
        "If Postgres cannot convert the values that the table has now, add a USING clause to the \
         SQL.",
    );
    for fix in type_sql_fixes(t, c) {
        f = f.fix(fix);
    }
    f
}

fn d103(t: &ResolvedTable, c: &ResolvedColumn, d: &CatalogColumn, m: &ResolvedMapping) -> Finding {
    let mapped = c.pg_type.name();
    column_facts(
        base(
            Code::D103,
            false,
            format!(
                "the column \"{}\" has the type \"{}\", but the mapping says \"{mapped}\"",
                c.name, d.type_name
            ),
            t,
        ),
        c,
        d,
        m,
    )
    .fact("mapping", mapped.clone())
    .explain(
        "Both types can hold the value, so the engine can write the column. But the DDL that the \
         check generates from the mapping no longer agrees with the database.",
    )
    .fix(Fix::text(format!(
        "Set the type of the column \"{}\" in the mapping to \"{}\".",
        c.name, d.type_name
    )))
    .fix(Fix::sql(
        "Change the type in the database. Run this SQL:",
        ddl::alter_type(t, &c.name, &mapped),
    ))
}

fn d104(
    t: &ResolvedTable,
    c: &ResolvedColumn,
    d: &CatalogColumn,
    m: &ResolvedMapping,
    why: &str,
) -> Finding {
    let rec = c.kind().recommended().name();
    column_facts(
        base(
            Code::D104,
            false,
            format!(
                "the type of the column \"{}\" can be too small for {}",
                c.name,
                source_words(c)
            ),
            t,
        ),
        c,
        d,
        m,
    )
    .explain(why)
    .fix(Fix::sql(
        format!("Change the type to the recommended type \"{rec}\". Run this SQL:"),
        ddl::alter_type(t, &c.name, &rec),
    ))
    .fix(Fix::text(
        "Keep the type, if you know that all the values fit.",
    ))
}

fn d105(t: &ResolvedTable, c: &ResolvedColumn, d: &CatalogColumn, m: &ResolvedMapping) -> Finding {
    let (title, why) = match &c.source {
        Source::System(s) => (
            format!(
                "the column \"{}\" is NOT NULL, but the system column \"{}\" can be null",
                c.name,
                s.name()
            ),
            format!(
                "The system column \"{}\" is null until the engine sees the delete of the object.",
                s.name()
            ),
        ),
        Source::Field(p) => (
            format!(
                "the column \"{}\" is NOT NULL, but the Stripe field can be null",
                c.name
            ),
            crate::check::null_reason(p),
        ),
    };
    let mut f = column_facts(base(Code::D105, true, title, t), c, d, m).explain(format!(
        "{why} The engine cannot write null to a NOT NULL column, so the write fails."
    ));
    if d.domain_not_null && !d.not_null {
        f = f.explain(format!(
            "The column is NOT NULL because its domain \"{}\" is NOT NULL.",
            d.type_name
        ));
        f = f.fix(Fix::text(format!(
            "Change the type of the column to a type that accepts null, for example \"{}\".",
            d.base_type.clone().unwrap_or_default()
        )));
    } else {
        f = f.fix(Fix::sql(
            "Let the column accept null. Run this SQL:",
            ddl::drop_not_null(t, &c.name),
        ));
    }
    f
}

fn d107(
    t: &ResolvedTable,
    c: &ResolvedColumn,
    d: &CatalogColumn,
    m: &ResolvedMapping,
    p: &crate::path::ResolvedPath,
) -> Finding {
    column_facts(
        base(
            Code::D107,
            false,
            format!(
                "the column \"{}\" is NOT NULL, but Stripe does not promise to send the field",
                c.name
            ),
            t,
        ),
        c,
        d,
        m,
    )
    .explain(format!(
        "{} A write of null to a NOT NULL column fails.",
        crate::check::absent_reason(p)
    ))
    .fix(Fix::sql(
        "Let the column accept null. Run this SQL:",
        ddl::drop_not_null(t, &c.name),
    ))
    .fix(Fix::text(
        "If you know that Stripe always sends this field, set \"nullable = false\" for the \
         column in the mapping. The check of the mapping then gives a warning (M303) instead.",
    ))
}

fn d106(t: &ResolvedTable, c: &ResolvedColumn, d: &CatalogColumn) -> Finding {
    let (what, sql) = if d.generated {
        ("a generated column", ddl::drop_expression(t, &c.name))
    } else {
        (
            "an identity column GENERATED ALWAYS",
            ddl::drop_identity(t, &c.name),
        )
    };
    base(
        Code::D106,
        true,
        format!("the column \"{}\" is {what}", c.name),
        t,
    )
    .fact("column", with_note(&c.name, &d.type_name))
    .explain(format!(
        "Postgres makes the value of {what}. The engine cannot write to it, so each write \
             fails."
    ))
    .fix(Fix::text(format!(
        "Remove the column \"{}\" from the mapping.",
        c.name
    )))
    .fix(Fix::sql(
        "Let the engine write the column. Run this SQL:",
        sql,
    ))
}

fn d201(t: &ResolvedTable, d: &CatalogColumn) -> Finding {
    base(
        Code::D201,
        true,
        format!(
            "the column \"{}\" is NOT NULL, but the mapping gives it no value",
            d.name
        ),
        t,
    )
    .fact("column", with_note(&d.name, &d.words()))
    .explain(format!(
        "The engine writes only the columns in the mapping. Postgres needs a value for \"{}\", \
         so each insert fails.",
        d.name
    ))
    .fix(Fix::sql(
        "Give the column a default. Run this SQL, with your value:",
        ddl::set_default(t, &d.name),
    ))
    .fix(Fix::sql(
        "Let the column accept null. Run this SQL:",
        ddl::drop_not_null(t, &d.name),
    ))
    .fix(Fix::text("Map the column in the mapping."))
}

fn d301(t: &ResolvedTable, near: &[&CatalogIndex]) -> Finding {
    let key = t.upsert_key().join(", ");
    let mut f = base(
        Code::D301,
        true,
        format!(
            "the table \"{}\" has no unique index on ({key})",
            t.qualified()
        ),
        t,
    )
    .fact("key", key.clone())
    .explain(format!(
        "The engine writes each row with \"INSERT ... ON CONFLICT ({key})\". Postgres needs a \
         unique index or a primary key on exactly these columns. Without it, each write fails."
    ));
    for i in near {
        let why = if i.partial {
            "it is a partial index (it has a WHERE clause)"
        } else if i.expression {
            "it has an expression"
        } else {
            "it is deferrable"
        };
        f = f.explain(format!(
            "The index \"{}\" does not count, because {why}.",
            i.name
        ));
    }
    f.fix(Fix::sql("Run this SQL:", ddl::create_unique_index(t)))
}

fn d302(t: &ResolvedTable, c: &ResolvedColumn, d: &CatalogColumn, m: &ResolvedMapping) -> Finding {
    column_facts(
        base(
            Code::D302,
            true,
            format!(
                "the column \"{}\" uses the Postgres enum \"{}\"",
                c.name, d.type_name
            ),
            t,
        ),
        c,
        d,
        m,
    )
    .explain(
        "Stripe can add values without a new API version. Postgres rejects a value that the enum \
         does not have, and then each write of that value fails.",
    )
    .fix(Fix::sql(
        "Change the type to text. Run this SQL:",
        ddl::alter_type_using_text(t, &c.name),
    ))
}

fn d401(
    t: &ResolvedTable,
    ct: &CatalogTable,
    mapped: &[&str],
    domain_checks: Vec<String>,
) -> Option<Finding> {
    let touches =
        |cols: &[String]| cols.is_empty() || cols.iter().any(|c| mapped.contains(&c.as_str()));
    let mut items: Vec<String> = Vec::new();
    for c in ct.checks.iter().filter(|c| touches(&c.columns)) {
        items.push(format!(
            "the CHECK constraint \"{}\" on ({})",
            c.name,
            c.columns.join(", ")
        ));
    }
    for k in ct
        .foreign_keys
        .iter()
        .filter(|k| k.columns.iter().any(|c| mapped.contains(&c.as_str())))
    {
        items.push(format!(
            "the foreign key \"{}\" on ({})",
            k.name,
            k.columns.join(", ")
        ));
    }
    for tg in &ct.triggers {
        items.push(format!("the trigger \"{tg}\""));
    }
    items.extend(domain_checks);
    if items.is_empty() {
        return None;
    }
    let list: Vec<String> = items.iter().map(|i| format!("- {i}")).collect();
    Some(
        base(
            Code::D401,
            false,
            format!(
                "the table \"{}\" has rules that the check cannot verify",
                t.qualified()
            ),
            t,
        )
        .explain(format!("The table has:\n{}", list.join("\n")))
        .explain(
            "The check cannot know if the writes of the engine satisfy these rules. If a write \
             breaks a rule, the write fails. A foreign key can also fail when the engine writes \
             the rows of two tables in an order that the key does not allow.",
        )
        .fix(Fix::text(
            "Make sure that each Stripe value satisfies these rules, or remove the rules.",
        )),
    )
}
