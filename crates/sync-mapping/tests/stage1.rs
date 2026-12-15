//! Stage 1: one test for each finding code, with the full text of the message, and the
//! behaviour of the resolved mapping.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use common::*;
use ductkit_sync_mapping::pg_type::PgType;
use ductkit_sync_mapping::*;

#[test]
fn m001_unknown_api_version() {
    let c = {
        let mut m = customers("");
        m.api_version = "2026-13-01.zebra".into();
        check(&m)
    };
    assert_text(
        &only(&c, Code::M001),
        r##"error[M001]: the API version "2026-13-01.zebra" is not known

  version  2026-13-01.zebra

  The check compares the mapping with the Stripe spec of its API version. It has no spec for this
  version, so it cannot check the tables.

  These are the supported API versions: 2025-02-24.acacia, 2026-08-26.dahlia, 2026-11-18.endive.

  To fix this, set a supported API version in the mapping:
    api_version = "2026-11-18.endive""##,
    );
}

#[test]
fn m002_unknown_object_type() {
    let c = check(&one_table("custmer", "billing.customers", CUSTOMER_COLUMNS));
    assert_text(
        &only(&c, Code::M002),
        r##"error[M002]: the Stripe object type "custmer" is not known

  table    billing.customers        (Stripe object: custmer)

  API version 2026-11-18.endive has no object type "custmer". The object type is the value of the
  field "object" of the Stripe object, for example "customer" or "checkout.session".

  Did you mean "customer"?

  To fix this, change the object type of the table in the mapping:
    object = "customer""##,
    );
}

#[test]
fn m003_a_table_is_mapped_twice() {
    let c = {
        let mut m = customers("");
        let mut t = m.tables[0].clone();
        t.object = "invoice".into();
        t.columns.truncate(5);
        m.tables.push(t);
        check(&m)
    };
    assert_text(
        &only(&c, Code::M003),
        r##"error[M003]: the table "billing.customers" is in the mapping twice

  table    billing.customers        (Stripe object: invoice)

  Table number 1 of the mapping has the same name. Each table holds one Stripe object type, and the
  engine cannot write two object types to one table.

  To fix this, remove one of the two tables from the mapping, or give it a different name."##,
    );
}

#[test]
fn m003_an_object_type_is_mapped_twice() {
    let c = {
        let mut m = customers("");
        let mut t = m.tables[0].clone();
        t.table = "billing.other".into();
        m.tables.push(t);
        check(&m)
    };
    assert_text(
        &only(&c, Code::M003),
        r##"error[M003]: the Stripe object type "customer" has two tables for the platform account

  table    billing.other            (Stripe object: customer)

  Table number 1 of the mapping has the same Stripe object type and the same kind of account. Each
  object type has at most one table for the platform account and one table for the connected
  accounts.

  To fix this, do one of these:
    1. Remove one of the two tables from the mapping.
    2. If one of the tables holds the objects of the connected accounts, set this in that table, and
       map the system column "account":
         accounts = "connected""##,
    );
}

#[test]
fn m003_a_platform_table_and_a_connected_table_cannot_share_a_postgres_table() {
    let c = {
        let mut m = customers("");
        let mut t = m.tables[0].clone();
        t.accounts = Some("connected".into());
        t.columns.push(ColumnMapping {
            column: "account".into(),
            system: Some("account".into()),
            ..ColumnMapping::default()
        });
        m.tables.push(t);
        check(&m)
    };
    assert_eq!(
        only(&c, Code::M003).title,
        "the table \"billing.customers\" is in the mapping twice"
    );
}

