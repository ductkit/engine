# Sync mapping: design

Date: 2026-12-11. Status: draft 1, not yet approved.

The sync engine copies Stripe objects into the customer's Postgres database. The **mapping** tells the engine where each value goes: which table holds each Stripe object type, and which column holds each field. This document describes the mapping, the two checks on it, the error messages of those checks, and the DDL generator.

Every decision here is marked as one of:

- **[D]** decided by Violet in the design conversation;
- **[C]** a call made while writing, to be reviewed with this document.
## 1. Purpose

The user writes the mapping, for example: "put the JSON snapshot of the customer in the column `data` (`jsonb`), and put `customer` in the column `cus_id` (`varchar(255)`)". Two things can go wrong before the first row is written:

1. The mapping does not agree with Stripe. For example, a field does not exist, a Unix time goes into a `text` column, or a field that can be null goes into a `NOT NULL` column.
2. The database does not agree with the mapping. For example, a column is missing, a type is different, or there is no unique index for the upsert.

The new crate finds both kinds of problems. It explains each problem in a message that contains all the information to fix it. The crate only parses and checks the mapping, and generates DDL. It does not decide what the engine syncs: the user chooses the tables in the mapping (section 4.6), and the caller reads the report and decides what to do. **[D]** Later, the crate can also generate the queries that the engine uses to write rows.

## 2. Requirements

1. The mapping puts each Stripe object type into at most two tables (section 4.6). One table is for the objects of the platform account. The other is for the objects of the connected accounts. Each table holds one object type, and each column gets one source: a Stripe field or a system column. **[D]**
2. The engine has system columns, for example `fetched_at`, `deleted_at` and the JSON snapshot of the object. **[D]**
3. `deleted_at` is optional. If the table has it, deletes are soft: the engine sets `deleted_at` and keeps the row. If the table does not have it, deletes are hard: the engine removes the row. **[D]**
4. The engine does not map arrays to child tables. Before it writes an object, the engine fetches all the items of each list in it (for example the lines of an invoice or the items of a subscription). Each list in the snapshot is then complete. **[D]**
5. The mapping has no transforms. **[D]**
6. The crate checks the mapping against the Stripe spec of the API version in use. **[D]**
7. The crate checks the database schema against the mapping. **[D]**
8. Some columns must be `NOT NULL`, some must accept null, and for some the user chooses. **[D]**
9. The crate can generate DDL for the mapping. The engine never runs DDL. **[D]**
10. The code is in a new crate, `ductkit-sync-mapping` (`crates/sync-mapping`), which does no I/O. **[D]**
11. Each error message is friendly, easy to read, and contains all the information to fix the problem. The messages of both checks have the same form. **[D]**

**Not in this design**

- Transforms, for example "divide `amount` by 100".
- Child tables for arrays.
- Running DDL, and migrations.
- More than one Stripe object type in one table.
- One table for the objects of both the platform and the connected accounts. A user who wants one table can make a view with `UNION ALL`. **[D]**
- A choice of which connected accounts to sync. That is a filter in the config of the engine, not in the mapping. **[D]**
- Columns with a constant value (for example a tenant ID).
- Expanding references: a reference field gives the ID only (section 4.3).
- How the engine reads Stripe and orders writes. That belongs to the design of the sync engine, which is not written yet.

## 3. Architecture

```
     mapping (from the host, through ConfigProvider)
        │
        ▼
 ┌──────────────────┐   stage 1: mapping ↔ Stripe spec     (no database)
 │ check_mapping    │──────────────────────────────────────► Report
 └──────────────────┘
        │ ResolvedMapping (the tables that passed)
        ├──────────────► ddl()                                ► SQL text
        ▼
 ┌──────────────────┐   stage 2: database ↔ mapping
 │ check_database   │◄── Catalog ◄── CATALOG_QUERY, run by the engine
 └──────────────────┘──────────────────────────────────────► Report
        │
        ▼
     the caller reads both reports and decides what to do
```

The crate has no I/O **[D]**. It gives the SQL text of the catalog query (`CATALOG_QUERY`) and parses its result. The engine runs the query through the relay pool. So the tests of both checks need no Docker.

