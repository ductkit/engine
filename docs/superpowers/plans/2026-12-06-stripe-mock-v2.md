# Stripe Mock v2 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace `crates/stripe-mock` with a v2 mock of the Stripe API built from a version-neutral internal model, one module per object type, and flows with declared event orders.

**Architecture:** Four crates with one-way dependencies: `stripe-codegen` (tool), `stripe-schema` (vendored OpenAPI specs, generated types per API version, validator), `stripe-world` (internal model, type modules, flows, task queue, truth log), `stripe-mock` (views over HTTP, events, webhooks, faults, the Rust handle). The world records what happened; everything a consumer sees is rendered from it when served, at the API version asked for.

**Tech Stack:** Rust edition 2024, tokio, axum 0.8, reqwest, serde / serde_json (`preserve_order`), rand_chacha, hmac + sha2, syn / quote / prettyplease for the generator.

**Spec:** `docs/2026-12-06-stripe-mock-v2-design.md`. Section numbers below ("spec 8.2") refer to it. Calibration rows ("A.6", "T.2") refer to `docs/stripe-mock-calibration.md`.

## Global Constraints

- Work on branch `feat/stripe-mock-v2`, created in place from `docs/stripe-mock-v2-design`. No git worktrees.
- v1 is reachable only through the git tag `stripe-mock-v1` made in Task 1. Read it with `git show stripe-mock-v1:<path>`. v1 code may be reused where it fits this structure without bending it (spec 16); otherwise write new.
- Package names are `ductkit-stripe-codegen`, `ductkit-stripe-schema`, `ductkit-stripe-world`, `ductkit-stripe-mock`; directories `crates/stripe-codegen`, `crates/stripe-schema`, `crates/stripe-world`, `crates/stripe-mock`.
- Crate metadata inherits from `[workspace.package]`; every dependency version is declared once in the root `[workspace.dependencies]`.
- Dependencies run schema → world → mock only. `stripe-world` must not depend on axum, reqwest or tokio's net features.
- Supported API versions: `2026-11-18.endive`, `2026-08-26.dahlia`, `2025-02-24.acacia`. None is primary; no code may special-case one as the default.
- The world's write interface is `pub(crate)`. The mock changes truth only through `World::run`, `World::advance_to`, `World::pagination_write`, `World::connect_account`, `World::disconnect_account`.
- Every write passes an `Announce` value. There is no default.
- The Stripe-facing API is `GET` only.
- Every fault defaults to off. `Config.api_version` has no default.
- Internal structs never leave `stripe-world`; every truth read takes an `ApiVersion` and returns rendered JSON.
- Every task ends with `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` clean, then a commit ending with the repository's attribution lines.
- No test assertion may depend on luck in the seed or on real-HTTP timing.

## Review Focus

Inputs and conditions the spec implies but does not test, most likely first. Each is pinned by a test in the task named.

1. **Malformed query input** (`limit=abc`, `created[gt]=x`, `expand[]=no.such.path`, an over-long cursor): a Stripe-style 400, never a panic or a 500. Task 9 and Task 10.
2. **A webhook receiver that is unreachable or never answers**: deliveries fail and retry, `settle` still returns with the delivery recorded as abandoned, and the mock shuts down cleanly. Task 14 and Task 26.
3. **An empty world** (all rates 0, no history, no destinations): every list is empty, both event lists are empty, `settle` returns without advancing more than the largest lag. Task 8 and Task 26.
4. **A very large clock step** (400 simulated days at busy rates): completes without stack growth or quadratic time, retention drops old events, and a cursor naming an expired event answers 404. Task 8 and Task 24.
5. **Clock misuse** (`advance_to` a past time, `step(0)`, operations after `settle` without `resume`): a typed error or a no-op, never a corrupted truth log. Task 9 and Task 26.

---

## File Structure

```
crates/stripe-codegen/
  src/lib.rs            generate(): specs + allowlist -> generated files
  src/mapping.rs        OpenAPI schema -> Rust type mapping
  src/share.rs          shape hashing and sharing across versions
  src/main.rs           thin CLI: write or check
crates/stripe-schema/
  openapi/<version>.json, openapi/README.md
  fixtures/calibration/<row>/*.json
  src/lib.rs
  src/version.rs        ApiVersion
  src/spec.rs           lazily parsed specs; path, parameter, event and field queries
  src/validator.rs      validate_schema, validate_response
  src/support/          expandable.rs, list.rs, double_option.rs
  src/generated/        shapes/*.rs, acacia.rs, dahlia.rs, endive.rs, v2.rs (never edited by hand)
  tests/vendored.rs, tests/generated_fresh.rs, tests/validator.rs
crates/stripe-world/
  src/lib.rs
  src/time.rs, rng.rs, dist.rs, id.rs, scope.rs
  src/registry.rs       ObjectType, Object, TypeDescriptor, REGISTRY
  src/truth.rs          Entry, TruthLog, ChangeKind, Cause
  src/write.rs          Step, Announce, Evidence, WhenOff
  src/events.rs         EventRecord, EventStore
  src/view.rs           View, Found
  src/render.rs         render(), render_deleted(), ExpandTree
  src/tags.rs           Tag, Claim
  src/tasks.rs          Task, TaskClass, TaskQueue
  src/flows/mod.rs      Flow, FlowDecl, StepDecl, Ev, FlowError, FlowRun
  src/flows/{customers,catalog,payments,invoices,subscriptions,checkout,accounts}.rs
  src/generator.rs      rate-driven driver, history
  src/config.rs         WorldConfig and its parts
  src/world.rs          World: the only public entry to state
  src/types/<name>/{mod,model,descriptor,render,fields}.rs   one directory per type
  tests/*.rs
crates/stripe-mock/
  src/lib.rs
  src/config.rs         Config (wraps WorldConfig), validation, TOML
  src/handle.rs         MockStripe
  src/clock.rs          virtual and wall clock drivers
  src/claims.rs         tagged API rules (spec 13.4)
  src/api/{mod,gate,scope,error,list,expand,resources,events_v1,events_v2,accounts,destinations}.rs
  src/truth.rs          rendered truth reads, subscription
  src/delivery/{mod,queue,signing,sender,log}.rs
  src/faults/{mod,log,transport,stale_read,pagination_write,event_visibility,delivery}.rs
  src/settle.rs
  tests/common/mod.rs, tests/*.rs, tests/acceptance/*.rs
```

---

### Task 1: Tag v1, move the specs, delete v1

**Files:**
- Create: `crates/stripe-schema/Cargo.toml`, `crates/stripe-schema/src/lib.rs`, `crates/stripe-schema/src/version.rs`, `crates/stripe-schema/openapi/README.md`, `crates/stripe-schema/tests/vendored.rs`
- Move: `crates/stripe-mock/openapi/spec3.json` → `crates/stripe-schema/openapi/2026-11-18.endive.json`; `spec3.2026-08-26.dahlia.json` → `2026-08-26.dahlia.json`; `spec3.2025-02-24.acacia.json` → `2025-02-24.acacia.json`
- Delete: `crates/stripe-mock/`, `docs/stripe-mock-spec.md`
- Modify: `Cargo.toml` (root), `CLAUDE.md`

**Interfaces:**
- Produces:
  ```rust
  // ductkit_stripe_schema
  #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
  pub enum ApiVersion { Acacia, Dahlia, Endive }   // ordered oldest first
  impl ApiVersion {
      pub const ALL: [ApiVersion; 3];
      pub fn as_str(self) -> &'static str;          // "2025-02-24.acacia" etc.
      pub fn parse(s: &str) -> Option<ApiVersion>;
      pub fn spec_json(self) -> &'static str;       // include_str! of the vendored file
  }
  ```

- [ ] **Step 1: Branch and tag**

```bash
git switch -c feat/stripe-mock-v2
git tag stripe-mock-v1
```

- [ ] **Step 2: Write the failing test `crates/stripe-schema/tests/vendored.rs`**

`vendored_specs_are_pinned`: for each version, assert `info.version` in the parsed JSON equals `as_str()`, and the file's byte length and SHA-256 equal:

| Version | Bytes | SHA-256 |
|---|---|---|
| endive | 5,190,895 | `e1fd0c9ed163b6ec53594ac30d60b251d7cef5a0ee911760bc89cdceafbe227b` |
| dahlia | 4,518,735 | `2c31317cdff103e4495b5b3501004d9ddc0af61f43b0ab819e2db392eef008f6` |
| acacia | 6,823,874 | `1199cc3c55746cb73b7be5c67b6e41f9b30b6ac428ca6c6d5ac904fa0f7b6acd` |

`parse_round_trips`: `ApiVersion::parse(v.as_str()) == Some(v)` for all; `parse("2020-01-01") == None`.

- [ ] **Step 3: Move the three spec files with `git mv`; write `openapi/README.md`** with the provenance table from `git show stripe-mock-v1:crates/stripe-mock/openapi/README.md` (file, `info.version`, source path, commit, size, SHA-256), dropping every mention of a pinned version.

- [ ] **Step 4: Create the schema crate** with `ApiVersion` as above. Dependencies: `serde`, `serde_json`; dev: `sha2`, `hex`.

- [ ] **Step 5: Delete v1**

```bash
git rm -r -q crates/stripe-mock docs/stripe-mock-spec.md
```

In the root `Cargo.toml`: remove the `ductkit-stripe-mock` path dependency and `tokio-tungstenite`; add `ductkit-stripe-schema = { path = "crates/stripe-schema" }`.

- [ ] **Step 6: Rewrite `CLAUDE.md`'s Project, Design docs and Commands sections** for the four crates. Design doc: `docs/2026-12-06-stripe-mock-v2-design.md`. Regeneration command: `DUCTKIT_REGEN=1 cargo test -p ductkit-stripe-schema --test generated_fresh`. Remove the `serve` and `check` commands. Note that v1 is at tag `stripe-mock-v1`.

- [ ] **Step 7: Run** `cargo test --workspace`. Expected: `vendored_specs_are_pinned` and `parse_round_trips` pass.

- [ ] **Step 8: Commit** `chore: remove the v1 Stripe mock, keep its OpenAPI specs in a schema crate`

---

### Task 2: Code generator with shape sharing

**Files:**
- Create: `crates/stripe-codegen/{Cargo.toml,src/lib.rs,src/mapping.rs,src/share.rs,src/main.rs}`
- Create: `crates/stripe-schema/src/support/{mod,expandable,list,double_option}.rs`, `crates/stripe-schema/src/generated/**`, `crates/stripe-schema/tests/generated_fresh.rs`
- Reference: `git show stripe-mock-v1:crates/stripe-mock/tests/codegen/` (type mapping), `git show stripe-mock-v1:crates/stripe-mock/src/stripe/{expandable,list,double_option}.rs`

**Interfaces:**
- Produces:
  ```rust
  // ductkit_stripe_codegen
  pub struct SpecInput<'a> { pub module: &'a str /* "acacia" */, pub json: &'a str }
  pub const ALLOWLIST: &[&str];
  pub fn generate(specs: &[SpecInput<'_>], allowlist: &[&str]) -> BTreeMap<String /* relative path */, String>;
  ```
  ```rust
  // ductkit_stripe_schema::generated
  pub mod shapes;                    // one file per distinct shape: shapes/<schema>_<oldest module>.rs
  pub mod acacia; pub mod dahlia; pub mod endive;   // `pub use super::shapes::customer_acacia::Customer;` etc.
  pub mod v2;                        // v2.core.event and v2.core.event_destination from the newest spec that has them
  // ductkit_stripe_schema::support
  pub enum Expandable<T> { Id(String), Object(Box<T>) }
  pub struct List<T> { pub data: Vec<T>, pub has_more: bool, pub url: String, pub total_count: Option<u64> }
  ```
- `ALLOWLIST`: `customer`, `deleted_customer`, `product`, `deleted_product`, `price`, `subscription`, `subscription_item`, `deleted_subscription_item`, `invoice`, `deleted_invoice`, `line_item`, `invoiceitem`, `deleted_invoiceitem`, `payment_intent`, `charge`, `refund`, `payment_method`, `invoice_payment`, `checkout.session`, `account`, `application`, `event`, `error`, `webhook_endpoint`, `v2.core.event`, `v2.core.event_destination`. A schema a version lacks (`invoice_payment` at acacia) is skipped for that version.

- [ ] **Step 1: Write failing unit tests in `crates/stripe-codegen/src/lib.rs`** over two small hand-written specs:
  - `identical_schemas_share_one_shape`: two specs with the same `customer` schema produce one `shapes/customer_a.rs`, and both `a.rs` and `b.rs` re-export it.
  - `different_schema_gets_its_own_shape`: adding a field in spec `b` produces `shapes/customer_b.rs`.
  - `a_change_in_a_referenced_schema_splits_the_referrer`: `invoice` unchanged but its non-expandable reference `line_item` changed gives two invoice shapes.
  - `required_nullable_field_is_always_serialized_option`, `optional_field_is_omitted_when_none`, `optional_nullable_field_is_double_option`, `one_value_enum_cannot_be_set_wrong`, `unknown_fields_are_denied_on_deserialize`: assert on the generated source text.

- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-codegen`. Expected: fail, `generate` not defined.

- [ ] **Step 3: Implement `generate`.** Port v1's mapping (spec 7.2). Sharing: a shape's identity is the hash of its schema with every non-expanded `$ref` replaced by the referenced schema's own identity; expandable references contribute only the target's name, and an expandable field is emitted as `Expandable<serde_json::Value>` (spec 7.2). A shape file is named after the oldest module that has it.

- [ ] **Step 4: Run** `cargo test -p ductkit-stripe-codegen`. Expected: pass.

- [ ] **Step 5: Write `crates/stripe-schema/tests/generated_fresh.rs`**

`generated_code_is_fresh`: call `generate` with the three vendored specs and `ALLOWLIST`; assert the result equals the files under `src/generated/` exactly (same set, same bytes). With `DUCTKIT_REGEN=1` it writes them instead and passes. `main.rs` offers the same as `cargo run -p ductkit-stripe-codegen -- write|check`.

- [ ] **Step 6: Generate and commit the output**

Run: `DUCTKIT_REGEN=1 cargo test -p ductkit-stripe-schema --test generated_fresh`, then `cargo test -p ductkit-stripe-schema`. Expected: pass; `cargo build -p ductkit-stripe-schema` compiles the generated types.

- [ ] **Step 7: Commit** `feat(stripe-schema): generate types per API version with shared shapes`

---

### Task 3: Spec queries and the validator

**Files:**
- Create: `crates/stripe-schema/src/spec.rs`, `crates/stripe-schema/src/validator.rs`, `crates/stripe-schema/tests/validator.rs`
- Reference: `git show stripe-mock-v1:crates/stripe-mock/tests/spec_validator/mod.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct Violation { pub path: String, pub message: String }
  pub struct FieldInfo { pub name: String, pub required: bool, pub nullable: bool, pub expandable: bool }
  pub fn validate_schema(v: ApiVersion, schema: &str, body: &serde_json::Value) -> Result<(), Vec<Violation>>;
  /// `path` is a concrete request path such as "/v1/customers/cus_1"; resolves the path template and its 200 schema.
  pub fn validate_response(v: ApiVersion, path: &str, body: &serde_json::Value) -> Result<(), Vec<Violation>>;
  pub fn has_path(v: ApiVersion, template: &str) -> bool;          // "/v1/invoice_payments/{invoice_payment}"
  pub fn query_params(v: ApiVersion, template: &str) -> Vec<String>;
  pub fn event_types(v: ApiVersion) -> &'static [String];          // the webhook `enabled_events` enum
  pub fn schema_fields(v: ApiVersion, schema: &str) -> Vec<FieldInfo>;
  /// The newest version whose spec has `schema`; used for `/v2/` and thin events.
  pub fn newest_with(schema: &str) -> Option<ApiVersion>;
  ```
- The validator reads the spec JSON only, never `generated`. It is as strict as the generated types: an unlisted field, a missing required field, a `null` the schema does not allow and an unknown enum value are each a violation.
- Allowances, as one `const ALLOWANCES` list (spec 13.1): `total_count` on list objects; an `invoice` with no `id` only when called through `validate_schema_allowing(v, schema, body, Allowance::UpcomingInvoice)`.

- [ ] **Step 1: Write failing tests `tests/validator.rs`**
  - `accepts_a_minimal_customer`: a customer built from the generated endive type with required fields validates at endive.
  - `rejects_unknown_field`, `rejects_missing_required`, `rejects_null_where_not_nullable`, `rejects_unknown_enum_value`: one mutation each of that customer, each yielding exactly one violation whose `path` names the field.
  - `invoice_payment_path_absent_at_acacia`: `has_path(Acacia, "/v1/invoice_payments") == false`, `true` at dahlia and endive.
  - `event_enum_has_core_types`: `event_types(v)` contains `customer.created` and `invoice.paid` at every version, and `invoice_payment.paid` only where `has_path(v, "/v1/invoice_payments")`.
  - `v2_event_schema_found`: `newest_with("v2.core.event") == Some(Endive)`.
  - `validate_response_resolves_templates`: a list body for `/v1/customers` and an object body for `/v1/customers/cus_x` both validate.

- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-schema --test validator`. Expected: fail.
- [ ] **Step 3: Implement `spec.rs`** (each spec parsed once into a `OnceLock`) **and `validator.rs`.**
- [ ] **Step 4: Run** the same command. Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-schema): spec queries and an independent payload validator`

---

### Task 4: World foundations

**Files:**
- Create: `crates/stripe-world/{Cargo.toml,src/lib.rs,src/time.rs,src/rng.rs,src/dist.rs,src/id.rs,src/scope.rs}`
- Reference: `git show stripe-mock-v1:crates/stripe-mock/src/{rng,time}.rs`

**Interfaces:**
- Produces:
  ```rust
  #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
  pub struct SimTime(pub i64);                       // milliseconds since the Unix epoch
  impl SimTime { pub fn unix_seconds(self) -> i64; pub fn plus(self, d: Duration) -> SimTime; pub fn rfc3339_millis(self) -> String; }
  #[derive(Clone)] pub struct RngStreams { /* seed */ }
  impl RngStreams { pub fn new(seed: u64) -> Self; pub fn stream(&self, name: &str) -> SimRng; }
  pub struct SimRng;                                  // ChaCha-based; uniform(), chance(p), range(lo..=hi), pick(&[T])
  pub enum Distribution { Fixed { ms: u64 }, Lognormal { median_ms: u64, p99_ms: u64, max_ms: u64 } }
  impl Distribution { pub fn sample(&self, rng: &mut SimRng) -> Duration; pub fn cap(&self) -> Duration; }
  pub fn new_id(rng: &mut SimRng, prefix: &str, len: usize) -> String;   // prefix + [A-Za-z0-9]{len}
  #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)] pub struct AccountId(String);   // "acct_" + 16 alphanumerics
  impl AccountId { pub fn parse(s: &str) -> Option<AccountId>; pub fn as_str(&self) -> &str; }
  ```
- `Lognormal.max_ms` is required: it is the cap that makes `settle` finite (spec 11.2).

- [ ] **Step 1: Write failing unit tests**
  - `streams_are_independent`: drawing 100 values from stream `"a"` leaves the first value of stream `"b"` unchanged.
  - `same_seed_same_draws`, `different_seed_different_draws`.
  - `lognormal_never_exceeds_cap`: 10,000 samples all `<= cap()`.
  - `account_id_rejects_bad_shapes`: `"acct_short"`, `"cus_1234567890abcdef"` → `None`.
  - `rfc3339_has_millis`: `SimTime(1_767_225_600_123).rfc3339_millis() == "2026-01-01T00:00:00.123Z"`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-world`. Expected: fail.
