//! Stage 1: the mapping and the Stripe spec (design section 7).

use std::collections::HashMap;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::walk::{self, Shape};
use serde::Serialize;

use crate::finding::{Code, Finding, Fix, Report, did_you_mean, similar, with_note};
use crate::mapping::{ColumnMapping, Mapping, TableMapping};
use crate::path::{self, NullReason, ResolvedPath, Segment, WalkError};
use crate::pg_type::{self, PgType, SourceKind, Verdict};

/// The kind of account of a table: the account of the objects that it holds (design section
/// 4.6). Stage 1 parses `TableMapping::accounts` into it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Accounts {
    /// The objects of the platform account. The upsert key is (id).
    #[default]
    Platform,
    /// The objects of all the connected accounts. The upsert key is (account, id).
    Connected,
}

impl Accounts {
    /// All the kinds of account.
    pub const ALL: [Accounts; 2] = [Accounts::Platform, Accounts::Connected];

    /// The name in the mapping.
    pub fn name(self) -> &'static str {
        match self {
            Accounts::Platform => "platform",
            Accounts::Connected => "connected",
        }
    }

    /// The kind of account with this name in the mapping, or None.
    pub fn parse(name: &str) -> Option<Accounts> {
        Accounts::ALL.into_iter().find(|a| a.name() == name)
    }

    /// The kind of account, in words, for the messages.
    fn words(self) -> &'static str {
        match self {
            Accounts::Platform => "the platform account",
            Accounts::Connected => "the connected accounts",
        }
    }

    fn other(self) -> Accounts {
        match self {
            Accounts::Platform => Accounts::Connected,
            Accounts::Connected => Accounts::Platform,
        }
    }
}

/// The kind of account of a table of the mapping: platform if it is absent, None if the value is
/// not known.
fn table_accounts(table: &TableMapping) -> Option<Accounts> {
    match &table.accounts {
        None => Some(Accounts::Platform),
        Some(raw) => Accounts::parse(raw),
    }
}

/// The note of the fact of a table: "(Stripe object: customer)", with ", connected accounts" for
/// a table of the connected accounts.
pub(crate) fn object_note(object: &str, accounts: Option<Accounts>) -> String {
    match accounts {
        Some(Accounts::Connected) => format!("(Stripe object: {object}, connected accounts)"),
        _ => format!("(Stripe object: {object})"),
    }
}

/// A system column of the engine (design section 4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemColumn {
    Id,
    Account,
    Snapshot,
    FetchedAt,
    SyncedAt,
    DeletedAt,
    Seq,
    ApiVersion,
}

impl SystemColumn {
    pub const ALL: [SystemColumn; 8] = [
        SystemColumn::Id,
        SystemColumn::Account,
        SystemColumn::Snapshot,
        SystemColumn::FetchedAt,
        SystemColumn::SyncedAt,
        SystemColumn::DeletedAt,
        SystemColumn::Seq,
        SystemColumn::ApiVersion,
    ];

    /// The name in the mapping.
    pub fn name(self) -> &'static str {
        match self {
            SystemColumn::Id => "id",
            SystemColumn::Account => "account",
            SystemColumn::Snapshot => "snapshot",
            SystemColumn::FetchedAt => "fetched_at",
            SystemColumn::SyncedAt => "synced_at",
            SystemColumn::DeletedAt => "deleted_at",
            SystemColumn::Seq => "seq",
            SystemColumn::ApiVersion => "api_version",
        }
    }

    pub fn parse(name: &str) -> Option<SystemColumn> {
        SystemColumn::ALL.into_iter().find(|s| s.name() == name)
    }

    /// Whether the column must accept null. All the other system columns must be NOT NULL.
    pub fn must_accept_null(self) -> bool {
        self == SystemColumn::DeletedAt
    }

    pub(crate) fn kind(self) -> SourceKind {
        match self {
            SystemColumn::Id | SystemColumn::Account => SourceKind::SysId,
            SystemColumn::Snapshot => SourceKind::Json,
            SystemColumn::FetchedAt | SystemColumn::SyncedAt | SystemColumn::DeletedAt => {
                SourceKind::SysTime
            }
            SystemColumn::Seq => SourceKind::Seq,
            SystemColumn::ApiVersion => SourceKind::ApiVersion,
        }
    }

    /// The value, in words, for the messages and the DDL.
    pub fn describe(self) -> &'static str {
        match self {
            SystemColumn::Id => "the ID of the object",
            SystemColumn::Account => "the connected account",
            SystemColumn::Snapshot => "the full object, as JSON",
            SystemColumn::FetchedAt => "the time when the engine read the object from Stripe",
            SystemColumn::SyncedAt => "the time when the engine wrote the row",
            SystemColumn::DeletedAt => "the time when the engine saw the delete of the object",
            SystemColumn::Seq => "an ordering number",
            SystemColumn::ApiVersion => "the API version of the snapshot",
        }
    }

    /// Why a table must map this column (for M008).
    fn why_required(self) -> &'static str {
        match self {
            SystemColumn::Id => {
                "The engine finds the row of an object by its ID. Without the system column \"id\", \
                 the engine cannot write the table."
            }
            SystemColumn::Seq => {
                "The engine writes an ordering number in the system column \"seq\". It uses it so \
                 that an old state of an object never replaces a newer state."
            }
            SystemColumn::Account => {
                "The table holds the objects of the connected accounts. The key of each row \
                 includes the account, so the table must map the system column \"account\"."
            }
            _ => "The engine needs this system column.",
        }
    }
}

/// The system columns that a table of this kind of account must map. This is the only list of
/// them: if the engine stops supporting hard deletes, add SystemColumn::DeletedAt here and to the
/// text of M008.
pub(crate) fn required_system_columns(accounts: Accounts) -> Vec<SystemColumn> {
    let mut required = vec![SystemColumn::Id, SystemColumn::Seq];
    if accounts == Accounts::Connected {
        required.push(SystemColumn::Account);
    }
    required
}

