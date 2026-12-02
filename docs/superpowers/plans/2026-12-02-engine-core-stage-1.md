# Sync engine stage 1 (core types, traits, rules, fakes, validation): implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task by task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `ductkit-core` holds every type, trait and pure rule the engine is built from, with an in-memory fake and a reusable contract test suite for each trait, and validates settings and mappings against the vendored Stripe schema.

**Architecture:**
- `crates/core` gains domain types, the pure rules of design section 5, the port traits of section 7, settings and mappings (section 8), and fakes behind a `test-util` feature.
- A new crate `crates/stripe-schema` holds a compact, generated index of the Stripe object shapes per API version, so core can check a mapping without parsing the 5 MB spec or depending on the mock.
- No engine tasks, no I/O, no SQLite, no relay. Those are stages 2 to 9, each with its own plan.

**Tech Stack:** Rust 2024, tokio, serde, serde_json (`preserve_order`), chrono, thiserror, async-trait.

**Spec:** `docs/superpowers/specs/2026-12-02-sync-engine-architecture-design.md`. Read sections 5, 7 and 8 before any task. Mock behaviour, where a task cites it: `docs/stripe-mock-spec.md`.

## Global Constraints

- **Every cargo command uses `-j 4`.** Higher job counts crash rustc on this machine.
- `cargo fmt --all` and `cargo clippy --workspace --all-targets -j 4 -- -D warnings` are clean before each commit.
- Dependency versions are declared once in the root `[workspace.dependencies]` and referenced with `dep.workspace = true`. Add a new one with `cargo add`, then move its version to the root.
- New crates: `cargo new --lib --vcs none --name ductkit-<name> crates/<name>`, then switch metadata to workspace inheritance.
- `ductkit-core` must not depend on `ductkit-stripe-mock`, not even as a dev-dependency in this stage.
- Every port trait is `Send + Sync`, uses `#[async_trait]`, and is object-safe. Each trait's file has a compile-time check `fn _object_safe(_: &dyn TheTrait) {}`.
- Every port method returns `Result<_, PortError>`; every error is classed transient or permanent (Task 1).
- Fakes and contract suites are gated `#[cfg(any(test, feature = "test-util"))]`, so the crate's own tests see them without a flag and other crates opt in.
- Timestamps are `chrono::DateTime<chrono::Utc>` under the alias `Timestamp`. Nothing reads the system clock except `SystemClock`.
- Work on branch `feat/engine-core`, created in place (no worktrees). Commit messages end with `Co-Authored-By: Claude Fable 5.2 <noreply@anthropic.com>`.
- Out of scope here, do not start: engine tasks and supervisor, status snapshot, observer fan-out, rate limiting, the HTTP Stripe client, `GET /v1/account` in the mock, SQLite, relay, agent.

## Review Focus

1. **A mapping path that goes through an expandable field** (`customer.email` on an invoice). Stripe returns an ID there unless expanded, so the column would always be empty. Validation rejects it and names the segment (Task 4).
2. **A fetched value that does not fit its column** (a string where the mapping says `BigInt`, an integer beyond `i64`). `project_row` returns an error naming the column; it never panics and never writes a wrong value (Task 4).
3. **Snapshots that differ only in key order.** They are equal, so the changed-at column must not move. A number written `1` versus `1.0` is a real difference (Task 6).
4. **A metadata key that contains a dot** (`metadata.order.id`). After a free-form map the rest of the path is one key, in both validation and projection (Tasks 3 and 4).
5. **An acknowledgement for an entity the store no longer has, or with a sequence above the stored one.** After a failover this is normal; it succeeds and changes nothing (Task 10).

---

### Task 1: Foundations (identifiers, errors, clock)

**Files:**
- Modify: `Cargo.toml` (workspace deps: add `async-trait`; add `ductkit-stripe-schema = { path = "crates/stripe-schema" }` in Task 3)
- Modify: `crates/core/Cargo.toml` (deps: `async-trait`, `chrono`, `serde`, `serde_json`, `thiserror`, `tokio`; feature `test-util = []`)
- Modify: `crates/core/src/lib.rs` (module declarations and re-exports; keep `version()`)
- Create: `crates/core/src/ids.rs`, `crates/core/src/error.rs`, `crates/core/src/time.rs`, `crates/core/src/fakes/mod.rs`, `crates/core/src/fakes/clock.rs`, `crates/core/src/fakes/faults.rs`

**Interfaces — Produces:**

```rust
// ids.rs — all derive Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize
pub struct AccountId(pub String);
pub struct PipelineId(pub String);
pub struct ApiVersion(pub String);
pub struct FencingToken(pub u64);   // Copy
pub struct Seq(pub u64);            // Copy
pub struct Generation(pub u32);     // Copy
#[non_exhaustive]
pub enum EntityType { Customer, Product, Price, Subscription, SubscriptionItem, Invoice, InvoiceLineItem } // Copy
impl EntityType {
    pub fn as_str(self) -> &'static str;                    // snake_case of the variant: "invoice_line_item"
    pub fn all() -> &'static [EntityType];
}
impl std::str::FromStr for EntityType { type Err = String; } // inverse of as_str; serde uses the same strings
pub struct EntityKey { pub account: AccountId, pub kind: EntityType, pub id: String }
pub enum Scope { Platform, Connected(AccountId) }

// error.rs
pub enum ErrorClass { Transient, Permanent }
pub enum PortErrorKind { Unavailable, Timeout, RateLimited { retry_after: Option<std::time::Duration> },
                         Unauthorized, NotPermitted, Fenced, Invalid, Other }
#[derive(thiserror::Error, Debug, Clone, PartialEq)]
#[error("{kind:?}: {message}")]
pub struct PortError { pub kind: PortErrorKind, pub message: String }
impl PortError {
    pub fn new(kind: PortErrorKind, message: impl Into<String>) -> Self;
    pub fn class(&self) -> ErrorClass; // Transient: Unavailable, Timeout, RateLimited. Permanent: the rest.
}

// time.rs
pub type Timestamp = chrono::DateTime<chrono::Utc>;
#[async_trait] pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
    async fn sleep(&self, d: std::time::Duration);
}
pub struct SystemClock;

// fakes/clock.rs
pub struct FakeClock; // Clone; clones share state
impl FakeClock {
    pub fn new(start: Timestamp) -> Self;
    pub fn advance(&self, d: std::time::Duration); // wakes every sleeper whose deadline has passed
}
// fakes/faults.rs — every later fake holds one and calls `check().await` first in each method
#[derive(Clone, Default)] pub struct Faults;
impl Faults {
    pub fn fail_next(&self, n: u32, error: PortError);
    pub fn calls(&self) -> u64;
    pub async fn check(&self) -> Result<(), PortError>; // counts the call; returns the queued error if any
}
```

- [ ] **Step 1: Create the branch and add dependencies.** `git checkout -b feat/engine-core`; `cargo add -p ductkit-core async-trait`, move its version to the root; add the other deps with `.workspace = true`; add `[dev-dependencies] tokio = { workspace = true }`.

- [ ] **Step 2: Write the failing tests** (unit tests in each file):

```rust
// ids.rs
#[test] fn entity_type_round_trips_through_its_string() {
    for t in EntityType::all() { assert_eq!(t.as_str().parse::<EntityType>().unwrap(), *t); }
    assert_eq!(EntityType::InvoiceLineItem.as_str(), "invoice_line_item");
    assert_eq!(serde_json::to_string(&EntityType::Customer).unwrap(), "\"customer\"");
    assert!("charge".parse::<EntityType>().is_err());
}
// error.rs
#[test] fn error_classes() {
    use PortErrorKind::*;
    for k in [Unavailable, Timeout, RateLimited { retry_after: None }] {
        assert_eq!(PortError::new(k, "x").class(), ErrorClass::Transient);
    }
    for k in [Unauthorized, NotPermitted, Fenced, Invalid, Other] {
        assert_eq!(PortError::new(k, "x").class(), ErrorClass::Permanent);
    }
}
// fakes/clock.rs
#[tokio::test] async fn fake_clock_sleep_resolves_only_after_advance() {
    let clock = FakeClock::new(t0());
    let c = clock.clone();
    let sleeper = tokio::spawn(async move { c.sleep(Duration::from_secs(10)).await; c.now() });
    tokio::task::yield_now().await;
    clock.advance(Duration::from_secs(9));
    tokio::task::yield_now().await;
    assert!(!sleeper.is_finished());
    clock.advance(Duration::from_secs(1));
    assert_eq!(sleeper.await.unwrap(), t0() + chrono::Duration::seconds(10));
}
// fakes/faults.rs
#[tokio::test] async fn faults_fail_the_next_n_calls_then_pass() {
    let f = Faults::default();
    f.fail_next(2, PortError::new(PortErrorKind::Timeout, "t"));
    assert!(f.check().await.is_err()); assert!(f.check().await.is_err());
    assert!(f.check().await.is_ok()); assert_eq!(f.calls(), 3);
}
```

- [ ] **Step 3: Run** `cargo test -p ductkit-core -j 4`. Expected: compile errors for the missing items.
- [ ] **Step 4: Implement** the items above.
- [ ] **Step 5: Run** `cargo test -p ductkit-core -j 4`. Expected: PASS. Run fmt and clippy.
- [ ] **Step 6: Commit** `feat(core): identifiers, port errors, clock and fake clock`.

---

### Task 2: Entity registry

**Files:**
- Create: `crates/core/src/registry.rs`

**Interfaces — Consumes:** `EntityType` (Task 1).

**Produces:**

```rust
pub enum Retrieve { Direct { path: &'static str }, None }          // path has "{id}"
pub enum List {
    TopLevel { path: &'static str, params: &'static [(&'static str, &'static str)] },
    OfParent { parent: EntityType, embedded_field: &'static str, path: &'static str }, // path has "{parent}"
}
pub struct EntityInfo {
    pub kind: EntityType,
    pub object: &'static str,                       // Stripe's `object` value
    pub retrieve: Retrieve,
    pub list: List,
    pub delete_events: &'static [&'static str],     // v1 event types that mean a real delete
}
pub fn info(kind: EntityType) -> &'static EntityInfo;
pub fn by_object(object: &str) -> Option<EntityType>;
pub fn children(kind: EntityType) -> Vec<EntityType>;              // types whose List is OfParent { parent: kind }
/// `event_type` may carry the thin-event prefix "v1.".
pub fn is_delete_event(kind: EntityType, event_type: &str) -> bool;
```