- [ ] **Step 3: Implement.** Stream seeds derive from `(seed, name)` by SHA-256.
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-world): time, random streams, distributions and IDs`

---

### Task 5: Registry, truth log and the write interface

**Files:**
- Create: `crates/stripe-world/src/{registry.rs,truth.rs,write.rs,events.rs,world.rs,config.rs}`, `crates/stripe-world/src/types/mod.rs`, `crates/stripe-world/src/types/customer/{mod,model,descriptor}.rs`
- Test: `crates/stripe-world/tests/truth.rs`

**Interfaces:**
- Produces:
  ```rust
  pub enum ObjectType { Customer, Product, Price, Subscription, SubscriptionItem, Invoice, InvoiceLineItem,
                        InvoiceItem, PaymentIntent, Charge, Refund, PaymentMethod, InvoicePayment, CheckoutSession, Account }
  pub struct ObjectKey { pub scope: AccountId, pub ty: ObjectType, pub id: String }
  pub(crate) enum Object { Customer(Customer), /* one variant per type, added as types arrive */ }
  pub(crate) trait Model: Clone + Into<Object> { const TYPE: ObjectType; fn of(o: &Object) -> Option<&Self>; }

  pub struct TypeDescriptor {
      pub ty: ObjectType, pub object: &'static str, pub prefix: &'static str,
      pub parent: Option<Parent>,                 // Parent { ty, link: fn(&Object) -> &str }
      pub since: ApiVersion,
      pub retrieve: Option<&'static str>,         // "/v1/customers/{id}"
      pub list: Option<ListEndpoint>,             // { path, required: &[&str] }
      pub sublists: &'static [SubList],           // { path, parent: ObjectType, child_order: Order }
      pub filters: &'static [&'static str],
      pub filter: fn(&Object, param: &str, value: &str) -> Option<bool>,   // None: bad value
      pub default_visible: fn(&Object) -> bool,
      pub has_created: bool,
      pub embedded: &'static [Embedded],          // { field, child, order: Order, includable: bool }
      pub expand: &'static [ExpandPath],          // { path, target: ObjectType }
      pub delete: DeleteStyle,                    // Stub | NotFound | Never
      pub events: &'static [&'static str],
      pub scope_object: bool,
  }
  pub enum Order { CreationAsc, NewestFirst }
  pub static REGISTRY: &[&TypeDescriptor];
  pub fn descriptor(ty: ObjectType) -> &'static TypeDescriptor;

  pub enum ChangeKind { Created, Updated, Deleted }
  pub enum Origin { Request, Time }
  pub struct Cause { pub flow: &'static str, pub run: u64, pub step: u32, pub origin: Origin }
  pub struct Entry { pub seq: u64, pub at: SimTime, pub key: ObjectKey, pub version: u64, pub kind: ChangeKind,
                     pub(crate) state: Object, pub announced: Announced, pub cause: Cause }
  pub enum Announced { Events(Vec<u64 /* event ordinal */>), ByParent, ScopeEvent, Silent }

  pub(crate) enum Announce {
      Events(&'static [&'static str]),
      ByParent,
      ScopeEvent,
      Silent { evidence: Evidence, when_off: WhenOff },
  }
  pub enum Evidence { Calibrated(&'static str), NoEventType }
  pub enum WhenOff { Announce(&'static str), Skip, ByHand }

  pub(crate) struct Step<'w> { /* world, cause */ }
  impl Step<'_> {
      pub(crate) fn now(&self) -> SimTime;
      pub(crate) fn get<T: Model>(&self, id: &str) -> Option<&T>;          // live only
      pub(crate) fn create<T: Model>(&mut self, id: String, obj: T, how: Announce);
      pub(crate) fn update<T: Model>(&mut self, id: &str, f: impl FnOnce(&mut T), how: Announce) -> bool;  // false: no change
      pub(crate) fn delete(&mut self, ty: ObjectType, id: &str, how: Announce);
      pub(crate) fn touch(&mut self, ty: ObjectType, id: &str, how: Announce);   // a new version with unchanged state
      pub(crate) fn emit(&mut self, event: &'static str, subject: Subject);  // an event with no write
      pub(crate) fn silent_on(&self) -> bool;
  }
  pub enum Subject { Object(ObjectKey), UpcomingInvoice { subscription: String }, Application }

  pub struct EventRecord { pub ordinal: u64, pub ty: &'static str, pub scope: AccountId, pub created: SimTime,
                           pub subject: Subject, pub write_seq: Option<u64>, pub seq: u64 /* end of step */,
                           pub origin: Origin, pub request_id: Option<String>, pub thin: bool /* has a thin twin */ }
  impl World {
      pub fn new(config: WorldConfig) -> World;
      pub fn now(&self) -> SimTime;
      pub fn platform(&self) -> &AccountId;
      pub fn truth_len(&self) -> u64;
      pub fn entries(&self, range: std::ops::Range<u64>) -> &[Entry];
      pub fn events(&self) -> &[EventRecord];
      pub(crate) fn step<R>(&mut self, scope: &AccountId, cause: Cause, f: impl FnOnce(&mut Step) -> R) -> R;
  }
  pub struct WorldConfig { pub seed: u64, pub start: SimTime, pub silent_changes: bool, pub platform_account: AccountId,
                           pub nested_list_page_size: usize, /* accounts, history, rates added in Task 8 */ }
  ```
- Rules the implementation must hold:
  - `seq` is `index + 1`; a per-object `version` starts at 1.
  - An `update` whose closure leaves the struct equal records nothing and returns `false`.
  - At the end of a step, every event of the step gets `seq` = the last truth `seq` of the step (spec 8.2, D.2).
  - `Announce::ByParent` on a type with no `parent` panics in debug and test builds.
  - `Announce::ScopeEvent` requires the step to `emit` an `account.application.*` event; same panic otherwise.
  - A child change is a parent change (spec 6.1): a step that writes a child with `ByParent` must also `update` or `touch` its parent with `Events`. `touch` exists because the parent's internal struct often does not change when a child does (items moving to the next period), and a no-op `update` records nothing. The step panics at its end if a `ByParent` child has no such parent write. (Tested in Task 15.)
  - With `silent_changes == false`: `Silent { when_off: Announce(e) }` behaves as `Events(&[e])`; `Skip` makes the write a no-op returning `false`; `ByHand` panics, because the flow must branch on `silent_on()` before reaching it.
  - `events` carries `thin = false` for the snapshot-only types of spec 5.4.
- `Customer` model fields: `id`, `created: SimTime`, `email: Option<String>`, `name: Option<String>`, `description: Option<String>`, `metadata: BTreeMap<String,String>`, `address: Option<Address>`, `currency: Option<String>`, `delinquent: bool`, `balance: i64`. Descriptor: prefix `cus_`, retrieve `/v1/customers/{id}`, list `/v1/customers`, filters `email`, `has_created: true`, `delete: Stub`, events `customer.created|updated|deleted`.

- [ ] **Step 1: Write failing tests `tests/truth.rs`** using a `#[doc(hidden)] pub mod testing` in the world crate that exposes `testing::with_step(world, |step| ...)`:
  - `seq_is_gap_free_and_versions_start_at_one`: three creates and two updates give `seq` 1..=5 and versions 1, 2, 3 on the updated customer.
  - `noop_update_records_nothing`.
  - `events_point_at_the_end_of_their_step`: a step that creates then updates a customer with `Events` each yields two events whose `seq` both equal the update's `seq`, with distinct `write_seq`.
  - `silent_off_announce_emits_the_event`, `silent_off_skip_drops_the_write`, `silent_off_by_hand_panics`.
  - `delete_keeps_last_state_and_kind_deleted`.
  - `registry_has_no_duplicate_prefixes_or_objects`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-world --test truth`. Expected: fail.
- [ ] **Step 3: Implement** the files above. Per object keep `Vec<(seq, version, kind)>` so Task 6 can look up state as of a `seq` by binary search.
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-world): registry, truth log and the announcing write interface`

---

### Task 6: Views and rendering, with the customer renderers

**Files:**
- Create: `crates/stripe-world/src/{view.rs,render.rs}`, `crates/stripe-world/src/types/customer/{render,fields}.rs`
- Test: `crates/stripe-world/tests/render_customer.rs`

**Interfaces:**
- Consumes: Task 3 `validate_schema`, `schema_fields`; Task 5 `World`, `Object`, `descriptor`.
- Produces:
  ```rust
  pub struct View<'w> { /* world */ pub scope: AccountId, pub version: ApiVersion, pub as_of: u64 }
  impl World { pub fn view(&self, scope: AccountId, version: ApiVersion, as_of: u64) -> View<'_>; }
  pub enum Found<'w> { Live(Obj<'w>), Deleted(Obj<'w>) }       // Obj is an opaque handle to an Object at a version
  impl<'w> View<'w> {
      pub fn find(&self, ty: ObjectType, id: &str) -> Option<Found<'w>>;          // None: did not exist at as_of
      pub fn all(&self, ty: ObjectType) -> Vec<Obj<'w>>;                           // creation order, live at as_of
      pub fn children(&self, parent: ObjectType, parent_id: &str, child: ObjectType) -> Vec<Obj<'w>>;  // creation order, live
      pub fn page_size(&self) -> usize;
  }
  impl Obj<'_> { pub fn key(&self) -> ObjectKey; pub fn created_ordinal(&self) -> u64; pub fn version(&self) -> u64;
                 pub fn passes(&self, param: &str, value: &str) -> Option<bool>; pub fn default_visible(&self) -> bool; }

  #[derive(Default, Clone)] pub struct ExpandTree { /* path segments */ }
  impl ExpandTree { pub fn parse(ty: ObjectType, paths: &[String], list: bool) -> Result<ExpandTree, ExpandError>;
                    pub fn child(&self, field: &str) -> Option<&ExpandTree>; }
  pub enum ExpandError { Unknown(String), TooDeep(String) }     // depth limit 4
  pub fn render(view: &View, obj: &Obj, expand: &ExpandTree) -> serde_json::Value;
  pub fn render_deleted(view: &View, obj: &Obj) -> Option<serde_json::Value>;     // Some for DeleteStyle::Stub
  pub enum Presence { Present, Null, Absent }
  pub fn field_presence(ty: ObjectType, version: ApiVersion) -> &'static [(&'static str, Presence)];
  ```
- Each type's `render.rs` exposes `pub(crate) fn render(view: &View, o: &T, expand: &ExpandTree) -> serde_json::Value`, which matches on `view.version` and calls one private function per distinct shape. Each such function returns the generated type for that shape and is serialized with `serde_json::to_value`. Expandable fields ask `expand.child("<field>")`; when present and the target is found in the view, they render it with the child tree, else emit the ID.

- [ ] **Step 1: Write failing tests**
  - `view_as_of_returns_the_older_state`: update a customer's email twice; a view at the first update's `seq` renders the first email.
  - `view_before_creation_finds_nothing`.
  - `customer_validates_at_every_version`: for each `ApiVersion`, `validate_schema(v, "customer", &render(..))` is `Ok`.
  - `deleted_customer_renders_the_stub`: exactly `{"id": .., "object": "customer", "deleted": true}`, valid against `deleted_customer`.
  - `customer_field_presence_covers_the_schema`: for each version, the names in `field_presence(Customer, v)` equal the names in `schema_fields(v, "customer")`, and every `Present` or `Null` field is a key of the rendered object while every `Absent` one is not.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-world --test render_customer`. Expected: fail.
- [ ] **Step 3: Implement.** Take the customer's presence list from `git show stripe-mock-v1:crates/stripe-mock/src/model/customer.rs`; the customer has no `next_invoice_sequence` (B.1).
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-world): as-of views and per-version rendering`

---

### Task 7: Flow framework, tags, and the customer and catalog flows

**Files:**
- Create: `crates/stripe-world/src/tags.rs`, `crates/stripe-world/src/flows/{mod,customers,catalog}.rs`, `crates/stripe-world/src/types/{product,price}/{mod,model,descriptor,render,fields}.rs`
- Test: `crates/stripe-world/tests/flows_catalog.rs`, `crates/stripe-world/tests/flow_declarations.rs`

**Interfaces:**
- Produces:
  ```rust
  pub enum Tag { Calibrated(&'static str), Documented(&'static str), Assumed(&'static str) }
  pub struct Claim { pub area: &'static str, pub what: &'static str, pub tag: Tag }

  pub enum Ev { One(&'static str), Opt(&'static str), Each(&'static str) }   // exactly once, zero or once, zero or more
  pub struct StepDecl { pub name: &'static str, pub origin: Origin, pub events: &'static [Ev], pub tag: Tag }
  pub struct FlowDecl { pub name: &'static str, pub steps: &'static [StepDecl] }
  pub fn flow_decls() -> Vec<&'static FlowDecl>;
  pub fn claims() -> Vec<Claim>;                    // every StepDecl tag and every Silent evidence

  pub enum Flow { /* one variant per flow, typed parameters */ 
      CreateCustomer { email: Option<String>, name: Option<String> },
      UpdateCustomer { id: String, change: CustomerChange },
      DeleteCustomer { id: String },
      CreateProduct { name: String }, UpdateProduct { id: String, name: String }, ArchiveProduct { id: String }, DeleteProduct { id: String },
      CreatePrice { product: String, unit_amount: i64, currency: String, recurring: Option<Recurring> },
      UpdatePrice { id: String, nickname: String }, ArchivePrice { id: String },
      /* later tasks add variants */ }
  pub struct FlowRun { pub flow: &'static str, pub run: u64, pub created: Vec<ObjectKey> }
  pub enum FlowError { NoSuchObject(ObjectKey), Deleted(ObjectKey), Refused(&'static str), UnknownScope(AccountId) }
  impl World { pub fn run(&mut self, scope: &AccountId, flow: Flow) -> Result<FlowRun, FlowError>; }
  ```
- Event order is the declaration's. At the end of each step the world sorts the step's events into the order of its `StepDecl.events`; if the emitted names do not fit the declaration (a `One` missing, an undeclared name), it panics in debug and test builds.
- Flow declarations for this task (spec 8.4): `create_customer` [`customer.created`], `update_customer` [`customer.updated`], `delete_customer` step 1 [`customer.deleted`] (cascade added in Task 19), `create_product` [`product.created`], `update_product` and `archive_product` [`product.updated`], `delete_product` [`product.deleted`] `Calibrated("T.2")`, `create_price` [`price.created`], `update_price` and `archive_price` [`price.updated`]. All origins `Request`. Tags: `Assumed("carried from v1")` unless a row is given.
- `delete_product` returns `FlowError::Refused("product has prices")` when any price, archived or not, names it.
- Product: prefix `prod_`, filters `active`, `delete: NotFound`. Price: prefix `price_`, filters `active`, `product`, `type`, `currency`, `delete: Never`, expand `product` → Product. Price `unit_amount` is immutable after creation.

- [ ] **Step 1: Write failing tests**
  - `flow_declarations.rs::every_flow_emits_what_it_declares`: a table `CASES: &[(&str, fn(&mut World) -> Flow)]` with at least one case per declared flow; for each, run it on a fresh world and assert the snapshot event names emitted per step equal the declaration under `One`/`Opt`/`Each`. The test fails if a `FlowDecl` has no case. Later tasks add cases to this table.
  - `flows_catalog.rs::delete_product_refused_while_it_has_prices`, `deleted_product_is_not_found_in_a_view`, `archived_price_stays_listed`, `price_expands_its_product` (render with `ExpandTree::parse(Price, &["product".into()], false)` gives an object, without it an ID).
  - `product_and_price_validate_at_every_version`, plus field-presence coverage as in Task 6.
  - `claims_list_every_step`: `claims().len() >=` number of `StepDecl`s.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-world`. Expected: the new tests fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-world): flows with declared event orders; customer, product and price`

---

### Task 8: Task queue, generator, history and reproducibility

**Files:**
- Create: `crates/stripe-world/src/{tasks.rs,generator.rs}`; modify `config.rs`, `world.rs`
- Test: `crates/stripe-world/tests/{tasks.rs,generator.rs}`

**Interfaces:**
- Produces:
  ```rust
  pub enum TaskClass { FillIn, Scheduled }
  impl Step<'_> { pub(crate) fn queue(&mut self, after: Duration, class: TaskClass, flow: Flow); }   // continues this step's cause
  impl World {
      pub fn advance_to(&mut self, t: SimTime) -> Result<(), ClockError>;   // runs generator draws and due tasks in time order
      pub fn next_due(&self) -> Option<SimTime>;                             // earliest runnable task or generator draw
      pub fn set_activity(&mut self, on: bool);                              // off: generator stops, Scheduled tasks freeze
      pub fn activity(&self) -> bool;
      pub fn last_change_at(&self) -> SimTime;                               // `at` of the newest truth entry
      pub fn pagination_write(&mut self, scope: &AccountId, ty: ObjectType) -> Option<FlowRun>;   // None while activity is off
      pub fn set_rates(&mut self, rates: Rates);
  }
  pub enum ClockError { InThePast { now: SimTime, target: SimTime } }
  pub struct Rates { /* f64 per simulated hour, all default 0.0 */
      pub create_customer, update_customer, delete_customer, create_product, update_product, archive_product, delete_product,
      create_price, update_price, archive_price, start_subscription, cancel_subscription, update_subscription,
      one_off_invoice, update_invoice, create_invoice_item, delete_invoice_item, one_off_payment, refund,
      detach_payment_method, checkout: f64,
      pub payment_failure_probability: f64,   // default 0.1
      pub retry_schedule: Vec<Duration>,      // default [3 days]
  }
  pub struct HistoryConfig { pub duration: Duration, pub scale: f64 }
  ```
- Rules:
  - Ties at one instant run in this order: platform before connected accounts in connection order; within a scope, tasks in queue order before generator draws.
  - A `FillIn` task must not queue anything; `Step::queue` called inside one panics in debug and test builds.
  - While activity is off, `advance_to` runs due `FillIn` tasks only. `set_activity(true)` runs overdue `Scheduled` tasks at the current time, in due order.
  - Each generator draw uses the stream `"{scope}/generate/{flow}"`, so changing one rate does not change another flow's draws.
  - History: `World::new` runs the generator from `start - history.duration` to `start` with every rate multiplied by `scale`.
  - `pagination_write` runs one flow touching `ty`: for Customer `update_customer` on a random live one (or `create_customer` if none); Product `update_product`; Price `update_price`; later tasks add their types. Stream `"{scope}/pagination_write"`.
  - `advance_to` iterates with a loop, never recursion.

- [ ] **Step 1: Write failing tests**
  - `same_config_and_seed_give_the_same_truth_log`: two worlds, `create_customer = 30.0`, `update_customer = 10.0`, `create_product = 5.0`, advanced 24 h; assert equal `(seq, at, key, version, kind)` sequences. A third world with another seed differs.
  - `changing_one_rate_keeps_other_flows_draws`: with and without `create_product`, the `at` of every `customer` creation is identical.
  - `scheduled_task_freezes_and_fill_in_runs_while_activity_is_off` (queue one of each through `testing`).
  - `overdue_scheduled_tasks_run_on_resume_in_due_order`.
  - `advance_to_the_past_is_an_error`, `advance_to_now_is_a_noop`.
  - `history_entries_precede_start`: with `history.duration = 2 d` every entry present after `new` has `at < start`.
  - `empty_world_stays_empty` (Review Focus 3): all rates 0, advance 30 d, `truth_len() == 0`, `next_due() == None`.
  - `a_400_day_step_completes` (Review Focus 4): `create_customer = 20.0`, `update_customer = 20.0`, advance 400 d inside `std::thread::Builder::new().stack_size(256 * 1024)`; assert it returns and `truth_len() > 300_000`.
  - `pagination_write_is_refused_while_activity_is_off`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-world --test tasks --test generator`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass; the 400-day test under 20 s in a debug build.
- [ ] **Step 5: Commit** `feat(stripe-world): one task queue, the rate-driven generator and history`

---

### Task 9: The mock crate: config, handle, and REST retrieve and list

**Files:**
- Create: `crates/stripe-mock/{Cargo.toml,src/lib.rs,src/config.rs,src/handle.rs,src/clock.rs,src/claims.rs}`, `crates/stripe-mock/src/api/{mod,gate,error,list,resources}.rs`, `crates/stripe-mock/tests/common/mod.rs`, `crates/stripe-mock/tests/{api_basics.rs,config.rs}`
- Reference: `git show stripe-mock-v1:crates/stripe-mock/src/api/{mod,list}.rs`, `...:tests/common/mod.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct Config { pub seed: u64, pub api_version: ApiVersion, pub silent_changes: bool, pub clock: ClockConfig,
                      pub accounts: AccountsConfig, pub history: HistoryConfig, pub rates: Rates, pub payloads: PayloadsConfig,
                      pub api: ApiConfig, pub events: EventsConfig, pub webhooks: WebhooksConfig, pub destinations: Vec<DestinationConfig> }
  impl Config { pub fn new(seed: u64, api_version: ApiVersion) -> Config;      // everything else at its default
                pub fn from_toml_str(s: &str) -> Result<Config, MockError>;
                pub fn validate(&self) -> Result<(), MockError>; }
  pub enum ClockMode { Virtual, Wall }
  pub struct ClockConfig { pub mode: ClockMode, pub start: SimTime, pub speed: f64 }   // default Virtual, 2026-01-01T00:00:00Z, 1.0
  pub struct ApiConfig { pub keys: Vec<String> /* default ["sk_test_mock"] */, /* fault fields added in Tasks 22-23 */ }

  pub struct MockStripe;
  impl MockStripe {
      pub async fn start(config: Config) -> Result<MockStripe, MockError>;
      pub fn api_url(&self) -> String;                 // "http://127.0.0.1:<port>"
      pub fn now(&self) -> SimTime;
      pub async fn step(&self, d: Duration) -> Result<(), MockError>;
      pub async fn advance_to(&self, t: SimTime) -> Result<(), MockError>;
      pub fn platform(&self) -> AccountId;
      pub fn run(&self, scope: &AccountId, flow: Flow) -> Result<FlowRun, MockError>;
      pub fn update_rates(&self, rates: Rates);
  }
  pub enum MockError { Config { key: String, message: String }, Flow(FlowError), Clock(ClockError), NotSettled, Settled, Io(std::io::Error) }
  ```
- Request gate order (spec 9.2, 10): method (non-`GET` → 400 `invalid_request_error`, message containing "read-only"), bearer key (unknown → 401), `Stripe-Version` (unsupported → 400 `Invalid Stripe API version: <v>` listing `ApiVersion::ALL`), scope (platform only until Task 21), path exists at the version (else 404), then the handler.
- Errors: `{"error": {"type", "code"?, "message", "param"?}}`; every response has `Request-Id: req_<14 alphanumerics>`.
- Generic handlers driven by `REGISTRY`: for each descriptor with `retrieve` and `list`, routes are registered from the descriptor. No per-type handler code.
- List rules: order newest first by creation ordinal; `limit` default 10, clamped to 1..=100; `starting_after` / `ending_before` looked up among all objects of the type including deleted ones, unknown → 404 `resource_missing`; `created[gt|gte|lt|lte]` only if `has_created`, else 400 `parameter_unknown`; any parameter not in `filters` or the standard set → 400 `parameter_unknown`; a filter value the type rejects → 400 `invalid_request_error`; a non-integer `limit` or `created` value → 400; a cursor longer than 255 bytes → 400. Response `{"object":"list","data":[..],"has_more":bool,"url":"<bare path>"}`.
- Retrieve: `Found::Deleted` → the stub for `DeleteStyle::Stub`, else 404 `resource_missing` with `No such <object>: '<id>'`.
- `claims.rs`: `pub fn claims() -> Vec<Claim>` listing each rule above with its tag: list order and limit range `Calibrated("H.1")`; clamping `Assumed`; unknown cursor `Calibrated("E.3")`; deleted and archived in lists `Calibrated("H.2")`.
- Payload validation: cargo feature `validate-payloads` (off by default; the crate's own dev-dependency on itself turns it on). When on, every 2xx JSON body is passed to `validate_response` at the served version; a violation is stored and the request panics. `MockStripe::validation_failures() -> Vec<String>`.
- The world sits behind one `std::sync::Mutex`; a request holds it only while computing its response.
- `tests/common/mod.rs`: `mock(config) -> MockStripe`, `get(&m, path) -> reqwest::Response`, `get_with(&m, path, headers)`, `json(resp) -> Value`, `page_all(&m, path) -> Vec<Value>`.

- [ ] **Step 1: Write failing tests `tests/api_basics.rs`**
  - `unknown_key_is_401`, `post_is_refused_as_read_only`, `unsupported_version_is_400_and_lists_supported`.
  - `request_without_version_uses_the_config_default`: with `api_version = Acacia`, a customer has the acacia shape (validates at acacia).
  - `retrieve_and_list_customers`: run `CreateCustomer` 25 times; `page_all("/v1/customers?limit=10")` returns 25 distinct IDs, newest first.
  - `deleted_customer_retrieves_as_stub_and_leaves_the_list`; `deleted_product_is_404_resource_missing`.
  - `cursor_naming_a_deleted_customer_still_pages`; `unknown_cursor_is_404`.
  - `limit_is_clamped`: `limit=0` returns 1 item, `limit=101` returns 100 of 150.
  - `malformed_input_is_a_400_not_a_500` (Review Focus 1): each of `limit=abc`, `created[gt]=x`, `nope=1`, `starting_after=<300 chars>`, `active=maybe` on `/v1/products` → status 400 with an `error.type`.
  - `every_response_has_a_request_id`.
- `tests/config.rs`: `api_version_is_required_in_toml` (error names `api_version`); `unknown_key_is_an_error`; `defaults_have_every_fault_off` (asserted field by field as fault configs arrive).
- `tests/api_basics.rs::clock_misuse_is_an_error` (Review Focus 5): `advance_to(now - 1s)` → `MockError::Clock`, `step(Duration::ZERO)` → `Ok` and `now()` unchanged.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock`. Expected: fail to compile, then fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): config, the handle, and registry-driven retrieve and list`

---

### Task 10: Expansion and the registry tests

**Files:**
- Create: `crates/stripe-mock/src/api/expand.rs`, `crates/stripe-mock/tests/{expand.rs,registry.rs}`
- Modify: `crates/stripe-mock/src/api/resources.rs`

**Interfaces:**
- Consumes: `ExpandTree::parse`, `render`, `schema_fields`, `has_path`, `query_params`.
- Produces: `expand[]` handling on retrieve (paths as declared) and on lists (paths after `data.`). `ExpandError::Unknown` → 400 `invalid_request_error` naming the path; `TooDeep` → 400.
- `tests/registry.rs` holds the registry tests of spec 13.3 and grows in later tasks. Reviewed exceptions live in one `const NOT_EXPANDABLE: &[(ObjectType, &str /* field */, &str /* reason */)]` in that file. A reason must hold for real Stripe or for what the mock models; the list must not grow to make a test pass.

- [ ] **Step 1: Write failing tests**
  - `expand.rs::price_product_expands_on_retrieve_and_list`, `unknown_expand_path_is_400` (Review Focus 1), `five_levels_is_400`.
  - `registry.rs::every_endpoint_is_in_the_spec_or_declared_absent`: for each descriptor and version `>= since`, `has_path` for the retrieve and list templates.
  - `registry.rs::every_filter_is_in_the_spec`: each `filters` entry is in `query_params(v, list_template)` for every version that has the path.
  - `registry.rs::every_expandable_field_expands_or_is_excused`: each `schema_fields(v, object)` entry with `expandable` is an `expand` path or in `NOT_EXPANDABLE`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test expand --test registry`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): expand[] and the first registry tests`

---

### Task 11: Truth reads and the subscription

**Files:**
- Create: `crates/stripe-mock/src/truth.rs`, `crates/stripe-mock/tests/truth_reads.rs`
- Modify: `crates/stripe-mock/src/handle.rs`
- Reference: `git show stripe-mock-v1:crates/stripe-mock/src/stream.rs`

**Interfaces:**
- Produces:
  ```rust
  pub enum TruthState { Live(serde_json::Value), Deleted }
  pub struct TruthEntry { pub seq: u64, pub at: SimTime, pub key: ObjectKey, pub version: u64, pub kind: ChangeKind,
                          pub state: TruthState, pub events: Vec<String /* snapshot event IDs */>, pub cause: Cause }
  pub struct SubscribeFilter { pub types: Option<Vec<ObjectType>>, pub scopes: Option<Vec<AccountId>> }
  pub enum SubscriptionItem { Update(TruthEntry), Synced, Lagged }
  impl MockStripe {
      pub fn truth_log(&self, v: ApiVersion, range: std::ops::Range<u64>) -> Vec<TruthEntry>;
      pub fn state(&self, v: ApiVersion) -> BTreeMap<ObjectKey, TruthState>;
      pub fn object(&self, v: ApiVersion, key: &ObjectKey) -> Option<TruthState>;
      pub fn subscribe(&self, v: ApiVersion, filter: SubscribeFilter) -> impl futures_core::Stream<Item = SubscriptionItem>;
  }
  ```
- Rendering rule (spec 12.1): exactly the unexpanded retrieve body at `v`, embedded lists cut to the page size; a type with no retrieve endpoint as its sub-list serves it. A type whose `since` is after `v` is left out of `state(v)` and `truth_log(v, ..)`.
- Subscription buffer: 1024 items; an overflowing subscriber gets `Lagged` and the stream ends.

- [ ] **Step 1: Write failing tests**
  - `state_equals_the_api_for_every_object`: after a 6 h run with customer and catalog rates, for each version and each key in `state(v)`, `Live(x)` equals the JSON of `GET` on its retrieve path with `Stripe-Version: v`, and `Deleted` keys answer the stub or 404.
  - `truth_log_states_are_rendered_at_the_asked_version`.
  - `subscribe_sends_snapshot_then_synced_then_changes`; `filter_by_type_and_scope`; `slow_subscriber_is_told_it_lagged` (create 2,000 customers without polling the stream).
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test truth_reads`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): truth reads and the latest-state subscription, rendered per version`

---

### Task 12: Snapshot events

**Files:**
- Create: `crates/stripe-mock/src/api/events_v1.rs`, `crates/stripe-mock/src/events.rs`, `crates/stripe-mock/tests/events_v1.rs`
- Reference: `git show stripe-mock-v1:crates/stripe-mock/src/engine/events.rs` (the diff), `...:src/api/events_v1.rs`

**Interfaces:**
- Consumes: `World::events()`, `EventRecord`, `View`, `render`.
- Produces:
  ```rust
  // crate::events
  pub(crate) fn snapshot_id(rec: &EventRecord) -> String;       // "evt_" + 24 alphanumerics, derived from (seed, ordinal)
  pub(crate) fn render_snapshot(world: &World, rec: &EventRecord, version: ApiVersion, pending_webhooks: u64) -> serde_json::Value;
  pub(crate) fn is_listed(rec: &EventRecord, now: SimTime) -> bool;   // always true until Task 24
  pub struct EventInfo { pub id: String, pub thin_id: Option<String>, pub ty: String, pub scope: AccountId,
                         pub created: SimTime, pub visible_at: SimTime, pub object: Option<ObjectKey>, pub seq: u64 }
  impl MockStripe { pub fn event_timeline(&self) -> Vec<EventInfo>; }
  ```
- Rendering (spec 8.2, 9.3):
  - `data.object`: the subject rendered through a view at `(rec.scope, version, rec.seq)`; a deleted subject renders its last live state.
  - `data.previous_attributes`: only for `*.updated` types and `charge.refunded`. Render the subject at `write_seq - 1` and at `rec.seq`; for each top-level key present in either: equal → skip; both objects → the keys of the old object whose values differ, plus keys only the new one has as `null`; otherwise the old value, or `null` if the old object lacked the key. Keys the new object lacks are included with their old value.
  - `api_version`: the version rendered at. `/v1/events` always renders at `Config.api_version` (D.5).
  - `context`: the platform's account ID for platform events (T.4). `request`: `{id, idempotency_key: null}` for `Origin::Request`, both `null` for `Origin::Time`. `livemode: false`.
  - An event whose type is not in `event_types(version)` is not listed at that version.
- `GET /v1/events`: newest first by `created` whole seconds, ties by ordinal descending; `type`, `types[]` (max 20; a trailing `*` matches a prefix; `type` with `types[]` → 400, E.4), `created`, `delivery_success` (accepted; filters once deliveries exist in Task 14), `limit`, cursors. A cursor must name a listed event in scope, else 404 `resource_missing` with message `No such notification: '<id>'`. `GET /v1/events/{id}` likewise.
- Add to `claims.rs`: D.2, D.3, D.4, D.5, E.3, E.4, E.5, T.4.
- Add to `tests/registry.rs`: `every_declared_event_is_in_the_enum_and_emitted` (each descriptor event name is in `event_types(v)` for versions `>= since`, and appears in some `FlowDecl`).

- [ ] **Step 1: Write failing tests**
  - `previous_attributes_reconstruct_the_previous_version`: run 6 h of customer and catalog churn; for each `*.updated` event, overlaying `previous_attributes` on `data.object` (one level deep for objects; `null` for a key the previous version lacked means absent) equals the object at `version - 1` from `truth_log`.
  - `removed_key_appears_in_previous_attributes`: remove a metadata key; `previous_attributes.metadata` holds it.
  - `created_and_deleted_events_have_no_previous_attributes`.
  - `data_object_shows_the_end_of_step_state`: a `testing` step that creates then updates a customer; `customer.created`'s `data.object.email` is the updated one.
  - `listed_newest_first_and_paged_once_each`.
  - `type_with_types_is_400`; `wildcard_types_match_prefix`.
  - `cursor_must_name_a_listed_event`.
  - `events_render_at_the_account_default_whatever_the_request_names`.
  - `platform_event_carries_context_and_no_account`.
  - `every_event_validates` (the `validate-payloads` layer covers it; assert `validation_failures().is_empty()`).
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test events_v1 --test registry`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): snapshot events rendered when served`

---

### Task 13: Thin events

**Files:**
- Create: `crates/stripe-mock/src/api/events_v2.rs`, `crates/stripe-mock/tests/events_v2.rs`
- Modify: `crates/stripe-mock/src/events.rs`
- Reference: `git show stripe-mock-v1:crates/stripe-mock/src/api/events_v2.rs`

**Interfaces:**
- Produces:
  ```rust
  pub(crate) fn thin_id(rec: &EventRecord) -> String;       // "evt_test_" + 46 alphanumerics (55 characters, E.8)
  pub(crate) fn render_thin(world: &World, rec: &EventRecord, full: bool, delivery: bool) -> serde_json::Value;
  pub fn thin_event_types() -> Vec<String>;                 // "v1." + every snapshot type with a twin; the helper of spec 9.5
  ```
- Thin payload (spec 9.4): `id`, `object: "v2.core.event"`, `type: "v1.<snapshot type>"`, `created` as `rfc3339_millis`, `livemode: false`, `context` (platform ID; `"{platform}/{account}"` for a connected account; the bare account ID when `delivery`), `related_object {id, type, url}` where `type` is the descriptor's `object` and `url` its retrieve path with the ID (a child without a retrieve path uses its parent's), `reason {type: "request", request: {id, idempotency_key: null}}` for `Origin::Request`. `full` adds `snapshot_event`. No `changes`, no `data`.
- Rendered from `generated::v2` and validated against `v2.core.event` at `newest_with("v2.core.event")`.
- `GET /v2/core/events`: `types` (exact names, repeated), `object_id`, `created[gt|gte|lt|lte]` (RFC 3339), `limit` 1..=100 (out of range → 400), order by `created` milliseconds descending then ordinal. Response `{"data": [...], "next_page_url": <string|null>, "previous_page_url": <string|null>}`; the page token is opaque (`page=<hex>`). `GET /v2/core/events/{id}` → the full event, or 404.
- Scope on `/v2/`: only `Stripe-Context` (Task 21).
- Add to `claims.rs`: D.7, D.8, D.9, E.6, E.8. Snapshot-only list with tags: `account.application.authorized` `Calibrated("D.7")`; `account.application.deauthorized`, `invoice.upcoming` `Assumed`.
- Add to `tests/registry.rs`: `every_thin_related_object_url_resolves`: for one event of every thin type produced by a busy run, `GET related_object.url` with the event's context answers 200 (object or stub) or 404 only when truth says the object is deleted.

- [ ] **Step 1: Write failing tests**
  - `thin_twin_shares_created_and_links_its_snapshot`: `snapshot_event` equals the `evt_` ID; `created` parses to the same millisecond as the record.
  - `thin_id_is_55_characters`.
  - `notification_has_no_object_data`: keys are exactly the list above.
  - `time_caused_event_has_no_reason`.
  - `pages_by_next_page_url_until_null_and_sees_each_event_once`.
  - `limit_out_of_range_is_400`.
  - `object_id_filters`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test events_v2 --test registry`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): thin events`

---

### Task 14: Webhook delivery

**Files:**
- Create: `crates/stripe-mock/src/delivery/{mod,queue,signing,sender,log}.rs`, `crates/stripe-mock/src/api/destinations.rs`, `crates/stripe-mock/tests/{delivery.rs,destinations.rs}`
- Modify: `handle.rs`, `config.rs`, `tests/common/mod.rs` (add `Receiver`, from v1's `tests/common/mod.rs`)
- Reference: `git show stripe-mock-v1:crates/stripe-mock/src/delivery/`

**Interfaces:**
- Produces:
  ```rust
  pub enum PayloadFormat { Snapshot, Thin }
  pub struct DestinationConfig { pub name: String, pub url: String, pub payload: PayloadFormat, pub enabled_events: Vec<String>,
                                 pub secret: String, pub api_version: Option<ApiVersion>, pub connect: bool, pub events_from: Vec<String> }
  pub struct WebhooksConfig { pub delivery_delay: Distribution /* default Fixed{ms:0} */, pub response_timeout: Duration /* 30 s real */,
                              pub retry_schedule: Vec<Duration> /* default: 1m,5m,30m,2h,5h,10h,10h,... */,
                              pub max_retry_duration: Duration /* 3 d */, /* fault fields added in Task 25 */ }
  pub enum AttemptOutcome { Delivered { status: u16 }, Failed { status: Option<u16>, reason: String }, AbandonedAtSettle, AbandonedAfterRetries }
  pub struct DeliveryRecord { pub destination: String, pub event_id: String, pub attempt: u32, pub due: SimTime, pub sent_at: SimTime,
                              pub outcome: AttemptOutcome, pub body_seq: u64, pub duplicate: bool }
  impl MockStripe {
      pub fn add_destination(&self, d: DestinationConfig) -> Result<(), MockError>;
      pub fn update_destination(&self, name: &str, d: DestinationConfig) -> Result<(), MockError>;
      pub fn remove_destination(&self, name: &str) -> Result<(), MockError>;
      pub fn rotate_secret(&self, name: &str, new_secret: String) -> Result<(), MockError>;   // both secrets sign for 24 simulated hours
      pub fn delivery_log(&self) -> Vec<DeliveryRecord>;
  }
  pub fn verify_signature(secret: &str, header: &str, body: &[u8], tolerance: Duration, now_unix: i64) -> bool;
  ```
- Rules (spec 9.5):
  - Validation: a snapshot destination may not set `events_from`; a thin one may not set `connect`, defaults `events_from` to `["@self"]`, and each `enabled_events` entry must be in `thin_event_types()` (F.3). Snapshot `enabled_events` takes exact names or `"*"`.
  - A destination receives only events created at or after the simulated time it was added; history events are never delivered.
  - First attempt due at `created + delivery_delay`; attempts are sent when the clock reaches them, by `step`/`advance_to`, which releases the world lock while sending.
  - Failure: non-2xx, connection error, or no response within `response_timeout` (real time). A retry is due `retry_schedule[n]` after the failed attempt (simulated), until `max_retry_duration` after the first, then `AbandonedAfterRetries`.
  - The body is rendered once, at the first attempt, at the destination's version (snapshot) and reused by every retry; `body_seq` is the event's `seq`.
  - Headers: `Stripe-Signature: t=<real unix seconds>,v1=<hex hmac-sha256(secret, "{t}.{body}")>` (one `v1` per active secret), `User-Agent: Stripe/1.0 (+https://stripe.com/docs/webhooks)` for snapshot and `Stripe/2.0 ...` for thin (F.10), `Content-Type: application/json`.
  - `pending_webhooks` on a snapshot event = snapshot destinations that match it and have not delivered it.
  - `GET /v1/webhook_endpoints` lists snapshot destinations as `webhook_endpoint` objects (`api_version` `null` when unset); `GET /v2/core/event_destinations` lists thin ones.

- [ ] **Step 1: Write failing tests**
  - `snapshot_and_thin_destinations_each_get_their_format`, with signatures verified by `verify_signature`.
  - `snapshot_destination_version_shapes_the_body`: an acacia destination's body validates at acacia while the API default is endive.
  - `thin_destination_rejects_patterns`: `enabled_events = ["v1.customer.*"]` → `MockError::Config`.
  - `events_before_the_destination_was_added_are_not_delivered`.
  - `failed_attempt_is_retried_with_the_first_body`: the receiver answers 500 then 200; update the customer between attempts; the retry's body equals the first attempt's, and `delivery_log` shows attempts 1 and 2 with the same `body_seq`.
  - `retry_is_due_on_the_simulated_schedule`: with `retry_schedule = [30 min]`, no second request arrives after `step(29 min)`, one arrives after one more minute.
  - `unreachable_receiver_fails_and_does_not_hang` (Review Focus 2): destination URL on a closed port; `step(1 h)` returns within 5 s of real time and the log shows `Failed`.
  - `pending_webhooks_counts_undelivered_matching_destinations`.
  - `webhook_endpoints_view_lists_snapshot_destinations`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test delivery --test destinations`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): signed webhook delivery with retries on simulated time`

---

### Task 15: Billing types

**Files:**
- Create: `crates/stripe-world/src/types/{subscription,subscription_item,invoice,invoice_line_item,invoice_item}/{mod,model,descriptor,render,fields}.rs`
- Test: `crates/stripe-world/tests/render_billing.rs`; extend `crates/stripe-mock/tests/registry.rs`
- Reference: `git show stripe-mock-v1:crates/stripe-mock/src/model/{subscription,invoice}*.rs`, `...:src/versions/` (the acacia rules)

**Interfaces:**
- Produces internal structs (links by ID, no copies; spec 6.1):
  - `Subscription { id, created, customer, status: SubStatus, cancel_at_period_end, canceled_at, cancellation_reason: Option<String>, billing_cycle_anchor, latest_invoice: Option<String>, default_payment_method: Option<String>, metadata, start_date, ended_at }`; `SubStatus { Incomplete, IncompleteExpired, Active, PastDue, Canceled }` with `fn can_become(self, next) -> bool` allowing `Incomplete→Active|IncompleteExpired`, `Active⇄PastDue`, `Active|PastDue→Canceled`.
  - `SubscriptionItem { id, created, subscription, price, quantity, period_start, period_end, metadata }`.
  - `Invoice { id, created, customer, subscription: Option<String>, status: InvStatus, number: Option<String>, currency, collection_method, auto_advance, automatically_finalizes_at: Option<SimTime>, finalized_at, paid_at, voided_at, marked_uncollectible_at, webhooks_delivered_at, attempt_count, period_start, period_end, billing_reason, metadata, customer_email: Option<String>, customer_name: Option<String> /* frozen copies */ }`; `InvStatus { Draft, Open, Paid, Void, Uncollectible }`. Amounts are not stored: `subtotal`, `total`, `amount_due` are the sum of live lines; `amount_paid` is the total when `Paid`, else 0; `amount_remaining = amount_due - amount_paid`.
  - `InvoiceLineItem { id, created_ordinal, invoice, amount, currency, description, quantity, unit_amount /* frozen */, price: String /* frozen ID */, subscription_item: Option<String>, invoice_item: Option<String>, period_start, period_end }`.
  - `InvoiceItem { id, date: SimTime, customer, invoice: Option<String>, amount, currency, description, quantity, price: String, unit_amount, period_start, period_end, metadata }`.
- Descriptors:
  - Subscription: `sub_`; filters `customer`, `price`, `status`; `default_visible`: status is not `Canceled` (H.3; `IncompleteExpired` shown, `Assumed`); `status=all` shows all, `status=ended` shows `Canceled` and `IncompleteExpired`; embedded `items` (SubscriptionItem, `CreationAsc`, not includable); expand `customer`, `latest_invoice`, `default_payment_method`; `delete: Never`.
  - SubscriptionItem: `si_`; parent Subscription; list `/v1/subscription_items` with `required: ["subscription"]`; retrieve `/v1/subscription_items/{id}`; `delete: NotFound`; `has_created: true`; no events.
  - Invoice: `in_`; filters `customer`, `subscription`, `status`; embedded `lines` (InvoiceLineItem, `NewestFirst`); sub-list `/v1/invoices/{id}/lines`; expand `customer`, `subscription` (and at acacia `payment_intent`, `charge`, added in Task 16); `delete: NotFound`.
  - InvoiceLineItem: `il_`; parent Invoice; no retrieve, no list; `has_created: false`; no events.
  - InvoiceItem: `ii_`; list `/v1/invoiceitems`; filters `customer`, `invoice`, `pending`; `has_created: false` (the list's `created` filter reads `date`: declare it via `filter`); expand `customer`, `invoice`; `delete: NotFound`.
- Version rules (spec 7.3): acacia subscription has `current_period_start/end` (earliest item start, latest item end); dahlia and endive carry them on the items. Acacia invoice has `subscription`, `paid`, and line `type` (`"subscription"` when `subscription_item` is set, else `"invoiceitem"`), `price` embedded; dahlia and endive use `parent` and `pricing`.
- Embedded list shape: `{"object":"list","data":[first page_size children],"has_more":bool,"url":"<sub-list path>","total_count":<n>}` where the schema or the allowance permits `total_count`.

- [ ] **Step 1: Write failing tests** (`render_billing.rs`, building objects through `testing::with_step`)
  - `each_billing_type_validates_at_every_version` and field-presence coverage, as in Task 6, for all five types.
  - `embedded_items_are_the_first_page_of_children`: 5 items with page size 2 → 2 in `data`, `has_more: true`, `total_count: 5`, `url` the sub-list path; they equal the first two of the children rendered alone.
  - `invoice_lines_embed_newest_first`.
  - `invoice_amounts_are_the_sum_of_live_lines`; deleting a line lowers `subtotal`.
  - `by_parent_child_write_requires_the_parent_event`: updating a subscription item with `ByParent` in a step that neither updates nor touches the subscription with `Events` panics; with a `touch`, the subscription gets a new version whose rendered `items` shows the change.
  - `acacia_subscription_period_comes_from_its_items`; `acacia_line_type_follows_its_source`.
  - `illegal_status_transition_is_refused`: `SubStatus::Canceled.can_become(Active) == false`.
- In `stripe-mock/tests/api_basics.rs`: `subscription_items_list_requires_subscription` (400 without the parameter), `subscriptions_list_hides_canceled_by_default_and_supports_all_and_ended`, and `invoiceitems_created_filter_reads_date`.
- [ ] **Step 2: Run** `cargo test --workspace`. Expected: the new tests fail.
- [ ] **Step 3: Implement.** Extend `pagination_write`: Subscription → `update_subscription`, Invoice → `update_invoice`, InvoiceItem → `create_invoice_item` (flows arrive in Tasks 18-19; until then return `None`).
- [ ] **Step 4: Run.** Expected: pass, registry tests included.
- [ ] **Step 5: Commit** `feat(stripe-world): subscription, invoice and invoice item types at three API versions`

---

### Task 16: Payment types

**Files:**
- Create: `crates/stripe-world/src/types/{payment_intent,charge,refund,payment_method,invoice_payment}/{mod,model,descriptor,render,fields}.rs`
- Test: `crates/stripe-world/tests/render_payments.rs`; extend `crates/stripe-mock/tests/registry.rs`
- Reference: `git show stripe-mock-v1:crates/stripe-mock/src/model/payments.rs`

**Interfaces:**
- Produces internal structs:
  - `PaymentIntent { id, created, customer: Option<String>, amount, currency, status: PiStatus, payment_method: Option<String>, latest_charge: Option<String>, invoice: Option<String>, last_payment_error: Option<PaymentError>, canceled_at, metadata }`; `PiStatus { RequiresPaymentMethod, Succeeded, Canceled }`.
  - `Charge { id, created, customer: Option<String>, payment_intent, payment_method, amount, currency, status: ChargeStatus /* Succeeded | Failed */, failure_code, failure_message, balance_transaction: Option<String> /* an unserved txn_ ID */, invoice: Option<String>, metadata }`. `amount_refunded` and `refunded` are derived from the charge's refunds.
  - `Refund { id, created, charge, payment_intent, amount, currency, status /* always succeeded */, reference: Option<String>, metadata }`.
  - `PaymentMethod { id, created, customer: Option<String>, brand, last4, exp_month, exp_year }`.
  - `InvoicePayment { id, created, invoice, payment_intent, amount_requested, amount_paid: Option<i64>, currency, status: InpayStatus /* Open | Paid */, paid_at }`.
- Descriptors:
  - PaymentIntent `pi_`; filters `customer`; expand `customer`, `payment_method`, `latest_charge` (acacia also `invoice`); `delete: Never`.
  - Charge `ch_`; filters `customer`, `payment_intent`; embedded `refunds` (Refund, `NewestFirst`, includable); expand `customer`, `payment_intent`, `refunds` (acacia also `invoice`); `balance_transaction` goes on `NOT_EXPANDABLE` with reason "balance transactions are not modelled in the core".
  - Refund `re_`; filters `charge`, `payment_intent`; expand `charge`, `payment_intent`. A `charge` filter naming no charge → 404 (v1 19.5).
  - PaymentMethod `pm_`; list `/v1/payment_methods` with filters `customer`, `type`; sub-list `/v1/customers/{id}/payment_methods`; `has_created: true` but the list takes no `created` filter (declare `filters` without it and have the generic handler consult `query_params`); expand `customer` (a deleted customer stays the ID).
  - InvoicePayment `inpay_`; parent Invoice; `since: Dahlia`; list `/v1/invoice_payments` with filters `invoice`, `payment`; retrieve `/v1/invoice_payments/{id}`; embedded on Invoice as `payments` (`CreationAsc`, includable); events `invoice_payment.paid`.
- Acacia rules: `invoice.payment_intent` is the intent of the invoice's first invoice payment and `invoice.charge` that intent's `latest_charge`; `charge.invoice` and `payment_intent.invoice` are the stored links. Add `payment_intent` and `charge` to the acacia invoice's expand paths.

- [ ] **Step 1: Write failing tests**
  - `each_payment_type_validates_at_every_version_it_exists_in`, with field-presence coverage.
  - `invoice_payment_is_absent_at_acacia`: `state`-style rendering skips it; `descriptor(InvoicePayment).since == Dahlia`.
  - `charge_refund_totals_are_derived`: two refunds of 300 and 700 on a 1000 charge → `amount_refunded: 1000`, `refunded: true`.
  - `charge_refunds_list_is_absent_unless_expanded`.
  - `acacia_invoice_names_its_intent_and_charge`; `acacia_charge_names_its_invoice`.
  - `detached_payment_method_leaves_the_customers_list` (model-level: `customer: None` fails the `customer` filter).
  - In `stripe-mock/tests/api_basics.rs`: `payment_methods_list_refuses_a_created_filter` (400 `parameter_unknown`).
- [ ] **Step 2: Run** `cargo test --workspace`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-world): payment types`

---

### Task 17: Payment flows

**Files:**
- Create: `crates/stripe-world/src/flows/payments.rs`; add cases to `tests/flow_declarations.rs`
- Test: `crates/stripe-world/tests/flows_payments.rs`

**Interfaces:**
- Produces `Flow` variants `OneOffPayment { customer: Option<String>, amount: i64, currency: String, fail: Option<bool> }`, `Refund { charge: String, amount: Option<i64> }`, `DetachPaymentMethod { id: String }`, and internal continuation variants `ChargeFillIn { charge }`, `RefundFillIn { refund }`.
- Produces the shared primitive later flows call:
  ```rust
  pub(crate) struct Attempt { pub charge: String, pub succeeded: bool }
  /// Ensures the customer has an attached card (creating and attaching one if not), creates a charge on `intent`,
  /// and moves the intent to Succeeded or back to RequiresPaymentMethod. `fail: None` draws from `payment_failure_probability`.
  pub(crate) fn attempt_payment(step: &mut Step, intent: &str, attach_card: bool, fail: Option<bool>) -> Attempt;
  pub(crate) fn create_intent(step: &mut Step, customer: Option<&str>, amount: i64, currency: &str, invoice: Option<&str>) -> String;
  ```
- Declarations (spec 8.4):
  - `one_off_payment`: success [`payment_intent.created`, `charge.succeeded`, `payment_intent.succeeded`]; failure [`payment_intent.created`, `charge.failed`, `payment_intent.payment_failed`]. The card is created unattached, `Silent { evidence: NoEventType, when_off: ByHand }` (A.13). With the switch off the flow requires a customer (draws one if `None`; `Refused` if there is none) and uses `attempt_payment(.., attach_card: true, ..)`, which adds `Opt("payment_method.attached")` first.
  - `refund` `Calibrated("A.14")`: [`refund.created`, `charge.refunded`]; queues `RefundFillIn` after 1 s, `FillIn`: [`refund.updated`, `charge.refund.updated`] (sets `reference`). `amount: None` refunds everything left with probability 0.7, else uniform in `1..=left`. `Refused` if the charge did not succeed or nothing is left.
  - `ChargeFillIn`, queued 3 s after every succeeded charge, `FillIn`, `Calibrated("B.6")`: [`charge.updated`] setting `balance_transaction` to a new `txn_` ID.
  - `detach_payment_method`: [`payment_method.detached`].
- Failed attempt: charge `Failed` with `failure_code: "card_declined"`; intent back to `RequiresPaymentMethod`, `payment_method` cleared, the card named in `last_payment_error` (A.6).
- Value rules: amounts in the minor unit; no charge above 99,999,999 (`Refused`).
- Generator: `one_off_payment` picks a random live customer, or none with probability 0.2; amount = an active price's `unit_amount` × quantity 1..=5, lowered until it fits the maximum. `pagination_write`: PaymentIntent, Charge → `one_off_payment`; Refund → `refund`; PaymentMethod → `detach_payment_method` if any attached, else `one_off_payment`.

- [ ] **Step 1: Write failing tests**
  - Declaration cases for each flow and both outcomes.
  - `charge_succeeded_shows_no_balance_transaction_until_the_fill_in`: `null` at once, a `txn_` ID after 3 s, announced by `charge.updated`.
  - `one_off_payment_does_not_attach_its_card`; `with_silent_off_it_attaches_and_announces`.
  - `failed_attempt_resets_the_intent`.
  - `refund_cannot_exceed_what_is_left`; `partial_refunds_add_up`.
  - `amount_above_the_maximum_is_refused`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-world`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-world): payment, refund and detach flows with their fill-ins`

---

### Task 18: Invoice flows

**Files:**
- Create: `crates/stripe-world/src/flows/invoices.rs`; add cases to `tests/flow_declarations.rs`
- Test: `crates/stripe-world/tests/flows_invoices.rs`

**Interfaces:**
- Consumes: `attempt_payment`, `create_intent`.
- Produces `Flow` variants `CreateInvoiceItem { customer, price, quantity }`, `DeleteInvoiceItem { id }`, `OneOffInvoice { customer, lines: Vec<(String /* price */, u32)>, outcome: Option<InvoiceOutcome> }`, `UpdateInvoice { id, note: String }`, and continuations `WebhooksDelivered { invoice }`. `InvoiceOutcome { Paid, FailedThenVoid, Uncollectible, DeletedDraft }`.
- Produces shared primitives:
  ```rust
  /// Creates a draft with `lines`, then joins the customer's pending invoice items in the invoice's currency, oldest first,
  /// while the subtotal stays <= 99_999_999. Does not join when `!step.silent_on()` or `join == false`.
  pub(crate) fn draft_invoice(step: &mut Step, customer: &str, subscription: Option<&str>, lines: Vec<NewLine>, join: bool) -> String;
  pub(crate) fn finalize(step: &mut Step, invoice: &str);                       // Draft -> Open, number, intent + open invoice payment
  pub(crate) fn pay(step: &mut Step, invoice: &str, fail: Option<bool>) -> bool; // one attempt; true: paid
  pub(crate) fn void(step: &mut Step, invoice: &str);
  pub(crate) fn mark_uncollectible(step: &mut Step, invoice: &str);
  ```
- Declarations (spec 8.4):
  - `create_invoice_item` `Calibrated("T.3")`: [`Opt(customer.updated)`, `invoiceitem.created`]; `customer.updated` only when the customer has no `currency` yet (the item sets it; `Assumed`).
  - `delete_invoice_item`: [`invoiceitem.deleted`, `Opt(invoice.updated)`]; only while pending or on a draft, else `Refused`. On a draft its line goes too (`ByParent`).
  - `one_off_invoice` `Calibrated("A.9")`: step `create` [`invoice.created`]; one step per line `add_item` [`invoiceitem.created`, `invoice.updated`]; then by outcome:
    - `Paid`: step `finalize` [`Opt(payment_intent.created)`, `invoice.updated`, `invoice.finalized`]; step `pay` [`Opt(payment_method.attached)`, `Opt(charge.succeeded)`, `Opt(payment_intent.succeeded)`, `Opt(invoice_payment.paid)`, `invoice.updated`, `invoice.paid`, `invoice.payment_succeeded`].
    - `FailedThenVoid`: `finalize`; step `pay` failing [`charge.failed`, `payment_intent.payment_failed`, `invoice.updated`, `invoice.payment_failed`]; step `void` [`invoice.updated`, `invoice.voided`, `payment_intent.canceled`]. The invoice payment stays `Open`.
    - `Uncollectible`: `finalize`; step [`invoice.updated`, `invoice.marked_uncollectible`].
    - `DeletedDraft`: step [`Each(invoiceitem.deleted)`, `invoice.deleted`].
    - `outcome: None` draws: Paid 0.7, FailedThenVoid 0.1, Uncollectible 0.1, DeletedDraft 0.1.
  - `update_invoice`: [`invoice.updated`] (sets `metadata.note`).
  - `WebhooksDelivered`, queued 5 s after `invoice.finalized` and after `invoice.paid`, `FillIn`: sets `webhooks_delivered_at` with `Silent { evidence: Calibrated("S.d"), when_off: Announce("invoice.updated") }`; declaration [`Opt(invoice.updated)`].
- Rules:
  - `invoice_payment.paid` is always recorded in the event store; Task 12's version filter hides it at acacia. It is `Opt` in the declarations only because a zero-amount invoice has no invoice payment.
  - A zero-amount invoice creates no intent, no invoice payment and no charge: `finalize` emits [`invoice.updated`, `invoice.finalized`] and `pay` emits [`invoice.updated`, `invoice.paid`, `invoice.payment_succeeded`]. Declare `payment_intent.created`, `charge.succeeded` and `payment_intent.succeeded` as `Opt` in those two steps for this reason.
  - Joining sets the item's `invoice` with `Silent { evidence: NoEventType, when_off: ByHand }`. A joined item's line must list before the invoice's own lines (K.10); lines list newest first, so create the invoice's own lines first and the joined lines after them.
  - The invoice payment is created `Open` at `finalize` with `ByParent`. On payment it becomes `Paid` with `Events(&["invoice_payment.paid"])`.

- [ ] **Step 1: Write failing tests**
  - Declaration cases for every outcome, the zero-amount case, and both `create_invoice_item` variants.
  - `one_off_invoice_lists_invoice_created_before_its_items`.
  - `pending_items_join_the_next_invoice_oldest_first_and_list_before_own_lines`.
  - `item_that_would_exceed_the_maximum_stays_pending`.
  - `with_silent_off_pending_items_never_join`.
  - `webhooks_delivered_at_is_set_silently_after_5s`; `with_silent_off_it_is_announced_by_invoice_updated`.
  - `voiding_leaves_the_invoice_payment_open_and_cancels_the_intent`.
  - `zero_amount_invoice_creates_no_payment_objects`.
  - `deleting_a_draft_deletes_its_items`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-world`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-world): invoice and invoice item flows`

---

### Task 19: Subscription flows and the customer cascade

**Files:**
- Create: `crates/stripe-world/src/flows/subscriptions.rs`; modify `flows/customers.rs`; add cases to `tests/flow_declarations.rs`
- Test: `crates/stripe-world/tests/flows_subscriptions.rs`

**Interfaces:**
- Consumes: Task 18 primitives, `attempt_payment`.
- Produces `Flow` variants `StartSubscription { customer, items: Vec<(String, u32)>, fail: Option<bool> }`, `CancelSubscription { id, at_period_end: bool }`, `UpdateSubscription { id, note }`, and continuations `Renew { subscription }`, `Collect { invoice }`, `RetryPayment { invoice, attempt: u32 }`, `ExpireIncomplete { subscription }`, `EndAtPeriodEnd { subscription }`.
- Declarations (spec 8.4):
  - `start_subscription`, success, `Calibrated("A.4")`, one step: [`Opt(payment_method.attached)`, `payment_intent.created`, `charge.succeeded`, `payment_intent.succeeded`, `customer.updated`, `invoice.created`, `invoice.finalized`, `invoice_payment.paid`, `invoice.paid`, `invoice.payment_succeeded`, `customer.subscription.created`]. The subscription is created `Active`. Queues `Renew` at the period end (`Scheduled`), `ChargeFillIn`, `WebhooksDelivered`.
  - `start_subscription`, failure, `Assumed`: [`Opt(payment_method.attached)`, `payment_intent.created`, `charge.failed`, `payment_intent.payment_failed`, `customer.updated`, `invoice.created`, `invoice.finalized`, `invoice.payment_failed`, `customer.subscription.created`]; the subscription is `Incomplete`; queues `ExpireIncomplete` after 23 h (`Scheduled`): [`customer.subscription.updated`] → `IncompleteExpired`, and the open invoice is voided in the same step ([`invoice.updated`, `invoice.voided`, `payment_intent.canceled`] appended).
  - `Renew`, `Calibrated("A.5")`, origin `Time`: [`invoice.upcoming`, `invoice.created`, `customer.subscription.updated`]. `invoice.upcoming` is `emit(.., Subject::UpcomingInvoice)`. Items move to the next period (`ByParent`); a draft is made with `automatically_finalizes_at = now + 1 h`; queues `Collect` after 1 h and the next `Renew` at the new period end (both `Scheduled`).
  - `Collect`, success, `Calibrated("A.5")`, one step: [`invoice.updated`, `invoice.finalized`, `payment_intent.created`, `Opt(payment_method.attached)`, `charge.succeeded`, `payment_intent.succeeded`, `invoice_payment.paid`, `invoice.paid`, `invoice.payment_succeeded`].
  - `Collect`, failure, `Calibrated("A.6")`, one step: [`charge.failed`, `payment_intent.payment_failed`, `payment_intent.created`, `invoice.updated`, `invoice.finalized`, `customer.updated`, `customer.subscription.updated`, `invoice.updated`, `invoice.payment_failed`]. Customer `delinquent: true`, subscription `PastDue`. Queues `RetryPayment { attempt: 0 }` after `retry_schedule[0]` (`Scheduled`).
  - `RetryPayment`, success, `Calibrated("A.7")`: [`charge.succeeded`, `payment_intent.succeeded`, `invoice_payment.paid`, `invoice.updated`, `invoice.paid`, `invoice.payment_succeeded`, `customer.updated`, `customer.subscription.updated`]. Failure: [`charge.failed`, `payment_intent.payment_failed`, `invoice.updated`, `invoice.payment_failed`], then the next entry of `retry_schedule`, or, when there is none, end of dunning in the same step: append [`customer.subscription.deleted`] with `cancellation_reason: "payment_failed"`; the invoice stays `Open`, the customer `delinquent`.
  - `cancel_subscription`: now [`customer.subscription.deleted`]; at period end [`customer.subscription.updated`] and queue `EndAtPeriodEnd` (`Scheduled`): [`customer.subscription.deleted`]. Canceling drops the subscription's queued `Renew`.
  - `update_subscription`: [`customer.subscription.updated`].
  - `delete_customer`, `Calibrated("A.3")`: step 1 [`customer.deleted`]; then one step per live subscription [`Each(invoice.updated)`, `Each(invoice.marked_uncollectible)`, `customer.subscription.deleted`] (its draft invoices become uncollectible; an `Incomplete` one ends `IncompleteExpired` with `customer.subscription.updated` instead). Payment methods keep the customer's ID. Pending invoice items are left untouched (`Calibrated("T.1")`).
- The declared order of the single-step flows differs from write order (`payment_intent.created` after the failure in A.6); the step's sort handles it.
- Periods: monthly or yearly from the price's `recurring.interval`, by calendar month addition anchored on `billing_cycle_anchor` (no drift at month ends). All items of one subscription share currency and interval, else `Refused`.
- Generator: `start_subscription` picks a random live customer and 1..=2 active recurring prices sharing currency and interval, quantities 1..=5 capped by the maximum charge; `cancel_subscription` picks a random `Active` or `PastDue` one, `at_period_end` with probability 0.5.

- [ ] **Step 1: Write failing tests**
  - Declaration cases for every flow and outcome above.
  - `renewal_draft_waits_one_hour_then_collects`: after the period end the invoice is `draft` with `automatically_finalizes_at`; after one more hour it is `paid`.
  - `invoice_upcoming_has_no_truth_entry_and_no_id` (its payload is checked in Task 12's renderer: add the `Allowance::UpcomingInvoice` path and a test there).
  - `failed_renewal_makes_customer_delinquent_and_subscription_past_due`; `successful_retry_clears_both`.
  - `end_of_dunning_cancels_with_payment_failed_and_leaves_the_invoice_open`.
  - `incomplete_subscription_expires_after_23h`.
  - `items_move_period_on_renewal_and_the_subscription_gets_a_new_version`.
  - `month_end_anchor_does_not_drift`: anchor 31 January → renewals on the last day of February, then 31 March.
  - `deleting_a_customer_cancels_subscriptions_and_keeps_pending_items`.
  - `canceled_subscription_never_renews`.
  - `silent_switch_off_names_every_truth_entry` in `tests/silent_switch.rs`: with `silent_changes = false` and every rate of Tasks 7-19 on for 10 simulated days, every truth entry's object, or its declared parent, is the subject of at least one event whose `seq >=` the entry's `seq` within the same step. (Checkout joins this test in Task 20.)
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-world`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-world): subscription lifecycle, renewal, dunning and the customer cascade`

---

### Task 20: Checkout

**Files:**
- Create: `crates/stripe-world/src/types/checkout_session/{mod,model,descriptor,render,fields}.rs`, `crates/stripe-world/src/flows/checkout.rs`
- Test: `crates/stripe-world/tests/flows_checkout.rs`; add cases to `tests/flow_declarations.rs`, `tests/silent_switch.rs`

**Interfaces:**
- `CheckoutSession { id, created, customer, mode: CheckoutMode /* Payment | Subscription */, status: CsStatus /* Open | Complete | Expired */, payment_status /* Unpaid | Paid */, amount_total, currency, expires_at, payment_intent: Option<String>, subscription: Option<String>, invoice: Option<String> }`. Prefix `cs_test_`; path `/v1/checkout/sessions`; filters `customer`, `payment_intent`, `subscription`, `status`; expand `customer`, `payment_intent`, `subscription`, `invoice`; events `checkout.session.completed|expired`; `ui_mode` renders `hosted` at acacia and `hosted_page` from dahlia on if the generated shapes differ so.
- `Flow::Checkout { customer, mode: Option<CheckoutMode>, completes: Option<bool> }`, continuations `CompleteCheckout { session }`, `ExpireCheckout { session }`.
- Declarations, `Calibrated("A.15")`:
  - `checkout` step `open`: no events. The session is created `Open` with `Silent { evidence: NoEventType, when_off: ByHand }`. Draws: completes with probability 0.7; mode `Subscription` with probability 0.3 (needs an active recurring price, else `Payment`); time to completion uniform 1..=30 min; `expires_at = created + 24 h`. Queues `CompleteCheckout` or `ExpireCheckout` (`Scheduled`).
  - `CompleteCheckout`, payment mode: the `one_off_payment` success events, then `checkout.session.completed`. The card is not attached.
  - `CompleteCheckout`, subscription mode: the `start_subscription` success events, then `checkout.session.completed`. The first invoice takes no pending items (`join: false`); the card becomes the subscription's `default_payment_method`.
  - If the customer was deleted meanwhile, nothing is bought and the session expires at `expires_at`.
  - `ExpireCheckout`: [`checkout.session.expired`].
  - With the switch off: the `open` step writes nothing and only queues; the session's `Created` entry is written in the completing or expiring step, announced by that step's `checkout.session.*` event.
- Generator rate `checkout`; `pagination_write` for CheckoutSession → `checkout`.

- [ ] **Step 1: Write failing tests**: declaration cases for each mode and for expiry; `open_session_has_no_event_and_is_listed`; `completed_subscription_session_links_subscription_and_invoice`; `amount_total_equals_the_first_invoice_total`; `deleted_customer_session_expires`; `with_silent_off_the_session_first_appears_with_its_event`; `checkout_session_validates_at_every_version`; and turn `checkout` on in `silent_switch_off_names_every_truth_entry`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-world`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace`. Expected: pass, including the mock crate's registry tests over all fourteen non-account types.
- [ ] **Step 5: Commit** `feat(stripe-world): Checkout sessions`

---

### Task 21: Connect scopes

**Files:**
- Create: `crates/stripe-world/src/types/account/{mod,model,descriptor,render,fields}.rs`, `crates/stripe-world/src/flows/accounts.rs`, `crates/stripe-mock/src/api/{scope,accounts}.rs`, `crates/stripe-mock/tests/connect.rs`
- Modify: `world.rs`, `generator.rs`, `config.rs` (both crates), `api/gate.rs`, `delivery/queue.rs`, `events.rs`, `handle.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct AccountsConfig { pub platform_account: AccountId /* acct_1PlatformMock000 */, pub initial: u32, pub connect_rate: f64, pub disconnect_rate: f64 }
  impl World { pub fn connect_account(&mut self) -> AccountId; pub fn disconnect_account(&mut self, id: &AccountId) -> Result<(), FlowError>;
               pub fn scopes(&self) -> Vec<(AccountId, bool /* connected */)>; }
  pub struct AccountInfo { pub id: AccountId, pub connected: bool, pub is_platform: bool }
  impl MockStripe { pub fn connect_account(&self) -> AccountId; pub fn disconnect_account(&self, id: &AccountId) -> Result<(), MockError>;
                    pub fn accounts(&self) -> Vec<AccountInfo>; }
  ```
- `Account { id, created, email, country, business_name }`, rendered as a v1 Standard account. Account objects live in the platform's scope. `scope_object: true`; retrieve `/v1/accounts/{id}`; list `/v1/accounts`; `delete: NotFound`; no object events.
- Flows, `Calibrated("A.35")`: `connect_account` [`account.application.authorized`], `disconnect_account` [`account.application.deauthorized`]. Each writes the account with `Announce::ScopeEvent` and calls `emit(.., Subject::Application)` in the **connected account's** scope. `Subject::Application` renders a fixed `application` object `{id: "ca_MockPlatformApplication", object: "application", name: "Mock platform"}`. Both events are snapshot-only.
- Each connected account gets its own generator (same rates) with streams prefixed by its ID, started at the connect instant. Initial accounts connect at the start of history. On disconnect its generator and queued tasks are dropped, its objects stay, and the account's truth entry is `Deleted`.
- Scope rules (spec 9.2), each a `Claim`:
  - `/v1/`: `Stripe-Account` or `Stripe-Context` selects the scope; both present and different → `Stripe-Account` wins (`Assumed`). `/v2/`: only `Stripe-Context`; `Stripe-Account` is ignored (`Calibrated("G.1")`). An empty value is absent.
  - Unknown or disconnected account → 403, `type: "api_error"`, `code: "account_invalid"`, message `The provided key does not have access to account '<id>' (or that account does not exist). Application access may have been revoked.` (code and type `Calibrated("G.2")`, status `Assumed`).
  - `/v1/accounts` and `/v1/accounts/{id}` under a scope header → 400 `Accounts endpoints must be called by the platform.` (list `Calibrated("G.3")`, retrieve `Assumed`). Retrieve of a disconnected account from the platform → the `account_invalid` error (`Calibrated("I.5")`).
  - `GET /v1/account`: the calling scope's account. The platform's is a fixed Standard account with ID `platform_account` and `created = clock.start`.
- Events: a connected account's snapshot events carry `account: <id>` and `context: "<platform>/<id>"` (D.6); thin `context` likewise, bare in a delivery (F.1). Events are listed only in their own scope; another scope's event is 404 (E.5).
- Delivery: a snapshot destination with `connect: true` also receives connected accounts' events; a thin one with `"@accounts"` in `events_from`.

- [ ] **Step 1: Write failing tests `tests/connect.rs`**
  - `objects_lists_and_events_are_scoped`: a customer created in account A is 404 from the platform and from B, and listed only under A.
  - `either_header_selects_the_scope_on_v1`; `only_context_selects_on_v2`.
  - `unknown_and_disconnected_accounts_are_account_invalid_403`.
  - `accounts_endpoints_refuse_scope_headers`.
  - `v1_account_returns_the_calling_scope`.
  - `connect_and_disconnect_emit_application_events_in_the_account_scope`, with `data.object.object == "application"`, and no thin twin.
  - `connected_events_carry_account_and_context_path`; `thin_delivery_context_is_the_bare_id`.
  - `disconnect_drops_tasks_and_keeps_truth`: a subscription due to renew never renews; `state(v)` still holds the account's objects and shows the account as `Deleted`.
  - `connect_true_destination_receives_account_events`; without it, not.
  - `same_seed_same_truth_with_three_accounts` (reproducibility across scopes).
  - Declaration cases for both flows; registry thin-URL test now runs with two connected accounts.
- [ ] **Step 2: Run** `cargo test --workspace`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat: Connect as scopes`