/// The source of a column.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    System(SystemColumn),
    Field(ResolvedPath),
}

/// A column that passed stage 1.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedColumn {
    pub name: String,
    pub source: Source,
    pub pg_type: PgType,
    /// Whether the mapping states the type. If not, pg_type is the recommended type.
    pub type_stated: bool,
    /// Whether the column accepts null.
    pub nullable: bool,
}

impl ResolvedColumn {
    pub(crate) fn kind(&self) -> SourceKind {
        match &self.source {
            Source::System(s) => s.kind(),
            Source::Field(p) => p.source_kind(),
        }
    }

    /// Whether the source can be null. For a system column: whether it must accept null.
    /// Whether Stripe can leave out the value of a field (design section 4.4, level 2).
    pub fn source_may_be_absent(&self) -> bool {
        match &self.source {
            Source::System(_) => false,
            Source::Field(p) => p.may_be_absent(),
        }
    }

    pub fn source_can_be_null(&self) -> bool {
        match &self.source {
            Source::System(s) => s.must_accept_null(),
            Source::Field(p) => p.can_be_null(),
        }
    }

    /// The source, in words: "Stripe field customer.created, Unix time, in seconds".
    pub fn source_words(&self, object: &str) -> String {
        match &self.source {
            Source::System(s) => format!("system column {}: {}", s.name(), s.describe()),
            Source::Field(p) => format!("Stripe field {object}.{}, {}", p.text, p.describe()),
        }
    }
}

/// A table that passed stage 1.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTable {
    pub object: String,
    /// The kind of account of the objects in the table.
    pub accounts: Accounts,
    pub schema: String,
    pub name: String,
    pub columns: Vec<ResolvedColumn>,
    /// The position of the table in the mapping, from 1.
    pub(crate) position: usize,
}

impl ResolvedTable {
    /// "schema.table".
    pub fn qualified(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    fn system(&self, s: SystemColumn) -> Option<&ResolvedColumn> {
        self.columns.iter().find(|c| c.source == Source::System(s))
    }

    /// The columns of the upsert key: (account, id) on a connected table, (id) on a platform table.
    pub fn upsert_key(&self) -> Vec<&str> {
        let key: &[SystemColumn] = match self.accounts {
            Accounts::Connected => &[SystemColumn::Account, SystemColumn::Id],
            Accounts::Platform => &[SystemColumn::Id],
        };
        key.iter()
            .copied()
            .filter_map(|s| self.system(s).map(|c| c.name.as_str()))
            .collect()
    }

    /// Whether deletes are soft: the table maps deleted_at.
    pub fn soft_deletes(&self) -> bool {
        self.system(SystemColumn::DeletedAt).is_some()
    }
}

/// The tables that passed stage 1.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ResolvedMapping {
    /// None if the API version is not known.
    pub api_version: Option<ApiVersion>,
    pub tables: Vec<ResolvedTable>,
}

/// The result of stage 1.
#[derive(Debug, Clone)]
pub struct MappingCheck {
    pub report: Report,
    /// Only the tables with no error.
    pub resolved: ResolvedMapping,
}

/// Checks the mapping against the Stripe spec of its API version.
pub fn check_mapping(mapping: &Mapping) -> MappingCheck {
    let version = ApiVersion::parse(&mapping.api_version);
    let mut report = Report::default();
    match version {
        // Without a version, the check cannot look at the tables.
        None => report.findings.push(m001(&mapping.api_version)),
        Some(_) => {
            for t in &mapping.tables {
                let name = display_table_name(&t.table);
                if !report.tables.contains(&name) {
                    report.tables.push(name);
                }
            }
        }
    }
    let mut seen_tables: HashMap<String, usize> = HashMap::new();
    let mut seen_objects: HashMap<(&str, Accounts), usize> = HashMap::new();
    let mut resolved = ResolvedMapping {
        api_version: version,
        tables: Vec::new(),
    };
    for (i, table) in mapping.tables.iter().enumerate() {
        let position = i + 1;
        let mut findings = Vec::new();
        let qualified = display_table_name(&table.table);
        if let Some(first) = seen_tables.get(&qualified) {
            findings.push(m003_table(table, *first));
        } else {
            seen_tables.insert(qualified.clone(), position);
        }
        // With an unknown kind of account (M010), the check cannot know which pair to compare.
        if let Some(accounts) = table_accounts(table) {
            let key = (table.object.as_str(), accounts);
            if let Some(first) = seen_objects.get(&key) {
                findings.push(m003_object(table, *first, accounts));
            } else {
                seen_objects.insert(key, position);
            }
        }
        let result = check_table(table, version, &mut findings);
        let has_errors = findings.iter().any(|f| f.level == crate::Level::Error);
        for mut f in findings {
            f.table = Some(qualified.clone());
            f.order.0 = position;
            report.findings.push(f);
        }
        if let Some(mut t) = result
            && !has_errors
        {
            t.position = position;
            resolved.tables.push(t);
        }
    }
    report.sort();
    MappingCheck { report, resolved }
}

/// "schema.table" for a table name of the mapping; "public.table" for a name without a schema.
pub(crate) fn display_table_name(raw: &str) -> String {
    if raw.contains('.') {
        raw.to_string()
    } else {
        format!("public.{raw}")
    }
}

/// Splits "schema.table". The error says why the name is not valid.
fn split_table_name(raw: &str) -> Result<(String, String), String> {
    let parts: Vec<&str> = raw.split('.').collect();
    let (schema, name) = match parts.as_slice() {
        [name] => ("public", *name),
        [schema, name] => (*schema, *name),
        _ => {
            return Err(format!(
                "A table name has the form \"schema.table\" or \"table\". The name \"{raw}\" has \
                 more than one dot."
            ));
        }
    };
    name_problem(schema)
        .or_else(|| name_problem(name))
        .map_or(Ok((schema.into(), name.into())), Err)
}

