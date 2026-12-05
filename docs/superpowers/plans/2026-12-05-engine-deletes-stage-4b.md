# Deletes Kept in the Target Row (Stage 4b) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A deleted entity's row, marked in the target, becomes the only record of its deletion: the datastore tombstones and the mapping's delete mode go away, and an optional setting removes rows that have been deleted for a long time.

**Architecture:** Every mapping names a `deleted_at` and a `delete_confirmed` column. The target decides inside each write whether a sighting may replace or restore a row and whether a delete mark inserts a stub, marks, or confirms, so the engine reads no delete state before writing. The worker and the backfiller lose every tombstone read and write. The backfiller gains an hourly step that removes rows deleted longer ago than `schedule.remove_deleted_rows_after`, when that is set.

**Tech Stack:** Rust 2024, tokio, serde, chrono; the in-memory fakes and the contract suites in `ductkit-core`; the Stripe mock for the end-to-end tests.

**Spec:** `docs/superpowers/specs/2026-12-02-sync-engine-architecture-design.md`, section 12, group "Deletes are kept in the target row" (items 1 to 11). Rule 4 (section 5) still holds; only where its evidence is kept changes.

## Global Constraints

- Every cargo command uses `-j 4`. Higher job counts crash rustc on this machine.
- Before each commit: `cargo fmt --all` and `cargo clippy --workspace --all-targets -j 4 -- -D warnings`, both clean.
- `ductkit-core` must not depend on `ductkit-stripe-mock`.
- Work on branch `feat/engine-deletes-4b`, in place. No git worktrees.
- Each task ends with the whole workspace compiling and `cargo test -p ductkit-core -j 4` passing. Tasks 1, 2 and 6 also run `cargo test -p ductkit-stripe-client -j 4`.
- **Naming (spec item 9).** No identifier, comment, test name, doc or settings key in the engine may say "hard delete", `HardDelete`, `Hard` (as a delete mode) or "purge". The optional feature is "removing deleted rows"; its identifiers use `remove_deleted`. The Stripe mock (`crates/stripe-mock`, `docs/stripe-mock-spec.md`, `docs/superpowers/specs/2026-11-25-*`) uses the phrase for how Stripe itself deletes an object and is not touched. Earlier plans under `docs/superpowers/plans/` are history and are not touched.
- A row is never removed by a delete. The only code that removes a row is `Target::remove_deleted` (Task 5).
- Rule 3 is unchanged: a write replaces a row only if its `fetched_at` is newer than the row's. Timestamps cross the target port at microsecond precision.
- The order of a unit's effects after this stage: target write, required observers, the confirming-refetch publish (worker) or the hand-over (backfiller), then the acknowledgement or the save.

## Decisions

| | Question | Decision |
|---|---|---|
| D1 | Shape of the marker | Two reserved columns on every mapping: `deleted_at_column` (timestamp, null when live) and `delete_confirmed_column` (boolean, false when live or provisional). `Mapping::delete` and `DeleteMode` are removed. |
| D2 | Who decides a restore | The target, by rule 3: a provisional mark sets the row's `fetched_at` to `max(row, evidence)`, and an upsert restores the row only if its `fetched_at` is newer. `RowOp::Upsert::revive` is removed. |
| D3 | Stubs | A mark on a missing row inserts a stub for confirmed and provisional deletes alike: key, reserved columns, every mapped column null, snapshot JSON `null`. |
| D4 | Outcome of a mark | Stub inserted, live row marked, provisional row confirmed: `Deleted`, changed-at set. Anything else: `Unchanged`, changed-at kept. `fetched_at` moves forwards only; the generation is always set. |
| D5 | Scan | `scan_leftovers` leaves out rows with a confirmed delete. `LeftoverRow::deleted` therefore means "provisionally deleted". |
| D6 | A provisionally deleted leftover of a listed type | Retrieved. Live: upsert. Deleted stub: confirmed mark. Not found: restamp. A failed retrieve: left as it is, and `children_unseen` is set as today. Never handed to the worker. |
| D7 | A live-row leftover that is not live in Stripe | Handed to the worker, as today (rule 4's recheck). |
| D8 | A child type's leftover | One provisional mark dated at the pass's start, for live and provisionally deleted rows alike. Changed after the whole-branch review: *(awaiting confirmation)* the mark's `deleted_at` is the time of its page (the unit's clock reading) and its `fetched_at` stays the pass's start; dated at the pass's start, a row marked late in a long pass could be removed seconds later under `schedule.remove_deleted_rows_after`. `delete_op` takes the two times separately. |
| D9 | Removal setting | `schedule.remove_deleted_rows_after: Option<Duration>`, default `None`, at least one hour. |
| D10 | Removal mechanics | The backfiller, before choosing a pass, at most once per `REMOVE_DELETED_EVERY` (one hour) per session: one `Target::remove_deleted` call of at most `REMOVE_DELETED_LIMIT` (1000) rows for each mapped, unhalted type, in `EntityType` order. A table that returned the limit makes the step due again at once. No unit gate, no observer event. |
| D11 | The warning | `Settings::warnings()` returns `SettingsWarning::DeletedRowsStayVisible { after }` when the setting is on. Its `Display` text is fixed in Task 5. Stage 5 shows it in `sync`. |
| D12 | Old tombstones | Not migrated and never read. `keys::tombstone` is removed. |