Table (the spec's values; `docs/stripe-mock-spec.md` sections 5.1 and 7.2):

| kind | object | retrieve | list | delete_events |
|------|--------|----------|------|---------------|
| Customer | `customer` | `/v1/customers/{id}` | TopLevel `/v1/customers` | `customer.deleted` |
| Product | `product` | `/v1/products/{id}` | TopLevel `/v1/products` | `product.deleted` |
| Price | `price` | `/v1/prices/{id}` | TopLevel `/v1/prices` | `price.deleted` |
| Subscription | `subscription` | `/v1/subscriptions/{id}` | TopLevel `/v1/subscriptions`, params `status=all` | none (`customer.subscription.deleted` is a cancel) |
| SubscriptionItem | `subscription_item` | `/v1/subscription_items/{id}` | OfParent Subscription, field `items`, `/v1/subscription_items?subscription={parent}` | none |
| Invoice | `invoice` | `/v1/invoices/{id}` | TopLevel `/v1/invoices` | `invoice.deleted` |
| InvoiceLineItem | `line_item` | None | OfParent Invoice, field `lines`, `/v1/invoices/{parent}/lines` | none |

Which entity an event names is read from the event's own `data.object.object` (v1) or `related_object.type` (v2), through `by_object`; the registry holds no event-prefix table.

- [ ] **Step 1: Write the failing tests:**

```rust
#[test] fn every_type_has_an_entry_and_objects_are_unique() {
    let mut seen = std::collections::HashSet::new();
    for t in EntityType::all() { assert_eq!(info(*t).kind, *t); assert!(seen.insert(info(*t).object)); }
    assert_eq!(by_object("line_item"), Some(EntityType::InvoiceLineItem));
    assert_eq!(by_object("charge"), None);
}
#[test] fn a_subscription_cancel_is_not_a_delete() {
    assert!(!is_delete_event(EntityType::Subscription, "customer.subscription.deleted"));
    assert!(is_delete_event(EntityType::Customer, "customer.deleted"));
    assert!(is_delete_event(EntityType::Customer, "v1.customer.deleted"));
    assert!(!is_delete_event(EntityType::Customer, "customer.updated"));
}
#[test] fn parents_and_children() {
    assert_eq!(children(EntityType::Subscription), vec![EntityType::SubscriptionItem]);
    assert_eq!(children(EntityType::Invoice), vec![EntityType::InvoiceLineItem]);
    assert!(children(EntityType::Customer).is_empty());
    assert!(matches!(info(EntityType::InvoiceLineItem).retrieve, Retrieve::None));
    assert!(matches!(info(EntityType::Subscription).list, List::TopLevel { params, .. } if params == [("status", "all")]));
}
```

- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 registry`. Expected: FAIL (missing module).
- [ ] **Step 3: Implement** `registry.rs` as a `static` table.
- [ ] **Step 4: Run** the tests. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): entity registry for the first seven types`.

---

### Task 3: Stripe schema index crate

**Files:**
- Create: `crates/stripe-schema/` (package `ductkit-stripe-schema`; deps `serde`, `serde_json`)
- Create: `crates/stripe-schema/src/lib.rs`
- Create: `crates/stripe-schema/index/2026-11-18.endive.json` (generated, committed)
- Create: `crates/stripe-schema/tests/index_codegen.rs`
- Modify: `Cargo.toml` (workspace dep), `CLAUDE.md` (crate list and the regenerate command)

**Interfaces — Produces:**

```rust
pub const INDEXED_OBJECTS: &[&str] =
    &["customer", "product", "price", "subscription", "subscription_item", "invoice", "line_item"];
pub fn supported_versions() -> &'static [&'static str];             // ["2026-11-18.endive"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind { String, Integer, UnixTime, Number, Boolean, Object, Array, Expandable, Mixed }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldShape { pub kind: FieldKind, pub nullable: bool }
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    UnknownVersion, UnknownObject,
    UnknownField { at: String },        // the first segment that does not exist
    ThroughExpandable { at: String },   // the path continues past an expandable field
    ThroughScalar { at: String },       // the path continues past a scalar, array or mixed field
    Found(FieldShape),
}
/// `path` is dot-separated object keys. After a free-form map (a schema with
/// `additionalProperties`), the whole remainder of the path is one key.
pub fn lookup(version: &str, object: &str, path: &str) -> Lookup;
```

**Index file.** One JSON object keyed by `object`. Each node is `{"k": <kind>, "n": true?, "f": {<name>: node}?, "m": node?}`: `k` is the kind in snake_case, `n` is present when nullable, `f` holds named fields of an object, `m` is the value shape of a free-form map. The crate embeds the file with `include_str!` and parses it once (`std::sync::OnceLock`).

**Generator rules** (in `tests/index_codegen.rs`, reading `../stripe-mock/openapi/spec3.json` relative to `CARGO_MANIFEST_DIR`, starting at `components.schemas.<object>`):
- `$ref` is followed. A `$ref` already on the current path becomes `{"k":"object"}` with no fields.
- `anyOf` carrying `x-expansionResources` → `expandable`; do not descend.
- `anyOf` with one member → that member. With several members of the same scalar kind → that kind. Otherwise → `mixed`; do not descend.
- `nullable: true` sets `n`.
- `type: string` (with or without `enum`) → `string`; `integer` with `format: unix-time` → `unix_time`; other `integer` → `integer`; `number` → `number`; `boolean` → `boolean`; `array` → `array` (no descent).
- `type: object` with `properties` → `object` with `f`; with an `additionalProperties` schema → `object` with `m`; with neither → `object`.
- Output is serialized with sorted keys and no whitespace, so it is deterministic.

With `DUCTKIT_REGEN=1` the test writes the file; without it the test fails if the file differs, printing the regenerate command: `DUCTKIT_REGEN=1 cargo test -p ductkit-stripe-schema --test index_codegen -j 4`.

- [ ] **Step 1: Create the crate** and switch it to workspace inheritance.

- [ ] **Step 2: Write the failing tests** in `src/lib.rs`. The expected shapes below are what the pinned spec is believed to say. If one disagrees with `spec3.json`, the spec wins: check that field in the spec, correct the expectation, and say so in the commit message.

```rust
const V: &str = "2026-11-18.endive";
fn found(kind: FieldKind, nullable: bool) -> Lookup { Lookup::Found(FieldShape { kind, nullable }) }
#[test] fn scalar_fields() {
    assert_eq!(lookup(V, "customer", "id"), found(FieldKind::String, false));
    assert_eq!(lookup(V, "customer", "email"), found(FieldKind::String, true));
    assert_eq!(lookup(V, "customer", "created"), found(FieldKind::UnixTime, false));
    assert_eq!(lookup(V, "customer", "livemode"), found(FieldKind::Boolean, false));
    assert_eq!(lookup(V, "price", "unit_amount"), found(FieldKind::Integer, true));
}
#[test] fn nested_and_container_fields() {
    assert!(matches!(lookup(V, "customer", "invoice_settings"), Lookup::Found(FieldShape { kind: FieldKind::Object, .. })));
    assert!(matches!(lookup(V, "subscription", "items.data"), Lookup::Found(FieldShape { kind: FieldKind::Array, .. })));
}
#[test] fn expandable_fields_are_found_but_not_descended() {
    assert!(matches!(lookup(V, "invoice", "customer"), Lookup::Found(FieldShape { kind: FieldKind::Expandable, .. })));
    assert_eq!(lookup(V, "invoice", "customer.email"), Lookup::ThroughExpandable { at: "customer".into() });
}
#[test] fn free_form_maps_take_the_rest_of_the_path_as_one_key() {
    assert!(matches!(lookup(V, "customer", "metadata.order.id"), Lookup::Found(FieldShape { kind: FieldKind::String, .. })));
}
#[test] fn failures_name_where_they_stopped() {
    assert_eq!(lookup("1999-01-01", "customer", "id"), Lookup::UnknownVersion);
    assert_eq!(lookup(V, "charge", "id"), Lookup::UnknownObject);
    assert_eq!(lookup(V, "customer", "invoice_settings.nope"), Lookup::UnknownField { at: "invoice_settings.nope".into() });
    assert_eq!(lookup(V, "customer", "email.domain"), Lookup::ThroughScalar { at: "email".into() });
}
```

- [ ] **Step 3: Write the generator test**, run it with `DUCTKIT_REGEN=1` to produce the index, then run `cargo test -p ductkit-stripe-schema -j 4`. Expected before `lookup` exists: compile failure.
- [ ] **Step 4: Implement** `lookup` and the embedded index.
- [ ] **Step 5: Run** `cargo test -p ductkit-stripe-schema -j 4`. Expected: PASS, including the freshness check. fmt, clippy.
- [ ] **Step 6: Update `CLAUDE.md`**: add the crate to the project list and the regenerate command to Commands.
- [ ] **Step 7: Commit** `feat(stripe-schema): generated field index of the pinned spec`.

---

### Task 4: Mappings

**Files:**
- Create: `crates/core/src/mapping.rs`, `crates/core/src/mapping/validate.rs`, `crates/core/src/mapping/project.rs`
- Modify: `crates/core/Cargo.toml` (dep `ductkit-stripe-schema`)

**Interfaces — Consumes:** `EntityType`, `ApiVersion`, `Timestamp` (Task 1); `registry::info` (Task 2); `ductkit_stripe_schema::{lookup, Lookup, FieldKind}` (Task 3).

**Produces:**

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mapping {
    pub table: String,
    pub api_version: ApiVersion,
    pub columns: Vec<ColumnMap>,
    pub account_column: String,
    pub id_column: String,
    pub fetched_at_column: String,
    pub changed_at_column: Option<String>,
    pub generation_column: String,
    pub snapshot_column: String,
    pub delete: DeleteMode,
}
pub struct ColumnMap { pub path: String, pub column: String, #[serde(rename = "type")] pub ty: ColumnType }
#[serde(rename_all = "snake_case")] pub enum ColumnType { Text, BigInt, Double, Boolean, Timestamp, Json }   // Copy
#[serde(rename_all = "snake_case")] pub enum DeleteMode { Hard, Soft { deleted_at_column: String } }

pub enum MappingProblem {
    EmptyName { what: &'static str },                       // "table", "column", "path", ...
    DuplicateColumn { column: String },                     // across mapped and reserved columns, ASCII case-insensitive
    UnsupportedVersion { version: String },
    UnknownField { column: String, path: String, at: String },
    ThroughExpandable { column: String, path: String, at: String },
    ThroughScalar { column: String, path: String, at: String },
    TypeMismatch { column: String, path: String, field: FieldKind, column_type: ColumnType },
}
pub fn validate(kind: EntityType, mapping: &Mapping) -> Vec<MappingProblem>;   // empty = valid

pub enum MappingChange { None, ColumnsRemovedOnly, NewGeneration }
pub fn classify_change(old: &Mapping, new: &Mapping) -> MappingChange;

pub enum ColumnValue { Null, Text(String), BigInt(i64), Double(f64), Boolean(bool), Timestamp(Timestamp), Json(serde_json::Value) }
pub struct ProjectError { pub column: String, pub path: String, pub expected: ColumnType, pub found: &'static str }
/// The mapped columns only, in mapping order. Reserved columns are the target's business.
pub fn project_row(mapping: &Mapping, entity: &serde_json::Value) -> Result<Vec<(String, ColumnValue)>, ProjectError>;
```

**Type compatibility** (`validate`): a field kind may map to these column types.

| Field kind | Allowed column types |
|------------|----------------------|
| String | Text, Json |
| Integer | BigInt, Double, Json |
| UnixTime | Timestamp, BigInt, Json |
| Number | Double, Json |
| Boolean | Boolean, Json |
| Object, Array, Mixed | Json |
| Expandable | Text (the ID), Json |

**`classify_change`:** `None` if equal. `ColumnsRemovedOnly` if every field other than `columns` is equal and `new.columns` is `old.columns` with one or more entries removed (remaining entries equal and in the same relative order). Everything else, including a rename and a changed `api_version`, is `NewGeneration`.

**`project_row`:** walks the path one segment at a time; when a segment is missing at some object, it tries the whole remaining path as a single key of that object. A missing key or JSON `null` gives `Null`. Conversions: `Text` from a string, or from an object's string `id` (an expanded field); `BigInt` from a number that is an `i64`; `Double` from any number; `Boolean` from a bool; `Timestamp` from an integer number of seconds; `Json` from anything. Anything else is a `ProjectError` whose `found` is the JSON type name (`"string"`, `"number"`, `"object"`, ...).

- [ ] **Step 1: Write the failing tests.** As in Task 3, where an expected field shape disagrees with `spec3.json`, the spec wins: pick another field of the same kind and say so in the commit message. Use a helper `fn customer_mapping() -> Mapping` with table `customers`, version `2026-11-18.endive`, columns `email`→`email` Text and `created`→`created` Timestamp, reserved columns `account`, `id`, `fetched_at`, `generation`, `snapshot`, `changed_at_column: None`, `DeleteMode::Hard`.

```rust
#[test] fn a_valid_mapping_has_no_problems() { assert!(validate(EntityType::Customer, &customer_mapping()).is_empty()); }
#[test] fn problems_are_reported_together() {
    let mut m = customer_mapping();
    m.api_version = ApiVersion("1999-01-01".into());
    assert_eq!(validate(EntityType::Customer, &m), vec![MappingProblem::UnsupportedVersion { version: "1999-01-01".into() }]);
    let mut m = customer_mapping();
    m.columns.push(col("nope", "c1", ColumnType::Text));
    m.columns.push(col("created", "c2", ColumnType::Boolean));
    m.columns.push(col("balance", "EMAIL", ColumnType::BigInt));
    let p = validate(EntityType::Customer, &m);
    assert!(p.contains(&MappingProblem::UnknownField { column: "c1".into(), path: "nope".into(), at: "nope".into() }));
    assert!(p.contains(&MappingProblem::TypeMismatch { column: "c2".into(), path: "created".into(), field: FieldKind::UnixTime, column_type: ColumnType::Boolean }));
    assert!(p.contains(&MappingProblem::DuplicateColumn { column: "EMAIL".into() }));
}
#[test] fn a_mapped_column_may_not_reuse_a_reserved_column() {
    let mut m = customer_mapping(); m.columns.push(col("balance", "fetched_at", ColumnType::BigInt));
    assert!(validate(EntityType::Customer, &m).contains(&MappingProblem::DuplicateColumn { column: "fetched_at".into() }));
}
// Review Focus 1
#[test] fn a_path_through_an_expandable_field_is_rejected() {
    let mut m = customer_mapping(); m.table = "invoices".into();
    m.columns = vec![col("customer.email", "customer_email", ColumnType::Text), col("customer", "customer_id", ColumnType::Text)];
    assert_eq!(validate(EntityType::Invoice, &m), vec![MappingProblem::ThroughExpandable {
        column: "customer_email".into(), path: "customer.email".into(), at: "customer".into() }]);
}
#[test] fn change_classification() {
    let old = { let mut m = customer_mapping(); m.columns.push(col("balance", "balance", ColumnType::BigInt)); m };
    assert_eq!(classify_change(&old, &old), MappingChange::None);
    assert_eq!(classify_change(&old, &customer_mapping()), MappingChange::ColumnsRemovedOnly);
    assert_eq!(classify_change(&customer_mapping(), &old), MappingChange::NewGeneration);            // added
    let mut renamed = old.clone(); renamed.columns[2].column = "bal".into();
    assert_eq!(classify_change(&old, &renamed), MappingChange::NewGeneration);
    let mut version = old.clone(); version.api_version = ApiVersion("x".into());
    assert_eq!(classify_change(&old, &version), MappingChange::NewGeneration);
    let mut removed_and_table = customer_mapping(); removed_and_table.table = "c2".into();
    assert_eq!(classify_change(&old, &removed_and_table), MappingChange::NewGeneration);
}
#[test] fn projection_converts_by_column_type() {
    let e = json!({ "id": "cus_1", "email": null, "created": 1_700_000_000, "metadata": { "order.id": "42" },
                    "default_source": { "id": "card_1", "object": "card" } });
    let mut m = customer_mapping();
    m.columns.push(col("metadata.order.id", "order_id", ColumnType::Text));        // Review Focus 4
    m.columns.push(col("default_source", "source", ColumnType::Text));             // expanded object -> its id
    m.columns.push(col("name", "name", ColumnType::Text));                         // absent key
    let row = project_row(&m, &e).unwrap();
    assert_eq!(row[0], ("email".into(), ColumnValue::Null));
    assert_eq!(row[1], ("created".into(), ColumnValue::Timestamp(chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap())));
    assert_eq!(row[2], ("order_id".into(), ColumnValue::Text("42".into())));
    assert_eq!(row[3], ("source".into(), ColumnValue::Text("card_1".into())));
    assert_eq!(row[4], ("name".into(), ColumnValue::Null));
}
// Review Focus 2
#[test] fn a_value_that_does_not_fit_is_an_error_naming_the_column() {
    let mut m = customer_mapping(); m.columns = vec![col("balance", "balance", ColumnType::BigInt)];
    let err = project_row(&m, &json!({ "balance": "12" })).unwrap_err();
    assert_eq!((err.column.as_str(), err.expected, err.found), ("balance", ColumnType::BigInt, "string"));
    assert!(project_row(&m, &json!({ "balance": 18446744073709551615u64 })).is_err());
    assert!(project_row(&m, &json!({ "balance": 1.5 })).is_err());
}
#[test] fn a_mapping_round_trips_through_serde() {
    let m = customer_mapping();
    assert_eq!(serde_json::from_value::<Mapping>(serde_json::to_value(&m).unwrap()).unwrap(), m);
}
```

- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 mapping`. Expected: FAIL (missing items).
- [ ] **Step 3: Implement** the three files.
- [ ] **Step 4: Run** the tests. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): mappings, schema validation, change classification and row projection`.

---

### Task 5: Settings

**Files:**
- Create: `crates/core/src/settings.rs`, `crates/core/src/settings/duration.rs`

**Interfaces — Consumes:** `Mapping`, `mapping::validate`, `MappingProblem` (Task 4); ids (Task 1). **Forward reference:** `SecretRef` is defined here (it is plain data) and re-used by the secrets port in Task 11.

**Produces:**

```rust
pub struct SecretRef(pub String);                 // Serialize, Deserialize, Clone, Eq, Hash, Debug
pub struct SettingsVersion(pub String);
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] #[serde(deny_unknown_fields)]
pub struct Settings {
    pub stripe: StripeSettings, #[serde(default)] pub connect: ConnectSettings,
    #[serde(default)] pub limits: Limits, #[serde(default)] pub schedule: Schedule,
    #[serde(default)] pub lease: LeaseSettings, #[serde(default)] pub thresholds: Thresholds,
    #[serde(default)] pub webhooks: WebhookSettings,
    pub mappings: std::collections::BTreeMap<EntityType, Mapping>,
}
pub struct StripeSettings { pub key: SecretRef, #[serde(default)] pub expected_account: Option<AccountId>, #[serde(default)] pub sources: Sources }
pub struct Sources { pub webhooks: bool, pub poll_v1: bool, pub poll_v2: bool }
pub struct ConnectSettings { pub enabled: bool, pub poll_events: bool, pub poll_share: f64 }
pub struct Limits { pub api_rps: f64, pub events_rps: f64, pub backfill_reserved_share: f64, pub worker_concurrency: u32 }
pub struct Schedule { pub poll_interval: Duration, pub settle_age: Duration, pub sweep_interval: Option<Duration>,
                      pub refetch_wait: Duration, pub confirm_refetch_after: Option<Duration>, pub delete_recheck_after: Duration }
pub struct LeaseSettings { pub duration: Duration, pub margin: Duration }
pub struct Thresholds { pub offline_backfill_after: Duration, pub receiver_silence_backfill_after: Duration,
                        pub max_entity_attempts: u32, pub max_task_restarts: u32, pub halt_pipeline_on_type_error: bool }
pub struct WebhookSettings { pub signing_secrets: Vec<SecretRef>, pub tolerance: Duration }

pub enum SettingsProblem {
    OutOfRange { field: &'static str, reason: &'static str },
    NoChangeSource,
    Mapping { kind: EntityType, problem: MappingProblem },
    MissingParentMapping { kind: EntityType, parent: EntityType },
    DuplicateTable { table: String },
}
impl Settings { pub fn validate(&self) -> Vec<SettingsProblem>; }
```

**Durations** serialize as strings `<integer><unit>` with unit `ms`, `s`, `m`, `h` or `d` (`"30s"`, `"7d"`); `settings/duration.rs` is the serde module, with an `option` submodule. Anything else is a deserialize error.

**Defaults** (every sub-struct implements `Default`; every field of the defaulted structs has `#[serde(default)]` semantics via the struct default):

| Field | Default |
|-------|---------|
| `sources` | webhooks `true`, poll_v1 `true`, poll_v2 `false` |
| `connect` | enabled `false`, poll_events `false`, poll_share `0.5` |
| `limits` | api_rps `25.0`, events_rps `5.0`, backfill_reserved_share `0.2`, worker_concurrency `8` |
| `schedule` | poll_interval `5s`, settle_age `10s`, sweep_interval `24h`, refetch_wait `2s`, confirm_refetch_after none, delete_recheck_after `60s` |
| `lease` | duration `30s`, margin `5s` |
| `thresholds` | offline_backfill_after `7d`, receiver_silence_backfill_after `60h`, max_entity_attempts `10`, max_task_restarts `5`, halt_pipeline_on_type_error `false` |
| `webhooks` | signing_secrets empty, tolerance `300s` |

**`validate` rules:** `api_rps`, `events_rps` > 0; `worker_concurrency` ≥ 1; `poll_share` and `backfill_reserved_share` within 0..=1; `lease.margin` > 0 and `margin * 2 < duration`; at least one of the three sources on (`NoChangeSource`); `webhooks` on requires at least one signing secret (`OutOfRange { field: "webhooks.signing_secrets", .. }`); every mapping passes `mapping::validate`; a mapped child type requires its parent mapped (`registry::info(kind).list` is `OfParent`); no two mappings share a table name.

- [ ] **Step 1: Write the failing tests:**

```rust
fn minimal() -> Settings { serde_json::from_value(json!({
    "stripe": { "key": "env:STRIPE_KEY", "sources": { "webhooks": false, "poll_v1": true, "poll_v2": false } },
    "mappings": { "customer": customer_mapping_json() } })).unwrap() }
#[test] fn defaults_are_the_documented_ones() {
    let s = minimal();
    assert_eq!(s.limits.api_rps, 25.0); assert_eq!(s.schedule.settle_age, Duration::from_secs(10));
    assert_eq!(s.schedule.sweep_interval, Some(Duration::from_secs(86_400)));
    assert_eq!(s.schedule.confirm_refetch_after, None);
    assert_eq!(s.thresholds.receiver_silence_backfill_after, Duration::from_secs(60 * 3600));
    assert!(!s.connect.enabled && !s.connect.poll_events);
    assert!(s.validate().is_empty());
}
#[test] fn durations_parse_units_and_reject_garbage() {
    let s: Schedule = serde_json::from_value(json!({ "poll_interval": "250ms", "settle_age": "2m", "sweep_interval": null })).unwrap();
    assert_eq!(s.poll_interval, Duration::from_millis(250)); assert_eq!(s.settle_age, Duration::from_secs(120));
    assert_eq!(s.sweep_interval, None);
    assert!(serde_json::from_value::<Schedule>(json!({ "poll_interval": "5 minutes" })).is_err());
    assert!(serde_json::from_value::<Schedule>(json!({ "poll_interval": 5 })).is_err());
}
#[test] fn unknown_fields_are_rejected() {
    let ok = json!({ "stripe": { "key": "k" }, "mappings": {} });
    assert!(serde_json::from_value::<Settings>(ok.clone()).is_ok());           // `sources` defaults too
    let mut bad = ok; bad["bogus"] = json!(1);
    assert!(serde_json::from_value::<Settings>(bad).is_err());
}
#[test] fn validation_reports_each_problem() {
    let mut s = minimal();
    s.lease.margin = Duration::from_secs(20);                       // margin * 2 >= duration
    s.connect.poll_share = 1.5;
    s.stripe.sources = Sources { webhooks: false, poll_v1: false, poll_v2: false };
    let p = s.validate();
    assert!(p.iter().any(|x| matches!(x, SettingsProblem::OutOfRange { field: "lease.margin", .. })));
    assert!(p.iter().any(|x| matches!(x, SettingsProblem::OutOfRange { field: "connect.poll_share", .. })));
    assert!(p.contains(&SettingsProblem::NoChangeSource));
}
#[test] fn webhooks_need_a_signing_secret() {
    let mut s = minimal(); s.stripe.sources.webhooks = true;
    assert!(s.validate().iter().any(|x| matches!(x, SettingsProblem::OutOfRange { field: "webhooks.signing_secrets", .. })));
}
#[test] fn a_child_mapping_needs_its_parent_and_tables_are_unique() {
    let mut s = minimal();
    s.mappings.insert(EntityType::InvoiceLineItem, line_item_mapping("lines"));
    assert!(s.validate().contains(&SettingsProblem::MissingParentMapping { kind: EntityType::InvoiceLineItem, parent: EntityType::Invoice }));
    s.mappings.insert(EntityType::Invoice, invoice_mapping("customers"));
    assert!(s.validate().contains(&SettingsProblem::DuplicateTable { table: "customers".into() }));
}
#[test] fn mapping_problems_carry_their_type() {
    let mut s = minimal(); s.mappings.get_mut(&EntityType::Customer).unwrap().api_version = ApiVersion("x".into());
    assert!(matches!(&s.validate()[..], [SettingsProblem::Mapping { kind: EntityType::Customer, problem: MappingProblem::UnsupportedVersion { .. } }]));
}
```

- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 settings`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the tests. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): settings with defaults and validation`.

---

### Task 6: Pure rules — write guard and delete evidence

**Files:**
- Create: `crates/core/src/rules/mod.rs`, `crates/core/src/rules/guard.rs`, `crates/core/src/rules/delete.rs`

**Interfaces — Consumes:** `Timestamp` (Task 1).

**Produces:**

```rust
// guard.rs — design rules 3 and 4, and the changed-at column
pub struct ExistingRow<'a> { pub fetched_at: Timestamp, pub deleted: bool, pub snapshot: &'a serde_json::Value }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertDecision { Insert, Update, TouchOnly, SkipOlder, SkipDeleted }
pub fn decide_upsert(existing: Option<ExistingRow<'_>>, fetched_at: Timestamp, snapshot: &serde_json::Value, revive: bool) -> UpsertDecision;

// delete.rs — design rule 4
#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum FetchOutcome { Live, DeletedStub, NotFound }
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tombstone { Confirmed { at: Timestamp }, Revocable { at: Timestamp } }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteDecision {
    WriteLive { revive: bool },   // revive: also drop the revocable tombstone
    ConfirmDelete,                // remove or mark the row; store Tombstone::Confirmed
    RecheckLater,                 // write nothing; fetch again after the recheck delay
    ProvisionalDelete,            // remove or mark the row; store Tombstone::Revocable
    Ignore,
}
#[derive(Debug, Clone, Copy)]
pub struct DeleteInput { pub fetch: FetchOutcome, pub fetched_at: Timestamp, pub delete_seen: bool,
                         pub is_recheck: bool, pub tombstone: Option<Tombstone> }
pub fn decide_delete(input: &DeleteInput) -> DeleteDecision;
```

**`decide_upsert`, first match wins:**
1. no row → `Insert`
2. row deleted and not `revive` → `SkipDeleted`
3. `fetched_at <= row.fetched_at` → `SkipOlder` (a tie is older)
4. row deleted and `revive` → `Update`
5. snapshots equal → `TouchOnly`
6. otherwise → `Update`

Snapshot equality is `serde_json::Value` equality: object key order does not matter, `1` and `1.0` differ.

**`decide_delete`, first match wins:**

| Tombstone | Fetch | Other | Decision |
|-----------|-------|-------|----------|
| Confirmed | any | | Ignore |
| any or none | DeletedStub | | ConfirmDelete |
| any or none | NotFound | `delete_seen` | ConfirmDelete |
| Revocable { at } | Live | `fetched_at > at` | WriteLive { revive: true } |
| Revocable | Live | otherwise | Ignore |
| Revocable | NotFound | | Ignore |
| none | Live | | WriteLive { revive: false } |
| none | NotFound | `is_recheck` | ProvisionalDelete |
| none | NotFound | otherwise | RecheckLater |

- [ ] **Step 1: Write the failing tests.** One test per row of each list above, named for the row (`a_tie_is_older`, `a_bare_not_found_is_rechecked_first`, `a_confirmed_tombstone_blocks_a_live_fetch`, and so on), each asserting the decision. Plus:

```rust
// Review Focus 3
#[test] fn key_order_is_not_a_change_but_number_form_is() {
    let a: Value = serde_json::from_str(r#"{"a":1,"b":{"x":1,"y":2}}"#).unwrap();
    let b: Value = serde_json::from_str(r#"{"b":{"y":2,"x":1},"a":1}"#).unwrap();
    let c: Value = serde_json::from_str(r#"{"a":1.0,"b":{"x":1,"y":2}}"#).unwrap();
    let row = |s| Some(ExistingRow { fetched_at: t(0), deleted: false, snapshot: s });
    assert_eq!(decide_upsert(row(&a), t(1), &b, false), UpsertDecision::TouchOnly);
    assert_eq!(decide_upsert(row(&a), t(1), &c, false), UpsertDecision::Update);
}
#[test] fn a_stale_live_answer_cannot_undo_a_stub_delete_but_can_undo_a_provisional_one() {
    let confirmed = DeleteInput { fetch: FetchOutcome::Live, fetched_at: t(9), delete_seen: false, is_recheck: false,
                                  tombstone: Some(Tombstone::Confirmed { at: t(5) }) };
    assert_eq!(decide_delete(&confirmed), DeleteDecision::Ignore);
    let revocable = DeleteInput { tombstone: Some(Tombstone::Revocable { at: t(5) }), ..confirmed };
    assert_eq!(decide_delete(&revocable), DeleteDecision::WriteLive { revive: true });
    assert_eq!(decide_delete(&DeleteInput { fetched_at: t(5), ..revocable }), DeleteDecision::Ignore);
}
#[test] fn a_stub_upgrades_a_revocable_tombstone() {
    let i = DeleteInput { fetch: FetchOutcome::DeletedStub, fetched_at: t(9), delete_seen: false, is_recheck: false,
                          tombstone: Some(Tombstone::Revocable { at: t(5) }) };
    assert_eq!(decide_delete(&i), DeleteDecision::ConfirmDelete);
}
```

- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 rules`. Expected: FAIL.
- [ ] **Step 3: Implement** both functions as a single `match` each, in the listed order.
- [ ] **Step 4: Run** the tests. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): write guard and delete-evidence rules`.

---

### Task 7: Pure rules — lease, event cursor, notification merge

**Files:**
- Create: `crates/core/src/rules/lease.rs`, `crates/core/src/rules/cursor.rs`, `crates/core/src/rules/notify.rs`

**Interfaces — Consumes:** ids, `Timestamp` (Task 1).

**Produces:**

```rust
// lease.rs — design rule 8
pub fn write_deadline(expires_at: Timestamp, margin: Duration) -> Timestamp;                 // expires_at - margin
pub fn may_work(now: Timestamp, expires_at: Timestamp, margin: Duration) -> bool;            // now < write_deadline
pub fn first_write_not_before(acquired_at: Timestamp, margin: Duration, previous_released_cleanly: bool) -> Timestamp;
pub fn skew_ok(engine_now: Timestamp, target_now: Timestamp, margin: Duration) -> bool;      // |difference| <= margin / 2

// cursor.rs — design section 9.2
/// The newest `created` that is at least `settle_age` old; never earlier than `current`.
pub fn advance_cursor(current: Option<Timestamp>, created: &[Timestamp], now: Timestamp, settle_age: Duration) -> Option<Timestamp>;
#[derive(Default)] pub struct SeenEvents;      // event IDs already acted on, in memory only
impl SeenEvents {
    pub fn insert(&mut self, event_id: &str, created: Timestamp) -> bool;   // true if new
    pub fn prune(&mut self, older_than: Timestamp);                         // drop entries created before the cursor
    pub fn len(&self) -> usize;
}

// notify.rs — design rule 5; every notification store uses these so they agree
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingRecord {
    pub key: EntityKey, pub seq: Seq,
    pub first_pending_at: Timestamp, pub last_observed_at: Timestamp,
    pub delete_seen: bool, pub recheck: bool,
    pub attempts: u32, pub deferred_until: Option<Timestamp>,
    pub parked: Option<String>,                 // the error, when parked
}
pub struct Incoming<'a> { pub key: &'a EntityKey, pub observed_at: Timestamp, pub delete_seen: bool }
pub fn merge(existing: Option<PendingRecord>, incoming: &Incoming<'_>, seq: Seq) -> PendingRecord;
pub enum AckOutcome { Cleared, StillPending(PendingRecord) }
pub fn ack(existing: PendingRecord, acked: Seq) -> AckOutcome;
pub fn is_due(record: &PendingRecord, first_pending_before: Timestamp, now: Timestamp) -> bool;
```

**`merge`:** a new record has `first_pending_at = last_observed_at = observed_at`, zero attempts, nothing deferred, not parked. Merging into an existing one sets `seq`, moves `last_observed_at` forward (never back), ORs `delete_seen`, keeps `first_pending_at`, `recheck` and `attempts`, clears `deferred_until`, and clears `parked` (a fresh notification un-parks).

**`ack`:** `Cleared` when `acked >= existing.seq`. Otherwise `StillPending` with `first_pending_at = last_observed_at`, `attempts = 0`, `deferred_until = None`, `recheck = false`; `seq` and `delete_seen` kept.

**`is_due`:** not parked, `first_pending_at <= first_pending_before`, and `deferred_until` is none or `<= now`.

- [ ] **Step 1: Write the failing tests:**

```rust
#[test] fn lease_deadline_and_standoff() {
    let m = Duration::from_secs(5);
    assert_eq!(write_deadline(t(30), m), t(25));
    assert!(may_work(t(24), t(30), m)); assert!(!may_work(t(25), t(30), m));
    assert_eq!(first_write_not_before(t(100), m, false), t(105));
    assert_eq!(first_write_not_before(t(100), m, true), t(100));
}
#[test] fn skew_is_allowed_up_to_half_the_margin_either_way() {
    let m = Duration::from_secs(4);
    assert!(skew_ok(t(100), t(102), m)); assert!(skew_ok(t(102), t(100), m));
    assert!(!skew_ok(t(100), t(103), m)); assert!(!skew_ok(t(103), t(100), m));
}
#[test] fn the_cursor_stops_at_the_newest_settled_event() {
    let age = Duration::from_secs(10);
    assert_eq!(advance_cursor(None, &[t(80), t(89), t(95)], t(100), age), Some(t(89)));
    assert_eq!(advance_cursor(Some(t(85)), &[t(95)], t(100), age), Some(t(85)));     // nothing settled: stays
    assert_eq!(advance_cursor(Some(t(89)), &[t(80)], t(100), age), Some(t(89)));     // never backwards
    assert_eq!(advance_cursor(None, &[], t(100), age), None);
    assert_eq!(advance_cursor(None, &[t(90)], t(100), age), Some(t(90)));            // exactly settle_age old counts
}
#[test] fn seen_events_dedupe_and_prune() {
    let mut s = SeenEvents::default();
    assert!(s.insert("evt_1", t(1))); assert!(!s.insert("evt_1", t(1))); assert!(s.insert("evt_2", t(5)));
    s.prune(t(3)); assert_eq!(s.len(), 1); assert!(s.insert("evt_1", t(1)));
}
#[test] fn a_second_notification_during_processing_forces_another_pass() {
    let k = key("cus_1");
    let r1 = merge(None, &Incoming { key: &k, observed_at: t(1), delete_seen: false }, Seq(7));
    let r2 = merge(Some(r1.clone()), &Incoming { key: &k, observed_at: t(2), delete_seen: true }, Seq(9));
    assert_eq!((r2.seq, r2.first_pending_at, r2.last_observed_at, r2.delete_seen), (Seq(9), t(1), t(2), true));
    let AckOutcome::StillPending(r3) = ack(r2.clone(), Seq(7)) else { panic!("must stay pending") };
    assert_eq!((r3.seq, r3.first_pending_at, r3.attempts, r3.delete_seen), (Seq(9), t(2), 0, true));
    assert!(matches!(ack(r2, Seq(9)), AckOutcome::Cleared));
    assert!(matches!(ack(r1, Seq(99)), AckOutcome::Cleared));
}
#[test] fn an_out_of_order_observation_does_not_move_time_back() {
    let k = key("cus_1");
    let r = merge(Some(merge(None, &Incoming { key: &k, observed_at: t(5), delete_seen: false }, Seq(1))),
                  &Incoming { key: &k, observed_at: t(3), delete_seen: false }, Seq(2));
    assert_eq!(r.last_observed_at, t(5));
}
#[test] fn a_new_notification_unparks_and_undefers() {
    let k = key("cus_1");
    let mut r = merge(None, &Incoming { key: &k, observed_at: t(1), delete_seen: false }, Seq(1));
    r.parked = Some("boom".into()); r.deferred_until = Some(t(50)); r.attempts = 4;
    assert!(!is_due(&r, t(10), t(10)));
    let r = merge(Some(r), &Incoming { key: &k, observed_at: t(2), delete_seen: false }, Seq(2));
    assert_eq!((r.parked.clone(), r.deferred_until, r.attempts), (None, None, 4));
    assert!(is_due(&r, t(1), t(10))); assert!(!is_due(&r, t(0), t(10)));
}
```

- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 rules`. Expected: FAIL.
- [ ] **Step 3: Implement** the three files.
- [ ] **Step 4: Run** the tests. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): lease, event-cursor and notification-merge rules`.

---

### Task 8: Target port, in-memory target, contract suite, MongoDB fit check

**Files:**
- Create: `crates/core/src/ports/mod.rs`, `crates/core/src/ports/target.rs`
- Create: `crates/core/src/fakes/target.rs`
- Create: `crates/core/src/contract/mod.rs`, `crates/core/src/contract/target.rs`
- Create: `docs/target-mongodb-fit.md`

**Interfaces — Consumes:** `Mapping`, `ColumnValue`, `ColumnType`, `DeleteMode` (Task 4); `rules::guard::{decide_upsert, ExistingRow, UpsertDecision}` (Task 6); `Faults`, `FakeClock` (Task 1).

**Produces:**

```rust
#[async_trait] pub trait Target: Send + Sync {
    async fn validate(&self, mappings: &[Mapping]) -> Result<Vec<TableReport>, PortError>;
    async fn apply(&self, batch: &ApplyBatch) -> Result<Vec<RowOutcome>, PortError>;   // one outcome per op, in order
    async fn scan_leftovers(&self, scan: &LeftoverScan) -> Result<LeftoverPage, PortError>;
    async fn now(&self) -> Result<Timestamp, PortError>;                               // the database's clock
}
pub struct TableReport { pub table: String, pub problems: Vec<TargetProblem> }
pub enum TargetProblem { MissingTable, MissingColumn { column: String },
                         IncompatibleColumn { column: String, expected: ColumnType, found: String }, KeyNotUnique }
/// The reserved columns of one table, taken from its mapping.
pub struct TableRef { pub table: String, pub account_column: String, pub id_column: String, pub fetched_at_column: String,
                      pub changed_at_column: Option<String>, pub generation_column: String, pub snapshot_column: String,
                      pub deleted_at_column: Option<String> }
impl From<&Mapping> for TableRef {}
pub struct RowKey { pub account: AccountId, pub id: String }
pub struct ApplyBatch { pub deadline: Timestamp, pub ops: Vec<RowOp> }
pub enum RowOp {
    Upsert { table: TableRef, key: RowKey, columns: Vec<(String, ColumnValue)>, snapshot: serde_json::Value,
             fetched_at: Timestamp, generation: Generation, revive: bool },
    MarkDeleted { table: TableRef, key: RowKey, deleted_at: Timestamp, fetched_at: Timestamp, generation: Generation },
    HardDelete { table: TableRef, key: RowKey },
    Restamp { table: TableRef, key: RowKey, fetched_at: Timestamp, generation: Generation },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)] #[serde(rename_all = "snake_case")]
pub enum RowOutcome { Inserted, Updated, Unchanged, Deleted, SkippedOlder, SkippedDeleted, NotFound, PastDeadline }
pub struct LeftoverScan { pub table: TableRef, pub below_generation: Option<Generation>, pub fetched_before: Option<Timestamp>,
                          pub after: Option<RowKey>, pub limit: u32 }
pub struct LeftoverRow { pub key: RowKey, pub deleted: bool }
pub struct LeftoverPage { pub rows: Vec<LeftoverRow>, pub next: Option<RowKey> }

// fakes/target.rs
pub struct MemoryTarget;                         // Clone; clones share state
impl MemoryTarget {
    pub fn new(clock: FakeClock) -> Self;        // `now()` and deadlines use this clock
    pub fn create_table(&self, mapping: &Mapping);
    pub fn row(&self, table: &str, key: &RowKey) -> Option<MemoryRow>;
    pub fn faults(&self) -> &Faults;
}
pub struct MemoryRow { pub columns: Vec<(String, ColumnValue)>, pub snapshot: serde_json::Value, pub fetched_at: Timestamp,
                       pub changed_at: Timestamp, pub generation: Generation, pub deleted_at: Option<Timestamp> }

// contract/target.rs — every driver must pass this; stage 5 runs it against SQLite and Postgres
pub async fn run<T: Target>(target: &T, mapping_soft: &Mapping, mapping_hard: &Mapping);
```

**Contract** (the suite asserts each line; `MemoryTarget` implements it):

- **Deadline.** If the target's clock is at or past `batch.deadline` when the batch is applied, every op returns `PastDeadline` and nothing changes. The check and the write are one atomic step per op.
- **Upsert** follows `decide_upsert`: `Insert`→`Inserted`, `Update`→`Updated`, `TouchOnly`→`Unchanged`, `SkipOlder`→`SkippedOlder`, `SkipDeleted`→`SkippedDeleted`.
  - Inserted and Updated set every mapped column, the snapshot, `fetched_at`, the generation, and changed-at (when mapped) to `fetched_at`. Updated with `revive` also clears deleted-at.
  - Unchanged sets only `fetched_at` and the generation.
- **MarkDeleted.** No row → `NotFound`, nothing inserted. Row already deleted → `Unchanged`, generation and `fetched_at` restamped. Otherwise → `Deleted`: deleted-at set, generation set, `fetched_at` set to the later of the two, changed-at set to `deleted_at`. It applies regardless of the row's `fetched_at`, because a delete is only sent once it is decided.
- **HardDelete.** Row → `Deleted`; none → `NotFound`.
- **Restamp.** Row → `Unchanged`, with `fetched_at` (only forwards) and generation set; none → `NotFound`.
- **Scan.** Returns rows where `generation < below_generation` **or** `fetched_at < fetched_before` (a `None` criterion matches nothing; both `None` returns nothing), ordered by (account, id), starting after `after`, at most `limit`, with `next` set when more remain.
- **Idempotence.** Applying the same batch twice gives, the second time, only `SkippedOlder`, `Unchanged`, `NotFound` or `SkippedDeleted` (an upsert replayed onto a row the same batch soft-deleted), and identical row contents.
- **Row contents.** The port has no row read, by design. The suite reads rows back through a test-only `RowInspector` that each driver's tests implement out of band, and asserts mapped column values, snapshot, `fetched_at`, changed-at, generation and deleted-at after each operation.
- **Validate.** A missing table, a missing reserved or mapped column, each reported per table; a valid table reports no problems.
- **Now** is non-decreasing across calls.

The suite never controls the target's clock: it builds deadlines from `target.now()` (one hour ahead to pass, one second behind to fail), so it runs unchanged against a real database.

- [ ] **Step 1: Write `docs/target-mongodb-fit.md` first.** For each of Upsert (all five decisions, including the snapshot comparison and changed-at), MarkDeleted, HardDelete, Restamp and the deadline, write the single MongoDB command that performs it atomically (an update with an aggregation pipeline using `$$NOW` and `$cond`, or a filtered `deleteOne`), and how the outcome is read back from the result. If any operation cannot be one atomic command, stop and report it before continuing: the contract above must change first (design section 7.3).

- [ ] **Step 2: Write the contract suite** `contract::target::run`, one clearly named block per contract line, using `assert_eq!` with messages that name the line.

- [ ] **Step 3: Write the failing tests** in `fakes/target.rs`:

```rust
#[tokio::test] async fn memory_target_passes_the_contract() {
    let target = MemoryTarget::new(FakeClock::new(t(1_000)));
    let (soft, hard) = (soft_mapping(), hard_mapping());
    target.create_table(&soft); target.create_table(&hard);
    crate::contract::target::run(&target, &soft, &hard).await;
}
#[tokio::test] async fn a_write_at_the_deadline_is_refused() {
    let clock = FakeClock::new(t(100)); let target = MemoryTarget::new(clock.clone());
    target.create_table(&hard_mapping());
    let batch = ApplyBatch { deadline: t(100), ops: vec![upsert("cus_1", t(99), json!({"id": "cus_1"}))] };
    assert_eq!(target.apply(&batch).await.unwrap(), vec![RowOutcome::PastDeadline]);
    assert!(target.row("customers", &row_key("cus_1")).is_none());
}
#[tokio::test] async fn changed_at_moves_only_when_the_snapshot_changes() {
    // insert at t(1); same snapshot at t(2) -> Unchanged, changed_at still t(1), fetched_at t(2);
    // new snapshot at t(3) -> Updated, changed_at t(3)
}
#[tokio::test] async fn injected_faults_surface_as_port_errors() {
    let target = MemoryTarget::new(FakeClock::new(t(0)));
    target.faults().fail_next(1, PortError::new(PortErrorKind::Unavailable, "down"));
    assert_eq!(target.now().await.unwrap_err().class(), ErrorClass::Transient);
    assert!(target.now().await.is_ok());
}
```

Write the body of `changed_at_moves_only_when_the_snapshot_changes` from its comment.

- [ ] **Step 4: Run** `cargo test -p ductkit-core -j 4 target`. Expected: FAIL (missing `MemoryTarget`).
- [ ] **Step 5: Implement** the port types and `MemoryTarget` (tables in a `Mutex<HashMap>`; upserts call `decide_upsert`).
- [ ] **Step 6: Run** the tests. Expected: PASS. fmt, clippy.
- [ ] **Step 7: Commit** `feat(core): target port, in-memory target and its contract suite`.

---

### Task 9: Datastore and lock ports, fakes, contract suites, tombstones

**Files:**
- Create: `crates/core/src/ports/datastore.rs`, `crates/core/src/ports/lock.rs`
- Create: `crates/core/src/fakes/datastore.rs`, `crates/core/src/fakes/lock.rs`
- Create: `crates/core/src/contract/datastore.rs`, `crates/core/src/contract/lock.rs`
- Create: `crates/core/src/state/mod.rs`, `crates/core/src/state/keys.rs`, `crates/core/src/state/tombstones.rs`

**Interfaces — Consumes:** ids, `PortError`, `Faults`, `FakeClock` (Task 1); `Tombstone` (Task 6).

**Produces:**

```rust
// ports/datastore.rs — design section 7.4
pub struct StoreKey(pub String);                 // "/"-separated; Ord is byte order
pub enum StoreOp { Put { key: StoreKey, value: Vec<u8> }, Delete { key: StoreKey } }
#[async_trait] pub trait Datastore: Send + Sync {
    async fn get(&self, keys: &[StoreKey]) -> Result<Vec<Option<Vec<u8>>>, PortError>;       // same order as `keys`
    async fn scan(&self, prefix: &StoreKey, after: Option<&StoreKey>, limit: u32) -> Result<Vec<(StoreKey, Vec<u8>)>, PortError>;
    async fn write(&self, token: FencingToken, ops: &[StoreOp]) -> Result<(), PortError>;
}
// ports/lock.rs — design section 7.5
pub struct Lease { pub pipeline: PipelineId, pub holder: String, pub token: FencingToken,
                   pub acquired_at: Timestamp, pub expires_at: Timestamp, pub previous_released_cleanly: bool }
#[async_trait] pub trait Lock: Send + Sync {
    async fn acquire(&self, pipeline: &PipelineId, holder: &str, ttl: Duration) -> Result<Option<Lease>, PortError>; // None: held by another
    async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<Lease, PortError>;      // Fenced if no longer the holder
    async fn release(&self, lease: &Lease) -> Result<(), PortError>;                       // Ok even if already lost
}
// fakes
pub struct MemoryDatastore; impl MemoryDatastore { pub fn new() -> Self; pub fn faults(&self) -> &Faults; }   // Clone, shared
pub struct MemoryLock;      impl MemoryLock { pub fn new(clock: FakeClock) -> Self; pub fn faults(&self) -> &Faults; }
// contract suites
pub async fn contract::datastore::run<D: Datastore>(store: &D);
pub async fn contract::lock::run<L: Lock, F, Fut>(lock: &L, advance: F) where F: Fn(Duration) -> Fut, Fut: Future<Output = ()>;
// state/keys.rs — the one place key layout is defined
pub fn tombstone(key: &EntityKey) -> StoreKey;          // "tomb/{account}/{type}/{id}"
pub const PIPELINE_ACCOUNT: &str = "pipeline/account";
pub const PIPELINE_STATE: &str = "pipeline/state";
pub fn event_cursor(scope: &Scope, stream: &str) -> StoreKey;     // "cursor/{account|platform}/{stream}"
pub fn applied_mapping(kind: EntityType) -> StoreKey;            // "mapping/{type}"
// state/tombstones.rs
pub struct Tombstones<'a> { pub store: &'a dyn Datastore }
impl Tombstones<'_> {
    pub async fn get(&self, keys: &[EntityKey]) -> Result<Vec<Option<Tombstone>>, PortError>;       // one datastore call
    pub async fn put(&self, token: FencingToken, items: &[(EntityKey, Tombstone)]) -> Result<(), PortError>;
    pub async fn revoke(&self, token: FencingToken, keys: &[EntityKey]) -> Result<(), PortError>;
}
```

Only the key layout and the tombstone wrapper are built now. Wrappers for cursors, pipeline state and applied mappings come with the stages that use them. Values are `serde_json` bytes.

**Datastore contract:**
- `write` is atomic: all ops or none.
- The store remembers the highest token it has accepted. A `write` with a lower token fails with `PortErrorKind::Fenced` and changes nothing, **even with no ops**. An equal or higher token is accepted, and a higher one becomes the new highest.
- `get` of a missing key is `None`. `scan` returns keys with the given prefix, in key order, strictly after `after`, at most `limit`.
- Reads need no token.

**Lock contract:**
- `acquire` on a free or expired lock returns a lease whose token is strictly greater than every earlier token for that pipeline, with `expires_at = now + ttl`.
- `acquire` while another holder's lease is unexpired returns `None`. Pipelines are independent.
- `renew` by the holder returns the same token with a later `expires_at`. `renew` after another holder acquired, or after expiry, fails with `Fenced`.
- After `release`, the next `acquire` succeeds at once and has `previous_released_cleanly = true`. After an expiry without release it is `false`. The very first acquisition is `true`.
- `release` of a lease that was already lost is `Ok` and does not disturb the current holder.

- [ ] **Step 1: Write both contract suites**, one named block per contract line.
- [ ] **Step 2: Write the failing tests:**

```rust
#[tokio::test] async fn memory_datastore_passes_the_contract() { contract::datastore::run(&MemoryDatastore::new()).await; }
#[tokio::test] async fn memory_lock_passes_the_contract() {
    let clock = FakeClock::new(t(0)); let lock = MemoryLock::new(clock.clone());
    contract::lock::run(&lock, |d| { let c = clock.clone(); async move { c.advance(d) } }).await;
}
#[tokio::test] async fn a_stale_token_cannot_write_even_an_empty_batch() {
    let s = MemoryDatastore::new();
    s.write(FencingToken(5), &[put("a", b"1")]).await.unwrap();
    for ops in [vec![], vec![put("a", b"2")]] {
        assert_eq!(s.write(FencingToken(4), &ops).await.unwrap_err().kind, PortErrorKind::Fenced);
    }
    assert_eq!(s.get(&[StoreKey("a".into())]).await.unwrap(), vec![Some(b"1".to_vec())]);
    s.write(FencingToken(5), &[put("a", b"3")]).await.unwrap();
}
#[tokio::test] async fn tombstones_round_trip_and_revoke() {
    let s = MemoryDatastore::new(); let tombs = Tombstones { store: &s };
    let (a, b, c) = (key("cus_a"), key("cus_b"), key("cus_c"));
    tombs.put(FencingToken(1), &[(a.clone(), Tombstone::Confirmed { at: t(1) }), (b.clone(), Tombstone::Revocable { at: t(2) })]).await.unwrap();
    assert_eq!(tombs.get(&[a.clone(), b.clone(), c]).await.unwrap(),
               vec![Some(Tombstone::Confirmed { at: t(1) }), Some(Tombstone::Revocable { at: t(2) }), None]);
    tombs.revoke(FencingToken(1), &[b.clone()]).await.unwrap();
    assert_eq!(tombs.get(&[b]).await.unwrap(), vec![None]);
    assert_eq!(tombs.put(FencingToken(0), &[(a, Tombstone::Confirmed { at: t(9) })]).await.unwrap_err().kind, PortErrorKind::Fenced);
}
#[test] fn tombstone_keys_keep_entities_apart() {
    let k = |acct: &str, kind, id: &str| keys::tombstone(&EntityKey { account: AccountId(acct.into()), kind, id: id.into() });
    assert_ne!(k("acct_1", EntityType::Customer, "x"), k("acct_2", EntityType::Customer, "x"));
    assert_ne!(k("acct_1", EntityType::Customer, "x"), k("acct_1", EntityType::Product, "x"));
    assert_eq!(k("acct_1", EntityType::Customer, "cus_1").0, "tomb/acct_1/customer/cus_1");
}
```

- [ ] **Step 3: Run** `cargo test -p ductkit-core -j 4`. Expected: FAIL (missing fakes).
- [ ] **Step 4: Implement** ports, fakes, keys and `Tombstones`.
- [ ] **Step 5: Run** the tests. Expected: PASS. fmt, clippy.
- [ ] **Step 6: Commit** `feat(core): datastore and lock ports, fakes, contract suites and tombstones`.

---

### Task 10: Notification store port, fake, contract suite

**Files:**
- Create: `crates/core/src/ports/notify.rs`, `crates/core/src/fakes/notify.rs`, `crates/core/src/contract/notify.rs`

**Interfaces — Consumes:** `rules::notify::{PendingRecord, Incoming, merge, ack, is_due, AckOutcome}` (Task 7); ids, `Faults`.

**Produces:**

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)] pub enum Source { Webhook, PollV1, PollV2, Control }
pub struct Notification { pub key: EntityKey, pub source: Source, pub observed_at: Timestamp, pub delete_seen: bool }
/// The side webhook ingest and the event pollers use. Not fenced.
#[async_trait] pub trait NotificationSink: Send + Sync {
    async fn publish(&self, items: &[Notification]) -> Result<(), PortError>;
    async fn heartbeat(&self, receiver: &str, at: Timestamp) -> Result<(), PortError>;
}
pub struct PendingQuery { pub first_pending_before: Timestamp, pub now: Timestamp, pub limit: u32, pub wait: Duration }
pub enum DeferReason { Error(String), Recheck }
pub struct NotificationStats { pub pending: u64, pub oldest_pending_at: Option<Timestamp>, pub parked: u64 }
/// The side the engine uses.
#[async_trait] pub trait NotificationSource: Send + Sync {
    async fn pending(&self, query: &PendingQuery) -> Result<Vec<PendingRecord>, PortError>;
    async fn ack(&self, token: FencingToken, items: &[(EntityKey, Seq)]) -> Result<(), PortError>;
    async fn defer(&self, token: FencingToken, key: &EntityKey, until: Timestamp, reason: DeferReason) -> Result<(), PortError>;
    async fn park(&self, token: FencingToken, key: &EntityKey, error: &str) -> Result<(), PortError>;
    async fn unpark(&self, token: FencingToken, keys: Option<&[EntityKey]>) -> Result<u64, PortError>;   // None: all; returns how many
    async fn stats(&self) -> Result<NotificationStats, PortError>;
    /// The longest gap between consecutive receiver heartbeats in `since..=now`,
    /// counting `since` and `now` as the ends. Any receiver's heartbeat counts.
    async fn longest_silence(&self, since: Timestamp, now: Timestamp) -> Result<Duration, PortError>;
}
pub struct MemoryNotifications;      // Clone, shared; implements both traits
impl MemoryNotifications { pub fn new() -> Self; pub fn faults(&self) -> &Faults; }
pub async fn contract::notify::run<N: NotificationSink + NotificationSource>(store: &N);
```

**Contract:**
- `publish` assigns each item a sequence strictly greater than any assigned before, in batch order, and stores `merge(existing, item, seq)` per entity. One record per entity.
- `pending` returns the records for which `is_due(record, query.first_pending_before, query.now)`, oldest `first_pending_at` first, at most `limit`. If none are due it waits up to `query.wait` for a publish and then looks once more; `wait` of zero returns at once.
- `ack` applies `rules::notify::ack` per item. **An entity with no record, or a sequence above the stored one, is not an error** and clears whatever is there at or below it.
- `defer` sets `deferred_until`, adds one to `attempts` for `DeferReason::Error`, and sets `recheck` for `DeferReason::Recheck` (attempts unchanged). `park` sets `parked`. `unpark` clears `parked`, zeroes `attempts`, and returns the number changed. Each of the three on a missing entity is `Ok` and does nothing.
- `ack`, `defer`, `park` and `unpark` are fenced exactly like `Datastore::write`. `publish` and `heartbeat` are not.
- `stats.pending` counts unparked records; `oldest_pending_at` is their earliest `first_pending_at`.
- `longest_silence` with no heartbeats in the window is `now - since`.

- [ ] **Step 1: Write the contract suite**, one named block per line.
- [ ] **Step 2: Write the failing tests:**

```rust
#[tokio::test] async fn memory_notifications_pass_the_contract() { contract::notify::run(&MemoryNotifications::new()).await; }
#[tokio::test] async fn a_notification_arriving_mid_processing_survives_the_ack() {
    let n = MemoryNotifications::new(); let k = key("cus_1");
    n.publish(&[note(&k, t(1), false)]).await.unwrap();
    let first = n.pending(&due_at(t(10))).await.unwrap().remove(0);
    n.publish(&[note(&k, t(2), true)]).await.unwrap();
    n.ack(FencingToken(1), &[(k.clone(), first.seq)]).await.unwrap();
    let again = n.pending(&due_at(t(10))).await.unwrap();
    assert_eq!(again.len(), 1); assert!(again[0].seq > first.seq); assert!(again[0].delete_seen);
    n.ack(FencingToken(1), &[(k, again[0].seq)]).await.unwrap();
    assert!(n.pending(&due_at(t(10))).await.unwrap().is_empty());
}
// Review Focus 5
#[tokio::test] async fn acks_for_unknown_entities_or_future_sequences_succeed() {
    let n = MemoryNotifications::new(); let k = key("cus_1");
    n.ack(FencingToken(1), &[(key("cus_gone"), Seq(3))]).await.unwrap();
    n.publish(&[note(&k, t(1), false)]).await.unwrap();
    n.ack(FencingToken(1), &[(k, Seq(u64::MAX))]).await.unwrap();
    assert_eq!(n.stats().await.unwrap().pending, 0);
}
#[tokio::test] async fn engine_side_writes_are_fenced_and_publish_is_not() {
    let n = MemoryNotifications::new(); let k = key("cus_1");
    n.publish(&[note(&k, t(1), false)]).await.unwrap();
    n.park(FencingToken(5), &k, "boom").await.unwrap();
    assert_eq!(n.unpark(FencingToken(4), None).await.unwrap_err().kind, PortErrorKind::Fenced);
    n.publish(&[note(&k, t(2), false)]).await.unwrap();           // un-parks by merge; no token needed
    assert_eq!(n.stats().await.unwrap().parked, 0);
}
#[tokio::test] async fn the_refetch_wait_holds_back_young_records() {
    let n = MemoryNotifications::new();
    n.publish(&[note(&key("cus_1"), t(100), false)]).await.unwrap();
    let q = |before| PendingQuery { first_pending_before: before, now: t(101), limit: 10, wait: Duration::ZERO };
    assert!(n.pending(&q(t(99))).await.unwrap().is_empty());
    assert_eq!(n.pending(&q(t(100))).await.unwrap().len(), 1);
}
#[tokio::test] async fn pending_wakes_on_publish() {
    let n = MemoryNotifications::new(); let n2 = n.clone();
    let waiter = tokio::spawn(async move {
        n2.pending(&PendingQuery { first_pending_before: t(10), now: t(10), limit: 1, wait: Duration::from_secs(30) }).await.unwrap() });
    tokio::task::yield_now().await;
    n.publish(&[note(&key("cus_1"), t(1), false)]).await.unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), waiter).await.unwrap().unwrap().len(), 1);
}
#[tokio::test] async fn receiver_silence_is_the_longest_gap() {
    let n = MemoryNotifications::new();
    assert_eq!(n.longest_silence(t(0), t(100)).await.unwrap(), Duration::from_secs(100));
    for (r, at) in [("a", 10), ("b", 20), ("a", 70)] { n.heartbeat(r, t(at)).await.unwrap(); }
    assert_eq!(n.longest_silence(t(0), t(100)).await.unwrap(), Duration::from_secs(50));
    assert_eq!(n.longest_silence(t(60), t(100)).await.unwrap(), Duration::from_secs(30));
}
```

- [ ] **Step 3: Run** `cargo test -p ductkit-core -j 4 notif`. Expected: FAIL.
- [ ] **Step 4: Implement** the port and `MemoryNotifications` (a `tokio::sync::Notify` wakes waiters; the wait uses real time, since it only bounds a long-poll).
- [ ] **Step 5: Run** the tests. Expected: PASS. fmt, clippy.
- [ ] **Step 6: Commit** `feat(core): notification store port, fake and contract suite`.

---

### Task 11: Stripe, secrets, configuration, observer and control ports, with fakes and caching wrappers

**Files:**
- Create: `crates/core/src/ports/stripe.rs`, `ports/secrets.rs`, `ports/config.rs`, `ports/observer.rs`, `ports/control.rs`
- Create: `crates/core/src/fakes/stripe.rs`, `fakes/secrets.rs`, `fakes/config.rs`, `fakes/observer.rs`, `fakes/control.rs`
- Create: `crates/core/src/caching.rs`
- Modify: `crates/core/src/lib.rs` (final re-exports), `CLAUDE.md` (one paragraph on core's layout and the `test-util` feature)

**Interfaces — Consumes:** everything above; `Settings`, `SettingsVersion`, `SecretRef` (Task 5); `RowOutcome` (Task 8); `Clock`.

**Produces:**

```rust
// ports/stripe.rs — design section 7.1. The HTTP implementation is stage 3.
pub struct RetrieveRequest { pub scope: Scope, pub kind: EntityType, pub id: String, pub api_version: ApiVersion }
pub enum Retrieved { Live(serde_json::Value), DeletedStub, NotFound }
pub struct ListRequest { pub scope: Scope, pub kind: EntityType, pub parent_id: Option<String>,
                         pub cursor: Option<String>, pub limit: u32, pub api_version: ApiVersion }