/// Why a Postgres name is not valid, or None.
fn name_problem(name: &str) -> Option<String> {
    if name.is_empty() {
        Some("The name is empty.".to_string())
    } else if name.len() > 63 {
        Some(format!(
            "The name \"{name}\" has {} bytes. Postgres allows at most 63 bytes. It cuts a longer \
             name without an error, so the engine and the database use different names.",
            name.len()
        ))
    } else {
        None
    }
}

/// The fact of the table: "billing.customers   (Stripe object: customer)".
fn table_fact(table: &TableMapping) -> (String, String) {
    (
        "table".to_string(),
        with_note(
            &display_table_name(&table.table),
            &object_note(&table.object, table_accounts(table)),
        ),
    )
}

fn with_table(f: Finding, table: &TableMapping) -> Finding {
    let (label, value) = table_fact(table);
    f.fact(&label, value)
}

/// A line of the mapping, in TOML.
pub(crate) fn mapping_line(c: &ColumnMapping) -> String {
    let mut parts = vec![format!("column = {}", toml_string(&c.column))];
    if let Some(f) = &c.field {
        parts.push(format!("field = {}", toml_string(f)));
    }
    if let Some(s) = &c.system {
        parts.push(format!("system = {}", toml_string(s)));
    }
    if let Some(t) = &c.pg_type {
        parts.push(format!("type = {}", toml_string(t)));
    }
    if let Some(n) = c.nullable {
        parts.push(format!("nullable = {n}"));
    }
    format!("{{ {} }}", parts.join(", "))
}

fn toml_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The type of a column, as in a fact: "text NOT NULL".
pub(crate) fn column_type_words(ty: &str, nullable: bool) -> String {
    if nullable {
        ty.to_string()
    } else {
        format!("{ty} NOT NULL")
    }
}

/// A marker line under a part of a path: "^^^^^ note".
fn marker(text: &str, span: std::ops::Range<usize>, note: &str) -> String {
    let start = text[..span.start].chars().count();
    let len = text[span].chars().count().max(1);
    let carets = format!("{}{}", " ".repeat(start), "^".repeat(len));
    // The fact column starts at 11; keep the line within the width of the text form.
    if 11 + carets.chars().count() + 1 + note.chars().count() > crate::finding::WIDTH {
        format!("{carets}\n{note}")
    } else {
        format!("{carets} {note}")
    }
}

fn m001(raw: &str) -> Finding {
    let known: Vec<String> = ApiVersion::ALL
        .iter()
        .map(|v| v.as_str().to_string())
        .collect();
    let newest = ApiVersion::ALL[ApiVersion::ALL.len() - 1].as_str();
    Finding::error(
        Code::M001,
        format!("the API version \"{raw}\" is not known"),
    )
    .fact("version", raw)
    .explain(
        "The check compares the mapping with the Stripe spec of its API version. It has no \
             spec for this version, so it cannot check the tables.",
    )
    .explain(did_you_mean(raw, &known, "the supported API versions"))
    .fix(Fix::mapping(
        "Set a supported API version in the mapping:",
        format!("api_version = {}", toml_string(newest)),
    ))
}

fn m003_table(table: &TableMapping, first: usize) -> Finding {
    with_table(
        Finding::error(
            Code::M003,
            format!(
                "the table \"{}\" is in the mapping twice",
                display_table_name(&table.table)
            ),
        ),
        table,
    )
    .explain(format!(
        "Table number {first} of the mapping has the same name. Each table holds one Stripe \
         object type, and the engine cannot write two object types to one table."
    ))
    .fix(Fix::text(
        "Remove one of the two tables from the mapping, or give it a different name.",
    ))
}

fn m003_object(table: &TableMapping, first: usize, accounts: Accounts) -> Finding {
    let other = accounts.other();
    with_table(
        Finding::error(
            Code::M003,
            format!(
                "the Stripe object type \"{}\" has two tables for {}",
                table.object,
                accounts.words()
            ),
        ),
        table,
    )
    .explain(format!(
        "Table number {first} of the mapping has the same Stripe object type and the same kind \
         of account. Each object type has at most one table for the platform account and one \
         table for the connected accounts."
    ))
    .fix(Fix::text("Remove one of the two tables from the mapping."))
    .fix(Fix::mapping(
        format!(
            "If one of the tables holds the objects of {}, set this in that table, and {}:",
            other.words(),
            match other {
                Accounts::Connected => "map the system column \"account\"",
                Accounts::Platform => "remove its column for the system column \"account\"",
            }
        ),
        format!("accounts = {}", toml_string(other.name())),
    ))
}

fn m010(table: &TableMapping, raw: &str) -> Finding {
    let known: Vec<String> = Accounts::ALL.iter().map(|a| a.name().to_string()).collect();
    let close = similar(raw, &known);
    let mut f = with_table(
        Finding::error(
            Code::M010,
            format!("the kind of account \"{raw}\" is not known"),
        ),
        table,
    )
    .fact("accounts", raw)
    .explain(
        "The key \"accounts\" of a table chooses the account of the objects in the table: \
         \"platform\" (the default) or \"connected\".",
    )
    .explain(did_you_mean(raw, &known, "the kinds of account"));
    if let Some(best) = close.first() {
        f = f.fix(Fix::mapping(
            "Change the kind of account of the table in the mapping:",
            format!("accounts = {}", toml_string(best)),
        ));
    }
    f
}

fn m011(table: &TableMapping, column: &str) -> Finding {
    with_table(
        Finding::error(
            Code::M011,
            format!(
                "the platform table \"{}\" maps the system column \"account\"",
                display_table_name(&table.table)
            ),
        ),
        table,
    )
    .fact("column", column)
    .explain(if table.accounts.is_some() {
        "The key \"accounts\" of the table is \"platform\", so the table holds the objects of the \
         platform account. These objects have no connected account, so the engine has no value \
         to write to the column."
    } else {
        "The table has no key \"accounts\", so it holds the objects of the platform account. These \
         objects have no connected account, so the engine has no value to write to the column."
    })
    .fix(Fix::text(format!(
        "Remove the column \"{column}\" from the mapping."
    )))
    .fix(Fix::mapping(
        "If the table holds the objects of the connected accounts, set this in the table:",
        format!("accounts = {}", toml_string(Accounts::Connected.name())),
    ))
}

