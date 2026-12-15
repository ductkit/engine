//! Stage 2: one test for each finding code, with the full text of the message, the behaviour
//! of check_database on catalogs built by hand, and the DDL.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use common::*;
use ductkit_sync_mapping::*;

#[test]
fn d001_missing_table() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        cat.tables.clear();
        cat.others.push(OtherTable {
            schema: "public".into(),
            name: "customers".into(),
        });
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D001),
        r##"error[D001]: the table "billing.customers" does not exist

  table    billing.customers        (Stripe object: customer)

  The engine writes to this table, but the database has no table with this name.

  The database has a table with the same name in another schema: "public.customers". If you mean
  that table, change the name of the table in the mapping.

  To fix this, create the table. Run this SQL:
    CREATE TABLE billing.customers (
        id text NOT NULL,
        data jsonb NOT NULL,
        fetched_at timestamptz NOT NULL,
        deleted_at timestamptz,
        cus_seq bigint NOT NULL,
        created_at timestamptz NOT NULL,
        email text,
        order_id text,
        default_pm text,
        PRIMARY KEY (id)
    );
    COMMENT ON COLUMN billing.customers.id IS
        'system column id: the ID of the object';
    COMMENT ON COLUMN billing.customers.data IS
        'system column snapshot: the full object, as JSON';
    COMMENT ON COLUMN billing.customers.fetched_at IS
        'system column fetched_at: the time when the engine read the '
        'object from Stripe';
    COMMENT ON COLUMN billing.customers.deleted_at IS
        'system column deleted_at: the time when the engine saw the '
        'delete of the object';
    COMMENT ON COLUMN billing.customers.cus_seq IS
        'system column seq: an ordering number';
    COMMENT ON COLUMN billing.customers.created_at IS
        'Stripe field customer.created, Unix time, in seconds';
    COMMENT ON COLUMN billing.customers.email IS
        'Stripe field customer.email, text, at most 5000 characters';
    COMMENT ON COLUMN billing.customers.order_id IS
        'Stripe field customer.metadata["order_id"], text, at most 500 '
        'characters';
    COMMENT ON COLUMN billing.customers.default_pm IS
        'Stripe field customer.invoice_settings.default_payment_method, '
        'reference to a payment_method (the ID)';"##,
    );
}

#[test]
fn d002_missing_privileges() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        cat.tables[0].privileges.insert = false;
        cat.tables[0].privileges.update = false;
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D002),
        r##"error[D002]: the role "engine" cannot write the table "billing.customers"

  table    billing.customers        (Stripe object: customer)
  role     engine
  missing  INSERT, UPDATE

  The engine needs SELECT, INSERT and UPDATE on the table. Without them, each write fails.

  To fix this, run this SQL as the owner of the table:
    GRANT INSERT, UPDATE ON billing.customers TO engine;"##,
    );
}

#[test]
fn d002_hard_deletes_need_delete() {
    let report: Report = {
        let r = check(&one_table(
            "customer",
            "customers",
            r#"{ column = "id", system = "id" }, { column = "seq", system = "seq" }"#,
        ))
        .resolved;
        let mut cat = perfect_catalog(&r);
        cat.tables[0].privileges.delete = false;
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D002),
        r##"error[D002]: the role "engine" cannot write the table "public.customers"

  table    public.customers         (Stripe object: customer)
  role     engine
  missing  DELETE

  The engine needs SELECT, INSERT and UPDATE on the table. It also needs DELETE, because the table
  has hard deletes: it does not map the system column "deleted_at". Without them, each write fails.

  To fix this, run this SQL as the owner of the table:
    GRANT DELETE ON public.customers TO engine;"##,
    );
}

#[test]
fn d101_missing_column() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        column(&mut cat, "email").name = "emial".into();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D101),
        r##"error[D101]: the column "email" does not exist

  table    billing.customers        (Stripe object: customer)
  column   email                    text

  The mapping writes the Stripe field "email" to this column, but the table has no column with this
  name.

  Did you mean "emial"?

  To fix this, add the column. Run this SQL:
    ALTER TABLE billing.customers ADD COLUMN email text;"##,
    );
}