pub struct Page { pub items: Vec<serde_json::Value>, pub next_cursor: Option<String> }
#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub enum EventStream { V1, V2 }
pub struct EventsRequest { pub scope: Scope, pub stream: EventStream, pub created_gte: Option<Timestamp>,
                           pub cursor: Option<String>, pub limit: u32 }
pub struct EventHint { pub event_id: String, pub created: Timestamp, pub event_type: String,
                       pub object: String, pub object_id: String, pub account: Option<AccountId> }
pub struct EventPage { pub events: Vec<EventHint>, pub next_cursor: Option<String> }
#[async_trait] pub trait StripeApi: Send + Sync {
    async fn account(&self) -> Result<AccountId, PortError>;                               // NotPermitted for a key that may not read it
    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError>;       // Invalid for a type with Retrieve::None
    async fn list(&self, req: &ListRequest) -> Result<Page, PortError>;
    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError>;
}
// ports/secrets.rs — design section 7.7
pub struct SecretValue(String);                   // Debug and Display print "[redacted]"; `new(impl Into<String>)`, `expose(&self) -> &str`
pub struct SecretVersion(pub String);
pub struct Secret { pub values: Vec<SecretValue>, pub version: SecretVersion }
#[async_trait] pub trait Secrets: Send + Sync {
    async fn get(&self, r: &SecretRef) -> Result<Secret, PortError>;                       // Invalid if unknown
    async fn report_rejected(&self, r: &SecretRef, version: &SecretVersion) -> Result<(), PortError>;
}
// ports/config.rs — design section 7.8
pub struct VersionedSettings { pub version: SettingsVersion, pub settings: Settings }
#[async_trait] pub trait ConfigProvider: Send + Sync { async fn current(&self) -> Result<Arc<VersionedSettings>, PortError>; }
// ports/observer.rs — design section 7.9. Fan-out to required and best-effort observers is stage 3.
#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub enum Delivery { Required, BestEffort }
pub struct Event { pub id: String, pub at: Timestamp, pub pipeline: PipelineId, pub kind: EventKind }
#[non_exhaustive] #[derive(Debug, Clone, PartialEq, Serialize)] #[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    PipelineStarted, LeaseAcquired { token: FencingToken }, LeaseLost, Paused { reason: String }, Resumed, Halted { error_id: String },
    ErrorRaised { error_id: String, component: String, message: String }, ErrorCleared { error_id: String },
    TaskRestarted { task: String, restarts: u32 },
    ConfigApplied { version: SettingsVersion }, ConfigRejected { version: SettingsVersion, problems: u32 },
    SecretRejected { secret: SecretRef },
    NotificationReceived { key: EntityKey, source: Source },
    EntityFetched { key: EntityKey, fetched_at: Timestamp },
    EntityWritten { key: EntityKey, fetched_at: Timestamp, outcome: RowOutcome, generation: Generation },
    EntityDeferred { key: EntityKey, attempts: u32 }, EntityParked { key: EntityKey },
    BackfillStarted { kind: EntityType, account: AccountId, generation: Generation },
    BackfillProgressed { kind: EntityType, account: AccountId, rows: u64 },
    BackfillCompleted { kind: EntityType, account: AccountId, rows: u64 },
    SweepStarted { kind: EntityType, account: AccountId },
    SweepCompleted { kind: EntityType, account: AccountId, rows: u64, leftovers: u64 },
    EventGapDetected { account: AccountId, stream: String }, RateLimited { retry_after_ms: Option<u64> },
    AgentConnected { agent: String }, AgentDisconnected { agent: String },
    AccountDisconnected { account: AccountId },
}
impl Event {
    /// "{account}/{type}/{id}@{fetched_at as microseconds}#{tag}" — the same after a repeat of the same work.
    pub fn entity_event_id(key: &EntityKey, fetched_at: Timestamp, tag: &str) -> String;
}
#[async_trait] pub trait Observer: Send + Sync { async fn emit(&self, events: &[Event]) -> Result<(), PortError>; }
// ports/control.rs — design section 7.10
#[derive(Debug, Clone, PartialEq)]
pub enum Command { Pause { reason: String }, Resume, ClearError { error_id: Option<String> }, Resync { key: EntityKey },
                   Backfill { kind: Option<EntityType> }, SweepNow, RetryParked, Shutdown }