/// Checks one table. Pushes its findings; gives the resolved table if the walk could resolve
/// all of it (the caller drops it when a finding is an error).
fn check_table(
    table: &TableMapping,
    version: Option<ApiVersion>,
    findings: &mut Vec<Finding>,
) -> Option<ResolvedTable> {
    let accounts = table_accounts(table);
    if let (None, Some(raw)) = (accounts, &table.accounts) {
        findings.push(m010(table, raw));
    }
    let names = split_table_name(&table.table);
    if let Err(problem) = &names {
        findings.push(
            with_table(
                Finding::error(Code::M004, "the name of the table is not valid"),
                table,
            )
            .explain(problem.clone())
            .fix(Fix::text("Change the name of the table in the mapping.")),
        );
    }
    let shape = match version {
        Some(v) => {
            let shape = walk::object_shape(v, &table.object);
            if shape.is_none() {
                findings.push(m002(table, v));
            }
            shape
        }
        None => None,
    };
    let mut columns = Vec::new();
    let mut seen_columns: HashMap<&str, usize> = HashMap::new();
    let mut seen_systems: HashMap<SystemColumn, &str> = HashMap::new();
    let mut complete = shape.is_some();
    let mut source_unknown = false;
    for (ci, column) in table.columns.iter().enumerate() {
        let mut col_findings = Vec::new();
        if let Some(problem) = name_problem(&column.column) {
            col_findings.push(
                with_table(
                    Finding::error(Code::M004, "the name of the column is not valid"),
                    table,
                )
                .fact("column", &column.column)
                .explain(problem)
                .fix(Fix::text("Change the name of the column in the mapping.")),
            );
        }
        if seen_columns.contains_key(column.column.as_str()) {
            col_findings.push(
                with_table(
                    Finding::error(
                        Code::M005,
                        format!("the column \"{}\" is in the table twice", column.column),
                    ),
                    table,
                )
                .fact("column", &column.column)
                .explain("Each column of a table gets its value from one source.")
                .fix(Fix::text(
                    "Remove one of the two columns from the mapping, or give it a different name.",
                )),
            );
        } else {
            seen_columns.insert(&column.column, ci);
        }
        let resolved = check_column(table, column, shape.as_ref(), version, &mut col_findings);
        // Record the system column when its name is known, also if the column has another
        // problem (a bad type, for example), so that M008 and M009 stay correct.
        match (
            &column.field,
            column.system.as_deref().map(SystemColumn::parse),
        ) {
            (None, Some(Some(s))) => {
                if let Some(first) = seen_systems.get(&s) {
                    col_findings.push(m009(table, column, s, first));
                } else {
                    seen_systems.insert(s, &column.column);
                }
            }
            (Some(_), None) => {}
            // An unknown system column, or no single source: this column can be the system
            // column that seems to be missing, so M008 is not reliable.
            _ => source_unknown = true,
        }
        match resolved {
            Some(c) => columns.push(c),
            None => complete = false,
        }
        for mut f in col_findings {
            f.column = Some(column.column.clone());
            f.order.1 = ci + 1;
            findings.push(f);
        }
    }
    // With an unknown kind of account (M010), the check cannot know if "account" is required.
    if let Some(a) = accounts {
        for s in required_system_columns(a) {
            if !source_unknown && !seen_systems.contains_key(&s) {
                findings.push(m008(table, s));
            }
        }
    }
    if let (Some(Accounts::Platform), Some(column)) =
        (accounts, seen_systems.get(&SystemColumn::Account))
    {
        let ci = table
            .columns
            .iter()
            .position(|c| c.column == *column)
            .unwrap_or(0);
        let mut f = m011(table, column);
        f.column = Some(column.to_string());
        f.order.1 = ci + 1;
        findings.push(f);
    }
    if let (Some(v), Some(column)) = (version, seen_systems.get(&SystemColumn::DeletedAt))
        && shape.is_some()
        && walk::deleted_shape(v, &table.object).is_none()
    {
        let ci = table
            .columns
            .iter()
            .position(|c| c.column == *column)
            .unwrap_or(0);
        let mut f = m401(table, column, v);
        f.column = Some(column.to_string());
        f.order.1 = ci + 1;
        findings.push(f);
    }
    let (schema, name) = names.ok()?;
    let accounts = accounts?;
    complete.then(|| ResolvedTable {
        object: table.object.clone(),
        accounts,
        schema,
        name,
        columns,
        position: 0,
    })
}

fn m002(table: &TableMapping, v: ApiVersion) -> Finding {
    let known = walk::object_types(v);
    let close = similar(&table.object, &known);
    let mut f = with_table(
        Finding::error(
            Code::M002,
            format!("the Stripe object type \"{}\" is not known", table.object),
        ),
        table,
    )
    .explain(format!(
        "API version {} has no object type \"{}\". The object type is the value of the field \
         \"object\" of the Stripe object, for example \"customer\" or \"checkout.session\".",
        v.as_str(),
        table.object
    ))
    .explain(did_you_mean(
        &table.object,
        &known,
        "the object types of this version",
    ));
    if let Some(best) = close.first() {
        f = f.fix(Fix::mapping(
            "Change the object type of the table in the mapping:",
            format!("object = {}", toml_string(best)),
        ));
    }
    f
}

fn m008(table: &TableMapping, s: SystemColumn) -> Finding {
    with_table(
        Finding::error(
            Code::M008,
            format!(
                "the table \"{}\" does not map the system column \"{}\"",
                display_table_name(&table.table),
                s.name()
            ),
        ),
        table,
    )
    .explain(s.why_required())
    .fix(Fix::mapping(
        "Add this column to the table in the mapping:",
        mapping_line(&ColumnMapping {
            column: s.name().to_string(),
            system: Some(s.name().to_string()),
            ..ColumnMapping::default()
        }),
    ))
}