## Review Focus

1. **A list page fetched before a confirmed delete and written after it, for an entity never written.** The stub must make the upsert `SkippedDeleted`. (Task 2 contract; Task 6 end to end.)
2. **A sighting older than a provisional delete.** It must not restore the row; a newer one must, with every mapped column, `deleted_at` null and `delete_confirmed` false. (Task 2.)
3. **A repeated unit.** A second identical mark gives `Unchanged` and moves neither `deleted_at` nor changed-at; a second identical upsert gives `SkippedOlder`. (Task 2 idempotence block.)
4. **Removal takes only what it should.** A row deleted less than the period ago, a restored row, and every row past the deadline stay. (Task 5.)
5. **A mapped column that refuses nulls.** Validation must report it, so a stub insert never fails at run time. (Task 2.)

---

### Task 1: One way to delete

Removes the delete mode. Every delete is `MarkDeleted`; tombstones are still read and written (Tasks 3 and 4 remove them).

**Files:**
- Modify: `crates/core/src/mapping.rs`, `crates/core/src/mapping/validate.rs`, `crates/core/src/lib.rs` (re-export), `crates/core/src/fakes/settings.rs`
- Modify: `crates/core/src/ports/target.rs`, `crates/core/src/fakes/target.rs`, `crates/core/src/contract/target.rs`
- Modify: `crates/core/src/engine/worker/plan.rs`, `crates/core/src/engine/worker/unit.rs` (`op_stamp`), `crates/core/src/engine/apply.rs` (`op_table`), `crates/core/src/engine/backfill/mod.rs`
- Modify: `crates/stripe-client/tests/common/mod.rs` (the op match near line 518, and the verifier, see step 5)
- Tests: the modules above

**Interfaces:**
- Produces:
  - `Mapping { table, api_version, columns, account_column, id_column, fetched_at_column, changed_at_column: Option<String>, generation_column, snapshot_column, deleted_at_column: String, delete_confirmed_column: String }`. No `delete` field; `DeleteMode` no longer exists.
  - `TableRef { …, deleted_at_column: String, delete_confirmed_column: String }` (both required).
  - `RowOp` has three variants: `Upsert` (unchanged in this task), `MarkDeleted` (unchanged in this task), `Restamp`.
  - `contract::target::run(target, inspect, mapping: &Mapping)` takes one mapping, which must have a changed-at column.
  - The settings fake's JSON uses `"deleted_at_column": "deleted_at", "delete_confirmed_column": "delete_confirmed"`.

- [ ] **Step 1: Write the failing tests**

In `mapping.rs` tests:

```rust
#[test]
fn the_delete_columns_are_reserved_and_required() {
    let mut m = customer_mapping();
    m.delete_confirmed_column = String::new();
    assert!(validate(EntityType::Customer, &m).contains(&MappingProblem::EmptyName {
        what: "delete_confirmed_column"
    }));
    let mut m = customer_mapping();
    m.deleted_at_column = "email".into();
    assert!(validate(EntityType::Customer, &m).contains(&MappingProblem::DuplicateColumn {
        column: "email".into()
    }));
}

#[test]
fn renaming_a_delete_column_is_a_new_generation() {
    let old = customer_mapping();
    let mut new = old.clone();
    new.delete_confirmed_column = "gone_for_good".into();
    assert_eq!(classify_change(&old, &new), MappingChange::NewGeneration);
}

#[test]
fn a_mapping_with_a_delete_mode_is_a_deserialize_error() {
    let mut v = serde_json::to_value(customer_mapping()).unwrap();
    v["delete"] = json!("soft");
    assert!(serde_json::from_value::<Mapping>(v).is_err());
}
```