---

### Task 22: Fault framework and transport faults

**Files:**
- Create: `crates/stripe-mock/src/faults/{mod,log,transport}.rs`, `crates/stripe-mock/tests/faults_transport.rs`
- Modify: `config.rs`, `api/gate.rs`, `handle.rs`

**Interfaces:**
- Produces:
  ```rust
  pub enum FaultKind { RateLimit, Error500, Error503, Timeout, Reset, Latency, StaleRead, PaginationWrite,
                       VisibilityLag, LateTail, Shuffle, Duplicate, Reorder, SignatureSkew, InvalidSignature, Outage, Disabled }
  pub struct FaultRecord { pub at: SimTime, pub kind: FaultKind, pub subject: String /* request ID or event ID */, pub detail: String }
  impl MockStripe { pub fn fault_log(&self) -> Vec<FaultRecord>;
                    pub fn update_faults(&self, f: impl FnOnce(&mut FaultsConfig));
                    pub fn force_rate_limit(&self, real: Duration); }
  pub struct FaultsConfig { pub api: ApiFaults, pub events: EventsConfig, pub webhooks: WebhookFaults }
  pub struct ApiFaults { pub latency: Option<Distribution>, pub rate_limit: Option<RateLimit /* requests_per_second, burst */>,
                         pub errors: ApiErrors /* p500, p503, timeout, reset: f64 */, pub timeout_hold: Duration /* 2 s real */,
                         pub stale_read: StaleRead /* probability, max_lag */, pub pagination_writes: f64 }
  ```
  All probabilities default 0.0 and options `None`.