fn m009(table: &TableMapping, column: &ColumnMapping, s: SystemColumn, first: &str) -> Finding {
    with_table(
        Finding::error(
            Code::M009,
            format!("the system column \"{}\" is mapped twice", s.name()),
        ),
        table,
    )
    .fact("column", &column.column)
    .explain(format!(
        "The columns \"{first}\" and \"{}\" both get the system column \"{}\". A table can map \
         each system column once.",
        column.column,
        s.name()
    ))
    .fix(Fix::text(format!(
        "Remove the column \"{}\" from the mapping.",
        column.column
    )))
}

fn m401(table: &TableMapping, column: &str, v: ApiVersion) -> Finding {
    with_table(
        Finding::warning(
            Code::M401,
            format!(
                "Stripe never deletes objects of the type \"{}\"",
                table.object
            ),
        ),
        table,
    )
    .fact("column", column)
    .explain(format!(
        "API version {} has no deleted form of \"{}\", so the engine never sees a delete. The \
         column \"{column}\" is always null.",
        v.as_str(),
        table.object
    ))
    .fix(Fix::text(format!(
        "Remove the column \"{column}\" from the mapping. Nothing else changes, because the engine \
         never sees a delete of these objects."
    )))
}

/// Checks one column. Gives the resolved column if its source and type are known.
fn check_column(
    table: &TableMapping,
    column: &ColumnMapping,
    shape: Option<&Shape>,
    version: Option<ApiVersion>,
    findings: &mut Vec<Finding>,
) -> Option<ResolvedColumn> {
    let source = match (&column.field, &column.system) {
        (Some(_), Some(_)) => {
            findings.push(m006_both(table, column));
            return None;
        }
        (None, None) => {
            findings.push(m006_neither(table, column));
            return None;
        }
        (None, Some(name)) => match SystemColumn::parse(name) {
            Some(s) => Source::System(s),
            None => {
                findings.push(m007(table, column, name));
                return None;
            }
        },
        (Some(text), None) => {
            let parsed = match path::parse(text) {
                Ok(p) => p,
                Err(e) => {
                    findings.push(m105(table, column, text, e.at, &e.message));
                    return None;
                }
            };
            let (shape, v) = (shape?, version?);
            match path::walk(text, shape, parsed.clone()) {
                Ok(p) => Source::Field(p),
                Err(e) => {
                    findings.push(walk_finding(table, column, text, &parsed, &e, v));
                    return None;
                }
            }
        }
    };
    let kind = match &source {
        Source::System(s) => s.kind(),
        Source::Field(p) => p.source_kind(),
    };
    let (pg_type, type_stated) = match &column.pg_type {
        Some(raw) => match pg_type::parse(raw) {
            Ok(t) => (t, true),
            Err(e) => {
                findings.push(m106(table, column, raw, &e, &kind));
                return None;
            }
        },
        None => (kind.recommended(), false),
    };
    let source_null = match &source {
        Source::System(s) => s.must_accept_null(),
        // Level 1 (can be null) and level 2 (Stripe can leave it out) both accept null by default.
        Source::Field(p) => p.can_be_null() || p.may_be_absent(),
    };
    let nullable = column.nullable.unwrap_or(source_null);
    let resolved = ResolvedColumn {
        name: column.column.clone(),
        source,
        pg_type,
        type_stated,
        nullable,
    };
    if type_stated {
        match pg_type::judge(&kind, &resolved.pg_type) {
            Verdict::Ok | Verdict::Unknown => {}
            Verdict::Warning(why) => findings.push(m202(table, column, &resolved, version, &why)),
            Verdict::Error(why) => findings.push(m201(table, column, &resolved, version, &why)),
        }
    }
    match (&resolved.source, column.nullable) {
        (Source::System(s), Some(n)) if n != s.must_accept_null() => {
            findings.push(m302(table, column, *s));
        }
        (Source::Field(p), Some(false)) if p.can_be_null() => {
            findings.push(m301(table, column, &resolved, p, version));
        }
        (Source::Field(p), Some(false)) if p.may_be_absent() => {
            findings.push(m303(table, column, &resolved, p, version));
        }
        _ => {}
    }
    Some(resolved)
}

/// The column fact: "created_at   integer NOT NULL".
fn column_fact(column: &ColumnMapping, resolved: Option<&ResolvedColumn>) -> String {
    match resolved {
        Some(r) => with_note(
            &column.column,
            &column_type_words(&r.pg_type.name(), r.nullable),
        ),
        None => column.column.clone(),
    }
}

/// The source fact: ("field", ...) or ("system", ...).
pub(crate) fn source_fact(
    resolved: &ResolvedColumn,
    version: Option<ApiVersion>,
) -> (String, String) {
    match &resolved.source {
        Source::System(s) => ("system".into(), with_note(s.name(), s.describe())),
        Source::Field(p) => ("field".into(), field_value(&p.text, &p.describe(), version)),
    }
}

fn field_value(text: &str, describe: &str, version: Option<ApiVersion>) -> String {
    let v = version
        .map(|v| format!(" (API version {})", v.as_str()))
        .unwrap_or_default();
    with_note(text, &format!("{describe}{v}"))
}

pub(crate) fn source_words(resolved: &ResolvedColumn) -> String {
    match &resolved.source {
        Source::System(s) => format!("the system column \"{}\"", s.name()),
        Source::Field(p) => format!("the Stripe field \"{}\"", p.text),
    }
}