#[test]
fn d102_unix_time_in_integer() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        column(&mut cat, "created_at").type_name = "integer".into();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D102),
        r##"error[D102]: the column "created_at" cannot hold the Stripe field "created"

  table    billing.customers        (Stripe object: customer)
  column   created_at               integer NOT NULL, no default
  field    created                  Unix time, in seconds (API version 2026-11-18.endive)

  The type "integer" holds numbers up to 2147483647. Unix times become larger than that on
  2038-01-19. After that date, each write to this table fails.

  If Postgres cannot convert the values that the table has now, add a USING clause to the SQL.

  To fix this, do one of these:
    1. Change the type to "timestamptz" (recommended). The engine writes the time as a timestamp.
         ALTER TABLE billing.customers ALTER COLUMN created_at TYPE timestamptz;
    2. Change the type to "bigint". The engine writes the number of seconds.
         ALTER TABLE billing.customers ALTER COLUMN created_at TYPE bigint;"##,
    );
}

#[test]
fn d102_unknown_type() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        column(&mut cat, "email").type_name = "hstore".into();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D102),
        r##"error[D102]: the column "email" cannot hold the Stripe field "email"

  table    billing.customers        (Stripe object: customer)
  column   email                    hstore
  field    email                    text, at most 5000 characters (API version 2026-11-18.endive)

  The check does not know the type "hstore", so it cannot tell if the type holds the value.

  Each write to this table fails, or the value changes.

  If Postgres cannot convert the values that the table has now, add a USING clause to the SQL.

  To fix this, do one of these:
    1. Change the type to "text" (recommended). It holds text of any length.
         ALTER TABLE billing.customers ALTER COLUMN email TYPE text;
    2. Change the type to "varchar(5000)". It holds the longest text that Stripe documents.
         ALTER TABLE billing.customers ALTER COLUMN email TYPE varchar(5000);"##,
    );
}

#[test]
fn d103_type_differs_from_the_mapping() {
    let report: Report = {
        let r = resolved_customers(r#"{ column = "name", field = "name", type = "text" }"#);
        let mut cat = perfect_catalog(&r);
        column(&mut cat, "name").type_name = "character varying".into();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D103),
        r##"warning[D103]: the column "name" has the type "character varying", but the mapping says "text"

  table    billing.customers        (Stripe object: customer)
  column   name                     character varying
  field    name                     text, at most 5000 characters (API version 2026-11-18.endive)
  mapping  text

  Both types can hold the value, so the engine can write the column. But the DDL that the check
  generates from the mapping no longer agrees with the database.

  To fix this, do one of these:
    1. Set the type of the column "name" in the mapping to "character varying".
    2. Change the type in the database. Run this SQL:
         ALTER TABLE billing.customers ALTER COLUMN name TYPE text;"##,
    );
}

#[test]
fn d104_amount_in_integer() {
    let report: Report = {
        let r = resolved_customers(r#"{ column = "balance", field = "balance" }"#);
        let mut cat = perfect_catalog(&r);
        column(&mut cat, "balance").type_name = "integer".into();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D104),
        r##"warning[D104]: the type of the column "balance" can be too small for the Stripe field "balance"

  table    billing.customers        (Stripe object: customer)
  column   balance                  integer
  field    balance                  integer (API version 2026-11-18.endive)

  The type "integer" holds numbers up to 2147483647. Amounts in currencies such as JPY or IDR can be
  larger. A larger value makes the write fail.

  To fix this, do one of these:
    1. Change the type to the recommended type "bigint". Run this SQL:
         ALTER TABLE billing.customers ALTER COLUMN balance TYPE bigint;
    2. Keep the type, if you know that all the values fit."##,
    );
}