In `engine/worker/plan.rs` tests, replace `a_stub_confirms_the_delete_in_both_modes` and every other test that loops over `soft` with single-mode tests; the delete step is always

```rust
RowOp::MarkDeleted { table, key, deleted_at: t(10), fetched_at: t(10), generation: FIRST_GENERATION }
```

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test -p ductkit-core -j 4 --lib mapping`
Expected: does not compile (`delete_confirmed_column` unknown).

- [ ] **Step 3: Change the mapping and the port**

Make the changes under Interfaces. `validate` reserves both delete columns. `delete_op` in `plan.rs` always builds `MarkDeleted`. Remove `RowOp::HardDelete` and every match arm for it. In `contract/target.rs` delete the block that tested it and the second mapping parameter; fold what the block checked about a missing row into `mark_deleted` (a mark on a missing row is `NotFound` until Task 2). In the memory target, drop the per-table "has no `deleted_at`" case.

- [ ] **Step 4: Update the engine tests that expected a row to disappear**

Every test in `engine/worker/unit/tests.rs`, `engine/backfill/tests.rs`, `engine/backfill/tests/leftovers.rs` and `engine/supervisor/tests*` that asserted a deleted row is absent now asserts `row.deleted_at.is_some()`. Do not weaken any other assertion.

- [ ] **Step 5: Update the end-to-end verifier**

In `crates/stripe-client/tests/common/mod.rs`, an entity the mock has deleted is correct when its row is absent or has `deleted_at` set, and is a problem when its row is live. A marked row of an entity the mock still has is a problem.

- [ ] **Step 6: Run everything**

Run: `cargo test -p ductkit-core -j 4` then `cargo test -p ductkit-stripe-client -j 4`
Expected: all pass.

Run: `grep -rniE "hard.?delete|DeleteMode" crates/core crates/store-sqlite crates/stripe-client crates/sync`
Expected: no output.

- [ ] **Step 7: Commit**

```bash
git commit -am "feat(core): a delete always marks the row; the delete mode is gone"
```

---

### Task 2: The target decides

The confirmed marker, stubs, restore by rule 3, the scan, and the null check. Tombstones are still read and written by the engine; where the engine's old decision and the target's now differ, the target wins and the test is updated to say so.

**Files:**
- Modify: `crates/core/src/rules/delete.rs` (add `DeleteMark`), `crates/core/src/rules/guard.rs`
- Modify: `crates/core/src/ports/target.rs`, `crates/core/src/fakes/target.rs`, `crates/core/src/contract/target.rs`
- Modify: `crates/core/src/engine/worker/plan.rs`, `crates/core/src/engine/backfill/{mod,listing,leftovers}.rs` (callers only)
- Modify: `docs/target-mongodb-fit.md`
- Tests: `rules/guard.rs`, `contract/target.rs`, `fakes/target.rs`

**Interfaces:**
- Consumes: Task 1's `TableRef` and `RowOp`.
- Produces:

```rust
// rules/delete.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMark { Provisional, Confirmed }