- Rules (spec 10):
  - Order per request after the checks of Task 9: forced storm, rate-limit bucket, drawn error, latency, handler.
  - Whether a request gets a drawn error depends only on `(seed, scope, the request's ordinal within its scope, fault name)`: hash them to a uniform value and compare with the probability. No shared RNG state, so one fault's setting cannot change another's draws.
  - 429: `rate_limit_error`-style body, `Retry-After: 1`, `Stripe-Should-Retry: true`. 500 and 503: `api_error`, `Stripe-Should-Retry: true`. All carry `Request-Id`.
  - Timeout: hold the connection for `timeout_hold` real time, then drop it without a response. Reset: drop at once.
  - The bucket refills in real time. Latency sleeps in real time.
  - Every firing appends a `FaultRecord` with the request's `Request-Id`.

- [ ] **Step 1: Write failing tests**
  - `same_request_sequence_gets_the_same_errors`: two mocks, `p500 = 0.2`, 200 identical requests each; the indices that got 500 are equal, non-empty, and not all.
  - `turning_on_latency_does_not_change_which_requests_fail`.
  - `scopes_draw_independently`: interleaving requests to another scope leaves the first scope's failing indices unchanged.
  - `errors_carry_should_retry_and_request_id`.
  - `forced_storm_returns_429_with_retry_after`.
  - `reset_gives_no_response`; `timeout_hangs_about_timeout_hold_then_drops` (with `timeout_hold = 200 ms`; assert the client error arrives after at least 150 ms).
  - `every_firing_is_in_the_fault_log_with_its_request_id`.
  - `faults_apply_only_after_authentication`: a bad key always gets 401.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test faults_transport`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): fault log and transport faults drawn by request ordinal`

