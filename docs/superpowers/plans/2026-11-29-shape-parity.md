# Shape parity checks: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task by task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Three things:
- `previous_attributes` and thin `changes` provably describe each update;
- every schema-expandable field is accepted one level down, except a reviewed list;
- the busy conformance run has same-second shuffle and a late tail on.

**Architecture:**
- A pure test compares the mock's expand allowlist (`ductkit_stripe_mock::expand_paths`) with the schema's (`stripe::expandable_fields`). The gaps it finds are fixed in `src/api/expand.rs`, and the busy run's existing coverage check proves each new path really expands.
- A new busy-run test reconstructs every update's previous version from its snapshot event and checks the paired thin event against it.

**Tech Stack:** Rust 2024, tokio, serde_json; `ductkit_stripe_mock` public API.

**Spec:** `docs/superpowers/specs/2026-11-29-shape-parity-design.md`. Mock behaviour: `docs/stripe-mock-spec.md`, sections 7.3, 8.1, 8.2 and 14.

## Global Constraints

- **Every cargo command uses `-j 4`.** Higher job counts crash rustc 1.97.1 on this machine.
- `cargo fmt --all` and `cargo clippy -p ductkit-stripe-mock --all-targets -j 4 -- -D warnings` must be clean before each commit.
- **Exclusion lists.** Every entry has a one-line reason. It is either a target the mock doesn't model, or a field the mock never sets (already in the busy run's `never_set`). A mock bug that a check finds is fixed in `src/` with a regression test, not excluded.
- Commits go on branch `test/shape-parity`. Messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **The busy run is slow,** about 1–2 min in a debug build. Run single tests with `--test openapi_conformance -j 4 <name>`.

## Review Focus

1. **Events other than `*.updated` also carry `previous_attributes`.** Archived and state-changed kinds do, for example `invoice.paid` (`src/engine/events.rs:226-230`). Task 2 checks every snapshot event that has `previous_attributes`, not only `*.updated`.
2. **A key present in the previous version but absent from the new one.** `previous_attributes` only walks the new object's keys (`events.rs:365-390`). Task 2's reconstruction catches a dropped key. If it finds one, fix `previous_attributes` in `src/` and add a unit test in `events.rs`.
3. **An Account object's events are labelled with the account, while its truth entries are platform scope** (`events.rs:232-238`). Task 2 finds the previous version through the event's `truth_seq`, not its label.
4. **Expand paths on a type with no retrieve endpoint** (line items). The new `line_item` paths are reached through `/v1/invoices/{id}/lines?expand[]=data.<field>`. Task 1 extends the busy run's coverage if it doesn't already reach them.
5. **A deleted discount in `line_item.discounts`.** `lookup` (`expand.rs`) returns a tombstone only for an `Invoice` parent. Task 1 checks what the pinned schema allows for `line_item.discounts`, and keeps the conformance check green on a deleted one.

---

### Task 1: Expand parity