The crate depends on `ductkit-stripe-schema` for the specs, and on `serde` and `serde_json`. It does not depend on `ductkit-engine`. Later, the engine depends on it. **[C]**

## 4. The mapping

### 4.1 Types **[C]**

```rust
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Mapping {
    /// The Stripe API version, for example "2026-11-18.endive".
    pub api_version: String,
    pub tables: Vec<TableMapping>,
}

pub struct TableMapping {
    /// The Stripe object type, as in the field `object`: "customer", "checkout.session".
    pub object: String,
    /// "schema.table", or "table" for the schema `public`.
    pub table: String,
    /// "platform" or "connected": the account of the objects in the table (section 4.6).
    /// If it is absent, the table holds the objects of the platform account.
    pub accounts: Option<String>,
    pub columns: Vec<ColumnMapping>,
}

pub struct ColumnMapping {
    pub column: String,
    /// Exactly one of `field` and `system`.
    pub field: Option<String>,
    pub system: Option<String>,
    /// The Postgres type, for example "timestamptz" or "varchar(255)".
    /// If it is absent, the check uses the recommended type of the source.
    #[serde(rename = "type")]
    pub pg_type: Option<String>,
    /// If it is absent, the column accepts null when the source can be null,
    /// and is NOT NULL when the source always has a value.
    pub nullable: Option<bool>,
}
```

The mapping keeps the raw strings that the user wrote. Stage 1 parses them, so a bad value (an unknown version, an unknown system column, both `field` and `system`, an unknown value of `accounts`) becomes a finding with a friendly message, not a serde error. The host reads the mapping from TOML or JSON; the crate does not read files.

Example in TOML:

```toml
api_version = "2026-11-18.endive"

[[tables]]
object = "customer"
table  = "billing.customers"
columns = [
  { column = "id",         system = "id" },
  { column = "data",       system = "snapshot" },
  { column = "fetched_at", system = "fetched_at" },
  { column = "deleted_at", system = "deleted_at" },
  { column = "cus_seq",    system = "seq" },
  { column = "created_at", field = "created" },
  { column = "email",      field = "email",      type = "varchar(255)" },
  { column = "order_id",   field = "metadata[\"order_id\"]" },
  { column = "default_pm", field = "invoice_settings.default_payment_method" },
]

[[tables]]
object   = "customer"
table    = "billing.connect_customers"
accounts = "connected"
columns = [
  { column = "account",    system = "account" },
  { column = "id",         system = "id" },
  { column = "data",       system = "snapshot" },
  { column = "cus_seq",    system = "seq" },
]
```

### 4.2 System columns

| `system`    | Required                  | Nullability           | Allowed types (recommended first)        | Value |
|-------------|---------------------------|-----------------------|------------------------------------------|-------|
| `id`        | yes                       | must be NOT NULL      | `text`, `varchar(n ≥ 255)`               | The ID of the object. |
| `account`   | yes on a `connected` table; not allowed on a `platform` table (section 4.6) | must be NOT NULL | `text`, `varchar(n ≥ 255)` | The connected account (`acct_…`). |
| `snapshot`  | no                        | must be NOT NULL      | `jsonb`, `json`                          | The full object, with all lists complete. |
| `fetched_at`| no **[D]**                | must be NOT NULL      | `timestamptz`; `timestamp` gives a warning | The time when the engine read the object from Stripe. |
| `synced_at` | no                        | must be NOT NULL      | as `fetched_at`                          | The time when the engine wrote the row. |
| `deleted_at`| no **[D]**                | must accept null      | as `fetched_at`                          | Null until the engine sees the delete of the object (section 5). |
| `seq`       | yes **[D]**               | must be NOT NULL      | `bigint`, `numeric` (scale 0, precision ≥ 19 or none) **[D]** | An opaque ordering number. The mapping does not know what it means; it only checks the column. |
| `api_version` | no                      | must be NOT NULL      | `text`, `varchar(n ≥ 32)`                | The API version of the snapshot. |

The **upsert key** is (`account`, `id`) on a `connected` table, and (`id`) on a `platform` table. The database must have a unique index or primary key on exactly these columns (finding D301).