---

### Task 23: Stale reads and pagination writes

**Files:**
- Create: `crates/stripe-mock/src/faults/{stale_read,pagination_write}.rs`, `crates/stripe-mock/tests/faults_consistency.rs`
- Modify: `api/resources.rs`, `api/accounts.rs`

**Interfaces:**
- Consumes: `World::view`, `World::pagination_write`, `World::entries`.
- Rules:
  - Stale read: when drawn (by request ordinal, as in Task 22), the request's view uses `as_of` = the last truth `seq` whose `at <= now - lag`, with `lag` uniform in `1 ms..=max_lag`. The whole response (object, embedded lists, expansions, list membership) reads that one view. Applies to every object read including `GET /v1/account` and `/v1/accounts`; never to `/v1/events`, `/v2/core/events` or the destination views.
  - Pagination write: on a list request carrying `starting_after` or `ending_before`, when drawn, call `World::pagination_write(scope, listed type)` before computing the page. For a sub-list the listed type is the child's parent flow target (`/v1/invoices/{id}/lines` → Invoice; `/v1/customers/{id}/payment_methods` → PaymentMethod). `None` (activity off) records nothing.
  - Each firing is logged with `detail` naming the lag and `as_of`, or the flow run.

- [ ] **Step 1: Write failing tests**
  - `stale_read_returns_an_older_version`: `probability = 1.0`, `max_lag = 10 s`; update a customer, read at once → the old email; `step(11 s)`, read → the new email.
  - `stale_response_is_internally_consistent`: a subscription with items changed inside the lag window; the stale response's embedded `items` equals the items as of the same `seq` as the subscription.
  - `stale_read_can_hide_a_new_object_and_show_a_deleted_one`.
  - `event_lists_are_never_stale`.
  - `v1_account_can_be_stale` (a connected account whose email changed).
  - `pagination_write_runs_one_flow_of_the_listed_type_before_a_cursor_page`; `first_page_never_writes`.
  - `full_pagination_under_writes_sees_every_object_that_existed_throughout`: page all customers with `pagination_writes = 1.0`; every customer alive before the first page and not deleted during paging appears at least once.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test faults_consistency`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): stale reads on every object read, and pagination writes`