#[test]
fn d105_not_null_for_a_field_that_can_be_null() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        column(&mut cat, "email").not_null = true;
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D105),
        r##"error[D105]: the column "email" is NOT NULL, but the Stripe field can be null

  table    billing.customers        (Stripe object: customer)
  column   email                    text NOT NULL, no default
  field    email                    text, at most 5000 characters (API version 2026-11-18.endive)

  The Stripe API reference marks "email" as nullable. It describes the field so: "The customer's
  email address." The engine cannot write null to a NOT NULL column, so the write fails.

  To fix this, let the column accept null. Run this SQL:
    ALTER TABLE billing.customers ALTER COLUMN email DROP NOT NULL;"##,
    );
}

#[test]
fn d105_deleted_at_not_null() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        column(&mut cat, "deleted_at").not_null = true;
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D105),
        r##"error[D105]: the column "deleted_at" is NOT NULL, but the system column "deleted_at" can be null

  table    billing.customers        (Stripe object: customer)
  column   deleted_at               timestamp with time zone NOT NULL, no default
  system   deleted_at               the time when the engine saw the delete of the object

  The system column "deleted_at" is null until the engine sees the delete of the object. The engine
  cannot write null to a NOT NULL column, so the write fails.

  To fix this, let the column accept null. Run this SQL:
    ALTER TABLE billing.customers ALTER COLUMN deleted_at DROP NOT NULL;"##,
    );
}

#[test]
fn d105_not_null_domain() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        let c = column(&mut cat, "email");
        c.type_name = "billing.email".into();
        c.type_kind = "d".into();
        c.base_type = Some("text".into());
        c.base_type_kind = Some("b".into());
        c.domain_not_null = true;
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D105),
        r##"error[D105]: the column "email" is NOT NULL, but the Stripe field can be null

  table    billing.customers        (Stripe object: customer)
  column   email                    billing.email NOT NULL, no default
  field    email                    text, at most 5000 characters (API version 2026-11-18.endive)

  The Stripe API reference marks "email" as nullable. It describes the field so: "The customer's
  email address." The engine cannot write null to a NOT NULL column, so the write fails.

  The column is NOT NULL because its domain "billing.email" is NOT NULL.

  To fix this, change the type of the column to a type that accepts null, for example "text"."##,
    );
}

#[test]
fn d106_generated_column() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        column(&mut cat, "email").generated = true;
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D106),
        r##"error[D106]: the column "email" is a generated column

  table    billing.customers        (Stripe object: customer)
  column   email                    text

  Postgres makes the value of a generated column. The engine cannot write to it, so each write
  fails.

  To fix this, do one of these:
    1. Remove the column "email" from the mapping.
    2. Let the engine write the column. Run this SQL:
         ALTER TABLE billing.customers ALTER COLUMN email DROP EXPRESSION;"##,
    );
}

#[test]
fn d106_identity_always() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        let c = column(&mut cat, "cus_seq");
        c.identity = "a".into();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D106),
        r##"error[D106]: the column "cus_seq" is an identity column GENERATED ALWAYS

  table    billing.customers        (Stripe object: customer)
  column   cus_seq                  bigint

  Postgres makes the value of an identity column GENERATED ALWAYS. The engine cannot write to it, so
  each write fails.

  To fix this, do one of these:
    1. Remove the column "cus_seq" from the mapping.
    2. Let the engine write the column. Run this SQL:
         ALTER TABLE billing.customers ALTER COLUMN cus_seq DROP IDENTITY;"##,
    );
}

#[test]
fn d201_not_null_column_that_is_not_mapped() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        cat.tables[0].columns.push(CatalogColumn {
            name: "tenant_id".into(),
            type_name: "uuid".into(),
            type_kind: "b".into(),
            not_null: true,
            ..CatalogColumn::default()
        });
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D201),
        r##"error[D201]: the column "tenant_id" is NOT NULL, but the mapping gives it no value

  table    billing.customers        (Stripe object: customer)
  column   tenant_id                uuid NOT NULL, no default

  The engine writes only the columns in the mapping. Postgres needs a value for "tenant_id", so each
  insert fails.

  To fix this, do one of these:
    1. Give the column a default. Run this SQL, with your value:
         ALTER TABLE billing.customers ALTER COLUMN tenant_id SET DEFAULT '<value>';
    2. Let the column accept null. Run this SQL:
         ALTER TABLE billing.customers ALTER COLUMN tenant_id DROP NOT NULL;
    3. Map the column in the mapping."##,
    );
}