### 4.3 Field paths **[C]**

A field path names a value in the object:

- `email`: a field of the object.
- `invoice_settings.default_payment_method`: a field of a nested object.
- `metadata["order_id"]`: the value of a key of a map. The key is in double quotes, so it can contain dots.

These rules apply:

1. Each segment must be a field of the schema at that point, in the spec of `api_version`.
2. A path can end at an object, an array or a list. Then the column gets the JSON of that value, and the type must be `jsonb` or `json`. A list (for example `lines` of an invoice) is complete (requirement 4).
3. A path cannot go into an array: there is no syntax for an index. To use an array, map the whole array to a `jsonb` column.
4. A path can end at a reference (an expandable field, for example `customer`). The column gets the ID, also if Stripe sent the expanded object. A path cannot go through a reference (`customer.email`), because the engine does not expand references.
5. If a field can have different shapes (for example a reference to one of several object types, or an object with different fields for each `type`), the path can continue into the field when at least one shape has the next segment. Then the value can be absent (section 4.4).

### 4.4 Nullability of a source **[D]**

Stage 1 walks the path and gives the source one of three levels:

1. **Can be null**: at least one segment is `nullable`, is a map key, or exists only in some shapes.
2. **Probably has a value**: no segment can be null, but at least one segment is not `required`. The spec does not promise that Stripe sends the field. Stripe sends most of these fields, but it leaves out some of them, for example fields that it sends only when you expand them.
3. **Always has a value**: each segment is `required` and not `nullable`, and each segment exists in all the shapes at its point.

Level 2 exists because the specs list few fields as `required` (for example, only 4 of the 31 fields of `customer`). If "not required" meant "can be null", almost no column could be NOT NULL.

A finding names the **first segment** that gives the level, and the reason. The user then knows why the value can be null.