#[test]
fn m003_an_object_type_has_two_tables_for_the_connected_accounts() {
    let c = {
        let mut m = connected(customers(r#"{ column = "account", system = "account" }"#));
        let mut t = m.tables[0].clone();
        t.table = "billing.other".into();
        m.tables.push(t);
        check(&m)
    };
    let f = only(&c, Code::M003);
    assert_eq!(
        f.title,
        "the Stripe object type \"customer\" has two tables for the connected accounts"
    );
    assert_eq!(
        f.fixes[1].code.as_ref().map(|c| c.text()),
        Some("accounts = \"platform\"")
    );
}

#[test]
fn one_object_type_can_have_a_platform_table_and_a_connected_table() {
    let mut m = customers("");
    let mut t = m.tables[0].clone();
    t.table = "billing.connect_customers".into();
    t.accounts = Some("connected".into());
    t.columns.push(ColumnMapping {
        column: "account".into(),
        system: Some("account".into()),
        ..ColumnMapping::default()
    });
    m.tables.push(t);
    let c = check(&m);
    assert!(c.report.findings.is_empty(), "{}", c.report);
    let r = &c.resolved.tables;
    assert_eq!(
        (r[0].accounts, r[0].upsert_key()),
        (Accounts::Platform, vec!["id"])
    );
    assert_eq!(
        (r[1].accounts, r[1].upsert_key()),
        (Accounts::Connected, vec!["account", "id"])
    );
}

#[test]
fn m004_table_name_with_two_dots() {
    let c = check(&one_table("customer", "a.b.c", CUSTOMER_COLUMNS));
    assert_text(
        &only(&c, Code::M004),
        r##"error[M004]: the name of the table is not valid

  table    a.b.c                    (Stripe object: customer)

  A table name has the form "schema.table" or "table". The name "a.b.c" has more than one dot.

  To fix this, change the name of the table in the mapping."##,
    );
}

#[test]
fn m004_column_name_longer_than_63_bytes() {
    let c = check(&customers(&format!(
        "{{ column = \"{}\", field = \"name\" }}",
        "x".repeat(64)
    )));
    assert_text(
        &only(&c, Code::M004),
        r##"error[M004]: the name of the column is not valid

  table    billing.customers        (Stripe object: customer)
  column   xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx

  The name "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" has 64 bytes. Postgres
  allows at most 63 bytes. It cuts a longer name without an error, so the engine and the database
  use different names.

  To fix this, change the name of the column in the mapping."##,
    );
}

#[test]
fn m005_duplicate_column() {
    let c = check(&customers(r#"{ column = "email", field = "name" }"#));
    assert_text(
        &only(&c, Code::M005),
        r##"error[M005]: the column "email" is in the table twice

  table    billing.customers        (Stripe object: customer)
  column   email

  Each column of a table gets its value from one source.

  To fix this, remove one of the two columns from the mapping, or give it a different name."##,
    );
}

#[test]
fn m006_both_field_and_system() {
    let c = check(&customers(
        r#"{ column = "x", field = "name", system = "id" }"#,
    ));
    assert_text(
        &only(&c, Code::M006),
        r##"error[M006]: the column "x" has both "field" and "system"

  table    billing.customers        (Stripe object: customer)
  column   x

  Each column gets its value from one source: a Stripe field ("field") or a system column
  ("system").

  To fix this, do one of these:
    1. Keep the Stripe field:
         { column = "x", field = "name" }
    2. Keep the system column:
         { column = "x", system = "id" }"##,
    );
}

#[test]
fn m006_no_source() {
    let c = check(&customers(r#"{ column = "x" }"#));
    assert_text(
        &only(&c, Code::M006),
        r##"error[M006]: the column "x" has no source

  table    billing.customers        (Stripe object: customer)
  column   x

  Each column gets its value from one source: a Stripe field ("field") or a system column
  ("system").

  To fix this, do one of these:
    1. Give the column a Stripe field:
         { column = "x", field = "<field path>" }
    2. Give the column a system column:
         { column = "x", system = "<system column>" }"##,
    );
}

#[test]
fn m007_unknown_system_column() {
    let c = check(&customers(r#"{ column = "x", system = "fetchd_at" }"#));
    assert_text(
        &only(&c, Code::M007),
        r##"error[M007]: the system column "fetchd_at" is not known

  table    billing.customers        (Stripe object: customer)
  column   x
  system   fetchd_at

  Did you mean "fetched_at"?

  To fix this, change the system column of the column "x" in the mapping:
    { column = "x", system = "fetched_at" }"##,
    );
}

#[test]
fn m008_seq_is_required() {
    let c = check(&one_table(
        "customer",
        "billing.customers",
        r#"{ column = "id", system = "id" }"#,
    ));
    assert_text(
        &only(&c, Code::M008),
        r##"error[M008]: the table "billing.customers" does not map the system column "seq"

  table    billing.customers        (Stripe object: customer)

  The engine writes an ordering number in the system column "seq". It uses it so that an old state
  of an object never replaces a newer state.

  To fix this, add this column to the table in the mapping:
    { column = "seq", system = "seq" }"##,
    );
}

#[test]
fn m008_account_is_required_on_a_connected_table() {
    let c = check(&connected(customers("")));
    assert_text(
        &only(&c, Code::M008),
        r##"error[M008]: the table "billing.customers" does not map the system column "account"

  table    billing.customers        (Stripe object: customer, connected accounts)

  The table holds the objects of the connected accounts. The key of each row includes the account,
  so the table must map the system column "account".

  To fix this, add this column to the table in the mapping:
    { column = "account", system = "account" }"##,
    );
}

#[test]
fn m010_unknown_kind_of_account() {
    let c = {
        let mut m = customers("");
        m.tables[0].accounts = Some("conected".into());
        check(&m)
    };
    assert_text(
        &only(&c, Code::M010),
        r##"error[M010]: the kind of account "conected" is not known

  table    billing.customers        (Stripe object: customer)
  accounts conected

  The key "accounts" of a table chooses the account of the objects in the table: "platform" (the
  default) or "connected".

  Did you mean "connected"?

  To fix this, change the kind of account of the table in the mapping:
    accounts = "connected""##,
    );
    assert!(c.resolved.tables.is_empty());
}

#[test]
fn an_unknown_kind_of_account_gives_no_m003_m008_or_m011() {
    for with_account in [false, true] {
        let mut m = customers("");
        let mut t = m.tables[0].clone();
        t.table = "billing.other".into();
        t.accounts = Some("both".into());
        if with_account {
            t.columns.push(ColumnMapping {
                column: "account".into(),
                system: Some("account".into()),
                ..ColumnMapping::default()
            });
        }
        m.tables.push(t);
        let c = check(&m);
        let codes: Vec<Code> = c.report.findings.iter().map(|f| f.code).collect();
        assert_eq!(codes, vec![Code::M010], "{}", c.report);
        // No kind of account is close to "both": the message lists them all, with no fix.
        let f = only(&c, Code::M010);
        assert!(
            f.explanation
                .ends_with("These are the kinds of account: platform, connected."),
            "{f}"
        );
        assert!(f.fixes.is_empty());
    }
}

#[test]
fn m011_a_platform_table_maps_the_account() {
    let c = check(&customers(r#"{ column = "acct", system = "account" }"#));
    assert_text(
        &only(&c, Code::M011),
        r##"error[M011]: the platform table "billing.customers" maps the system column "account"

  table    billing.customers        (Stripe object: customer)
  column   acct

  The table has no key "accounts", so it holds the objects of the platform account. These objects
  have no connected account, so the engine has no value to write to the column.

  To fix this, do one of these:
    1. Remove the column "acct" from the mapping.
    2. If the table holds the objects of the connected accounts, set this in the table:
         accounts = "connected""##,
    );
    assert_eq!(only(&c, Code::M011).column.as_deref(), Some("acct"));
    assert!(c.resolved.tables.is_empty());
}

#[test]
fn m011_names_the_kind_of_account_that_the_mapping_states() {
    let mut m = customers(r#"{ column = "acct", system = "account" }"#);
    m.tables[0].accounts = Some("platform".into());
    let f = only(&check(&m), Code::M011);
    assert!(
        f.explanation
            .starts_with("The key \"accounts\" of the table is \"platform\""),
        "{f}"
    );
}

#[test]
fn m302_the_account_must_be_not_null() {
    let c = check(&connected(customers(
        r#"{ column = "account", system = "account", nullable = true }"#,
    )));
    assert_eq!(only(&c, Code::M302).column.as_deref(), Some("account"));
}

#[test]
fn the_mapping_reads_the_kind_of_account() {
    let m: Mapping = toml::from_str(
        r#"api_version = "2026-11-18.endive"
[[tables]]
object = "customer"
table = "a"
accounts = "connected"
columns = []
[[tables]]
object = "customer"
table = "b"
columns = []
"#,
    )
    .unwrap();
    assert_eq!(m.tables[0].accounts.as_deref(), Some("connected"));
    assert_eq!(m.tables[1].accounts, None);
    // An absent kind of account stays absent when the mapping is written.
    let text = toml::to_string(&m.tables[1]).unwrap();
    assert!(!text.contains("accounts"), "{text}");
}

#[test]
fn m009_system_column_mapped_twice() {
    let c = check(&customers(r#"{ column = "id2", system = "id" }"#));
    assert_text(
        &only(&c, Code::M009),
        r##"error[M009]: the system column "id" is mapped twice

  table    billing.customers        (Stripe object: customer)
  column   id2

  The columns "id" and "id2" both get the system column "id". A table can map each system column
  once.

  To fix this, remove the column "id2" from the mapping."##,
    );
}

#[test]
fn m101_unknown_field() {
    let c = check(&customers(r#"{ column = "x", field = "emial" }"#));
    assert_text(
        &only(&c, Code::M101),
        r##"error[M101]: the Stripe object "customer" has no field "emial"

  table    billing.customers        (Stripe object: customer)
  column   x
  field    emial
           ^^^^^ not found in "customer" (API version 2026-11-18.endive)

  Did you mean "email"?

  To fix this, change the source of the column "x" in the mapping:
    { column = "x", field = "email" }"##,
    );
}

#[test]
fn m101_unknown_nested_field() {
    let c = check(&customers(
        r#"{ column = "x", field = "invoice_settings.fotter" }"#,
    ));
    assert_text(
        &only(&c, Code::M101),
        r##"error[M101]: the field "invoice_settings" has no field "fotter"

  table    billing.customers        (Stripe object: customer)
  column   x
  field    invoice_settings.fotter
                            ^^^^^^ not found in "invoice_settings" (API version 2026-11-18.endive)

  Did you mean "footer"?

  To fix this, change the source of the column "x" in the mapping:
    { column = "x", field = "invoice_settings.footer" }"##,
    );
}

#[test]
fn m102_path_into_a_list() {
    let c = check(&one_table(
        "invoice",
        "billing.invoices",
        r#"{ column = "id", system = "id" }, { column = "seq", system = "seq" }, { column = "x", field = "lines.data" }"#,
    ));
    assert_text(
        &only(&c, Code::M102),
        r##"error[M102]: the field path "lines.data" goes into the array "lines"

  table    billing.invoices         (Stripe object: invoice)
  column   x
  field    lines.data
                 ^^^^ "lines" is an array (API version 2026-11-18.endive)

  A path cannot go into an array or a list: there is no syntax for an item. A column can hold the
  whole array as JSON. The engine fetches all the items of a list before it writes the row.

  To fix this, map the whole array to a JSON column:
    { column = "x", field = "lines", type = "jsonb" }"##,
    );
}

#[test]
fn m102_path_into_an_array() {
    let c = check(&one_table(
        "checkout.session",
        "s",
        r#"{ column = "id", system = "id" }, { column = "seq", system = "seq" }, { column = "x", field = "payment_method_types.x" }"#,
    ));
    assert_text(
        &only(&c, Code::M102),
        r##"error[M102]: the field path "payment_method_types.x" goes into the array "payment_method_types"

  table    public.s                 (Stripe object: checkout.session)
  column   x
  field    payment_method_types.x
                                ^ "payment_method_types" is an array (API version 2026-11-18.endive)

  A path cannot go into an array or a list: there is no syntax for an item. A column can hold the
  whole array as JSON. The engine fetches all the items of a list before it writes the row.

  To fix this, map the whole array to a JSON column:
    { column = "x", field = "payment_method_types", type = "jsonb" }"##,
    );
}

#[test]
fn m103_path_through_a_reference() {
    let c = check(&customers(
        r#"{ column = "x", field = "default_source.id" }"#,
    ));
    assert_text(
        &only(&c, Code::M103),
        r##"error[M103]: the field path "default_source.id" goes through the reference "default_source"

  table    billing.customers        (Stripe object: customer)
  column   x
  field    default_source.id
                          ^^ "default_source" is a reference (API version 2026-11-18.endive)

  "default_source" is a reference to a bank_account, a card or a source. The engine does not expand
  references, so a path cannot go into the referenced object. The reference itself gives the ID.

  To fix this, map the reference. The column gets the ID:
    { column = "x", field = "default_source" }"##,
    );
}

#[test]
fn m104_path_into_text() {
    let c = check(&customers(r#"{ column = "x", field = "email.domain" }"#));
    assert_text(
        &only(&c, Code::M104),
        r##"error[M104]: the field "email" has no fields

  table    billing.customers        (Stripe object: customer)
  column   x
  field    email.domain
                 ^^^^^^ "email" is not an object (API version 2026-11-18.endive)

  "email" is a value of the kind: text, at most 5000 characters. Only an object has fields.

  To fix this, map the field itself:
    { column = "x", field = "email" }"##,
    );
}

#[test]
fn m105_map_key_without_quotes() {
    let c = check(&customers(
        r#"{ column = "x", field = "metadata[order_id]" }"#,
    ));
    assert_text(
        &only(&c, Code::M105),
        r##"error[M105]: the field path "metadata[order_id]" is not valid

  table    billing.customers        (Stripe object: customer)
  column   x
  field    metadata[order_id]
                    ^ here

  A map key must be in double quotes, for example metadata["order_id"].

  A path has field names separated by dots, and map keys in brackets and double quotes. For example:
  invoice_settings.default_payment_method, metadata["order_id"].

  To fix this, correct the field path of the column "x" in the mapping."##,
    );
}

#[test]
fn m105_map_key_with_a_dot() {
    let c = check(&customers(
        r#"{ column = "x", field = "metadata.order_id" }"#,
    ));
    assert_text(
        &only(&c, Code::M105),
        r##"error[M105]: the field path "metadata.order_id" is not valid

  table    billing.customers        (Stripe object: customer)
  column   x
  field    metadata.order_id
                    ^^^^^^^^ "metadata" is a map (API version 2026-11-18.endive)

  "metadata" is a map. Write a key of a map in brackets and double quotes.

  To fix this, change the source of the column "x" in the mapping:
    { column = "x", field = "metadata[\"order_id\"]" }"##,
    );
}

#[test]
fn m105_field_in_brackets() {
    let c = check(&customers(
        r#"{ column = "x", field = "invoice_settings[\"footer\"]" }"#,
    ));
    assert_text(
        &only(&c, Code::M105),
        r##"error[M105]: the field path "invoice_settings["footer"]" is not valid

  table    billing.customers        (Stripe object: customer)
  column   x
  field    invoice_settings["footer"]
                           ^^^^^^^^^^
           "invoice_settings" is an object (API version 2026-11-18.endive)

  "invoice_settings" is an object, not a map. Use a dot for a field.

  To fix this, change the source of the column "x" in the mapping:
    { column = "x", field = "invoice_settings.footer" }"##,
    );
}

#[test]
fn m106_bad_type_syntax() {
    let c = check(&customers(
        r#"{ column = "x", field = "name", type = "varchar(abc)" }"#,
    ));
    assert_text(
        &only(&c, Code::M106),
        r##"error[M106]: the type "varchar(abc)" of the column "x" is not valid

  table    billing.customers        (Stripe object: customer)
  column   x                        varchar(abc)

  "abc" in the parentheses is not a number.

  Write a Postgres type, for example "text", "bigint", "timestamptz" or "varchar(255)".

  To fix this, use the recommended type "text":
    { column = "x", field = "name", type = "text" }"##,
    );
}

#[test]
fn m201_unix_time_in_integer() {
    let c = check(&customers(
        r#"{ column = "created_at2", field = "created", type = "integer" }"#,
    ));
    assert_text(
        &only(&c, Code::M201),
        r##"error[M201]: the column "created_at2" cannot hold the Stripe field "created"

  table    billing.customers        (Stripe object: customer)
  column   created_at2              integer NOT NULL
  field    created                  Unix time, in seconds (API version 2026-11-18.endive)

  The type "integer" holds numbers up to 2147483647. Unix times become larger than that on
  2038-01-19. After that date, each write to this table fails.

  To fix this, do one of these:
    1. Use the type "timestamptz" (recommended). The engine writes the time as a timestamp.
         { column = "created_at2", field = "created", type = "timestamptz" }
    2. Use the type "bigint". The engine writes the number of seconds.
         { column = "created_at2", field = "created", type = "bigint" }"##,
    );
}

#[test]
fn m201_seq_in_integer() {
    let c = check(&one_table(
        "customer",
        "c",
        r#"{ column = "id", system = "id" }, { column = "seq", system = "seq", type = "integer" }"#,
    ));
    assert_text(
        &only(&c, Code::M201),
        r##"error[M201]: the column "seq" cannot hold the system column "seq"

  table    public.c                 (Stripe object: customer)
  column   seq                      integer NOT NULL
  system   seq                      an ordering number

  The ordering number needs at least the range of "bigint". The type "integer" does not have it.

  Each write to this table fails, or the value changes.

  To fix this, do one of these:
    1. Use the type "bigint" (recommended). It holds the ordering number.
         { column = "seq", system = "seq", type = "bigint" }
    2. Use the type "numeric". It holds the ordering number.
         { column = "seq", system = "seq", type = "numeric" }"##,
    );
}

#[test]
fn m202_amount_in_integer() {
    let c = check(&customers(
        r#"{ column = "x", field = "balance", type = "integer" }"#,
    ));
    assert_text(
        &only(&c, Code::M202),
        r##"warning[M202]: the type of the column "x" can be too small for the Stripe field "balance"

  table    billing.customers        (Stripe object: customer)
  column   x                        integer
  field    balance                  integer (API version 2026-11-18.endive)

  The type "integer" holds numbers up to 2147483647. Amounts in currencies such as JPY or IDR can be
  larger. A larger value makes the write fail.

  To fix this, do one of these:
    1. Use the recommended type "bigint":
         { column = "x", field = "balance", type = "bigint" }
    2. Keep the type, if you know that all the values fit."##,
    );
}

#[test]
fn m301_the_example_of_the_design() {
    // invoice_settings is not required (level 2); default_payment_method is nullable (level 1).
    let c = check(&customers(
        r#"{ column = "x", field = "invoice_settings.default_payment_method", nullable = false }"#,
    ));
    assert_text(
        &only(&c, Code::M301),
        r##"error[M301]: the column "x" is NOT NULL, but the Stripe field can be null

  table    billing.customers        (Stripe object: customer)
  column   x                        text NOT NULL
  field    invoice_settings.default_payment_method
                            ^^^^^^^^^^^^^^^^^^^^^^ can be null (API version 2026-11-18.endive)

  The Stripe API reference marks "default_payment_method" as nullable. It describes the field so:
  "ID of a payment method that's attached to the customer, to be used as the customer's default
  payment method for subscriptions and invoices." The engine cannot write null to a NOT NULL column,
  so the write fails.

  To fix this, do one of these:
    1. Let the column accept null. Set "nullable = true" in the mapping, or remove "nullable" and
       the check chooses it:
         { column = "x", field = "invoice_settings.default_payment_method", nullable = true }
    2. Map a field that always has a value."##,
    );
}

#[test]
fn m303_not_null_for_a_field_that_stripe_does_not_promise() {
    let c = check(&customers(
        r#"{ column = "b", field = "balance", nullable = false }"#,
    ));
    assert_text(
        &only(&c, Code::M303),
        r##"warning[M303]: the column "b" is NOT NULL, but Stripe does not promise to send the field

  table    billing.customers        (Stripe object: customer)
  column   b                        bigint NOT NULL
  field    balance
           ^^^^^^^ not always present (API version 2026-11-18.endive)

  The Stripe API reference does not mark "balance" as always present. Stripe sends most of these
  fields, but it leaves out some of them, for example fields that it sends only when you expand
  them. If Stripe leaves out the value, the engine writes null. A write of null to a NOT NULL column
  fails.

  To fix this, do one of these:
    1. Let the column accept null. Remove "nullable" from the column in the mapping:
         { column = "b", field = "balance" }
    2. Keep NOT NULL, if you know that Stripe always sends this field."##,
    );
}

#[test]
fn m301_nullable_field() {
    let c = check(&customers(
        r#"{ column = "x", field = "email", nullable = false }"#,
    ));
    assert_text(
        &only(&c, Code::M301),
        r##"error[M301]: the column "x" is NOT NULL, but the Stripe field can be null

  table    billing.customers        (Stripe object: customer)
  column   x                        text NOT NULL
  field    email
           ^^^^^ can be null (API version 2026-11-18.endive)

  The Stripe API reference marks "email" as nullable. It describes the field so: "The customer's
  email address." The engine cannot write null to a NOT NULL column, so the write fails.

  To fix this, do one of these:
    1. Let the column accept null. Set "nullable = true" in the mapping, or remove "nullable" and
       the check chooses it:
         { column = "x", field = "email", nullable = true }
    2. Map a field that always has a value."##,
    );
}

#[test]
fn m301_map_key() {
    let c = check(&one_table(
        "charge",
        "c",
        r#"{ column = "id", system = "id" }, { column = "seq", system = "seq" }, { column = "x", field = "metadata[\"a.b\"]", nullable = false }"#,
    ));
    assert_text(
        &only(&c, Code::M301),
        r##"error[M301]: the column "x" is NOT NULL, but the Stripe field can be null

  table    public.c                 (Stripe object: charge)
  column   x                        text NOT NULL
  field    metadata["a.b"]
                   ^^^^^^^ can be null (API version 2026-11-18.endive)

  A map can have no value for the key "a.b" in "metadata". The engine cannot write null to a NOT
  NULL column, so the write fails.

  To fix this, do one of these:
    1. Let the column accept null. Set "nullable = true" in the mapping, or remove "nullable" and
       the check chooses it:
         { column = "x", field = "metadata[\"a.b\"]", nullable = true }
    2. Map a field that always has a value."##,
    );
}

#[test]
fn m302_seq_accepts_null() {
    let c = check(&one_table(
        "customer",
        "c",
        r#"{ column = "id", system = "id" }, { column = "seq", system = "seq", nullable = true }"#,
    ));
    assert_text(
        &only(&c, Code::M302),
        r##"error[M302]: the column "seq" must be NOT NULL, but the mapping lets it accept null

  table    public.c                 (Stripe object: customer)
  column   seq
  system   seq

  The engine always writes a value to the system column "seq" (an ordering number). The column must
  be NOT NULL.

  To fix this, remove "nullable" from the column in the mapping:
    { column = "seq", system = "seq" }"##,
    );
}

#[test]
fn m302_deleted_at_not_null() {
    let c = check(&one_table(
        "customer",
        "c",
        r#"{ column = "id", system = "id" }, { column = "seq", system = "seq" }, { column = "d", system = "deleted_at", nullable = false }"#,
    ));
    assert_text(
        &only(&c, Code::M302),
        r##"error[M302]: the column "d" must accept null, but the mapping makes it NOT NULL

  table    public.c                 (Stripe object: customer)
  column   d
  system   deleted_at

  The system column "deleted_at" is null until the engine sees the delete of the object. With NOT
  NULL, each write of an object that is not deleted fails.

  To fix this, remove "nullable" from the column in the mapping:
    { column = "d", system = "deleted_at" }"##,
    );
}

#[test]
fn m401_deleted_at_for_a_type_that_is_never_deleted() {
    let c = check(&one_table(
        "charge",
        "c",
        r#"{ column = "id", system = "id" }, { column = "seq", system = "seq" }, { column = "d", system = "deleted_at" }"#,
    ));
    assert_text(
        &only(&c, Code::M401),
        r##"warning[M401]: Stripe never deletes objects of the type "charge"

  table    public.c                 (Stripe object: charge)
  column   d

  API version 2026-11-18.endive has no deleted form of "charge", so the engine never sees a delete.
  The column "d" is always null.

  To fix this, remove the column "d" from the mapping. Nothing else changes, because the engine
  never sees a delete of these objects."##,
    );
}

fn codes(c: &MappingCheck) -> Vec<Code> {
    c.report.findings.iter().map(|f| f.code).collect()
}

#[test]
fn a_required_system_column_with_another_problem_gives_no_m008() {
    let base = r#"{ column = "seq", system = "seq" }"#;
    let with = |id: &str| check(&one_table("customer", "c", &format!("{id}, {base}")));
    assert_eq!(
        codes(&with(
            r#"{ column = "id", system = "id", type = "varchar(abc)" }"#
        )),
        vec![Code::M106]
    );
    assert_eq!(
        codes(&with(r#"{ column = "id", system = "ID" }"#)),
        vec![Code::M007]
    );
    assert_eq!(codes(&with(r#"{ column = "id" }"#)), vec![Code::M006]);
    assert_eq!(
        codes(&with(r#"{ column = "id", system = "id", field = "id" }"#)),
        vec![Code::M006]
    );
}

#[test]
fn a_system_column_mapped_twice_gives_m009_also_when_the_second_has_another_problem() {
    let c = check(&customers(
        r#"{ column = "id2", system = "id", type = "varchar(abc)" }"#,
    ));
    assert_eq!(codes(&c), vec![Code::M009, Code::M106]);
}

#[test]
fn a_field_that_stripe_does_not_promise_accepts_null_by_default() {
    let c = check(&customers(r#"{ column = "b", field = "balance" }"#));
    assert!(c.report.findings.is_empty(), "{}", c.report);
    let col = c.resolved.tables[0]
        .columns
        .iter()
        .find(|c| c.name == "b")
        .unwrap()
        .clone();
    assert!(col.nullable);
    assert!(!col.source_can_be_null());
    assert!(col.source_may_be_absent());
}

#[test]
fn not_null_for_a_field_that_stripe_does_not_promise_is_a_warning() {
    let c = check(&customers(
        r#"{ column = "b", field = "balance", nullable = false }"#,
    ));
    assert_eq!(codes(&c), vec![Code::M303]);
    assert!(!c.report.has_errors());
    let col = c.resolved.tables[0]
        .columns
        .iter()
        .find(|c| c.name == "b")
        .unwrap()
        .clone();
    assert!(!col.nullable);
}

#[test]
fn titles_and_facts_wrap_at_100_characters() {
    let c = check(&customers(
        r#"{ column = "default_payment_method_id", field = "invoice_settings.default_payment_method", type = "bigint" }"#,
    ));
    let f = only(&c, Code::M201);
    let codes: Vec<&str> = f
        .fixes
        .iter()
        .filter_map(|x| x.code.as_ref())
        .map(|c| c.text())
        .collect();
    for line in f.to_string().lines() {
        let is_code = codes
            .iter()
            .any(|c| c.lines().any(|l| l == line.trim_start()));
        assert!(
            is_code || line.chars().count() <= 100,
            "line wider than 100: {line}\n{f}"
        );
    }
}

#[test]
fn a_syntax_error_at_a_non_ascii_character_gives_m105_and_no_panic() {
    for path in [
        "metadata[\\\"a\\\"]é",
        "metadata[é]",
        "metadata[\\\"a\\\"é",
        "é..b",
        "a.é[",
    ] {
        let c = check(&customers(&format!(
            "{{ column = \"x\", field = \"{path}\" }}"
        )));
        assert_eq!(codes(&c), vec![Code::M105], "{path}");
        let text = c.report.findings[0].to_string();
        assert!(text.contains('^'), "{text}");
    }
}

#[test]
fn a_valid_mapping_has_no_findings_and_resolves() {
    let c = check(&customers(""));
    assert!(c.report.findings.is_empty(), "{}", c.report);
    assert!(!c.report.has_errors());
    assert_eq!(
        c.report.to_string(),
        "billing.customers   OK\n\nFound no problems in 1 table."
    );
    let t = &c.resolved.tables[0];
    assert_eq!(
        (t.schema.as_str(), t.name.as_str(), t.object.as_str()),
        ("billing", "customers", "customer")
    );
    assert_eq!(t.qualified(), "billing.customers");
    assert_eq!(t.accounts, Accounts::Platform);
    assert_eq!(t.upsert_key(), vec!["id"]);
    assert!(t.soft_deletes());
    let col = |name: &str| t.columns.iter().find(|c| c.name == name).unwrap();
    // Defaults: the recommended type, and nullability from the source.
    assert_eq!(
        (
            col("created_at").pg_type.clone(),
            col("created_at").nullable
        ),
        (PgType::Timestamptz, false)
    );
    assert_eq!(
        (col("email").pg_type.clone(), col("email").nullable),
        (PgType::Text, true)
    );
    assert_eq!(
        (col("data").pg_type.clone(), col("data").nullable),
        (PgType::Jsonb, false)
    );
    assert_eq!(
        (col("cus_seq").pg_type.clone(), col("cus_seq").nullable),
        (PgType::BigInt, false)
    );
    assert_eq!(
        (
            col("deleted_at").pg_type.clone(),
            col("deleted_at").nullable
        ),
        (PgType::Timestamptz, true)
    );
    assert!(col("default_pm").source_can_be_null());
    assert!(!col("created_at").type_stated);
    assert!(
        matches!(&col("order_id").source, Source::Field(p) if p.segments == vec![
            Segment::Field("metadata".into()), Segment::Key("order_id".into())
        ])
    );
    assert_eq!(col("id").source, Source::System(SystemColumn::Id));
}

#[test]
fn the_user_can_choose_not_null_for_a_field_that_always_has_a_value() {
    let c = check(&customers(
        r#"{ column = "c2", field = "created", nullable = true }, { column = "l", field = "livemode", nullable = false }"#,
    ));
    assert!(c.report.findings.is_empty(), "{}", c.report);
    let t = &c.resolved.tables[0];
    assert!(t.columns.iter().find(|c| c.name == "c2").unwrap().nullable);
    assert!(!t.columns.iter().find(|c| c.name == "l").unwrap().nullable);
}

#[test]
fn a_stated_type_is_kept() {
    let c = check(&customers(
        r#"{ column = "c2", field = "created", type = "bigint" }"#,
    ));
    assert!(c.report.findings.is_empty(), "{}", c.report);
    let col = c.resolved.tables[0]
        .columns
        .iter()
        .find(|c| c.name == "c2")
        .unwrap()
        .clone();
    assert_eq!(col.pg_type, PgType::BigInt);
    assert!(col.type_stated);
}

#[test]
fn a_type_that_is_not_built_in_gives_no_finding_in_stage_1() {
    let c = check(&customers(
        r#"{ column = "s", field = "tax_exempt", type = "billing.tax_exempt" }"#,
    ));
    assert!(c.report.findings.is_empty(), "{}", c.report);
}

#[test]
fn hard_deletes_when_deleted_at_is_not_mapped() {
    let c = check(&one_table(
        "customer",
        "customers",
        r#"{ column = "id", system = "id" }, { column = "seq", system = "seq" }"#,
    ));
    assert!(c.report.findings.is_empty(), "{}", c.report);
    let t = &c.resolved.tables[0];
    assert!(!t.soft_deletes());
    assert_eq!(t.qualified(), "public.customers");
}

#[test]
fn a_connected_table_puts_the_account_in_the_upsert_key() {
    let m = connected(customers(r#"{ column = "acct", system = "account" }"#));
    let c = check(&m);
    assert!(c.report.findings.is_empty(), "{}", c.report);
    assert_eq!(c.resolved.tables[0].accounts, Accounts::Connected);
    assert_eq!(c.resolved.tables[0].upsert_key(), vec!["acct", "id"]);
}

#[test]
fn a_table_with_an_error_is_not_resolved_and_the_others_are() {
    let mut m = customers(r#"{ column = "x", field = "emial" }"#);
    let mut ok = one_table(
        "invoice",
        "billing.invoices",
        r#"{ column = "id", system = "id" }, { column = "seq", system = "seq" }, { column = "lines", field = "lines" }"#,
    );
    m.tables.push(ok.tables.remove(0));
    let c = check(&m);
    assert_eq!(c.resolved.tables.len(), 1);
    assert_eq!(c.resolved.tables[0].object, "invoice");
    assert_eq!(c.report.errors_for("billing.customers").count(), 1);
    assert_eq!(c.report.errors_for("billing.invoices").count(), 0);
    assert!(c.report.to_string().ends_with(
        "billing.customers   1 error\nbilling.invoices    OK\n\nFound 1 error in 1 of 2 tables."
    ));
}

#[test]
fn a_warning_does_not_stop_a_table_from_resolving() {
    let c = check(&customers(
        r#"{ column = "b", field = "balance", type = "integer" }"#,
    ));
    assert!(!c.report.has_errors());
    assert_eq!(c.report.findings.len(), 1);
    assert_eq!(c.resolved.tables.len(), 1);
}

#[test]
fn all_problems_are_reported_at_once_and_sorted() {
    let m = one_table(
        "customer",
        "c",
        r#"{ column = "b", field = "balance", type = "integer" },
           { column = "a", field = "emial" },
           { column = "x", field = "created", type = "integer" },
           { column = "id", system = "id" }"#,
    );
    let c = check(&m);
    let codes: Vec<(Code, Option<&str>)> = c
        .report
        .findings
        .iter()
        .map(|f| (f.code, f.column.as_deref()))
        .collect();
    assert_eq!(
        codes,
        vec![
            (Code::M008, None),
            (Code::M202, Some("b")),
            (Code::M101, Some("a")),
            (Code::M201, Some("x")),
        ]
    );
    assert!(c.resolved.tables.is_empty());
}

#[test]
fn errors_come_before_warnings_in_one_column() {
    let c = check(&customers(
        r#"{ column = "b", field = "email", type = "varchar(10)", nullable = false }"#,
    ));
    let found: Vec<(Code, Level)> = c
        .report
        .findings
        .iter()
        .map(|f| (f.code, f.level))
        .collect();
    assert_eq!(
        found,
        vec![(Code::M301, Level::Error), (Code::M202, Level::Warning)]
    );
}

#[test]
fn the_structured_form_has_all_the_parts() {
    let c = check(&customers(
        r#"{ column = "x", field = "created", type = "integer" }"#,
    ));
    let json = serde_json::to_value(&c.report).unwrap();
    let f = &json["findings"][0];
    assert_eq!(f["code"], "M201");
    assert_eq!(f["level"], "error");
    assert_eq!(f["table"], "billing.customers");
    assert_eq!(f["column"], "x");
    assert_eq!(f["facts"][0][0], "table");
    assert_eq!(f["fixes"][0]["code"]["kind"], "mapping");
    assert_eq!(
        f["fixes"][0]["code"]["text"],
        r#"{ column = "x", field = "created", type = "timestamptz" }"#
    );
    assert!(f.get("order").is_none());
    assert_eq!(json["tables"][0], "billing.customers");
}

/// The TOML example of design section 4.1.
const DESIGN_EXAMPLE: &str = r#"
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
"#;

#[test]
fn the_design_example_parses_from_toml() {
    let m: Mapping = toml::from_str(DESIGN_EXAMPLE).unwrap();
    assert_eq!(m.api_version, "2026-11-18.endive");
    let t = &m.tables[0];
    assert_eq!(
        (t.object.as_str(), t.table.as_str()),
        ("customer", "billing.customers")
    );
    assert_eq!(t.columns.len(), 9);
    assert_eq!(
        t.columns[6],
        ColumnMapping {
            column: "email".into(),
            field: Some("email".into()),
            system: None,
            pg_type: Some("varchar(255)".into()),
            nullable: None,
        }
    );
    assert_eq!(
        t.columns[7].field.as_deref(),
        Some(r#"metadata["order_id"]"#)
    );
    assert_eq!(t.columns[0].system.as_deref(), Some("id"));
    // The example checks with one warning: varchar(255) is shorter than the 5000 of "email".
    let c = check(&m);
    let codes: Vec<Code> = c.report.findings.iter().map(|f| f.code).collect();
    assert_eq!(codes, vec![Code::M202]);
}

#[test]
fn the_mapping_round_trips_through_json_and_toml() {
    let m: Mapping = toml::from_str(DESIGN_EXAMPLE).unwrap();
    let json = serde_json::to_string(&m).unwrap();
    assert!(json.contains(r#""type":"varchar(255)""#));
    assert!(!json.contains("nullable"));
    assert_eq!(serde_json::from_str::<Mapping>(&json).unwrap(), m);
    let toml_text = toml::to_string(&m).unwrap();
    assert_eq!(toml::from_str::<Mapping>(&toml_text).unwrap(), m);
}

#[test]
fn an_unknown_key_in_the_mapping_is_rejected() {
    let bad = DESIGN_EXAMPLE.replace(r#"type = "varchar(255)""#, r#"typ = "varchar(255)""#);
    let err = toml::from_str::<Mapping>(&bad).unwrap_err().to_string();
    assert!(err.contains("typ"), "{err}");
}