pub struct ControlRequest { pub command: Command, pub reply: tokio::sync::oneshot::Sender<Result<(), String>> }
#[async_trait] pub trait ControlSource: Send + Sync { async fn next(&self) -> Result<ControlRequest, PortError>; } // waits for one

// caching.rs — design section 9.7
pub struct CachingSecrets<S> ; impl<S: Secrets> CachingSecrets<S> { pub fn new(inner: S, clock: Arc<dyn Clock>, ttl: Duration) -> Self; }
pub struct CachingConfig<C> ;  impl<C: ConfigProvider> CachingConfig<C> { pub fn new(inner: C, clock: Arc<dyn Clock>, ttl: Duration) -> Self; }
// both implement their trait

// fakes
pub struct FakeStripe;      // Clone, shared
impl FakeStripe {
    pub fn new(platform: AccountId) -> Self;
    pub fn put(&self, scope: &Scope, kind: EntityType, object: serde_json::Value);       // keyed by object["id"]; replaces
    pub fn delete(&self, scope: &Scope, kind: EntityType, id: &str, leaves_stub: bool);   // then retrieve gives DeletedStub or NotFound
    pub fn push_event(&self, scope: &Scope, stream: EventStream, hint: EventHint);
    pub fn script_retrieve(&self, id: &str, answers: Vec<Retrieved>);                    // served first, in order, before the stored state
    pub fn requests(&self) -> Vec<String>;                                                // "retrieve customer cus_1", "list customer", "events v1"
    pub fn faults(&self) -> &Faults;
}
pub struct StaticSecrets;   impl StaticSecrets { pub fn new() -> Self; pub fn set(&self, r: &str, values: &[&str]);   // bumps the version
                                                 pub fn rejected(&self) -> Vec<(SecretRef, SecretVersion)>; pub fn gets(&self) -> u64; }