| Source                          | Column NOT NULL        | Column accepts null    |
|---------------------------------|------------------------|------------------------|
| system column, must be NOT NULL | OK                     | error M302             |
| `deleted_at`                    | error M302             | OK                     |
| field, always has a value       | OK (user's choice)     | OK (user's choice)     |
| field, probably has a value     | warning M303 (user's choice) | OK (the default) |
| field, can be null              | error M301             | OK                     |

If `nullable` is absent, the check uses the default from this table (NOT NULL only for "always has a value"), and gives no finding.

### 4.5 Type rules **[C]**

The engine writes the value with no transform (requirement 5). So the column type must hold the value as Stripe sends it. The source kinds come from the spec (`type`, `format`, `enum`, `anyOf`):

| Source kind                              | OK (recommended first)                  | Warning                                             | Error |
|------------------------------------------|-----------------------------------------|-----------------------------------------------------|-------|
| Unix time (`integer`, `format: unix-time`) | `timestamptz`, `bigint`              | `timestamp` (the value depends on the session time zone) | all others, also `integer` (too small after 2038-01-19) |
| Date and time text (`format: date-time`) | `timestamptz`, `text`                  | `timestamp`                                         | all others |
| Integer (amounts, counts)                | `bigint`, `numeric`                     | `integer`, `smallint` (amounts in JPY or IDR can be too large); `numeric(p)` with p < 19 | all others |
| Number                                   | `double precision`, `numeric`           | `real`                                              | all others |
| Decimal text (`format: decimal`)         | `numeric`, `text`                       | `numeric(p, s)` that can be too small               | all others, also float types |
| Boolean                                  | `boolean`                               |                                                     | all others |
| Text with a fixed set of values (`enum`) | `text`, `varchar(n)`                    | `varchar(n)` shorter than the longest value         | all others, also a Postgres enum **[D]** (Stripe adds values without a new API version, and then each write fails) |
| Currency (`format: currency`)            | `text`, `char(3)`, `varchar(n ≥ 3)`     |                                                     | all others |
| Text, ID, reference                      | `text`, `varchar(n)`, `citext`          | `varchar(n)` shorter than the limit (below)         | all others |
| Object, map, array, list, mixed shapes   | `jsonb`, `json`                         |                                                     | all others |

The **length limit** of text is 255 for IDs and references, because Stripe documents IDs as at most 255 characters. For other text it is the `maxLength` of the spec (5000 for most fields, 500 for metadata values).

In stage 1, the check does not know a type that is not built in (an enum or a domain). It gives no finding, and stage 2 checks the type when it reads the database. A Postgres enum is always an error (D302).

### 4.6 Platform and connected accounts **[D]**

Users of the engine seldom want the objects of their own account and the objects of their connected accounts in one table. So each table holds the objects of one kind of account. The key `accounts` of a table chooses the kind:

| `accounts` | The table holds | `account` column | Upsert key |
|---|---|---|---|
| `"platform"` (the default) | the objects of the platform account | not allowed (M011) | (`id`) |
| `"connected"` | the objects of all the connected accounts | required, NOT NULL (M008, M302) | (`account`, `id`) |

These rules apply:

1. Each object type has at most one `platform` table and at most one `connected` table (M003). A type can have one of them, both, or neither.
2. The tables of the mapping are the choice of what the engine syncs. The engine syncs an object type from the platform account only if the type has a `platform` table. It syncs the type from the connected accounts only if the type has a `connected` table. The design of the sync engine gives the details.
3. No table holds the objects of both kinds of account. Such a table needs a column `account` that accepts null. A unique index on that column then needs `NULLS NOT DISTINCT`. Postgres 14 does not have it.
4. The key of a `connected` table includes the account. Stripe makes most IDs unique, but some object types accept an ID from the user. For example, two connected accounts can each have a coupon with the ID `SUMMER`.
5. The mapping does not choose which connected accounts the engine syncs. That is a filter in the config of the engine.
6. A value of `accounts` that is not known is an error (M010), with "did you mean". Then the check gives no M003 for the object type of the table, and no M008 or M011 for `account`.

In the messages, the fact of a `connected` table says "(Stripe object: customer, connected accounts)". The fact of a `platform` table does not change: "(Stripe object: customer)". **[C]**

## 5. Deletes

The engine supports soft and hard deletes. **[D]** The presence of `deleted_at` chooses the mode. **[D]** The value of `deleted_at` is the time when the engine saw the delete. **[D]** The details below are **[C]**. How the engine does hard deletes is not part of this design.

It is not decided yet if the engine keeps hard deletes. If it does not, `deleted_at` becomes a required system column. **[D]** That change touches only the list of required system columns (section 4.2) and the text of M008, so the code keeps that list in one place. **[C]**

- **Soft deletes** (the table maps `deleted_at`): the engine sets `deleted_at` to the time when it saw the delete, and sets `seq`. It keeps the values of all the other columns from the last state of the object. If the table has no row and the engine has the last state (`data.object` of a `*.deleted` event), it inserts the row with `deleted_at` set. If the engine has only a deleted stub (`{ id, object, deleted: true }`), it does not insert a row, because it cannot fill the `NOT NULL` columns.
- **Hard deletes** (the table does not map `deleted_at`): the engine removes the row.

If the spec has no deleted schema for the object type (for example there is `deleted_customer` but no `deleted_charge`), Stripe never deletes objects of that type. Then a mapped `deleted_at` gives warning M401: the column is always null.

## 6. Findings and error messages

### 6.1 The rules for messages **[D]** for the goal, **[C]** for the rules

1. **Report all problems at once.** A check never stops at the first problem. The user fixes everything in one pass.
2. **The title says what is wrong in one sentence.** It names the table, the column or the field, in double quotes.
3. **A block of facts follows**, with aligned labels: the table and its Stripe object type, the column with its type and nullability, the field with its kind and the API version. The user sees both sides of the problem.
4. **An explanation says why it is a problem**, and what happens at run time if it is not fixed ("the write fails", "the sync stops for this table").
5. **The fix is concrete.** It gives the exact mapping line or SQL statement to use. If there is more than one fix, the fixes are numbered, recommended first. The SQL comes from the DDL generator, with correct quoting. The engine never runs it.
6. **"Did you mean" for names.** For an unknown field, object type, system column or API version, the message gives the closest known names (by edit distance). If no name is close, it lists all the names at that point.
7. **No internal words.** Messages do not say `anyOf`, `$ref`, `x-expansionResources` or Rust type names. They say "can be one of several shapes", "a reference to a customer".
8. **Simple English**, in the style of ASD-STE100: short sentences, active voice, one meaning for each word.
9. **Plain text, at most 100 characters wide**, no colours. The host can add colours.
10. **Each finding has a stable code** (for example `M301`), so the user can search for it and the docs can explain it.

### 6.2 The types

```rust
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Finding {
    pub code: Code,                 // M301, D103, ...
    pub level: Level,               // Error or Warning
    pub table: Option<String>,
    pub column: Option<String>,
    pub title: String,
    pub facts: Vec<(String, String)>,
    pub explanation: String,
    pub fixes: Vec<Fix>,
}

pub struct Fix {
    pub text: String,               // "Set \"nullable = true\" for the column ..."
    pub code: Option<FixCode>,      // the SQL statement or the mapping line to use
}

pub struct Report {
    pub tables: Vec<String>,        // the tables that the check looked at, for the summary
    pub findings: Vec<Finding>,     // sorted: table, then column order, then errors first
}

impl Report {
    pub fn has_errors(&self) -> bool;
    pub fn errors_for(&self, table: &str) -> impl Iterator<Item = &Finding>;
}
impl std::fmt::Display for Finding { /* the text form, section 6.4 */ }
impl std::fmt::Display for Report { /* all findings, grouped by table, then the summary */ }
```

The crate gives both forms. **[D]** The host builds its own view from the structured form (`Serialize`), for example in a UI. The text form (`Display`) is for the terminal, logs and tests.

### 6.3 The list of findings

**Stage 1: the mapping and the Stripe spec**

| Code | Level   | Problem |
|------|---------|---------|
| M001 | error   | The API version is not known. The message lists the supported versions. |
| M002 | error   | The Stripe object type is not known in this version. "Did you mean". |
| M003 | error   | Two tables map the same Postgres table, or the same object type for the same kind of account (section 4.6). |
| M004 | error   | A name is not valid: empty, longer than 63 bytes (Postgres cuts it silently), or a table name with more than one dot. |
| M005 | error   | Two columns of a table have the same name. |
| M006 | error   | A column has both `field` and `system`, or neither. |
| M007 | error   | The system column is not known. "Did you mean". |
| M008 | error   | A required system column is not mapped (`id`, `seq`, and `account` on a `connected` table). |
| M009 | error   | A system column is mapped twice in a table. |
| M010 | error   | The value of `accounts` is not known. "Did you mean". The table then gets no M003 for its object type, and no M008 or M011 for `account`. |
| M011 | error   | A `platform` table maps the system column `account`. |
| M101 | error   | A segment of the path is not a field. "Did you mean". The message marks the segment with `^^^`. |
| M102 | error   | The path goes into an array. The fix maps the whole array to `jsonb`. |
| M103 | error   | The path goes through a reference. The fix maps the reference, which gives the ID. |
| M104 | error   | The path goes into a value that is not an object (`email.domain`). |
| M105 | error   | The path has a syntax error (for example a map key without quotes). |
| M106 | error   | The type is not a Postgres type that the check knows the syntax of (`varchar(abc)`). |
| M201 | error   | The column type cannot hold the source (section 4.5). The message lists the allowed types, recommended first. |
| M202 | warning | The column type can hold the source today, but can fail or lose information later (section 4.5). |
| M301 | error   | The column is NOT NULL, but the source can be null. The message names the first segment that can be null, and why. |
| M302 | error   | The nullability of a system column is wrong (section 4.2). |
| M303 | warning | The column is NOT NULL, but the source only probably has a value (section 4.4, level 2). The message names the first segment that is not required. |
| M401 | warning | `deleted_at` is mapped, but Stripe never deletes objects of this type. |

**Stage 2: the database and the mapping**

| Code | Level   | Problem |
|------|---------|---------|
| D001 | error   | The table does not exist. The fix gives the full `CREATE TABLE` from the DDL generator. If a table with the same name exists in another schema, the message says so. |
| D002 | error   | The role of the engine does not have `SELECT`, `INSERT`, `UPDATE` (and `DELETE` for hard deletes) on the table. The fix gives the `GRANT`. |
| D101 | error   | A mapped column does not exist. The fix gives `ALTER TABLE … ADD COLUMN`. "Did you mean" for a column with a similar name. |
| D102 | error   | The column type in the database cannot hold the source. The rules are those of section 4.5, applied to the database type. |
| D103 | warning | The column type in the database is not the type in the mapping, but it can hold the source. The generated DDL no longer agrees with the database. |
| D104 | warning | The database type can hold the source, but section 4.5 gives a warning for it (as M202). |
| D105 | error   | The column is NOT NULL in the database, but the source can be null (section 4.4, level 1). |
| D107 | warning | The column is NOT NULL in the database, the source only probably has a value (level 2), and the mapping does not choose NOT NULL. |
| D106 | error   | The mapped column is a generated column or an identity column `GENERATED ALWAYS`. The engine cannot write to it. |
| D201 | error   | A column that is not mapped is NOT NULL, has no default, and is not generated. Each insert fails. The fixes: add a default, accept null, or map the column. |
| D301 | error   | No unique index or primary key is on exactly the upsert key. The fix gives `CREATE UNIQUE INDEX`. A partial or expression index does not count, and the message says so. |
| D302 | error   | A mapped column uses a Postgres enum. Stripe can add values without a new API version, and then each write fails. The fix gives `ALTER TABLE … ALTER COLUMN … TYPE text`. |
| D401 | warning | The table has a `CHECK` constraint, a trigger, or a foreign key on a mapped column. The check cannot know if the engine's writes satisfy it. |
| D402 | warning | The table is partitioned, or is a view. |

A domain type is checked as its base type, with its own `NOT NULL` and `CHECK` constraints included.

### 6.4 Examples of messages

These examples show the target. The tests compare the rendered text of each finding with an expected text like these (section 10).

```
error[M201]: the column "created_at" cannot hold the Stripe field "created"

  table    billing.customers        (Stripe object: customer)
  column   created_at               integer
  field    created                  Unix time, in seconds (API version 2026-11-18.endive)

  The type "integer" holds numbers up to 2147483647. Unix times become larger than that
  on 2038-01-19. After that date, each write to this table fails.

  To fix this, change the type of the column "created_at" in the mapping to one of these:
    1. timestamptz   (recommended) The engine writes the time as a timestamp.
    2. bigint        The engine writes the number of seconds.
```

```
error[M101]: the Stripe object "customer" has no field "emial"

  table    billing.customers        (Stripe object: customer)
  column   email
  field    emial
           ^^^^^ not found in "customer" (API version 2026-11-18.endive)

  Did you mean "email"?

  To fix this, change the source of the column "email" in the mapping:
    { column = "email", field = "email" }
```

```
error[M301]: the column "default_pm" is NOT NULL, but the Stripe field can be null

  table    billing.customers        (Stripe object: customer)
  column   default_pm               text NOT NULL
  field    invoice_settings.default_payment_method
                            ^^^^^^^^^^^^^^^^^^^^^^ can be null (API version 2026-11-18.endive)

  Stripe sends null for "default_payment_method" when the customer has no default
  payment method. The engine cannot write null to a NOT NULL column, so the write fails.

  To fix this, do one of these:
    1. Let the column accept null. Set "nullable = true" in the mapping, or remove
       "nullable" and the check chooses it.
    2. Map a field that always has a value.
```

```
error[D301]: the table "billing.customers" has no unique index on (id)

  table    billing.customers        (Stripe object: customer)
  key      id

  The engine writes each row with "INSERT ... ON CONFLICT (id)". Postgres needs a unique
  index or a primary key on exactly these columns. Without it, each write fails.

  To fix this, run this SQL:
    CREATE UNIQUE INDEX customers_id_key ON billing.customers (id);
```

```
error[D201]: the column "tenant_id" is NOT NULL, but the mapping gives it no value

  table    billing.customers        (Stripe object: customer)
  column   tenant_id                uuid NOT NULL, no default

  The engine writes only the columns in the mapping. Postgres needs a value for
  "tenant_id", so each insert fails.

  To fix this, do one of these:
    1. Give the column a default. Run this SQL, with your value:
         ALTER TABLE billing.customers ALTER COLUMN tenant_id SET DEFAULT '<value>';
    2. Let the column accept null. Run this SQL:
         ALTER TABLE billing.customers ALTER COLUMN tenant_id DROP NOT NULL;
    3. Map the column in the mapping.
```

The report ends with a summary:

```
billing.customers   2 errors, 1 warning
billing.invoices    OK

Found 2 errors and 1 warning in 1 of 2 tables.
```

For M301, the explanation comes from the spec where it can: the `description` of the field often says when it is null. If it does not, the message says "The Stripe API reference marks this field as nullable", or "Stripe leaves out this field when …" for a field that is not required. **[C]**

## 7. Stage 1: `check_mapping`

```rust
/// The kind of account of a table (section 4.6). Stage 1 parses `TableMapping::accounts` into it.
pub enum Accounts {
    Platform,
    Connected,
}

pub struct MappingCheck {
    pub report: Report,
    pub resolved: ResolvedMapping,  // only the tables with no error
}

pub fn check_mapping(mapping: &Mapping) -> MappingCheck;
```

`ResolvedMapping` holds, for each table that passed: the parsed table name, the kind of account (`Accounts`), the `ApiVersion`, and for each column its parsed type, its nullability and its resolved source (the system column, or the path with the kind and nullability of each segment). The engine later uses it to extract values from objects and to write rows. A table with an error is not in `ResolvedMapping`, because the crate cannot resolve it. The caller decides what to do with the report. **[D]**

The check reads the spec through `ductkit-stripe-schema`. That crate needs a public API to walk a schema (section 10).

## 8. Stage 2: `check_database`

```rust
/// The SQL that reads the catalog. It returns one row with one `jsonb` value.
pub const CATALOG_QUERY: &str = "...";

pub struct Catalog { /* tables, columns, types, indexes, enums, domains, privileges */ }

impl Catalog {
    /// Parses the result of CATALOG_QUERY.
    pub fn from_json(json: &str) -> Result<Catalog, CatalogError>;
}

impl ResolvedMapping {
    pub fn check_database(&self, catalog: &Catalog) -> Report;
}
```

The query takes the schema-qualified table names of the mapping as a parameter (`$1 text[]`). It reads only those tables. It reads from `pg_catalog`: `pg_class`, `pg_attribute` (with `format_type`, `attnotnull`, `atthasdef`, `attgenerated`, `attidentity`), `pg_index`, `pg_type` and `pg_enum`, `pg_constraint`, `pg_trigger`, and `has_table_privilege`. **[C]** One query with one JSON result keeps `tokio-postgres` out of the crate.

Stage 2 runs only on the tables that passed stage 1. So a problem with the mapping does not also show as a problem with the database.

## 9. DDL

```rust
impl ResolvedMapping {
    pub fn ddl(&self) -> String;
}
```

For each table, it gives `CREATE TABLE` with the columns in mapping order, the types, `NOT NULL`, a primary key on the upsert key, and a `COMMENT ON COLUMN` with the source ("Stripe field customer.created, Unix time"). It quotes identifiers only when Postgres needs it. The engine never runs it **[D]**. The fixes of D001, D101 and D301 use the same code, so the SQL in the messages and in the DDL is always the same.

## 10. Crates and tests

**`crates/stripe-schema`** gets a public API to walk a schema. For an object type and a version, it gives the schema of the object. For each field, it gives the kind (the source kinds of section 4.5, with `format`, `enum` values and `maxLength`), `required`, `nullable`, the reference target of an expandable field, and the shapes of a field with several shapes. It also gives `deleted_shape(v, object)`. It finds the schema of an object type through `x-resourceId`. This extends the present `schema_fields` and `FieldInfo`.

**`crates/sync-mapping`** (package `ductkit-sync-mapping`) is new. **[D]** Its modules **[C]**:

| Module     | Contents |
|------------|----------|
| `mapping`  | The mapping types (section 4.1) and their serde forms. |
| `path`     | The path parser and the walk over the spec (sections 4.3 and 4.4). |
| `pg_type`  | The parser of Postgres type names, with aliases (`int8`, `timestamp with time zone`, `character varying(255)`), and the type rules (section 4.5). |
| `check`    | `check_mapping` and `ResolvedMapping` (section 7). |
| `catalog`  | `CATALOG_QUERY`, `Catalog` and `check_database` (section 8). |
| `ddl`      | The DDL generator and the quoting of identifiers (section 9). |
| `finding`  | `Finding`, `Fix`, `Report`, their text form, and the edit distance for "did you mean" (no new dependency). |

**`crates/engine`** later adds `Mapping` and the filter of connected accounts (section 4.6, rule 5) to `Config`. At start and at each config change, the engine runs stage 1, reads the catalog through the pool, runs stage 2, and sends each report to the `Observer` as an `Event`. This waits for the design of the sync engine.

**Tests**

- `stripe-schema`: the walk, with real fields of the vendored specs (`customer.created`, `customer.email`, `invoice.lines`, `customer.metadata`, `payment_method.card`).
- One test for each finding code. The test compares the full rendered message with an expected text, so a change to a message is always visible in review.
- The kinds of account (section 4.6): a table without `accounts` is a `platform` table; one object type with a `platform` and a `connected` table gives no M003; a `connected` table has the upsert key (`account`, `id`) in the DDL and in D301.
- One test for each row of the type table (section 4.5), and for each rule of the paths (section 4.3), also a path through a field with several shapes and a map key with a dot.
- The DDL: the full generated text.
- Stage 2: unit tests build `Catalog` values by hand, with no Docker.
- The catalog query: a test in `tests/` runs `CATALOG_QUERY` on `postgres:14` and `postgres:18` with `testcontainers` (a dev-dependency; the library stays without I/O). It creates tables with each feature of section 8 and checks the parsed `Catalog`. It also applies the generated DDL, and then expects no finding from stage 2.

## 11. Decisions

| Decision | Mark |
|---|---|
| One object type per table; each column has one source. | [D] |
| Each object type has at most one table for the platform and one for the connected accounts (`accounts`, default `platform`). | [D] |
| No table holds the objects of both kinds of account. | [D] |
| The mapping does not filter the connected accounts; the config of the engine does. | [D] |
| System columns, including `fetched_at`, `deleted_at` and the snapshot. | [D] |
| `deleted_at` optional; its presence chooses soft or hard deletes. | [D] |
| No child tables; lists are complete before the write. | [D] |
| No transforms. | [D] |
| DDL is generated, never run. | [D] |
| New crate `ductkit-sync-mapping`, no I/O. | [D] |
| Friendly messages with all the information to fix the problem. | [D] |
| The mapping states the type and nullability; both are optional, with defaults from the source. | [C] |
| `field` and `system` as two optional keys, not one string. | [C] |
| The other system columns and their rules (section 4.2). | [C] |
| The upsert key is (`account`, `id`) on a `connected` table, (`id`) on a `platform` table. | [D] |
| A path can end at a reference, but cannot go through it. | [D] |
| The path syntax, and no paths into arrays. | [C] |
| 255 as the length limit for IDs. | [D] |
| The other type rules (section 4.5). | [C] |
| `seq` is required, opaque, and at least `bigint`. | [D] |
| `fetched_at` is not required. | [D] |
| Three levels of nullability: "not required" gives a warning (M303, D107), not an error. | [D] |
| `deleted_at` is the time when the engine saw the delete. | [D] |
| Soft and hard deletes are both supported. If hard deletes are dropped later, `deleted_at` becomes required. | [D] |
| A Postgres enum column is an error. | [D] |
| Both a text form and a structured form of findings. | [D] |
| The crate parses, checks and generates SQL; it does not decide what is synced. | [D] |
| Soft delete details (section 5). | [C] |
| The finding codes and the rules for messages. | [C] |
| The catalog query gives one JSON value; the crate does not depend on `tokio-postgres`. | [C] |
| A table without a schema is in `public`. | [C] |