**Files:**
- Test: `crates/stripe-mock/tests/expand.rs` (new test at the end)
- Modify: `crates/stripe-mock/src/api/expand.rs` (`allowed()`, and `lookup` if Review Focus 5 needs it)
- Modify: `crates/stripe-mock/tests/openapi_conformance.rs` (only if `check_scope` can't reach line-item expansions; Review Focus 4)

**Interfaces:**
- Consumes:
  - `ductkit_stripe_mock::expand_paths(t) -> &'static [&'static str]`
  - `ductkit_stripe_mock::stripe::expandable_fields(schema: &str) -> &'static [&'static str]`
  - `ObjectType::ALL`, `ObjectType::as_str()`, which is the schema name.

- [ ] **Step 1: Write `expand_allowlist_covers_schema_expandable_fields`.**
  - For each `t` in `ObjectType::ALL`, for each `f` in `expandable_fields(t.as_str())`:
    - assert that `expand_paths(t)` contains `f`, or contains a path that starts with `f.`; or
    - that `(t, f)` is in `const NOT_EXPANDABLE: &[(ObjectType, &str, &str)]`, a list of type, field and reason.
  - Also assert every `NOT_EXPANDABLE` entry is in the schema list, so the list can't go stale.
  - The failure message lists every missing `(type, field)` at once.
- [ ] **Step 2: Run it and check that it fails.** `cargo test -p ductkit-stripe-mock --test expand -j 4 expand_allowlist`. It should name at least `Product default_price`, `InvoiceLineItem discounts` and `InvoiceLineItem subscription`. Record the full list in the ledger. Sort each entry into one of two piles:
  - **not modelled:** `application`, `on_behalf_of`, `default_source`, `latest_revision`, `generated_sepa_debit`, …, which goes into `NOT_EXPANDABLE` with a reason;
  - **modelled:** a fix.
- [ ] **Step 3: Add the modelled gaps to `allowed()`.** Follow the existing comments' style.
- [ ] **Step 4: Run it and check that it passes.**
- [ ] **Step 5: Run `busy_connect_run_conforms`.** It now requires each new path to expand somewhere.
  - If a new path never expands because the mock never sets the field, add it to `never_set` with a reason.
  - If `check_scope` doesn't request line-item expansions, extend it to expand through `/v1/invoices/{id}/lines`.
  - Run until it passes.
- [ ] **Step 6: Commit.** `fix(stripe-mock): expand every schema-expandable field one level down`

### Task 2: `previous_attributes` and `changes` reconstruct the previous version

**Files:**
- Test: `crates/stripe-mock/tests/openapi_conformance.rs` (new test)
- Modify: `crates/stripe-mock/src/engine/events.rs`, only for a bug this finds (Review Focus 2), with a unit test there.

**Interfaces:**
- Consumes:
  - `busy_run(&snap, &thin)`;
  - the `Receiver` bodies;
  - `m.truth_log()`;
  - `m.event_timeline()` (`id`, `format`, `truth_seq`, `pair_id`, `account`);
  - `get_json(m, path, headers)` and `scope_headers(scope, v2)`.
- Produces, in `openapi_conformance.rs`, `fn apply_previous(object: &Value, previous: &Value, prior: &Value) -> Value`:
  - Overlay `previous` onto `object`.
  - An object-valued key whose current value is an object merges key by key, one level deep.
  - Anything else replaces.
  - A `null` for a key that `prior` lacks (at that level) removes the key instead.

- [ ] **Step 1: Write `previous_attributes_reconstruct_the_previous_version`.**
  - Run `busy_run`, then index `truth_log()` by `seq`.
  - For every snapshot webhook body with `data.previous_attributes`:
    - Find its timeline entry by ID. Let `u` be the truth entry at `truth_seq`. Let `prev` be the entry with the same `(account, object_type, object_id)` and `version == u.version − 1`.
    - Assert `apply_previous(data.object, previous_attributes, prev.state) == prev.state`. The message names the event type, object ID and diff keys.
    - Assert every top-level key of `previous_attributes` differs between `prev.state` and `u.state`.
  - Count the checked events and assert there are more than 0. Print the count.
- [ ] **Step 2: Add the thin check to the same test.** It shares the busy run. For each checked snapshot event, fetch its pair with `GET /v2/core/events/{pair_id}` (using `Stripe-Context` when the event has an account). Assert three things:
  - the keys of `changes.before` and `changes.after` equal the keys of `previous_attributes`;
  - `changes.after[k] == data.object[k]`;
  - `apply_previous` on `changes.before` reconstructs `prev.state[k]` for each `k`.
- [ ] **Step 3: Run it.** `cargo test -p ductkit-stripe-mock --test openapi_conformance -j 4 previous_attributes`.
  - If it fails on a mock bug (for example Review Focus 2), write the unit test in `events.rs` and watch it fail; fix `previous_attributes` or `before_after`; then watch both pass. Record a `Ruling:` line for the fix.
  - If it passes at once, make a fault-off run to prove the test can fail: temporarily drop one key from `previous_attributes` in `events.rs`, watch the test fail, then restore it.
- [ ] **Step 4: Commit.** `test(stripe-mock): previous_attributes and changes reconstruct the previous version`

### Task 3: Shuffle and late tail in the busy run

**Files:**
- Modify: `crates/stripe-mock/tests/openapi_conformance.rs` (`busy_config`)

- [ ] **Step 1: Add the events section to `busy_config`.** Add `[events]\nsame_second_shuffle = true\nlate_tail = { probability = 0.01, min = \"30s\", max = \"10m\" }\n` after `{BUSY_RATES}`, and update its doc comment. First check that `BUSY_RATES` has no `[events]` table.
- [ ] **Step 2: Run the whole conformance file.** `cargo test -p ductkit-stripe-mock --test openapi_conformance -j 4`. Every test passes. A failure means a check depended on the order of events within a second or on visibility timing. Fix that check so it doesn't depend on it, and record a `Ruling:` line.
- [ ] **Step 3: Run the full checks:**
  - `cargo fmt --all`;
  - `cargo clippy -p ductkit-stripe-mock --all-targets -j 4 -- -D warnings`;
  - `cargo test -p ductkit-stripe-mock -j 4`.

  All pass.
- [ ] **Step 4: Commit.** `test(stripe-mock): busy conformance run with same-second shuffle and a late tail`