#[test]
fn d301_no_unique_index() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        cat.tables[0].indexes.clear();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D301),
        r##"error[D301]: the table "billing.customers" has no unique index on (id)

  table    billing.customers        (Stripe object: customer)
  key      id

  The engine writes each row with "INSERT ... ON CONFLICT (id)". Postgres needs a unique index or a
  primary key on exactly these columns. Without it, each write fails.

  To fix this, run this SQL:
    CREATE UNIQUE INDEX customers_id_key ON billing.customers (id);"##,
    );
}

#[test]
fn d301_partial_index_does_not_count() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        let i = &mut cat.tables[0].indexes[0];
        i.primary = false;
        i.partial = true;
        i.name = "customers_live".into();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D301),
        r##"error[D301]: the table "billing.customers" has no unique index on (id)

  table    billing.customers        (Stripe object: customer)
  key      id

  The engine writes each row with "INSERT ... ON CONFLICT (id)". Postgres needs a unique index or a
  primary key on exactly these columns. Without it, each write fails.

  The index "customers_live" does not count, because it is a partial index (it has a WHERE clause).

  To fix this, run this SQL:
    CREATE UNIQUE INDEX customers_id_key ON billing.customers (id);"##,
    );
}

#[test]
fn d302_enum_column() {
    let report: Report = {
        let r = resolved_customers(r#"{ column = "tax_exempt", field = "tax_exempt" }"#);
        let mut cat = perfect_catalog(&r);
        let c = column(&mut cat, "tax_exempt");
        c.type_name = "billing.tax_exempt".into();
        c.type_kind = "e".into();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D302),
        r##"error[D302]: the column "tax_exempt" uses the Postgres enum "billing.tax_exempt"

  table    billing.customers        (Stripe object: customer)
  column   tax_exempt               billing.tax_exempt
  field    tax_exempt               text, one of 3 values (API version 2026-11-18.endive)

  Stripe can add values without a new API version. Postgres rejects a value that the enum does not
  have, and then each write of that value fails.

  To fix this, change the type to text. Run this SQL:
    ALTER TABLE billing.customers ALTER COLUMN tax_exempt TYPE text USING tax_exempt::text;"##,
    );
}

#[test]
fn d302_domain_over_an_enum() {
    let report: Report = {
        let r = resolved_customers(r#"{ column = "tax_exempt", field = "tax_exempt" }"#);
        let mut cat = perfect_catalog(&r);
        let c = column(&mut cat, "tax_exempt");
        c.type_name = "billing.te".into();
        c.type_kind = "d".into();
        c.base_type = Some("billing.tax_exempt".into());
        c.base_type_kind = Some("e".into());
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D302),
        r##"error[D302]: the column "tax_exempt" uses the Postgres enum "billing.te"

  table    billing.customers        (Stripe object: customer)
  column   tax_exempt               billing.te
  field    tax_exempt               text, one of 3 values (API version 2026-11-18.endive)

  Stripe can add values without a new API version. Postgres rejects a value that the enum does not
  have, and then each write of that value fails.

  To fix this, change the type to text. Run this SQL:
    ALTER TABLE billing.customers ALTER COLUMN tax_exempt TYPE text USING tax_exempt::text;"##,
    );
}