---

### Task 24: Event faults

**Files:**
- Create: `crates/stripe-mock/src/faults/event_visibility.rs`, `crates/stripe-mock/tests/faults_events.rs`
- Modify: `events.rs`, `api/events_v1.rs`, `api/events_v2.rs`, `config.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct EventsConfig { pub visibility_lag: Option<Distribution>, pub late_tail: Option<LateTail /* probability, min, max */>,
                            pub same_second_shuffle: bool, pub retention: Duration /* default 30 d */ }
  pub(crate) fn visible_at(cfg: &EventsConfig, seed: u64, rec: &EventRecord) -> SimTime;
  pub(crate) fn tiebreak(seed: u64, rec: &EventRecord) -> u64;
  ```
- Rules:
  - `visible_at = created + lag (+ tail)`, both drawn from a hash of `(seed, ordinal, fault name)`, so they are stable across reads and independent of other faults. A snapshot event and its thin twin share them.
  - `is_listed(rec, now) = visible_at <= now && created > now - retention`. Retention is always on.
  - With `same_second_shuffle`, events sharing a `created` second order by `tiebreak` instead of ordinal in `/v1/events`; in `/v2/core/events` the shuffle applies within one millisecond.
  - Changing the config at runtime re-derives `visible_at` only for events created afterwards (store the drawn value on first use).
  - Logged once per event when a late tail or a shuffle that changes its position applies.
  - `EventInfo.visible_at` reports it.

