//! The catalog query on a real Postgres (design section 10): postgres:14 and postgres:18 in
//! Docker. It also applies the generated DDL and the SQL of some fixes.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::*;
use ductkit_sync_mapping::*;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use tokio_postgres::{Client, NoTls};

async fn start(version: &str) -> (ContainerAsync<GenericImage>, Client) {
    let container = GenericImage::new("postgres", version)
        .with_exposed_port(5432.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_startup_timeout(Duration::from_secs(180))
        .start()
        .await
        .expect("the Postgres container starts");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("the port is mapped");
    // The entrypoint starts a temporary server first. Wait for the real server.
    for _ in 0..480 {
        if let Ok(client) = connect(port, "postgres").await {
            return (container, client);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the Postgres server does not accept connections");
}

async fn connect(port: u16, user: &str) -> Result<Client, tokio_postgres::Error> {
    let (client, connection) = tokio_postgres::Config::new()
        .host("127.0.0.1")
        .port(port)
        .user(user)
        .password("postgres")
        .dbname("postgres")
        .connect(NoTls)
        .await?;
    tokio::spawn(connection);
    Ok(client)
}

/// Runs CATALOG_QUERY for the tables and parses the result.
async fn read_catalog(client: &Client, tables: &[String]) -> Catalog {
    let sql = format!("SELECT q::text FROM ({CATALOG_QUERY}) AS s(q)");
    let row = client
        .query_one(&sql, &[&tables])
        .await
        .expect("the catalog query runs");
    let json: String = row.get(0);
    Catalog::from_json(&json).expect("the result parses")
}

/// A mapping with two tables: customers (soft deletes, connected accounts) and invoices (hard
/// deletes, platform account).
fn two_tables() -> Mapping {
    let mut m = customers(
        r#"{ column = "acct", system = "account" }, { column = "balance", field = "balance" }"#,
    );
    let inv = one_table(
        "invoice",
        "billing.invoices",
        r#"{ column = "id", system = "id" },
           { column = "seq", system = "seq" },
           { column = "synced_at", system = "synced_at" },
           { column = "api_version", system = "api_version" },
           { column = "amount_due", field = "amount_due" },
           { column = "status", field = "status" },
           { column = "lines", field = "lines" },
           { column = "paid_at", field = "status_transitions.paid_at" },
           { column = "currency", field = "currency" },
           { column = "customer", field = "customer" }"#,
    );
    m.tables[0].accounts = Some("connected".into());
    m.tables.extend(inv.tables);
    m
}

async fn run(version: &str) {
    let (_container, admin) = start(version).await;
    let mapping = two_tables();
    let checked = check_mapping(&mapping);
    assert!(checked.report.findings.is_empty(), "{}", checked.report);
    let resolved = checked.resolved;
    let tables = resolved.catalog_tables();

    // No table yet: D001 for each table.
    let empty = read_catalog(&admin, &tables).await;
    assert_eq!(empty.role, "postgres");
    let report = resolved.check_database(&empty);
    let codes: Vec<Code> = report.findings.iter().map(|f| f.code).collect();
    assert_eq!(codes, vec![Code::D001, Code::D001], "{report}");

    // The generated DDL runs, and then stage 2 finds no problem.
    admin.batch_execute("CREATE SCHEMA billing").await.unwrap();
    admin
        .batch_execute(&resolved.ddl())
        .await
        .expect("the generated DDL runs");
    let catalog = read_catalog(&admin, &tables).await;
    let report = resolved.check_database(&catalog);
    assert!(report.findings.is_empty(), "{report}\n{catalog:#?}");

    // The catalog has what the DDL made.
    let customers = catalog
        .tables
        .iter()
        .find(|t| t.name == "customers")
        .unwrap();
    assert_eq!(customers.kind, "r");
    let id = customers.columns.iter().find(|c| c.name == "id").unwrap();
    assert_eq!(
        (id.type_name.as_str(), id.type_kind.as_str(), id.not_null),
        ("text", "b", true)
    );
    let created = customers
        .columns
        .iter()
        .find(|c| c.name == "created_at")
        .unwrap();
    assert_eq!(created.type_name, "timestamp with time zone");
    let pkey = &customers.indexes[0];
    assert!(pkey.unique && pkey.primary && pkey.immediate && !pkey.partial && !pkey.expression);
    assert_eq!(pkey.columns, vec!["acct".to_string(), "id".to_string()]);
    let invoices = catalog
        .tables
        .iter()
        .find(|t| t.name == "invoices")
        .unwrap();
    assert_eq!(invoices.indexes[0].columns, vec!["id".to_string()]);
    assert!(customers.privileges.select && customers.privileges.delete);

    // The features of section 8, on a table of their own.
    admin
        .batch_execute(
            r#"
            CREATE TYPE billing.tax_exempt AS ENUM ('none', 'exempt', 'reverse');
            CREATE DOMAIN billing.email AS text NOT NULL CHECK (VALUE <> '');
            CREATE TABLE billing.features (
                id text NOT NULL,
                ident bigint GENERATED ALWAYS AS IDENTITY,
                gen bigint GENERATED ALWAYS AS (1) STORED,
                te billing.tax_exempt,
                mail billing.email,
                amount integer CHECK (amount > 0),
                d bigint DEFAULT 1,
                cust text,
                cust_acct text,
                FOREIGN KEY (cust_acct, cust) REFERENCES billing.customers (acct, id),
                acct text
            );
            CREATE UNIQUE INDEX features_partial ON billing.features (id) WHERE amount > 0;
            CREATE UNIQUE INDEX features_lower ON billing.features (lower(id));
            ALTER TABLE billing.features
                ADD CONSTRAINT features_deferred UNIQUE (id, acct) DEFERRABLE INITIALLY DEFERRED;
            CREATE FUNCTION billing.noop() RETURNS trigger LANGUAGE plpgsql AS
                'BEGIN RETURN NEW; END';
            CREATE TRIGGER audit BEFORE INSERT ON billing.features
                FOR EACH ROW EXECUTE FUNCTION billing.noop();
            CREATE VIEW billing.customers_view AS SELECT * FROM billing.customers;
            CREATE TABLE billing.parts (id text NOT NULL) PARTITION BY LIST (id);
            CREATE TABLE public.features (id text);
            "#,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
    let wanted: Vec<String> = [
        "billing.features",
        "billing.customers_view",
        "billing.parts",
        "billing.nope",
    ]
    .map(String::from)
    .into();
    let cat = read_catalog(&admin, &wanted).await;
    let names: Vec<&str> = cat.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["customers_view", "features", "parts"]);
    let kind = |n: &str| {
        cat.tables
            .iter()
            .find(|t| t.name == n)
            .unwrap()
            .kind
            .clone()
    };
    assert_eq!(
        (kind("customers_view").as_str(), kind("parts").as_str()),
        ("v", "p")
    );
    assert_eq!(
        cat.others,
        vec![OtherTable {
            schema: "public".into(),
            name: "features".into()
        }]
    );
    let f = cat.tables.iter().find(|t| t.name == "features").unwrap();
    let col = |n: &str| f.columns.iter().find(|c| c.name == n).unwrap().clone();
    assert_eq!(col("ident").identity, "a");
    assert!(col("gen").generated);
    assert!(!col("id").generated && col("id").identity.is_empty());
    assert_eq!(
        (col("te").type_name.as_str(), col("te").type_kind.as_str()),
        ("billing.tax_exempt", "e")
    );
    let mail = col("mail");
    assert_eq!(mail.type_kind, "d");
    assert_eq!(mail.base_type.as_deref(), Some("text"));
    assert_eq!(mail.base_type_kind.as_deref(), Some("b"));
    assert!(mail.domain_not_null && mail.domain_has_check && !mail.not_null);
    assert!(col("d").has_default);
    assert!(!col("amount").has_default);
    let index = |n: &str| f.indexes.iter().find(|i| i.name == n).unwrap().clone();
    assert!(index("features_partial").partial && index("features_partial").unique);
    assert!(index("features_lower").expression);
    assert!(index("features_lower").columns.is_empty());
    assert!(!index("features_deferred").immediate);
    assert_eq!(
        index("features_deferred").columns,
        vec!["id".to_string(), "acct".to_string()]
    );
    assert_eq!(f.checks.len(), 1);
    assert_eq!(f.checks[0].columns, vec!["amount".to_string()]);
    assert_eq!(f.foreign_keys.len(), 1);
    assert_eq!(
        f.foreign_keys[0].columns,
        vec!["cust_acct".to_string(), "cust".to_string()]
    );
    assert_eq!(f.triggers, vec!["audit".to_string()]);

    // Privileges, read as a role with only SELECT.
    admin
        .batch_execute(
            "CREATE ROLE engine LOGIN PASSWORD 'postgres';
             GRANT USAGE ON SCHEMA billing TO engine;
             GRANT SELECT ON billing.customers, billing.invoices TO engine;",
        )
        .await
        .unwrap();
    let port = _container.get_host_port_ipv4(5432).await.unwrap();
    let engine = connect(port, "engine").await.unwrap();
    let cat = read_catalog(&engine, &tables).await;
    assert_eq!(cat.role, "engine");
    let report = resolved.check_database(&cat);
    let d002: Vec<&Finding> = report
        .findings
        .iter()
        .filter(|f| f.code == Code::D002)
        .collect();
    assert_eq!(d002.len(), 2, "{report}");
    // The GRANT of each fix makes the finding go away.
    for f in &d002 {
        let sql = f.fixes[0].code.as_ref().unwrap().text().to_string();
        admin
            .batch_execute(&sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let report = resolved.check_database(&read_catalog(&engine, &tables).await);
    assert!(report.findings.is_empty(), "{report}");

    // The SQL of other fixes runs, and makes its finding go away.
    admin
        .batch_execute(
            "ALTER TABLE billing.invoices DROP CONSTRAINT invoices_pkey;
             ALTER TABLE billing.invoices ALTER COLUMN status TYPE billing.tax_exempt
                 USING 'none';
             ALTER TABLE billing.invoices ALTER COLUMN paid_at SET NOT NULL;
             ALTER TABLE billing.invoices ADD COLUMN tenant_id uuid NOT NULL;",
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
    let report = resolved.check_database(&read_catalog(&admin, &tables).await);
    let codes: Vec<Code> = report.findings.iter().map(|f| f.code).collect();
    assert_eq!(
        codes,
        vec![Code::D301, Code::D302, Code::D105, Code::D201],
        "{report}"
    );
    for f in &report.findings {
        let sql = f
            .fixes
            .iter()
            .find_map(|x| x.code.as_ref())
            .unwrap()
            .text()
            .to_string();
        let sql = sql.replace("'<value>'", "gen_random_uuid()");
        admin
            .batch_execute(&sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let report = resolved.check_database(&read_catalog(&admin, &tables).await);
    assert!(report.findings.is_empty(), "{report}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_catalog_query_on_postgres_14() {
    run("14").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_catalog_query_on_postgres_18() {
    run("18").await;
}