#[test]
fn d401_checks_triggers_and_foreign_keys() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        let t = &mut cat.tables[0];
        t.checks.push(Constraint {
            name: "email_lower".into(),
            columns: vec!["email".into()],
        });
        t.checks.push(Constraint {
            name: "other".into(),
            columns: vec!["not_mapped".into()],
        });
        t.triggers.push("audit".into());
        t.foreign_keys.push(Constraint {
            name: "customers_default_pm_fkey".into(),
            columns: vec!["default_pm".into()],
        });
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D401),
        r##"warning[D401]: the table "billing.customers" has rules that the check cannot verify

  table    billing.customers        (Stripe object: customer)

  The table has:
  - the CHECK constraint "email_lower" on (email)
  - the foreign key "customers_default_pm_fkey" on (default_pm)
  - the trigger "audit"

  The check cannot know if the writes of the engine satisfy these rules. If a write breaks a rule,
  the write fails. A foreign key can also fail when the engine writes the rows of two tables in an
  order that the key does not allow.

  To fix this, make sure that each Stripe value satisfies these rules, or remove the rules."##,
    );
}

#[test]
fn d402_partitioned_table() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        cat.tables[0].kind = "p".into();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D402),
        r##"warning[D402]: the table "billing.customers" is a partitioned table

  table    billing.customers        (Stripe object: customer)

  Postgres can write to it with "INSERT ... ON CONFLICT" only if each unique index includes the
  partition key. The upsert key of the engine must then include the partition key. The check cannot
  tell if the writes of the engine work.

  To fix this, map the object type to a plain table, if the writes fail."##,
    );
}

#[test]
fn d402_view() {
    let report: Report = {
        let r = resolved_customers("");
        let mut cat = perfect_catalog(&r);
        cat.tables[0].kind = "v".into();
        r.check_database(&cat)
    };
    assert_text(
        &only_in(&report, Code::D402),
        r##"warning[D402]: the table "billing.customers" is a view

  table    billing.customers        (Stripe object: customer)

  Postgres can write to a view only in some cases, and "INSERT ... ON CONFLICT" does not work on
  most views. The check cannot tell if the writes of the engine work.

  To fix this, map the object type to a plain table, if the writes fail."##,
    );
}

#[test]
fn the_ddl_of_a_table() {
    let r = resolved_customers("");
    assert_eq!(
        r.ddl(),
        r##"-- Generated by ductkit-sync-mapping for the Stripe API version 2026-11-18.endive.
-- The engine never runs this SQL. Read it, then run it yourself.

CREATE TABLE billing.customers (
    id text NOT NULL,
    data jsonb NOT NULL,
    fetched_at timestamptz NOT NULL,
    deleted_at timestamptz,
    cus_seq bigint NOT NULL,
    created_at timestamptz NOT NULL,
    email text,
    order_id text,
    default_pm text,
    PRIMARY KEY (id)
);
COMMENT ON COLUMN billing.customers.id IS
    'system column id: the ID of the object';
COMMENT ON COLUMN billing.customers.data IS
    'system column snapshot: the full object, as JSON';
COMMENT ON COLUMN billing.customers.fetched_at IS
    'system column fetched_at: the time when the engine read the '
    'object from Stripe';
COMMENT ON COLUMN billing.customers.deleted_at IS
    'system column deleted_at: the time when the engine saw the '
    'delete of the object';
COMMENT ON COLUMN billing.customers.cus_seq IS
    'system column seq: an ordering number';
COMMENT ON COLUMN billing.customers.created_at IS
    'Stripe field customer.created, Unix time, in seconds';
COMMENT ON COLUMN billing.customers.email IS
    'Stripe field customer.email, text, at most 5000 characters';
COMMENT ON COLUMN billing.customers.order_id IS
    'Stripe field customer.metadata["order_id"], text, at most 500 '
    'characters';
COMMENT ON COLUMN billing.customers.default_pm IS
    'Stripe field customer.invoice_settings.default_payment_method, '
    'reference to a payment_method (the ID)';
"##
    );
}

#[test]
fn a_perfect_database_has_no_findings() {
    let r = resolved_customers("");
    let report = r.check_database(&perfect_catalog(&r));
    assert!(report.findings.is_empty(), "{report}");
    assert_eq!(
        report.to_string(),
        "billing.customers   OK\n\nFound no problems in 1 table."
    );
}