- [ ] **Step 1: Write failing tests**
  - `event_is_not_listed_before_its_lag`: `Fixed { ms: 5000 }`; absent at once, present after `step(5 s)`.
  - `late_event_becomes_visible_after_a_newer_one`: turn `late_tail { probability: 1.0, min: 60 s, max: 60 s }` on with `update_faults`, create customer A, turn it off, create customer B; after `step(1 s)` an `ending_before` poll sees B's event; after `step(60 s)` polling `ending_before=<B's event>` returns nothing, while `created[gte]=<A's created>` returns A's event.
  - `snapshot_and_thin_twins_become_visible_together`.
  - `same_second_events_can_list_out_of_truth_order_and_the_order_is_stable`: over 200 same-second update pairs at least one lists inverted, and two reads agree.
  - `expired_events_leave_the_list_and_their_cursor_is_404` (Review Focus 4): `retention = 1 d`; `step(2 d)`; the old event's ID as `starting_after` → 404; its retrieve → 404.
  - `history_older_than_retention_is_never_listed`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test faults_events`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): event visibility lag, late tail, shuffle and retention`

---

### Task 25: Webhook faults

**Files:**
- Create: `crates/stripe-mock/src/faults/delivery.rs`, `crates/stripe-mock/tests/faults_delivery.rs`
- Modify: `delivery/{queue,sender,signing}.rs`, `handle.rs`, `config.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct WebhookFaults { pub duplicate_probability: f64, pub reorder_window: Duration,
                             pub disable_after: Option<DisableAfter /* failures: u32, within: Duration */>,
                             pub clock_skew: ClockSkew /* probability, max */, pub invalid_signature_probability: f64 }
  impl MockStripe { pub fn start_outage(&self, destination: &str) -> Result<(), MockError>;
                    pub fn end_outage(&self, destination: &str) -> Result<(), MockError>;
                    pub fn enable_destination(&self, destination: &str) -> Result<(), MockError>; }
  ```
- Rules:
  - Duplicate: a second delivery of the same event, due `delivery_delay` after the first, flagged `duplicate`.
  - Reorder: each first attempt's due time gets a jitter uniform in `0..=reorder_window`.
  - Outage: every attempt to the destination fails without a request being sent, recorded `Failed { reason: "outage" }`; retries build up and are sent after `end_outage`.
  - Disabling: after `failures` consecutive failed attempts within `within` (simulated), the destination is disabled; no attempts are scheduled until `enable_destination`; events created meanwhile are not delivered to it.
  - Clock skew: `t` is shifted by up to `max` so it falls outside `signature_tolerance`; invalid signature: a wrong `v1`. Neither changes the body.
  - All draws hash `(seed, event ordinal, destination name, fault name)`.

- [ ] **Step 1: Write failing tests**
  - `duplicates_arrive_twice_with_the_same_event_id`.
  - `reorder_window_can_deliver_deleted_before_created`: scripted create then delete of one customer with `reorder_window = 5 s`, repeated until the log shows the delete's first successful attempt before the create's; assert it happens within 50 repetitions, using the delivery log's order, not arrival.
  - `outage_builds_a_backlog_that_floods_after_it_ends`.
  - `destination_is_disabled_after_repeated_failures_and_can_be_re_enabled`.
  - `skewed_timestamp_fails_verification_with_default_tolerance`; `invalid_signature_fails_verification`.
  - `each_firing_is_in_the_fault_log`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test faults_delivery`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): webhook duplicates, reordering, outages, disabling and signature faults`

---

### Task 26: Settle and resume

**Files:**
- Create: `crates/stripe-mock/src/settle.rs`, `crates/stripe-mock/tests/settle.rs`
- Modify: `handle.rs`, `clock.rs`

**Interfaces:**
- Produces: `impl MockStripe { pub async fn settle(&self) -> Result<(), MockError>; pub async fn resume(&self) -> Result<(), MockError>; pub fn is_settled(&self) -> bool; }`
- Algorithm (spec 11.2):
  1. `world.set_activity(false)`.
  2. `window = max(stale_read.max_lag, visibility_lag.cap(), late_tail.max, delivery_delay.cap() + reorder_window)`, 0 for faults that are off.
  3. Loop: `target = max(world.last_change_at(), newest event created) + window + 1 ms`. Advance the clock to the earlier of `world.next_due()` (fill-ins only) and `target`, sending due deliveries. Stop when the clock has reached `target` and no fill-in is due.
  4. Send every pending attempt now, one pass per destination; anything still failing is recorded `AbandonedAtSettle` and dropped. Skip disabled and outage destinations, recording their pending deliveries the same way.
  5. Mark settled.
- While settled: `run`, `connect_account`, `disconnect_account` → `MockError::Settled`; `step` and `advance_to` end the settled state before advancing and leave activity **off**; `resume` sets activity on (overdue scheduled tasks run at once). `resume` when not settled → `MockError::NotSettled`. `settle` when already settled is a no-op.
- In wall-clock mode `settle` jumps the clock forward the same way; the ticker continues from the new time after `resume`.

- [ ] **Step 1: Write failing tests** with every fault on (`stale_read {1.0, 5 s}`, lag `Lognormal{200, 5000, 10000}`, `late_tail {0.05, 30 s, 10 min}`, duplicates, reorder, `p500 = 0.05`) over a 12 h busy run with two connected accounts and both destination kinds:
  - `after_settle_every_read_equals_truth`: for each scope and type, a retried `page_all` equals `state(v)`.
  - `after_settle_every_event_is_listed`: `/v1/events` and `/v2/core/events` in each scope hold every event of `event_timeline()` inside retention.
  - `after_settle_no_delivery_is_pending`.
  - `nothing_changes_while_settled`: `truth_len` and the event count are equal before and after 200 list requests with `pagination_writes = 1.0`.
  - `scheduled_work_waits_for_resume_and_fill_ins_do_not`: a renewal due 2 minutes after `settle` begins has not run when it returns and runs on `resume`; a charge's `balance_transaction` fill-in due 3 s after it began has run.
  - `settle_terminates_with_dense_renewals`: 3,000 subscriptions renewing across one day; `settle` returns and advanced the clock by less than `window + 1 min`.
  - `settle_with_a_dead_receiver_returns_and_records_abandonment` (Review Focus 2).
  - `empty_world_settles_at_once` (Review Focus 3).
  - `operations_while_settled_are_typed_errors` (Review Focus 5): `run` → `Settled`; `resume` twice → `NotSettled` the second time.
  - `reads_while_settled_use_the_same_code_path`: the stale-read fault still fires (it is in the fault log) yet returns the latest state.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test settle`. Expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run.** Expected: pass.
- [ ] **Step 5: Commit** `feat(stripe-mock): settle advances time until the world is quiet; resume`

---

### Task 27: Acceptance suite

**Files:**
- Create: `crates/stripe-mock/tests/acceptance/{main,client,naive,careful,hooks,scenario,compare,hazards}.rs`
- Reference: `git show stripe-mock-v1:crates/stripe-mock/tests/reference_consumer/` (all eight files)

**Interfaces:**
- Consumes the public handle only.
- `client.rs`: an HTTP client that retries on `Stripe-Should-Retry`, 429 (`Retry-After`), resets and timeouts. `hooks.rs`: a webhook receiver that fails the first attempt of events chosen by a hash of the event ID (about one third).
- `naive.rs`: backfills each list per scope, takes snapshot webhooks, polls `/v1/events?ending_before=<newest seen>`, upserts `data.object` blindly, removes on `*.deleted`.
- `careful.rs`: the same backfill; takes thin events as hints, `GET`s `related_object.url` with `Stripe-Context` from the event's context, stores the body, removes on a deleted stub or 404; after `settle`, re-lists everything (subscriptions with `status=all`).
- `compare.rs`: `diff(target, &m.state(v)) -> Diff { missing, stale, resurrected, unknown }` keyed by `ObjectKey`, over customer, product, price, subscription, invoice.
- `scenario.rs`: fixed seed, virtual clock, platform plus 2 connected accounts, 1 day of history, 6 simulated hours with rates for every flow, deletes included. Faults: visibility lag with late tail and shuffle; duplicates, reorder window, `retry_schedule = [30 min]`; stale reads, pagination writes, `p500 = 0.01`, a rate limit. `timeout` stays off. Scripts 6 platform customers that are each re-updated until the update's event is one the receiver fails first, then deleted a minute later.

- [ ] **Step 1: Write the tests (failing until the consumers exist)**
  - `naive_diverges_and_careful_converges`, run once per `ApiVersion`: the careful target's `Diff` is empty; the naive one has at least one `stale` and one `resurrected` entry. A failure prints the counts and the seed.
  - `careful_converges_from_events_alone_with_silent_changes_off`: `silent_changes = false`, stale reads off, no final re-list; the `Diff` is empty.
  - `careful_lags_only_behind_silent_changes_with_them_on`: stale reads off, no re-list; every differing object is one whose last truth entry is `Announced::Silent`.
  - `hazards.rs`, one scripted test each: `stale_retry_carries_an_older_version`, `delete_before_create_under_reorder`, `ending_before_poller_misses_a_late_event`, `same_second_events_list_out_of_truth_order`, `thin_fetch_after_delete_returns_a_stub`, `stale_read_regresses_after_a_webhook`. Each asserts the hazard is observable and that the naive handling gets it wrong.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock --test acceptance`. Expected: fail.
- [ ] **Step 3: Implement the consumers and the scenario.**
- [ ] **Step 4: Run.** Expected: pass, twice in a row with identical output counts.
- [ ] **Step 5: Commit** `test(stripe-mock): acceptance suite of a naive and a careful consumer, and the hazards`

---

### Task 28: Assumption report, calibration fixtures and wrap-up

**Files:**
- Create: `crates/stripe-mock/tests/assumptions.rs`, `docs/stripe-mock-v2-assumptions.md` (generated), `crates/stripe-schema/fixtures/calibration/README.md`, `crates/stripe-mock/tests/perf.rs`
- Modify: `CLAUDE.md`, `docs/2026-12-06-stripe-mock-v2-design.md` (status line only)

**Interfaces:**
- Consumes: `ductkit_stripe_world::claims()`, `ductkit_stripe_mock::claims()`.
- `tests/assumptions.rs::assumption_report_is_fresh`: builds a Markdown report of every claim grouped by tag (`Assumed` first, each with its area, statement and note; then `Documented`, then `Calibrated` with row IDs) and asserts it equals `docs/stripe-mock-v2-assumptions.md`; `DUCTKIT_REGEN=1` rewrites it.
- `tests/assumptions.rs::every_calibrated_row_exists`: each `Calibrated(row)` matches a row ID at the start of a table row in `docs/stripe-mock-calibration.md`.
- `tests/assumptions.rs::every_silent_write_has_evidence`: each `Silent` claim is `Calibrated` with an existing row, or `NoEventType` where no name in `event_types(v)` for any version starts with the object's event prefix followed by the change (`invoiceitem.updated`, `checkout.session.created`, `payment_method.created`).
- Fixtures: `fixtures/calibration/<row>/` holds raw payloads captured with the Stripe CLI (path in the session's memory note; the logged-in sandbox is not a Connect platform). README states the naming rule and that a test compares the mock's rendering with a fixture where one exists. Capture fixtures for T.1 to T.4 now: the invoice item after its customer's deletion, the 404 body of a deleted product, the `customer.updated` and `invoiceitem.created` events, a platform event showing `context`.
- `tests/perf.rs::thirty_days_of_history_starts_quickly` (`#[ignore]` unless `--release`): the busy rates of the acceptance scenario with `history.duration = 30 d`; `MockStripe::start` returns in under 10 s.

- [ ] **Step 1: Write the three `assumptions.rs` tests.** Run: `cargo test -p ductkit-stripe-mock --test assumptions`. Expected: `assumption_report_is_fresh` fails (no file).
- [ ] **Step 2: Generate the report** with `DUCTKIT_REGEN=1`, read it, and for each `Assumed` entry that the calibration record or Stripe's documentation already settles, fix the tag in code and regenerate.
- [ ] **Step 3: Capture the T.1 to T.4 fixtures** and add `rendering_matches_fixture_shapes` to `crates/stripe-mock/tests/registry.rs`: for each fixture object, the mock's rendering of the same type at the fixture's `api_version` has the same set of top-level keys, minus the "Not applied" exceptions carried from v1 spec 19.6 (kept as one list in that test with reasons).
- [ ] **Step 4: Update `CLAUDE.md`** (crate list, commands, the assumption report and how to regenerate it) and set the design doc's status line to `built`.
- [ ] **Step 5: Final verification**

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test --workspace --release -- --ignored
```

Expected: all clean; the perf test passes.

- [ ] **Step 6: Commit** `docs: generated assumption report and calibration fixtures for the Stripe mock v2`

---

## Spec coverage

| Spec section | Tasks |
|---|---|
| 4 Architecture | 1, 4, 9 (crate boundaries); Global Constraints |
| 5.1-5.2 Types, Connect | 5-7, 15, 16, 20, 21 |
| 5.3 Endpoints | 9, 10, 15, 16, 20, 21 |
| 5.4 Event types | 7, 12, 13, 17-21 |
| 6 Internal model, type modules | 5-7, 15, 16 |
| 7 API versions, schema crate | 1-3, 6, 12, 14 |
| 8.1-8.2 Truth log, writes, silent switch | 5, 19 (`silent_switch.rs`), 20, 28 |
| 8.3-8.4 Flows and catalogue | 7, 17-21 |
| 8.5 Task queue, drivers, history | 8 |
| 8.6 Silent changes | 17, 18, 20, 28 |
| 9 Projection | 9-14 |
| 10 Faults | 22-25 |
| 11 Time and settling | 8, 9, 26 |
| 12 Handle and config | 9, 11, 14, 21, 22, 25, 26 |
| 13 Fidelity | 3, 6, 9, 10, 12, 13, 28 |
| 14 Tests | 8, 19, 26, 27 |
| 15 Growing the mock | exercised by 15, 16, 20 (types added after the framework) |
| 16 Build order | 1 → 28; types of spec steps 6-7 come before their flows |