fn m006_both(table: &TableMapping, column: &ColumnMapping) -> Finding {
    let field = ColumnMapping {
        system: None,
        ..column.clone()
    };
    let system = ColumnMapping {
        field: None,
        ..column.clone()
    };
    with_table(
        Finding::error(
            Code::M006,
            format!(
                "the column \"{}\" has both \"field\" and \"system\"",
                column.column
            ),
        ),
        table,
    )
    .fact("column", &column.column)
    .explain(
        "Each column gets its value from one source: a Stripe field (\"field\") or a system \
         column (\"system\").",
    )
    .fix(Fix::mapping("Keep the Stripe field:", mapping_line(&field)))
    .fix(Fix::mapping(
        "Keep the system column:",
        mapping_line(&system),
    ))
}

fn m006_neither(table: &TableMapping, column: &ColumnMapping) -> Finding {
    let field = ColumnMapping {
        field: Some("<field path>".into()),
        ..column.clone()
    };
    let system = ColumnMapping {
        system: Some("<system column>".into()),
        ..column.clone()
    };
    with_table(
        Finding::error(
            Code::M006,
            format!("the column \"{}\" has no source", column.column),
        ),
        table,
    )
    .fact("column", &column.column)
    .explain(
        "Each column gets its value from one source: a Stripe field (\"field\") or a system \
         column (\"system\").",
    )
    .fix(Fix::mapping(
        "Give the column a Stripe field:",
        mapping_line(&field),
    ))
    .fix(Fix::mapping(
        "Give the column a system column:",
        mapping_line(&system),
    ))
}

fn m007(table: &TableMapping, column: &ColumnMapping, name: &str) -> Finding {
    let known: Vec<String> = SystemColumn::ALL
        .iter()
        .map(|s| s.name().to_string())
        .collect();
    let close = similar(name, &known);
    let mut f = with_table(
        Finding::error(
            Code::M007,
            format!("the system column \"{name}\" is not known"),
        ),
        table,
    )
    .fact("column", &column.column)
    .fact("system", name)
    .explain(did_you_mean(name, &known, "the system columns"));
    if let Some(best) = close.first() {
        let fixed = ColumnMapping {
            system: Some(best.to_string()),
            ..column.clone()
        };
        f = f.fix(Fix::mapping(
            format!(
                "Change the system column of the column \"{}\" in the mapping:",
                column.column
            ),
            mapping_line(&fixed),
        ));
    }
    f
}

fn m105(
    table: &TableMapping,
    column: &ColumnMapping,
    text: &str,
    at: usize,
    message: &str,
) -> Finding {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    // The marker covers the character at the position (none at the end of the text).
    let end = at + text[at..].chars().next().map_or(0, char::len_utf8);
    with_table(
        Finding::error(
            Code::M105,
            format!("the field path \"{text}\" is not valid"),
        ),
        table,
    )
    .fact("column", &column.column)
    .fact("field", text)
    .fact("", marker(text, at..end, "here"))
    .explain(message)
    .explain(
        "A path has field names separated by dots, and map keys in brackets and double quotes. \
         For example: invoice_settings.default_payment_method, metadata[\"order_id\"].",
    )
    .fix(Fix::text(format!(
        "Correct the field path of the column \"{}\" in the mapping.",
        column.column
    )))
}

/// The finding for a path that the walk could not resolve (M101 to M105).
fn walk_finding(
    table: &TableMapping,
    column: &ColumnMapping,
    text: &str,
    parsed: &[(Segment, std::ops::Range<usize>)],
    e: &WalkError,
    v: ApiVersion,
) -> Finding {
    let at = e.at();
    let span = parsed[at].1.clone();
    let seg_name = match &parsed[at].0 {
        Segment::Field(f) | Segment::Key(f) => f.clone(),
    };
    let prev = at.checked_sub(1).map(|p| match &parsed[p].0 {
        Segment::Field(f) => f.clone(),
        Segment::Key(k) => format!("[\"{k}\"]"),
    });
    // The path up to the segment before the error: "invoice_settings".
    let prefix = at
        .checked_sub(1)
        .map(|p| &text[..parsed[p].1.end])
        .unwrap_or("");
    let with_field = |field: &str| ColumnMapping {
        field: Some(field.to_string()),
        ..column.clone()
    };
    let version = format!("(API version {})", v.as_str());
    let base = |code: Code, title: String, note: String| {
        with_table(Finding::error(code, title), table)
            .fact("column", &column.column)
            .fact("field", text)
            .fact("", marker(text, span.clone(), &note))
    };
    match e {
        WalkError::NotAField { known, parent, .. } => {
            let title = match &prev {
                None => format!("the Stripe object \"{parent}\" has no field \"{seg_name}\""),
                Some(p) => format!("the field \"{p}\" has no field \"{seg_name}\""),
            };
            let mut f = base(
                Code::M101,
                title,
                format!("not found in \"{parent}\" {version}"),
            )
            .explain(did_you_mean(
                &seg_name,
                known,
                &format!("the fields of \"{parent}\""),
            ));
            if let Some(best) = similar(&seg_name, known).first() {
                let fixed = format!("{}{best}{}", &text[..span.start], &text[span.end..]);
                f = f.fix(Fix::mapping(
                    format!(
                        "Change the source of the column \"{}\" in the mapping:",
                        column.column
                    ),
                    mapping_line(&with_field(&fixed)),
                ));
            }
            f
        }
        WalkError::IntoArray { .. } => {
            let p = prev.unwrap_or_default();
            base(
                Code::M102,
                format!("the field path \"{text}\" goes into the array \"{p}\""),
                format!("\"{p}\" is an array {version}"),
            )
            .explain(
                "A path cannot go into an array or a list: there is no syntax for an item. A \
                 column can hold the whole array as JSON. The engine fetches all the items of a \
                 list before it writes the row.",
            )
            .fix(Fix::mapping(
                "Map the whole array to a JSON column:",
                mapping_line(&ColumnMapping {
                    pg_type: Some("jsonb".into()),
                    nullable: None,
                    ..with_field(prefix)
                }),
            ))
        }
        WalkError::ThroughReference { targets, .. } => {
            let p = prev.unwrap_or_default();
            base(
                Code::M103,
                format!("the field path \"{text}\" goes through the reference \"{p}\""),
                format!("\"{p}\" is a reference {version}"),
            )
            .explain(format!(
                "\"{p}\" is a reference to {}. The engine does not expand references, so a path \
                 cannot go into the referenced object. The reference itself gives the ID.",
                path::targets_words(targets)
            ))
            .fix(Fix::mapping(
                "Map the reference. The column gets the ID:",
                mapping_line(&with_field(prefix)),
            ))
        }
        WalkError::NotAnObject { kind, .. } => {
            let p = prev.unwrap_or_default();
            base(
                Code::M104,
                format!("the field \"{p}\" has no fields"),
                format!("\"{p}\" is not an object {version}"),
            )
            .explain(format!(
                "\"{p}\" is a value of the kind: {kind}. Only an object has fields."
            ))
            .fix(Fix::mapping(
                "Map the field itself:",
                mapping_line(&with_field(prefix)),
            ))
        }
        WalkError::MapNeedsKey { .. } => {
            let p = prev.unwrap_or_default();
            let fixed = format!("{prefix}[\"{seg_name}\"]{}", &text[span.end..]);
            base(
                Code::M105,
                format!("the field path \"{text}\" is not valid"),
                format!("\"{p}\" is a map {version}"),
            )
            .explain(format!(
                "\"{p}\" is a map. Write a key of a map in brackets and double quotes."
            ))
            .fix(Fix::mapping(
                format!(
                    "Change the source of the column \"{}\" in the mapping:",
                    column.column
                ),
                mapping_line(&with_field(&fixed)),
            ))
        }
        WalkError::KeyOnObject { .. } => {
            let p = prev.unwrap_or_default();
            let fixed = format!("{prefix}.{seg_name}{}", &text[span.end..]);
            base(
                Code::M105,
                format!("the field path \"{text}\" is not valid"),
                format!("\"{p}\" is an object {version}"),
            )
            .explain(format!(
                "\"{p}\" is an object, not a map. Use a dot for a field."
            ))
            .fix(Fix::mapping(
                format!(
                    "Change the source of the column \"{}\" in the mapping:",
                    column.column
                ),
                mapping_line(&with_field(&fixed)),
            ))
        }
    }
}