// rules/guard.rs
pub struct ExistingRow<'a> {
    pub fetched_at: Timestamp,
    pub deleted: Option<DeleteMark>,
    pub snapshot: &'a serde_json::Value,
}
pub fn decide_upsert(existing: Option<ExistingRow<'_>>, fetched_at: Timestamp, snapshot: &serde_json::Value) -> UpsertDecision;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkDecision { InsertStub, Mark, Confirm, Touch }
/// `existing`: `None` for no row, `Some(mark)` for a row and its mark.
pub fn decide_mark(existing: Option<Option<DeleteMark>>, confirmed: bool) -> MarkDecision;

// ports/target.rs
RowOp::Upsert { table, key, columns, snapshot, fetched_at, generation }          // no `revive`
RowOp::MarkDeleted { table, key, deleted_at, fetched_at, generation, confirmed: bool }
TargetProblem::NotNullable { column: String }

// contract/target.rs
pub struct InspectedRow { …, pub deleted_at: Option<Timestamp>, pub delete_confirmed: bool }

// fakes/target.rs
pub struct MemoryRow { …, pub deleted_at: Option<Timestamp>, pub delete_confirmed: bool }
impl MemoryTarget { pub fn create_table_not_null(&self, mapping: &Mapping, not_null: &[&str]); }

// engine/worker/plan.rs
pub(crate) fn delete_op(key: &EntityKey, fetched_at: Timestamp, confirmed: bool, settings: &Settings, generation: Generation) -> RowOp;
```

`decide_upsert`, first match wins: no row → `Insert`; confirmed → `SkipDeleted`; `fetched_at <= row.fetched_at` → `SkipOlder`; provisional → `Update`; equal snapshot → `TouchOnly`; else `Update`. An `Update` or `Insert` clears `deleted_at` and sets `delete_confirmed` false.

`decide_mark`: no row → `InsertStub`; live row → `Mark`; provisional row and `confirmed` → `Confirm`; else `Touch`. Outcomes and columns are D3 and D4. A stub's `fetched_at` and `deleted_at` are the op's.

- [ ] **Step 1: Write the failing rule tests** in `rules/guard.rs`

```rust
#[test]
fn a_confirmed_delete_blocks_every_sighting() {
    let s = json!({"a": 1});
    assert_eq!(decide_upsert(row(&s, 0, Some(DeleteMark::Confirmed)), t(9), &json!({"a": 2})), UpsertDecision::SkipDeleted);
}

#[test]
fn a_provisional_delete_is_restored_only_by_a_newer_sighting() {
    let s = json!({"a": 1});
    assert_eq!(decide_upsert(row(&s, 5, Some(DeleteMark::Provisional)), t(5), &s), UpsertDecision::SkipOlder);
    assert_eq!(decide_upsert(row(&s, 5, Some(DeleteMark::Provisional)), t(6), &s), UpsertDecision::Update);
}

#[test]
fn a_mark_decides_by_the_row_it_finds() {
    use MarkDecision::*;
    for (existing, confirmed, want) in [
        (None, true, InsertStub),
        (None, false, InsertStub),
        (Some(None), true, Mark),
        (Some(None), false, Mark),
        (Some(Some(DeleteMark::Provisional)), true, Confirm),
        (Some(Some(DeleteMark::Provisional)), false, Touch),
        (Some(Some(DeleteMark::Confirmed)), true, Touch),
        (Some(Some(DeleteMark::Confirmed)), false, Touch),
    ] {
        assert_eq!(decide_mark(existing, confirmed), want, "{existing:?} {confirmed}");
    }
}
```

(`row` is the module's existing helper with its `deleted: bool` parameter changed to `Option<DeleteMark>`.)

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test -p ductkit-core -j 4 --lib rules::guard`
Expected: does not compile.

- [ ] **Step 3: Implement the rules, the port change and the memory target**

The memory target calls `decide_upsert` and `decide_mark`; it holds no logic of its own. `scan_leftovers` filters out rows with `delete_confirmed`. `validate` reports `NotNullable` for each mapped column, and the snapshot column, named in `create_table_not_null`.

- [ ] **Step 4: Extend the contract suite**

Add these blocks to `contract::target::run`, each asserting outcome, row contents through the inspector, and changed-at:

- `mark_deleted`: on a missing row, confirmed and provisional → `Deleted`, a stub with every mapped column `ColumnValue::Null`, snapshot `Value::Null`, `deleted_at` and `fetched_at` from the op; on a live row → `Deleted`; provisional then confirmed → `Deleted`, changed-at moved, `deleted_at` kept; confirmed then provisional → `Unchanged`, still confirmed; an older `fetched_at` does not move the row's back.
- `upsert_follows_the_write_guard`: onto a confirmed stub → `SkippedDeleted`, row untouched; onto a provisional mark with an equal `fetched_at` → `SkippedOlder`; with a newer one → `Updated`, `deleted_at` `None`, `delete_confirmed` false, mapped columns from the op.
- `scan`: a confirmed row matching both criteria is not returned; a provisional one is, with `deleted: true`.
- `idempotence`: each mark and each upsert above, applied twice, gives `Unchanged` or `SkippedOlder` the second time and leaves changed-at alone.
- `validate`: documented as checked per driver; the memory target's own test `a_mapped_column_that_refuses_nulls_is_reported` uses `create_table_not_null` and expects `TargetProblem::NotNullable { column: "email".into() }`.

- [ ] **Step 5: Adapt the callers**

`plan.rs`: `upsert` no longer takes `revive`; `delete_op` passes `confirmed` (true for `ConfirmDelete`, false for `ProvisionalDelete`); the child-leftover call in `leftovers.rs` passes false. Tombstone logic stays. Update engine tests whose expectation changed because the target now decides (for example a sighting the engine marked `revive` that rule 3 skips); each such change gets a one-line comment naming D2.

- [ ] **Step 6: Update `docs/target-mongodb-fit.md`**

Rewrite its sections for the three ops and the scan to match the new contract, showing the stub insert, the confirm, and the restore each as one atomic update. Remove the section on the op deleted in Task 1.

- [ ] **Step 7: Run everything and commit**

Run: `cargo test -p ductkit-core -j 4` then `cargo test -p ductkit-stripe-client -j 4`
Expected: all pass.

```bash
git commit -am "feat(core): the target decides restores, stubs and confirmed deletes"
```

---

### Task 3: The worker without tombstones

**Files:**
- Modify: `crates/core/src/rules/delete.rs`, `crates/core/src/engine/worker/{plan,unit,mod}.rs`
- Tests: `rules/delete.rs`, `engine/worker/plan.rs`, `engine/worker/unit/tests.rs`

**Interfaces:**
- Consumes: Task 2's `delete_op` and ops.
- Produces:

```rust
// rules/delete.rs: `Tombstone` stays until Task 4; `DeleteInput` loses `tombstone`.
pub enum DeleteDecision { WriteLive, ConfirmDelete, RecheckLater, ProvisionalDelete }
pub struct DeleteInput { pub fetch: FetchOutcome, pub delete_seen: bool, pub is_recheck: bool }
pub fn decide_delete(input: &DeleteInput) -> DeleteDecision;

// engine/worker/plan.rs
pub enum Step { Write { ops: Vec<(EntityKey, RowOp)> }, Recheck }
pub fn plan(record: &PendingRecord, fetch: &Fetch, settings: &Settings, generations: &BTreeMap<EntityType, Generation>) -> Result<Step, ProjectError>;
pub fn plan_sighting(row: &FetchedRow, children: &[FetchedRow], settings: &Settings, generations: &BTreeMap<EntityType, Generation>) -> Result<Vec<(EntityKey, RowOp)>, ProjectError>;
```

`TombstoneChange` is removed. `decide_delete`, first match wins: deleted stub → `ConfirmDelete`; not found with a delete event → `ConfirmDelete`; live with a delete event and not a recheck → `RecheckLater`; live → `WriteLive`; not found on a recheck → `ProvisionalDelete`; not found → `RecheckLater`.

Until Task 4 the backfiller still calls `plan_sighting`; adapt its two call sites to the new signature and keep its tombstone reads compiling (they become unused inputs it may ignore).

- [ ] **Step 1: Write the failing tests**

`rules/delete.rs`: replace the tombstone tests with one table test over all eight `(fetch, delete_seen, is_recheck)` combinations that matter, asserting the list above.

`engine/worker/unit/tests.rs`:

```rust
#[tokio::test]
async fn a_unit_reads_and_writes_no_tombstone() {
    // one live notification, one deleted-stub notification
    // after work_once: the datastore holds no key under the old tombstone prefix,
    // and `store.faults().calls()` grew only by the unit's notification and state calls
}

#[tokio::test]
async fn a_notification_for_a_confirmed_delete_is_fetched_and_skipped() {
    // row confirmed-deleted in the target; a notification arrives; Stripe answers live
    // expect: one fetch, outcome SkippedDeleted, the record acknowledged, the row unchanged
}

#[tokio::test]
async fn a_not_found_for_a_provisional_delete_is_rechecked_then_unchanged() {
    // row provisionally deleted; notification; Stripe answers not found twice
    // expect: Recheck, then MarkDeleted{confirmed:false} giving Unchanged, acknowledged
}
```

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test -p ductkit-core -j 4 --lib engine::worker`
Expected: does not compile.

- [ ] **Step 3: Implement**

Remove the tombstone read in `triage`, `child_tombstones`, `write_tombstones`, and the `Fate::Fetch` payload. Rewrite the module doc's order of effects (Global Constraints). Delete tests that only tested tombstone bookkeeping; rewrite the rest against row state.

- [ ] **Step 4: Run and commit**

Run: `cargo test -p ductkit-core -j 4`
Expected: all pass.

```bash
git commit -am "feat(core): the worker keeps no tombstones"
```

---

### Task 4: The backfiller without tombstones

**Files:**
- Modify: `crates/core/src/engine/backfill/{mod,listing,leftovers}.rs`
- Delete: `crates/core/src/state/tombstones.rs`; `keys::tombstone` in `crates/core/src/state/keys.rs`; `Tombstone` in `crates/core/src/rules/delete.rs`; the `mod` lines for them
- Tests: `engine/backfill/tests.rs`, `engine/backfill/tests/leftovers.rs`

**Interfaces:**
- Consumes: Task 3's `plan_sighting`; Task 2's `delete_op`, `LeftoverRow::deleted` (provisional).
- Produces: `Backfiller::finish_refused` without its `revived` parameter; no `read_tombstones`, `revoke` or `revived` in `backfill/mod.rs`.

Behaviour: D5 to D8. A list page writes `plan_sighting`'s ops for every item. `children_unseen` is set exactly as today (a projection error, a failed child list, a permanent retrieve error), including for a provisionally deleted leftover whose retrieve failed. A child type's page is: gate, scan, one `delete_op(key, started_at, false, …)` per row, write, observers, save.

- [ ] **Step 1: Write the failing tests** in `engine/backfill/tests/leftovers.rs`

```rust
#[tokio::test]
async fn a_provisionally_deleted_leftover_is_settled_by_its_retrieve() {
    // three provisionally deleted rows; Stripe: one live, one deleted stub, one not found
    // expect: restored (deleted_at None); confirmed (delete_confirmed true);
    //         restamped (fetched_at >= pass start, still provisional);
    //         nothing handed to the worker
}

#[tokio::test]
async fn a_confirmed_row_costs_a_pass_nothing() {
    // one confirmed-deleted row with an old generation
    // expect: no retrieve, no op for it, the pass completes
}

#[tokio::test]
async fn a_child_page_repeated_after_a_failed_save_marks_the_same_rows() {
    // fail the save once; expect the repeat to give Unchanged for every row,
    // deleted_at equal to the pass start both times, and no datastore write besides the save
}
```

Keep `a_soft_deleted_parent_whose_retrieve_failed_is_not_restamped` (or its current name) passing: it pins the `children_unseen` fix from stage 4.

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test -p ductkit-core -j 4 --lib engine::backfill`
Expected: FAIL (the first hands rows to the worker; the second restamps).

- [ ] **Step 3: Implement, then delete the tombstone state**

Rewrite the module docs of `leftovers.rs`, `listing.rs` and `backfill/mod.rs`: no ordering exception remains.

Run: `grep -rni "tombstone" crates/core crates/store-sqlite crates/stripe-client crates/sync`
Expected: no output.

- [ ] **Step 4: Run and commit**

Run: `cargo test -p ductkit-core -j 4`
Expected: all pass.

```bash
git commit -am "feat(core): passes keep no tombstones; the tombstone state is removed"
```

---

### Task 5: Removing deleted rows

**Files:**
- Modify: `crates/core/src/settings.rs`, `crates/core/src/ports/target.rs`, `crates/core/src/fakes/target.rs`, `crates/core/src/contract/target.rs`
- Create: `crates/core/src/engine/backfill/remove.rs`
- Modify: `crates/core/src/engine/backfill/mod.rs` (`step`, `Did`, `PassReport`)
- Tests: `settings.rs`, `contract/target.rs`, `crates/core/src/engine/backfill/tests/remove.rs`

**Interfaces:**
- Produces:

```rust
// settings.rs
pub struct Schedule { …, #[serde(with = "duration::option")] pub remove_deleted_rows_after: Option<Duration> } // default None
pub const REMOVE_DELETED_ROWS_MIN: Duration = Duration::from_secs(3600);
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsWarning { DeletedRowsStayVisible { after: Duration } }
impl Settings { pub fn warnings(&self) -> Vec<SettingsWarning>; }

// ports/target.rs
pub struct RemoveDeleted { pub deadline: Timestamp, pub table: TableRef, pub deleted_before: Timestamp, pub limit: u32 }
/// Removes up to `limit` rows whose `deleted_at` is before `deleted_before`, in one
/// atomic statement, and returns how many. Once the target's clock reaches `deadline`
/// it removes nothing and fails with `PortErrorKind::Unavailable`.
async fn remove_deleted(&self, batch: &RemoveDeleted) -> Result<u32, PortError>;

// engine/backfill
pub const REMOVE_DELETED_EVERY: Duration = Duration::from_secs(3600);
pub const REMOVE_DELETED_LIMIT: u32 = 1000;
Did::Removed            // new variant
PassReport::rows_removed: usize
```

`Display` for `SettingsWarning::DeletedRowsStayVisible`, exactly:

```text
schedule.remove_deleted_rows_after is set: a deleted row is removed only once it has been deleted for {after}. Until then it stays in the table, marked as deleted. Keep filtering on the deleted_at column in every query.
```

(`{after}` is formatted as the settings' own duration format writes it.)

- [ ] **Step 1: Write the failing tests**

`settings.rs`:

```rust
#[test]
fn removing_deleted_rows_is_off_by_default_and_warns_when_on() {
    let mut s = valid_settings();
    assert_eq!(s.schedule.remove_deleted_rows_after, None);
    assert!(s.warnings().is_empty());
    s.schedule.remove_deleted_rows_after = Some(Duration::from_secs(30 * 24 * 3600));
    assert!(s.validate().is_empty());
    let text = s.warnings()[0].to_string();
    assert!(text.contains("Keep filtering on the deleted_at column"), "{text}");
}

#[test]
fn a_removal_period_under_an_hour_is_out_of_range() {
    let mut s = valid_settings();
    s.schedule.remove_deleted_rows_after = Some(Duration::from_secs(3599));
    assert!(has_out_of_range(&s, "schedule.remove_deleted_rows_after"));
}
```

(Use the module's existing helpers for a valid settings value and for finding an `OutOfRange` problem.)

Contract block `remove_deleted`: three rows deleted at `ts(10)`, `ts(20)`, `ts(30)` (one confirmed, one provisional, one stub) and one live row; `deleted_before: ts(25)` removes exactly the first two and returns 2; a second call returns 0; `limit: 1` removes one; a call whose deadline has passed fails with `Unavailable` and removes nothing.

`engine/backfill/tests/remove.rs`:

```rust
#[tokio::test]
async fn nothing_is_removed_while_the_setting_is_off() { /* a row deleted a year ago stays; Did is never Removed */ }

#[tokio::test]
async fn expired_rows_are_removed_once_an_hour() {
    // setting: 30 days. Rows deleted 31 days and 29 days ago.
    // first idle step: Did::Removed, rows_removed == 1, the 29-day row stays.
    // steps within the next hour: no remove_deleted call. After an hour: one more call.
}

#[tokio::test]
async fn a_full_batch_is_followed_at_once_by_another() { /* REMOVE_DELETED_LIMIT + 1 expired rows: two consecutive steps remove them all */ }

#[tokio::test]
async fn a_halted_type_is_left_alone_and_a_permanent_error_is_a_type_error() { }
```

- [ ] **Step 2: Run them and see them fail**

Run: `cargo test -p ductkit-core -j 4 --lib remove`
Expected: does not compile.

- [ ] **Step 3: Implement**

`Backfiller::step` runs the removal before choosing a pass when the setting is on and the step is due (D10). Each `remove_deleted` call takes a fresh permit for its deadline and is bounded by `CALL_TIMEOUT`. The cut-off is `clock.now() − remove_deleted_rows_after`. The due time is kept in memory and starts due with each session.

- [ ] **Step 4: Run and commit**

Run: `cargo test -p ductkit-core -j 4`
Expected: all pass.

```bash
git commit -am "feat(core): optionally remove rows deleted longer ago than a set period"
```

---

### Task 6: End to end

**Files:**
- Create: `crates/stripe-client/tests/engine_deletes.rs`
- Modify: `crates/stripe-client/tests/common/mod.rs` (helpers only)

**Interfaces:**
- Consumes: the harness in `tests/common/mod.rs` (`Comparison::assert_converged`, the mock rig, the virtual clock).

- [ ] **Step 1: Write the tests**

```rust
#[tokio::test]
async fn a_deleted_customer_is_marked_confirmed_and_stays_deleted() {
    // sync a customer, delete it in the mock, let the engine catch up:
    // deleted_at set, delete_confirmed true; then run a sweep: unchanged, converged.
}

#[tokio::test]
async fn an_entity_deleted_before_its_first_write_gets_a_stub_that_blocks_a_stale_page() {
    // create and delete a customer before the engine fetches it; expect a stub
    // (mapped columns null, delete_confirmed true); then apply an upsert of that
    // customer with an older fetched_at straight to the target: SkippedDeleted.
}

#[tokio::test]
async fn a_subscription_item_removed_and_seen_again_is_restored() {
    // remove an item with no event, sweep: its row is provisionally deleted;
    // make the mock list it again, sweep: restored, converged.
}

#[tokio::test]
async fn deleted_rows_are_removed_after_the_period_and_not_before() {
    // remove_deleted_rows_after = 2 hours; delete a customer; advance 1 hour: row still
    // there and marked; advance 2 more hours: row gone; converged both times.
}
```

- [ ] **Step 2: Run them**

Run: `cargo test -p ductkit-stripe-client -j 4 --test engine_deletes`
Expected: all pass. A failure here is a defect in Tasks 1 to 5; fix it there, with a unit test that shows it.

- [ ] **Step 3: Run the earlier end-to-end suites on four seeds**

Run the sweep-convergence test of `engine_backfill.rs` on seeds 11, 3, 7 and 23, as stage 4 did.
Expected: 0 rows behind after the sweep on each.

- [ ] **Step 4: Commit**

```bash
git commit -am "test: deletes kept in the target row, end to end against the mock"
```

---

### Task 7: The spec and the docs

**Files:**
- Modify: `docs/superpowers/specs/2026-12-02-sync-engine-architecture-design.md`, `CLAUDE.md`

- [ ] **Step 1: Rewrite the sections that described the old design**

- Section 5, rule 4: the evidence of a delete is the row's mark; drop the tombstone bullets and the "to change in stage 4b" note.
- Section 7.3: the three ops as built, the stub, the scan's exclusion, `remove_deleted`, the null requirement.
- Section 7.4: tombstones leave the list of engine state.
- Section 8: the two delete columns in place of the delete mode; `remove_deleted_rows_after` with its warning, word for word from Task 5.
- Sections 9.1, 9.3, 9.4: the order of effects and the leftover handling as built; the removal step.
- Section 12: in the first group, replace the line on deletes with "Deletes mark the row; nothing else records them (stage 4b)". Mark the stage 4b group built; keep each item's confirmation state as it is. Note on stage 4 decisions 4, 5 and 23 that stage 4b replaced their tombstone parts.
- Section 13: stage 4b built.
- Section 15: delete every item this stage made moot (the stale revocable tombstone, the cost of soft-deleted rows per sweep, the child row whose removal finds no row, the tombstone read and test items). Add what this stage put off, from the task reviews.

- [ ] **Step 2: Update `CLAUDE.md`**

In the layout paragraph, `state` no longer lists tombstones.

- [ ] **Step 3: Check the naming rule**

Run: `grep -rniE "hard.?delete|purge" crates/core crates/store-sqlite crates/stripe-client crates/sync CLAUDE.md docs/target-mongodb-fit.md docs/superpowers/specs/2026-12-02-sync-engine-architecture-design.md`
Expected: no output.

Run: `grep -rni "tombstone" crates/core crates/store-sqlite crates/stripe-client crates/sync CLAUDE.md`
Expected: no output.

- [ ] **Step 4: Commit**

```bash
git commit -am "docs: the engine design after stage 4b"
```