pub struct StaticConfig;    impl StaticConfig { pub fn new(settings: Settings) -> Self; pub fn set(&self, settings: Settings); // version "1", "2", ...
                                                pub fn fetches(&self) -> u64; }
pub struct RecordingObserver; impl RecordingObserver { pub fn new() -> Self; pub fn events(&self) -> Vec<Event>; pub fn faults(&self) -> &Faults; }
pub fn control_channel() -> (ControlHandle, ChannelControl);                              // ChannelControl: ControlSource
impl ControlHandle { pub async fn send(&self, command: Command) -> Result<(), String>; } // resolves with the engine's reply
```

**`FakeStripe` behaviour:** `list` returns stored objects of that kind and scope, excluding deleted ones, ordered by `id`, `limit` per page, with `next_cursor` the last ID when more remain; a `parent_id` filters on the object's field named by the registry's parent (`subscription` for subscription items, `invoice` for line items). `events` returns pushed hints with `created >= created_gte`, newest first, paged the same way. `retrieve` of a kind with `Retrieve::None` is `Invalid`. `account` returns the platform ID.

**Caching wrappers:**
- `CachingSecrets::get` serves a cached secret until `ttl` has passed on the clock, then asks the inner provider. `report_rejected` forwards to the inner provider and drops that reference from the cache, so the next `get` asks again. Errors are not cached.
- `CachingConfig::current` serves the cached `Arc` until `ttl` has passed. Errors are not cached; while the inner provider fails and a cached value exists, the cached value is still returned.

- [ ] **Step 1: Write the failing tests:**

```rust
#[test] fn every_port_is_object_safe() {
    fn _f(_: &dyn StripeApi, _: &dyn Secrets, _: &dyn ConfigProvider, _: &dyn Observer, _: &dyn ControlSource,
          _: &dyn Target, _: &dyn Datastore, _: &dyn Lock, _: &dyn NotificationSink, _: &dyn NotificationSource, _: &dyn Clock) {}
}
#[test] fn secret_values_never_print() {
    let s = Secret { values: vec![SecretValue::new("sk_live_abc")], version: SecretVersion("1".into()) };
    assert!(!format!("{s:?}").contains("sk_live_abc")); assert_eq!(s.values[0].expose(), "sk_live_abc");
}
#[test] fn entity_event_ids_are_stable_and_distinct() {
    let k = key("cus_1");
    assert_eq!(Event::entity_event_id(&k, t(5), "written"), Event::entity_event_id(&k, t(5), "written"));
    assert_ne!(Event::entity_event_id(&k, t(5), "written"), Event::entity_event_id(&k, t(6), "written"));
    assert_ne!(Event::entity_event_id(&k, t(5), "written"), Event::entity_event_id(&k, t(5), "fetched"));
}
#[test] fn events_serialize_without_entity_data() {
    let e = EventKind::EntityWritten { key: key("cus_1"), fetched_at: t(5), outcome: RowOutcome::Updated, generation: Generation(2) };
    let v = serde_json::to_value(&e).unwrap();
    assert_eq!(v["type"], "entity_written"); assert_eq!(v["key"]["id"], "cus_1"); assert_eq!(v["outcome"], "updated");
}
#[tokio::test] async fn fake_stripe_tells_a_stub_from_not_found_and_serves_scripts_first() {
    let s = FakeStripe::new(AccountId("acct_p".into())); let scope = Scope::Platform;
    s.put(&scope, EntityType::Customer, json!({ "id": "cus_1", "object": "customer" }));
    s.script_retrieve("cus_1", vec![Retrieved::NotFound]);
    assert!(matches!(s.retrieve(&retrieve("cus_1")).await.unwrap(), Retrieved::NotFound));       // the scripted stale read
    assert!(matches!(s.retrieve(&retrieve("cus_1")).await.unwrap(), Retrieved::Live(_)));
    s.delete(&scope, EntityType::Customer, "cus_1", true);
    assert!(matches!(s.retrieve(&retrieve("cus_1")).await.unwrap(), Retrieved::DeletedStub));
    assert!(matches!(s.retrieve(&retrieve("cus_never")).await.unwrap(), Retrieved::NotFound));
    assert_eq!(s.requests().len(), 4);
}
#[tokio::test] async fn fake_stripe_pages_lists_and_filters_children() {
    // 5 customers, limit 2 -> pages of 2, 2, 1 following next_cursor, none repeated, deleted ones absent;
    // subscription items with "subscription": "sub_1" / "sub_2", list with parent_id "sub_1" -> only sub_1's
}
#[tokio::test] async fn fake_stripe_refuses_to_retrieve_a_line_item() {
    let s = FakeStripe::new(AccountId("acct_p".into()));
    let req = RetrieveRequest { kind: EntityType::InvoiceLineItem, ..retrieve("il_1") };
    assert_eq!(s.retrieve(&req).await.unwrap_err().kind, PortErrorKind::Invalid);
}
#[tokio::test] async fn caching_secrets_refresh_on_ttl_and_on_rejection() {
    let inner = StaticSecrets::new(); inner.set("k", &["v1"]);
    let clock = FakeClock::new(t(0));
    let c = CachingSecrets::new(inner.clone(), Arc::new(clock.clone()), Duration::from_secs(60));
    let r = SecretRef("k".into());
    let first = c.get(&r).await.unwrap(); c.get(&r).await.unwrap();
    assert_eq!(inner.gets(), 1);
    inner.set("k", &["v2"]);
    assert_eq!(c.get(&r).await.unwrap().values[0].expose(), "v1");                 // still cached
    c.report_rejected(&r, &first.version).await.unwrap();
    assert_eq!(inner.rejected().len(), 1);
    assert_eq!(c.get(&r).await.unwrap().values[0].expose(), "v2");                 // asked again
    clock.advance(Duration::from_secs(61)); c.get(&r).await.unwrap();
    assert_eq!(inner.gets(), 3);
}
#[tokio::test] async fn caching_config_serves_the_last_value_through_an_outage() {
    // StaticConfig wrapped with ttl 10s: two calls -> one fetch; advance 11s and set() -> new version;
    // make the inner fail (wrap it in a test-local provider that errors on demand), advance 11s -> the cached Arc, not an error;
    // a CachingConfig with nothing cached and a failing inner -> the error
}
#[tokio::test] async fn control_commands_get_their_reply() {
    let (handle, source) = control_channel();
    let engine = tokio::spawn(async move {
        let req = source.next().await.unwrap(); assert_eq!(req.command, Command::Pause { reason: "maintenance".into() });
        req.reply.send(Err("already paused".into())).unwrap();
    });
    assert_eq!(handle.send(Command::Pause { reason: "maintenance".into() }).await, Err("already paused".into()));
    engine.await.unwrap();
}
#[tokio::test] async fn the_recording_observer_keeps_order_and_can_fail() {
    // emit two batches -> events() in order; faults().fail_next(1, Unavailable) -> emit errs and records nothing
}
```

Write the three tests given as comments from their comments.

- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4`. Expected: FAIL (missing items).
- [ ] **Step 3: Implement** the ports, fakes and `caching.rs`.
- [ ] **Step 4: Run** `cargo test --workspace -j 4`. Expected: PASS, including the mock's suite untouched. fmt, clippy on the workspace.
- [ ] **Step 5: Update `CLAUDE.md`**: under Project, describe `crates/core`'s modules (`rules`, `ports`, `fakes`, `contract`, `state`, `mapping`, `settings`) in one short paragraph, and note that fakes and contract suites need the `test-util` feature from other crates.
- [ ] **Step 6: Commit** `feat(core): stripe, secrets, config, observer and control ports with fakes and caching`.

---

## After this plan

Stage 2 (`crates/store-sqlite`) implements `Datastore`, `Lock`, `NotificationSink` and `NotificationSource` and must pass `contract::datastore::run`, `contract::lock::run` and `contract::notify::run`. Stage 3 builds the engine's live path on these ports and adds `GET /v1/account` to the mock.