fn m106(
    table: &TableMapping,
    column: &ColumnMapping,
    raw: &str,
    why: &str,
    kind: &SourceKind,
) -> Finding {
    let fixed = ColumnMapping {
        pg_type: Some(kind.recommended().name()),
        ..column.clone()
    };
    with_table(
        Finding::error(
            Code::M106,
            format!(
                "the type \"{raw}\" of the column \"{}\" is not valid",
                column.column
            ),
        ),
        table,
    )
    .fact("column", with_note(&column.column, raw))
    .explain(why)
    .explain(
        "Write a Postgres type, for example \"text\", \"bigint\", \"timestamptz\" or \
         \"varchar(255)\".",
    )
    .fix(Fix::mapping(
        format!(
            "Use the recommended type \"{}\":",
            kind.recommended().name()
        ),
        mapping_line(&fixed),
    ))
}

fn type_fixes(column: &ColumnMapping, kind: &SourceKind) -> Vec<Fix> {
    kind.allowed()
        .into_iter()
        .enumerate()
        .map(|(i, (ty, note))| {
            let rec = if i == 0 { " (recommended)" } else { "" };
            let text = if note.is_empty() {
                format!("Use the type \"{ty}\"{rec}:")
            } else {
                format!("Use the type \"{ty}\"{rec}. {note}")
            };
            Fix::mapping(
                text,
                mapping_line(&ColumnMapping {
                    pg_type: Some(ty),
                    ..column.clone()
                }),
            )
        })
        .collect()
}

fn m201(
    table: &TableMapping,
    column: &ColumnMapping,
    resolved: &ResolvedColumn,
    version: Option<ApiVersion>,
    why: &str,
) -> Finding {
    let (label, value) = source_fact(resolved, version);
    let mut f = with_table(
        Finding::error(
            Code::M201,
            format!(
                "the column \"{}\" cannot hold {}",
                column.column,
                source_words(resolved)
            ),
        ),
        table,
    )
    .fact("column", column_fact(column, Some(resolved)))
    .fact(&label, value)
    .explain(why);
    if !why.contains("fails") {
        f = f.explain("Each write to this table fails, or the value changes.");
    }
    for fix in type_fixes(column, &resolved.kind()) {
        f = f.fix(fix);
    }
    f
}

fn m202(
    table: &TableMapping,
    column: &ColumnMapping,
    resolved: &ResolvedColumn,
    version: Option<ApiVersion>,
    why: &str,
) -> Finding {
    let (label, value) = source_fact(resolved, version);
    let kind = resolved.kind();
    let rec = kind.recommended().name();
    with_table(
        Finding::warning(
            Code::M202,
            format!(
                "the type of the column \"{}\" can be too small for {}",
                column.column,
                source_words(resolved)
            ),
        ),
        table,
    )
    .fact("column", column_fact(column, Some(resolved)))
    .fact(&label, value)
    .explain(why)
    .fix(Fix::mapping(
        format!("Use the recommended type \"{rec}\":"),
        mapping_line(&ColumnMapping {
            pg_type: Some(rec.clone()),
            ..column.clone()
        }),
    ))
    .fix(Fix::text(
        "Keep the type, if you know that all the values fit.",
    ))
}