#[test]
fn format_type_names_and_aliases_are_the_same_type() {
    // The catalog gives "timestamp with time zone" for "timestamptz" and so on: no D103.
    let r = resolved_customers(
        r#"{ column = "c2", field = "created", type = "timestamptz" }, { column = "n", field = "name", type = "varchar(5000)" }"#,
    );
    let report = r.check_database(&perfect_catalog(&r));
    assert!(report.findings.is_empty(), "{report}");
}

#[test]
fn no_d103_when_the_mapping_does_not_state_the_type() {
    let r = resolved_customers(r#"{ column = "n", field = "name" }"#);
    let mut cat = perfect_catalog(&r);
    column(&mut cat, "n").type_name = "character varying(5000)".into();
    let report = r.check_database(&cat);
    assert!(report.findings.is_empty(), "{report}");
}

#[test]
fn a_not_null_column_for_a_field_that_always_has_a_value_is_ok() {
    let r = resolved_customers("");
    let mut cat = perfect_catalog(&r);
    column(&mut cat, "created_at").not_null = true;
    column(&mut cat, "fetched_at").not_null = false;
    let report = r.check_database(&cat);
    assert!(report.findings.is_empty(), "{report}");
}

#[test]
fn unmapped_columns_with_a_default_null_or_generated_value_are_ok() {
    let r = resolved_customers("");
    let mut cat = perfect_catalog(&r);
    let extra = |name: &str| CatalogColumn {
        name: name.into(),
        type_name: "uuid".into(),
        type_kind: "b".into(),
        ..CatalogColumn::default()
    };
    cat.tables[0].columns.push(CatalogColumn {
        not_null: true,
        has_default: true,
        ..extra("a")
    });
    cat.tables[0].columns.push(extra("b"));
    cat.tables[0].columns.push(CatalogColumn {
        not_null: true,
        generated: true,
        ..extra("c")
    });
    cat.tables[0].columns.push(CatalogColumn {
        not_null: true,
        identity: "d".into(),
        ..extra("d")
    });
    let report = r.check_database(&cat);
    assert!(report.findings.is_empty(), "{report}");
}

#[test]
fn a_unique_index_on_the_key_in_any_order_counts() {
    let m = connected(customers(r#"{ column = "acct", system = "account" }"#));
    let r = check(&m).resolved;
    let mut cat = perfect_catalog(&r);
    let i = &mut cat.tables[0].indexes[0];
    i.primary = false;
    i.columns = vec!["id".into(), "acct".into()];
    assert!(r.check_database(&cat).findings.is_empty());
    // An index on more columns does not count.
    cat.tables[0].indexes[0].columns.push("email".into());
    assert_eq!(
        only_in(&r.check_database(&cat), Code::D301).code,
        Code::D301
    );
}

#[test]
fn d301_on_a_connected_table_names_the_account_and_the_id() {
    let m = connected(customers(r#"{ column = "account", system = "account" }"#));
    let r = check(&m).resolved;
    let mut cat = perfect_catalog(&r);
    cat.tables[0].indexes.clear();
    let f = only_in(&r.check_database(&cat), Code::D301);
    assert!(
        f.title.ends_with("has no unique index on (account, id)"),
        "{f}"
    );
    assert!(
        f.facts[0]
            .1
            .contains("(Stripe object: customer, connected accounts)"),
        "{f}"
    );
    assert_eq!(
        f.fixes[0].code.as_ref().map(|c| c.text()),
        Some("CREATE UNIQUE INDEX customers_account_id_key ON billing.customers (account, id);")
    );
}

#[test]
fn a_deferrable_unique_constraint_does_not_count() {
    let r = resolved_customers("");
    let mut cat = perfect_catalog(&r);
    cat.tables[0].indexes[0].immediate = false;
    let f = only_in(&r.check_database(&cat), Code::D301);
    assert!(f.explanation.contains("because it is deferrable"), "{f}");
}

#[test]
fn a_domain_is_checked_as_its_base_type() {
    let r = resolved_customers("");
    let mut cat = perfect_catalog(&r);
    let c = column(&mut cat, "created_at");
    c.type_name = "billing.stripe_time".into();
    c.type_kind = "d".into();
    c.base_type = Some("integer".into());
    c.base_type_kind = Some("b".into());
    let report = r.check_database(&cat);
    assert_eq!(
        only_in(&report, Code::D102).column.as_deref(),
        Some("created_at")
    );
}

#[test]
fn a_domain_with_a_check_constraint_gives_d401() {
    let r = resolved_customers("");
    let mut cat = perfect_catalog(&r);
    let c = column(&mut cat, "email");
    c.type_name = "billing.email".into();
    c.type_kind = "d".into();
    c.base_type = Some("text".into());
    c.base_type_kind = Some("b".into());
    c.domain_has_check = true;
    let f = only_in(&r.check_database(&cat), Code::D401);
    assert!(
        f.explanation.contains(
            "the domain \"billing.email\" of the column \"email\" has a CHECK constraint"
        ),
        "{f}"
    );
}

#[test]
fn a_check_constraint_only_on_unmapped_columns_is_not_reported() {
    let r = resolved_customers("");
    let mut cat = perfect_catalog(&r);
    cat.tables[0].checks.push(Constraint {
        name: "c".into(),
        columns: vec!["other".into()],
    });
    cat.tables[0].foreign_keys.push(Constraint {
        name: "f".into(),
        columns: vec!["other".into()],
    });
    assert!(r.check_database(&cat).findings.is_empty());
}

#[test]
fn soft_deletes_do_not_need_delete() {
    let r = resolved_customers("");
    let mut cat = perfect_catalog(&r);
    cat.tables[0].privileges.delete = false;
    assert!(r.check_database(&cat).findings.is_empty());
}

#[test]
fn a_missing_table_gives_only_d001() {
    let r = resolved_customers("");
    let report = r.check_database(&Catalog::default());
    let codes: Vec<Code> = report.findings.iter().map(|f| f.code).collect();
    assert_eq!(codes, vec![Code::D001]);
}

#[test]
fn stage_2_reports_all_problems_sorted_by_column() {
    let r = resolved_customers("");
    let mut cat = perfect_catalog(&r);
    cat.tables[0].indexes.clear();
    column(&mut cat, "email").not_null = true;
    column(&mut cat, "created_at").type_name = "integer".into();
    cat.tables[0].columns.push(CatalogColumn {
        name: "tenant_id".into(),
        type_name: "uuid".into(),
        type_kind: "b".into(),
        not_null: true,
        ..CatalogColumn::default()
    });
    let report = r.check_database(&cat);
    let codes: Vec<(Code, Option<&str>)> = report
        .findings
        .iter()
        .map(|f| (f.code, f.column.as_deref()))
        .collect();
    assert_eq!(
        codes,
        vec![
            (Code::D301, None),
            (Code::D102, Some("created_at")),
            (Code::D105, Some("email")),
            (Code::D201, Some("tenant_id")),
        ]
    );
    assert!(report.has_errors());
}

#[test]
fn the_catalog_parses_from_json() {
    let json = r#"{
        "role": "engine",
        "tables": [{
            "schema": "billing", "name": "customers", "kind": "r",
            "privileges": {"select": true, "insert": true, "update": true, "delete": false},
            "columns": [{
                "name": "id", "type_name": "text", "type_kind": "b", "base_type": null,
                "base_type_kind": null, "not_null": true, "has_default": false,
                "generated": false, "identity": "", "domain_not_null": false,
                "domain_has_check": false
            }],
            "indexes": [{"name": "customers_pkey", "columns": ["id"], "unique": true,
                         "primary": true, "partial": false, "expression": false,
                         "immediate": true}],
            "checks": [], "foreign_keys": [], "triggers": ["t"]
        }],
        "others": [{"schema": "public", "name": "customers"}]
    }"#;
    let cat = Catalog::from_json(json).unwrap();
    assert_eq!(cat.role, "engine");
    assert_eq!(cat.tables[0].columns[0].name, "id");
    assert!(cat.tables[0].columns[0].not_null);
    assert!(cat.tables[0].indexes[0].primary);
    assert_eq!(cat.tables[0].triggers, vec!["t".to_string()]);
    assert_eq!(cat.others[0].schema, "public");
    let err = Catalog::from_json("{\"tables\": 5}").unwrap_err();
    assert!(
        err.to_string()
            .starts_with("the result of the catalog query is not valid"),
        "{err}"
    );
}

#[test]
fn catalog_tables_gives_the_parameter_of_the_query() {
    let r = resolved_customers("");
    assert_eq!(r.catalog_tables(), vec!["billing.customers".to_string()]);
    assert!(CATALOG_QUERY.contains("$1::text[]"));
}

#[test]
fn identifiers_are_quoted_only_when_needed() {
    use ductkit_sync_mapping::ddl::quote_ident;
    assert_eq!(quote_ident("customers"), "customers");
    assert_eq!(quote_ident("cus_id2"), "cus_id2");
    assert_eq!(quote_ident("Customers"), "\"Customers\"");
    assert_eq!(quote_ident("order"), "\"order\"");
    assert_eq!(quote_ident("user"), "\"user\"");
    assert_eq!(quote_ident("a b"), "\"a b\"");
    assert_eq!(quote_ident("1x"), "\"1x\"");
    assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
}

#[test]
fn the_ddl_quotes_names_and_uses_the_upsert_key() {
    let m = one_table(
        "customer",
        "Billing.order",
        r#"{ column = "ID", system = "id" }, { column = "acct", system = "account" }, { column = "seq", system = "seq" }, { column = "it's", field = "name" }"#,
    );
    let r = check(&connected(m)).resolved;
    let ddl = r.ddl();
    assert!(
        ddl.contains("CREATE TABLE \"Billing\".\"order\" (\n    \"ID\" text NOT NULL,"),
        "{ddl}"
    );
    assert!(ddl.contains("    PRIMARY KEY (acct, \"ID\")\n);"), "{ddl}");
    assert!(
        ddl.contains("COMMENT ON COLUMN \"Billing\".\"order\".\"it's\" IS"),
        "{ddl}"
    );
}

#[test]
fn d107_not_null_in_the_database_for_a_field_that_stripe_does_not_promise() {
    let r = resolved_customers(r#"{ column = "balance", field = "balance" }"#);
    let mut cat = perfect_catalog(&r);
    column(&mut cat, "balance").not_null = true;
    let report = r.check_database(&cat);
    let codes: Vec<Code> = report.findings.iter().map(|f| f.code).collect();
    assert_eq!(codes, vec![Code::D107], "{report}");
    assert!(!report.has_errors());
}

#[test]
fn no_d107_when_the_mapping_chooses_not_null() {
    let c = check(&customers(
        r#"{ column = "balance", field = "balance", nullable = false }"#,
    ));
    let r = c.resolved;
    let cat = perfect_catalog(&r);
    assert!(r.check_database(&cat).findings.is_empty());
}

#[test]
fn d107_text() {
    let r = resolved_customers(r#"{ column = "balance", field = "balance" }"#);
    let mut cat = perfect_catalog(&r);
    column(&mut cat, "balance").not_null = true;
    assert_text(
        &only_in(&r.check_database(&cat), Code::D107),
        r##"warning[D107]: the column "balance" is NOT NULL, but Stripe does not promise to send the field

  table    billing.customers        (Stripe object: customer)
  column   balance                  bigint NOT NULL, no default
  field    balance                  integer (API version 2026-11-18.endive)

  The Stripe API reference does not mark "balance" as always present. Stripe sends most of these
  fields, but it leaves out some of them, for example fields that it sends only when you expand
  them. If Stripe leaves out the value, the engine writes null. A write of null to a NOT NULL column
  fails.

  To fix this, do one of these:
    1. Let the column accept null. Run this SQL:
         ALTER TABLE billing.customers ALTER COLUMN balance DROP NOT NULL;
    2. If you know that Stripe always sends this field, set "nullable = false" for the column in the
       mapping. The check of the mapping then gives a warning (M303) instead."##,
    );
}