/// Why the value of a path can be null, in words (for M301 and D105).
pub(crate) fn null_reason(p: &ResolvedPath) -> String {
    let null_at = p.null_at.as_ref().expect("the path can be null");
    let seg = match &p.segments[null_at.segment] {
        Segment::Field(f) | Segment::Key(f) => f.clone(),
    };
    let prev = null_at
        .segment
        .checked_sub(1)
        .map(|i| match &p.segments[i] {
            Segment::Field(f) | Segment::Key(f) => f.clone(),
        });
    match null_at.reason {
        NullReason::Nullable => {
            let sentence = first_sentence(&null_at.description);
            if sentence.is_empty() {
                format!("The Stripe API reference marks \"{seg}\" as nullable.")
            } else {
                format!(
                    "The Stripe API reference marks \"{seg}\" as nullable. It describes the field \
                     so: \"{sentence}\""
                )
            }
        }
        NullReason::NotRequired => format!(
            "Stripe leaves out \"{seg}\" in some cases: the Stripe API reference does not mark it \
             as always present."
        ),
        NullReason::MapKey => format!(
            "A map can have no value for the key \"{seg}\" in \"{}\".",
            prev.clone().unwrap_or_default()
        ),
        NullReason::SomeShapes => format!(
            "\"{}\" can be one of several shapes, and only some of them have \"{seg}\".",
            prev.clone().unwrap_or_default()
        ),
    }
}

/// The first sentence of a description of the spec, without Markdown links.
fn first_sentence(description: &str) -> String {
    let mut text = String::new();
    let mut rest = description;
    // [text](url) -> text
    while let Some(open) = rest.find('[') {
        let Some(mid) = rest[open..].find("](") else {
            break;
        };
        let Some(close) = rest[open + mid..].find(')') else {
            break;
        };
        text.push_str(&rest[..open]);
        text.push_str(&rest[open + 1..open + mid]);
        rest = &rest[open + mid + close + 1..];
    }
    text.push_str(rest);
    let text = text.replace('@', "");
    let line = text.lines().next().unwrap_or("").trim();
    let end = line.find(". ").map(|i| i + 1).unwrap_or(line.len());
    line[..end].to_string()
}

fn m301(
    table: &TableMapping,
    column: &ColumnMapping,
    resolved: &ResolvedColumn,
    p: &ResolvedPath,
    version: Option<ApiVersion>,
) -> Finding {
    let null_at = p.null_at.as_ref().expect("the path can be null");
    let v = version
        .map(|v| format!(" (API version {})", v.as_str()))
        .unwrap_or_default();
    let why = null_reason(p);
    let accept = ColumnMapping {
        nullable: Some(true),
        ..column.clone()
    };
    with_table(
        Finding::error(
            Code::M301,
            format!(
                "the column \"{}\" is NOT NULL, but the Stripe field can be null",
                column.column
            ),
        ),
        table,
    )
    .fact("column", column_fact(column, Some(resolved)))
    .fact("field", &p.text)
    .fact(
        "",
        marker(
            &p.text,
            p.spans[null_at.segment].clone(),
            &format!("can be null{v}"),
        ),
    )
    .explain(format!(
        "{why} The engine cannot write null to a NOT NULL column, so the write fails."
    ))
    .fix(Fix::mapping(
        "Let the column accept null. Set \"nullable = true\" in the mapping, or remove \
         \"nullable\" and the check chooses it:",
        mapping_line(&accept),
    ))
    .fix(Fix::text("Map a field that always has a value."))
}

/// Why Stripe can leave out the value of a path, in words (for M303 and D107).
pub(crate) fn absent_reason(p: &ResolvedPath) -> String {
    let absent_at = p.absent_at.as_ref().expect("the path can be absent");
    let seg = match &p.segments[absent_at.segment] {
        Segment::Field(f) | Segment::Key(f) => f.clone(),
    };
    format!(
        "The Stripe API reference does not mark \"{seg}\" as always present. Stripe sends most \
         of these fields, but it leaves out some of them, for example fields that it sends only \
         when you expand them. If Stripe leaves out the value, the engine writes null."
    )
}

fn m303(
    table: &TableMapping,
    column: &ColumnMapping,
    resolved: &ResolvedColumn,
    p: &ResolvedPath,
    version: Option<ApiVersion>,
) -> Finding {
    let absent_at = p.absent_at.as_ref().expect("the path can be absent");
    let v = version
        .map(|v| format!(" (API version {})", v.as_str()))
        .unwrap_or_default();
    let accept = ColumnMapping {
        nullable: None,
        ..column.clone()
    };
    with_table(
        Finding::warning(
            Code::M303,
            format!(
                "the column \"{}\" is NOT NULL, but Stripe does not promise to send the field",
                column.column
            ),
        ),
        table,
    )
    .fact("column", column_fact(column, Some(resolved)))
    .fact("field", &p.text)
    .fact(
        "",
        marker(
            &p.text,
            p.spans[absent_at.segment].clone(),
            &format!("not always present{v}"),
        ),
    )
    .explain(format!(
        "{} A write of null to a NOT NULL column fails.",
        absent_reason(p)
    ))
    .fix(Fix::mapping(
        "Let the column accept null. Remove \"nullable\" from the column in the mapping:",
        mapping_line(&accept),
    ))
    .fix(Fix::text(
        "Keep NOT NULL, if you know that Stripe always sends this field.",
    ))
}

fn m302(table: &TableMapping, column: &ColumnMapping, s: SystemColumn) -> Finding {
    let fixed = ColumnMapping {
        nullable: None,
        ..column.clone()
    };
    let f = if s.must_accept_null() {
        Finding::error(
            Code::M302,
            format!(
                "the column \"{}\" must accept null, but the mapping makes it NOT NULL",
                column.column
            ),
        )
        .explain(format!(
            "The system column \"{}\" is null until the engine sees the delete of the object. \
             With NOT NULL, each write of an object that is not deleted fails.",
            s.name()
        ))
    } else {
        Finding::error(
            Code::M302,
            format!(
                "the column \"{}\" must be NOT NULL, but the mapping lets it accept null",
                column.column
            ),
        )
        .explain(format!(
            "The engine always writes a value to the system column \"{}\" ({}). The column must \
             be NOT NULL.",
            s.name(),
            s.describe()
        ))
    };
    with_table(f, table)
        .fact("column", &column.column)
        .fact("system", s.name())
        .fix(Fix::mapping(
            "Remove \"nullable\" from the column in the mapping:",
            mapping_line(&fixed),
        ))
}
