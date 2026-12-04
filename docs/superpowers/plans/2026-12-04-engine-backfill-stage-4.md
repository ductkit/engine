# Sync engine stage 4 (backfill, generations, sweeps): implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task by task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The engine fills and repairs its tables without waiting for an event: it backfills every type on first run, after a mapping change, after an event gap and on command, sweeps on a schedule, and removes rows that Stripe no longer has. After a quiesce and a sweep the target equals the mock's latest state.

**Architecture:**
- **One kind of pass.** A backfill and a sweep are the same pass over one listed type and the child types under it: page the type's list, write rows straight from the pages, then deal with the rows the pass did not touch (leftovers). Only the reason differs, and with it the observer events.
- **One more step function.** `Backfiller::step` does one unit (start a pass, one list page, one page of leftovers, or completion) and saves progress per unit. A new supervisor loop calls it, like the poller's and the worker's.
- **Generations follow the settings.** The coordinator compares each type's mapping with the one stored and bumps the type's generation when the change needs a refetch. Loops work only with generations computed for the settings version they read.
- **Out of scope:** the relay and real target drivers (stage 5), webhook ingest (stage 6), connected-account scopes and disconnected accounts (stage 9). Everything here runs for `Scope::Platform`, but state is keyed by scope.

**Tech Stack:** Rust 2024, tokio, serde_json, chrono, async-trait. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-02-sync-engine-architecture-design.md`.
- Rules 3, 4, 6, 8, 9 and 10 (section 5).
- Sections 7.3 (scan leftovers), 7.9, 7.10, 7.11, 8 (applying changes, generations), 9.2, 9.4 and 9.5.
- Section 15.2 lists what earlier stages left for this one. Every item there is in a task below, or is moved on in Task 11.

Core's existing pieces are binding: `ports/*`, `rules/*`, `state/{keys,tombstones,pipeline}.rs`, `mapping.rs` (`classify_change`), `registry.rs`, `settings.rs`, and `engine/{lease_keeper,poller,throttle,worker,supervisor,status,control}`. The fakes are in `fakes/`.

## Decisions made in this plan

Each is a recommendation to confirm when reviewing the plan. Task 11 records them in section 12 of the spec.

| # | Question | Decision |
|---|---|---|
| D1 | Backfill versus sweep | One pass. Its leftovers are the rows of a covered table with a generation below the current one, or with `fetched_at` before the pass started. |
| D2 | Backfiller and sweeper tasks | One task, `backfiller`, runs every pass, one at a time, types in `EntityType` order. Section 9.1 lists two tasks; they would only take turns. |
| D3 | Child types | A pass over a listed type covers the mapped child types under it. A child type has no pass of its own. |
| D4 | Leftovers of a listed type | Each is retrieved (Background lane). A live one is written like a page row, with its children. One that is not live is handed to the notification worker as a notification (`Source::Leftover`), which applies rule 4 with its recheck. A row with a confirmed tombstone is restamped without a retrieve. |
| D5 | Leftovers of a child type | Removed without a retrieve, with a revocable tombstone dated at the pass start. Their parent was listed or retrieved in this pass with its whole child list, so absence from it is the evidence. This departs from "each leftover is retrieved" for subscription items, which do have a retrieve endpoint. |
| D6 | Rule 9 between the worker and the backfiller | One mutex, the unit gate. The worker holds it from reading records to settling them; the backfiller holds it from reading tombstones to saving progress, not during its Stripe calls. |
| D7 | `fetched_at` under the throttle | It is the engine clock's reading when the throttle lets the request through, not when the caller asked (rule 3, section 15.2). |
| D8 | Generations and settings versions | Generations are published with the settings version they were computed for; a loop skips its step while the two differ. A type removed from the settings and added again gets a new generation. |
| D9 | What triggers a pass | Timestamps, not flags: a type needs a pass when its last completed pass started before the newest demand (gap, silence, command) or is older than the sweep interval. Gap reports and demands are never deleted. |
| D10 | Receiver silence | It backfills a scope only when no event poller is on for that scope, and at most once per threshold. With a poller on, the cursor already detects gaps. |
| D11 | Start of a pass | No pass starts before the scope has an event cursor for every poller that is on (section 9.4: polling runs before a backfill starts). |
| D12 | A list cursor Stripe refuses | A page request that carries a cursor and fails with `Invalid` (its object was deleted) restarts the listing once, keeping the pass's start time. A second refusal is a type error. |
| D13 | Event identity for a page | `{account}/{type}/{id}#p{pass start in µs}.{unit}#{tag}`. A repeated unit sends the same IDs. |
| D14 | Clearing a type error | It demands a backfill of the type's listed type when the type is a child type (the live path skipped it while halted), or when the error is older than `offline_backfill_after`. |
| D15 | `convergence_guaranteed` in status | True exactly when `schedule.sweep_interval` is set. |
| D16 | A row that cannot be written from a page | A projection error, or a child list that fails with `Invalid` (the parent was deleted meanwhile): the entity is handed to the worker as a notification, which defers and parks it like any other. The page goes on. |

## Global Constraints

- **Every cargo command uses `-j 4`.** Higher job counts crash rustc on this machine.
- `cargo fmt --all` and `cargo clippy --workspace --all-targets -j 4 -- -D warnings` are clean before each commit.
- **Which tests to run:** Tasks 1 to 9 do not touch `crates/stripe-mock`, so each runs `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Task 10 runs the full `cargo test --workspace -j 4`.
- `ductkit-core` must not depend on `ductkit-stripe-mock`, not even as a dev-dependency. Tests that need the mock live in `crates/stripe-client/tests/`.
- Engine code reads time only through `Clock`. Tests use `FakeClock`. No test sleeps on real time to wait for the engine; a real-time bound only fails a hung test.
- Every Stripe, datastore, notification, target and observer call is bounded with `engine::bounded` (design 7). Stripe calls are bounded by the `StripeApi` stack the caller is given.
- Observer events and error messages carry identifiers, types, times, counts and outcomes, never entity data or secret values (design 7.9).
- **Order of effects for every unit of a pass** (rule 6, design 7.9): target write, tombstone change, required observers, notifications handed to the worker, progress save. Everything before the save is safe to repeat.
- A unit takes a fresh permit from the lease just before each target call, for the token it started with (section 12, stage 3b decisions 20 and 21).
- Work on branch `feat/engine-backfill-4`, which exists (no worktrees). Commit messages end with the `Co-Authored-By` trailer of the model writing the commit.
- A review finding that is put off is written down in the task's report, with the stage that should pick it up. Task 11 moves every one of them into the spec.

## Review Focus

1. **A list cursor names an object that was deleted during the pass.** Stripe answers 4xx. The pass restarts its listing once and still completes; it does not halt the type (Task 6).
2. **A live entity the list left out,** such as one created just before the pass. Its row and its children's rows stay, with no delete in between (Task 7).
3. **The process dies between a page's target write and its progress save.** The next holder repeats the page from the saved cursor, the rows end the same, and the events carry the same IDs (Task 6).
4. **The worker deletes an entity while a page fetched earlier still shows it live.** The page does not write it back (Task 6).
5. **A covered child type is halted, or its mapping changes, in the middle of a pass.** Its rows are not treated as leftovers and nothing of it is removed (Task 7).

## File structure

| File | Responsibility |
|---|---|
| `crates/core/src/rules/pass.rs` (new) | Pure: whether a group of types needs a pass and why; when its next sweep is due. |
| `crates/core/src/state/generations.rs` (new) | `AppliedMapping`, the pure `reconcile`, and its typed store. |
| `crates/core/src/state/passes.rs` (new) | `PassRecord`, `PassDone`, `Demand`, `SilenceRecord` and their typed store. |
| `crates/core/src/engine/apply.rs` (new) | `Writer`: the skew check and the batched, permit-guarded apply, shared by the worker and the backfiller. |
| `crates/core/src/engine/backfill/mod.rs` (new) | `Backfiller::step`: choose, start, complete; the report. |
| `crates/core/src/engine/backfill/listing.rs` (new) | One list page: fetch, children, plan, write. |
| `crates/core/src/engine/backfill/leftovers.rs` (new) | One page of leftovers of a listed type or of a child type. |
| `crates/core/src/engine/backfill/silence.rs` (new) | The receiver-silence check. |
| `crates/core/src/engine/supervisor/{loops,session}.rs`, `session/commands.rs` | The backfill loop, the mappings step, the commands. |

---

### Task 1: Carried-over fixes

Section 15.2 items: keep the earliest gap, gap detection against the last poll, the far-future heartbeat.

**Files:**
- Modify: `crates/core/src/engine/poller.rs`
- Modify: `crates/store-sqlite/src/notify.rs`

**Interfaces — Produces:**

```rust
// engine/poller.rs — stored at keys::gap_report(scope). Never deleted.
pub struct GapReport {
    /// The latest detection.
    pub detected_at: Timestamp,
    /// The earliest last poll among the reports merged into this one.
    pub last_polled_at: Timestamp,
    /// Every stream that reported, each once, in report order.
    pub streams: Vec<EventStream>,
}
```

**Behaviour:**
- **Poller:** on a gap it reads the stored report in the same bounded call as before the write. With one stored, the new report keeps the smaller `last_polled_at`, takes `detected_at = now` and adds its stream to `streams`.
- **Poller doc comment** on the gap check: a cursor whose `created` is old while polls were recent loses nothing, because every poll since asked from that `created` and Stripe still held those events.
- **SQLite store:** `heartbeat` prunes rows older than `min(at, the store's clock) − heartbeat_retention`.

- [ ] **Step 1: Write the failing tests:**
  - `poller.rs`: `a_second_gap_keeps_the_earlier_last_poll`: the v1 poller reports a gap with `last_polled_at = t(0)`; a v2 poller on the same store reports one with `last_polled_at = t(500)` at `t(9_000_000)`. The stored report has `last_polled_at == t(0)`, `detected_at == t(9_000_000)` and `streams == [V1, V2]`.
  - `poller.rs`: `an_old_cursor_with_recent_polls_reports_no_gap`: a stored cursor with `created` 40 days old and `polled_at` 5 s old. `poll_once` returns `gap: false`, and its events request carries that `created` as `created_gte`.
  - `store-sqlite/src/notify.rs`: `a_far_future_heartbeat_does_not_prune_real_ones`: heartbeats at `now − 1 h` and `now`, then one at `now + 10 years`. `longest_silence(now − 2 h, now)` is still 1 h.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -p ductkit-store-sqlite -j 4 -- gap heartbeat`. Expected: the three new tests FAIL (the first does not compile until `streams` exists).
- [ ] **Step 3: Implement.** Update the poller tests and `supervisor/loops.rs` that read `GapReport::stream`.
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `fix(core): keep the earliest gap; fix(store-sqlite): clamp the heartbeat prune`.

---

### Task 2: `fetched_at` is read when the throttle lets the request through (D7)

**Files:**
- Modify: `crates/core/src/engine/throttle.rs`, `crates/core/src/engine/worker/fetch.rs`

**Interfaces — Produces:**

```rust
// engine/throttle.rs
/// Runs `call`. With its result, the engine clock's reading at which a throttle let the
/// call's last request through on this task; `None` if the call passed no throttle.
pub async fn stamped<T>(call: impl Future<Output = T>) -> (T, Option<Timestamp>);
```

**Behaviour:**
- A `tokio::task_local!` cell in `throttle.rs` holds the reading. `stamped` scopes it around `call`; the throttle's `retrieve` and `list` set it after the token is granted and before the inner call. Outside a `stamped` scope the throttle sets nothing.
- `fetch_entity` and the child list paging wrap each `retrieve` and `list` in `stamped`. `fetched_at` is the stamp, or the reading taken before the call when there is none (a `StripeApi` without a throttle, as in most tests).
- `fetch_children` becomes `pub(crate) async fn children_of(...)` with the same parameters, for Task 6.

- [ ] **Step 1: Write the failing tests** in `fetch.rs`:
  - `fetched_at_is_read_after_the_throttle_wait`: a `Throttle` at `api_rps = 1` over `FakeStripe`, clock at `t(100)`. Two `fetch_entity` calls are started one after the other and driven with `testutil::finish`. The second row's `fetched_at` is `t(101)`, not `t(100)`.
  - `a_paged_child_list_is_stamped_per_page_after_the_wait`: the same throttle; a subscription whose `items` is cut short (`has_more: true`) with 150 items. The second page's rows carry a `fetched_at` one second after the first page's.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 -- fetched_at paged_child`. Expected: FAIL (both rows carry the time before the wait).
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `fix(core): stamp a fetch when the throttle lets it through`.

---

### Task 3: Generations

**Files:**
- Create: `crates/core/src/state/generations.rs`
- Modify: `crates/core/src/state/mod.rs`, `engine/supervisor/session.rs`, `engine/supervisor/loops.rs`, `engine/supervisor.rs`, `engine/status.rs`

**Interfaces — Produces:**

```rust
// state/generations.rs — stored at keys::applied_mapping(kind) as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppliedMapping {
    pub mapping: Mapping,
    pub generation: Generation,
    /// The type is no longer in the settings.
    #[serde(default)]
    pub removed: bool,
}

/// What to store for a type given what is stored and the mapping in force. `None`: no change.
pub fn reconcile(stored: Option<&AppliedMapping>, current: Option<&Mapping>) -> Option<AppliedMapping>;

pub struct GenerationStore<'a> { pub store: &'a dyn Datastore }
impl GenerationStore<'_> {
    /// One datastore call for every `EntityType`.
    pub async fn load(&self) -> Result<BTreeMap<EntityType, AppliedMapping>, PortError>;
    /// One fenced write.
    pub async fn save(&self, token: FencingToken, changes: &[(EntityType, AppliedMapping)]) -> Result<(), PortError>;
}

// engine/supervisor.rs — what the coordinator hands the loops.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Generations {
    pub(crate) version: SettingsVersion,
    pub(crate) by_type: BTreeMap<EntityType, Generation>,
}
```

**`reconcile`:**

| Stored | Current | Result |
|---|---|---|
| none | a mapping | that mapping, `FIRST_GENERATION`, not removed |
| none, or removed | none | `None` |
| not removed | none | the stored record with `removed: true` |
| removed | a mapping | that mapping, generation + 1, not removed |
| not removed | a mapping | by `classify_change`: `None` → `None`; `ColumnsRemovedOnly` → the new mapping, same generation; `NewGeneration` → the new mapping, generation + 1 |

**Behaviour:**
- **A new start step, `apply_mappings`,** runs after `check_types` whenever the settings version differs from the one it last ran for. It loads the applied mappings and reconciles every `EntityType`. For a type with a `settings/{type}` or `target/{type}` error it passes the stored mapping as current, so nothing changes for that type. It saves the changes in one fenced write and publishes `Generations` for this version on a `watch` channel. A failure is a failed start step (`start_failed`).
- `by_type` holds every stored type that is not removed.
- `Runner` gets the `Generations` receiver. `work_loop` builds its `WorkContext` from it, and skips its step (waits `WORKER_IDLE`) while the published version is not the version of the settings it read.
- Status: `TypeStatus::generation` is the published generation, `FIRST_GENERATION` until one is published. `Live` gets `generations: BTreeMap<EntityType, Generation>`.

- [ ] **Step 1: Write the failing tests:**
  - `generations.rs`: one test per row of the table, named `reconcile_<case>`; for the last row, three tests using a mapping with a column added, a column removed and a renamed table.
  - `generations.rs`: `the_store_round_trips_and_reads_in_one_call`: save two types, load returns both; `MemoryDatastore`'s call count for `load` is 1.
  - `supervisor/tests.rs`:
    - `a_mapping_change_bumps_the_generation_once`: run to idle, swap in settings version 2 whose customer mapping has one more column, run to idle. A notified customer's row is written with `Generation(2)`; status shows generation 2 for customer and 1 for the other types. Version 3 with the same mappings keeps 2.
    - `removing_a_column_keeps_the_generation`.
    - `a_type_with_a_target_problem_keeps_its_generation`: version 2 changes the mapping of a type whose table is missing a column; its generation stays 1 and `target/{type}` is raised.
    - `the_worker_waits_for_the_generations_of_its_settings`: a datastore fault makes `apply_mappings` fail for version 2. While it fails, a pending notification stays pending and nothing is written; once the fault clears the row is written with the new generation.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 -- reconcile generation`. Expected: FAIL to compile, then FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): per-type generations from applied mappings`.

---

### Task 4: Pass rules and pass state

**Files:**
- Create: `crates/core/src/rules/pass.rs`, `crates/core/src/state/passes.rs`
- Modify: `crates/core/src/rules/mod.rs`, `state/mod.rs`, `state/keys.rs`, `ports/notify.rs`, `ports/observer.rs`

**Interfaces — Produces:**

```rust
// rules/pass.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassReason { Generation, Gap, Silence, Backfill, Sweep }
impl PassReason {
    /// `Sweep` sends sweep events; every other reason sends backfill events.
    pub fn is_sweep(self) -> bool;
}

/// The last completed pass that covered a type. Stored at keys::pass_done(scope, kind).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PassDone {
    pub generation: Generation, pub reason: PassReason,
    pub started_at: Timestamp, pub completed_at: Timestamp,
    pub rows: u64, pub leftovers: u64,
}

/// One covered type as the rule sees it.
pub struct Covered<'a> { pub kind: EntityType, pub generation: Generation, pub done: Option<&'a PassDone> }

/// The newest time each trigger asked for a pass of this group.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Demands {
    pub gap: Option<Timestamp>, pub silence: Option<Timestamp>,
    pub backfill: Option<Timestamp>, pub sweep: Option<Timestamp>,
    pub sweep_interval: Option<Duration>,
}

/// Why the group (the listed type first, then its covered children) needs a pass now.
pub fn pass_reason(now: Timestamp, group: &[Covered<'_>], demands: &Demands) -> Option<PassReason>;
/// When the group's next scheduled sweep is due; `None` with sweeps off or a type never done.
pub fn next_sweep_at(group: &[Covered<'_>], sweep_interval: Option<Duration>) -> Option<Timestamp>;

// state/passes.rs — stored at keys::pass(scope, kind), kind being the listed type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PassRecord {
    pub reason: PassReason,
    pub started_at: Timestamp,
    /// The covered types with the generation each was on at the start.
    pub covers: BTreeMap<EntityType, Generation>,
    pub phase: Phase,
    /// The number of the next unit; units saved so far.
    pub unit: u32,
    pub rows: u64,
    pub leftovers: u64,
    /// The listing was restarted after a refused cursor (D12).
    pub restarted: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Listing { cursor: Option<String> },
    Leftovers { kind: EntityType, after: Option<RowKey> },
}
/// Stored at keys::demand(scope). Written by the coordinator only.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Demand {
    pub backfill_all: Option<Timestamp>,
    pub backfill: BTreeMap<EntityType, Timestamp>,
    pub sweep: Option<Timestamp>,
}
/// Stored at keys::RECEIVER_SILENCE. Written by the backfiller only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SilenceRecord { pub watch_from: Timestamp, pub detected_at: Option<Timestamp> }

pub struct PassStore<'a> { pub store: &'a dyn Datastore }
impl PassStore<'_> {
    /// Everything `Backfiller::step` chooses from, in one datastore call: the pass and
    /// done records of every `EntityType` in `scope`, the gap report, the demand, the
    /// silence record, and whether each stream's event cursor exists.
    pub async fn load(&self, scope: &Scope) -> Result<PassState, PortError>;
}
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PassState {
    pub passes: BTreeMap<EntityType, PassRecord>,
    pub done: BTreeMap<EntityType, PassDone>,
    pub gap: Option<GapReport>,
    pub demand: Demand,
    pub silence: Option<SilenceRecord>,
    pub cursors: Vec<EventStream>,
}

// state/keys.rs
pub const RECEIVER_SILENCE: &str = "silence";
pub fn pass(scope: &Scope, kind: EntityType) -> StoreKey;      // "pass/{account|platform}/{type}"
pub fn pass_done(scope: &Scope, kind: EntityType) -> StoreKey; // "done/{account|platform}/{type}"
pub fn demand(scope: &Scope) -> StoreKey;                      // "demand/{account|platform}"

// ports/notify.rs: `Source` gains `Leftover` (a row a pass could not settle itself).

// ports/observer.rs
pub enum Work { Notification(Seq), Page { pass: Timestamp, unit: u32 } }
impl Event {
    // entity_event_id for Work::Page: "{account}/{type}/{id}#p{pass µs}.{unit}#{tag}"
    /// "{account}/{type}#p{pass µs}#{tag}": a pass's own events.
    pub fn pass_event_id(account: &AccountId, kind: EntityType, pass: Timestamp, tag: &str) -> String;
}
```

**`pass_reason`**, first match wins. `started` is the earliest `started_at` among the group's `done` entries:
1. A covered type has no `done`, or its `done.generation` differs from its generation: `Generation`.
2. `demands.gap` is after `started`: `Gap`.
3. `demands.silence` is after `started`: `Silence`.
4. `demands.backfill` is after `started`: `Backfill`.
5. `demands.sweep` is after `started`: `Sweep`.
6. `sweep_interval` is set and `started + sweep_interval <= now`: `Sweep`.

`next_sweep_at` is `started + sweep_interval`.

- [ ] **Step 1: Write the failing tests:**
  - `rules/pass.rs`: one test per numbered case, plus `a_demand_at_the_pass_start_asks_for_nothing` (a demand equal to `started` gives `None`), `the_earliest_covered_start_counts` (parent done at `t(100)`, child at `t(50)`, gap at `t(60)`: `Gap`), `generation_comes_before_every_demand`, and `no_sweep_with_the_interval_off`.
  - `state/passes.rs`: `records_round_trip` (each record through serde, `Phase` as `{"listing": {"cursor": null}}`), and `load_reads_everything_in_one_call` against `MemoryDatastore` with one of each record stored.
  - `state/keys.rs`: extend `the_other_keys_follow_the_layout` with `pass/platform/customer`, `done/acct_1/invoice` and `demand/platform`.
  - `ports/observer.rs`: `page_event_ids_follow_the_unit`: `Work::Page { pass: t(7), unit: 3 }` and tag `written` give `acct_test/customer/cus_1#p7000000.3#written`; `pass_event_id` gives `acct_test/customer#p7000000#started`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 -- pass keys page_event`. Expected: FAIL to compile, then FAIL.
- [ ] **Step 3: Implement.** `Event::entity_event_id` matches on both `Work` variants. Fix the exhaustive matches on `Source` in `crates/store-sqlite` and the fakes.
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): pass rules, pass state and page event identity`.

---

### Task 5: A shared apply path and the unit gate (D6)

No behaviour of the worker changes except the gate. Its existing tests must pass unchanged.

**Files:**
- Create: `crates/core/src/engine/apply.rs`
- Modify: `crates/core/src/engine/mod.rs`, `engine/worker/unit.rs`, `engine/worker/plan.rs`, `engine/supervisor.rs`, `engine/supervisor/loops.rs`

**Interfaces — Produces:**

```rust
// engine/apply.rs — moved here from worker/unit.rs: APPLY_BATCH, SKEW_CHECK_EVERY.
pub struct Writer { /* target, clock, lease, last skew check, lapsed flag */ }
pub struct Applied {
    /// One slot per op, in the order given; `None` for an op whose batch failed.
    pub outcomes: Vec<Option<RowOutcome>>,
    /// Indexes of the ops whose batch the target refused with a permanent error.
    pub refused: Vec<(usize, PortError)>,
    pub last_apply: Option<Duration>,
}
impl Writer {
    pub fn new(target: Arc<dyn Target>, clock: Arc<dyn Clock>, lease: Option<watch::Receiver<LeaseStatus>>) -> Self;
    /// The permit for `started`'s token now (stage 3b decision 20).
    pub fn permit(&self, started: Permit) -> Result<Permit, PortError>;
    pub fn take_lease_lapsed(&mut self) -> bool;
    /// Rule 8, at most every `SKEW_CHECK_EVERY`. `Some(skew)` when it measured.
    pub async fn check_skew(&mut self, now: Timestamp, settings: &Settings) -> Result<Option<TimeDelta>, PortError>;
    /// Groups the ops by table in order of first appearance and applies them in batches
    /// of `APPLY_BATCH`, each under a fresh permit's deadline.
    pub async fn apply(&self, ops: &[&RowOp], started: Permit) -> Result<Applied, PortError>;
}

// engine/worker/unit.rs
pub struct WorkerDeps { /* as before, plus: */ pub units: Option<Arc<tokio::sync::Mutex<()>>> }

// engine/worker/plan.rs
/// The row ops for a live sighting no notification asked for (a list page row, or a
/// leftover retrieved live): rule 4 with no delete event and no recheck. `Write` with
/// `TombstoneChange::Keep` or `Revoke`, or `Skip`.
pub fn plan_sighting(
    row: &FetchedRow, children: &[FetchedRow], tombstone: Option<Tombstone>,
    child_tombstones: &HashMap<EntityKey, Tombstone>, settings: &Settings,
    generations: &BTreeMap<EntityType, Generation>,
) -> Result<Step, ProjectError>;
/// The op that removes `key`'s row under its table's delete mode (now `pub(crate)`).
pub(crate) fn delete_op(key: &EntityKey, fetched_at: Timestamp, settings: &Settings, generation: Generation) -> RowOp;
```

**Behaviour:**
- `Writer::apply` keeps the worker's rules: an outcome of `PastDeadline` is `Unavailable` ("a target write reached the lease deadline"); a wrong outcome count is `Other`; a transient or `Fenced` error is returned; a permanent error is recorded in `refused` for every op of that batch and the remaining batches still run.
- The worker's `check_skew`, `permit`, `apply` and lapsed flag become calls on a `Writer` it owns.
- **The gate:** with `units` set, `work_once` locks it once `read` has returned at least one record and holds it until the unit returns. The long-poll in `read` runs without it.
- `Context` gets `units: Arc<tokio::sync::Mutex<()>>`, passed to the worker.
- `plan` uses `plan_sighting` for its live branch.

- [ ] **Step 1: Write the failing tests:**
  - `apply.rs`:
    - `ops_are_batched_per_table_under_a_fresh_permit`: 250 upserts into two tables in mixed order; `MemoryTarget` sees batches of at most 100, each of one table, and `outcomes` is in the order given.
    - `a_permanent_refusal_marks_its_batch_and_the_rest_still_runs`: a batch naming a missing table is refused; its ops are in `refused` with `None` outcomes, the other table's ops have outcomes.
    - `a_write_past_the_deadline_is_unavailable`, `a_lapsed_lease_gives_no_permit` (the lease watch moves to another token: `permit` is `Unavailable` and `take_lease_lapsed` is true once).
  - `worker/unit/tests.rs`: `a_unit_waits_for_the_gate`: the test holds `units`; a unit with one due record is started. While the gate is held `FakeStripe::requests()` shows no retrieve and the target has no row; after it is released the row is written.
  - `worker/plan.rs`: `a_sighting_with_a_confirmed_tombstone_is_skipped`, `a_sighting_newer_than_a_revocable_tombstone_revives`, `a_sighting_no_newer_than_a_revocable_tombstone_is_skipped`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 -- apply gate sighting`. Expected: FAIL to compile, then FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS, including every existing worker test. fmt, clippy.
- [ ] **Step 5: Commit** `refactor(core): a shared apply path; feat(core): the unit gate`.

---

### Task 6: The backfiller: choosing a pass, list pages, completion

**Files:**
- Create: `crates/core/src/engine/backfill/mod.rs`, `engine/backfill/listing.rs`
- Modify: `crates/core/src/engine/mod.rs`, `crates/core/src/fakes/stripe.rs`

**Interfaces:**
- Consumes: `PassStore`, `PassRecord`, `Phase`, `PassDone`, `pass_reason`, `next_sweep_at`, `Demands` (Task 4); `Writer`, `plan_sighting` (Task 5); `children_of`, `stamped` (Task 2).
- Produces:

```rust
// engine/backfill/mod.rs
/// Items per list page.
pub const LIST_PAGE_LIMIT: u32 = 100;
/// How long a step with nothing to do waits before it looks again.
pub const PASS_IDLE: Duration = Duration::from_secs(10);

pub struct BackfillDeps {
    /// Throttled on the Background lane and bounded.
    pub stripe: Arc<dyn StripeApi>,
    pub sink: Arc<dyn NotificationSink>,
    pub source: Arc<dyn NotificationSource>,
    pub store: Arc<dyn Datastore>,
    pub target: Arc<dyn Target>,
    pub observers: Observers,
    pub clock: Arc<dyn Clock>,
    pub platform: AccountId,
    pub lease: Option<watch::Receiver<LeaseStatus>>,
    pub units: Arc<tokio::sync::Mutex<()>>,
}
/// What one step works with; it never changes during the step.
pub struct PassContext<'a> {
    pub settings: &'a Settings,
    /// Halted types and types whose mapping has a problem.
    pub halted: &'a BTreeSet<EntityType>,
    pub generations: &'a BTreeMap<EntityType, Generation>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Did { Idle, Started, Listed, Leftovers, Completed }
#[derive(Debug, Clone, PartialEq)]
pub struct PassReport {
    pub did: Did,
    /// The listed type of the pass the step worked on.
    pub kind: Option<EntityType>,
    pub rows_written: usize,
    /// Entities handed to the worker as notifications.
    pub handed_over: usize,
    pub type_errors: Vec<(EntityType, PortError)>,
    /// With `Did::Idle`: when to look again at the latest.
    pub idle_until: Option<Timestamp>,
    pub last_apply: Option<Duration>,
    pub skew: Option<TimeDelta>,
}
pub struct Backfiller { /* deps, a Writer, the pass state last loaded */ }
impl Backfiller {
    pub fn new(deps: BackfillDeps) -> Self;
    /// One unit. `None` permit: does nothing and returns `Ok(None)`.
    pub async fn step(&mut self, permit: Option<Permit>, ctx: &PassContext<'_>) -> Result<Option<PassReport>, PortError>;
    pub fn take_lease_lapsed(&mut self) -> bool;
    /// The pass and done records as last loaded or written, for status.
    pub fn state(&self) -> &PassState;
}

// fakes/stripe.rs
impl FakeStripe {
    /// Lists leave this object out from now on; a retrieve still finds it.
    pub fn hide_from_lists(&self, id: &str);
}
```

**Groups.** A group is a mapped type with `List::TopLevel` that is not in `ctx.halted`, with its mapped children (`registry::children`) that are not in `ctx.halted`.

**Choosing (`Did::Idle` or `Did::Started`).** With no pass in hand, the step loads `PassState` and takes the first group, in `EntityType` order, for which one of these holds:
1. It has a stored `PassRecord`. If the record's `covers` generations all equal the current ones, the pass is resumed and the step goes straight on to a unit of it. Otherwise the record is replaced by a new one with reason `Generation`.
2. `pass_reason` gives a reason, with `Demands` built from the gap report's `detected_at`, the silence record's `detected_at` (Task 8 says when it counts), `max(demand.backfill_all, demand.backfill[kind])`, `demand.sweep` and `settings.schedule.sweep_interval`.

A new pass is not started while a poller that is on (`stripe.sources.poll_v1`, `poll_v2`) has no cursor in `PassState::cursors` (D11). Starting writes the `PassRecord` (`started_at = now`, `covers` from the group, `Phase::Listing { cursor: None }`, `unit: 0`) after the required observers accepted `BackfillStarted { kind, account, generation }` or `SweepStarted { kind, account }`, with ID `pass_event_id(.., "started")`. With nothing to start the step is `Idle` and `idle_until` is the earliest `next_sweep_at` of the groups, at most `now + PASS_IDLE`.

A stored record whose listed type is no longer mapped is deleted. One whose listed type is halted is left stored and not chosen.

**One list page (`Did::Listed`).**
1. Drop from `covers` every child type that is now halted or unmapped (saved with the unit's progress).
2. List one page of the listed type (`limit: LIST_PAGE_LIMIT`, the mapping's `api_version`), in `stamped`. For each item, `children_of` for every covered child type. Stripe calls run without the gate.
3. Lock the gate. Read the tombstones of every row and child in one call. Plan each item with `plan_sighting`.
4. `Writer::check_skew`, then `Writer::apply`.
5. Revoke the tombstones of revived rows and children, in one fenced write.
6. Deliver to the observers: `EntityWritten` per applied op (`Work::Page { pass: started_at, unit }`, tag `written`), then `BackfillProgressed { kind, account, rows }` with the pass's running total (ID `pass_event_id(.., "progress{unit}")`); a sweep sends no progress event.
7. Publish the notifications of step D16, if any (`Source::Leftover`, `observed_at = now`, `delete_seen: false`).
8. Save the record: the page's `next_cursor`, `unit + 1`, `rows` plus the ops applied. With no `next_cursor` the phase becomes `Leftovers { kind: <listed type>, after: None }`.

**Errors of a page.**

| What fails | What happens |
|---|---|
| The list call: transient, `Unauthorized` or `Fenced` | The step returns the error. |
| The list call: `Invalid`, the request carried a cursor, `restarted` is false | D12: the record is saved with `cursor: None`, `restarted: true`, same `started_at`, `unit + 1`. The step is `Listed` with no rows. |
| The list call: any other permanent error | A type error for the listed type; nothing is saved. |
| A child list: `Invalid` | D16 for that parent; it is left out of the write. |
| A child list: any other error | As for the list call, with the child type for a type error. |
| A next cursor equal to the one sent | `Unavailable` ("the {type} list did not advance"). |
| `plan_sighting`: a projection error | D16 for that item. |
| `Writer::apply`: `refused` ops | A type error per refused op's type; nothing is saved, so the page is repeated. |
| The lease gives the token no permit | `Unavailable`, and `take_lease_lapsed` is true. |

**Completion (`Did::Completed`).** When the leftovers phase has no table left, the step delivers `BackfillCompleted { kind, account, rows }` or `SweepCompleted { kind, account, rows, leftovers }` (ID `pass_event_id(.., "completed")`), then in one fenced write puts a `PassDone` for every type still in `covers` and deletes the pass record. Until Task 7 builds the leftovers units, a pass that reaches `Phase::Leftovers` completes at its next step.

- [ ] **Step 1: Write the failing tests** in `backfill/mod.rs` (a `World` helper with `FakeClock` at `t(1000)`, `FakeStripe`, `MemoryTarget`, `MemoryDatastore`, `MemoryNotifications`, a required `RecordingObserver`, a stored v1 cursor, and `run(n)` that calls `step` until `Did::Idle`):
  - `a_first_pass_writes_every_listed_row`: 250 customers. Run to `Idle`: the steps begin with `Started` and three `Listed` and end with `Completed` (Task 7 adds `Leftovers` units in between, so do not assert the whole sequence). Every customer has a row with `Generation(1)` and the `fetched_at` of its page's request (the clock is advanced 1 s between steps, so the three pages differ). `done/platform/customer` holds `rows: 250`, reason `Generation`, and no pass record is left.
  - `nothing_starts_before_the_event_cursor_exists`: without the stored cursor the step is `Idle` and no list request is made; with `poll_v1` off it starts.
  - `children_come_from_the_embedded_list_or_their_own_pages`: two subscriptions, one with three embedded items, one with `has_more: true` and 150 items. All 153 item rows exist, and `done` records exist for both types.
  - `a_repeated_page_sends_the_same_event_ids` (Review Focus 3): a datastore fault fails the first page's progress save. The step errors; the next one lists from the same cursor; the observer's event IDs for the page are the same set both times; the rows are unchanged; `rows` in the record counts the page once.
  - `a_page_does_not_write_back_a_deleted_entity` (Review Focus 4): three listed customers with tombstones `Confirmed { at: t(0) }`, `Revocable { at: t(5000) }` (after the page) and `Revocable { at: t(10) }`. The first two get no row; the third is written and its tombstone is gone.
  - `a_page_waits_for_the_gate`: the test holds `units`; the step makes its list request and writes nothing until the gate is released.
  - `a_refused_cursor_restarts_the_listing_once` (Review Focus 1): a `StripeApi` wrapper answers `Invalid` to the first request that carries a cursor. The pass completes with every row written, `started_at` unchanged; a wrapper that always refuses a cursor gives a type error for the listed type on the second refusal.
  - `an_item_that_cannot_be_projected_is_handed_to_the_worker`: one item has a string where a `BigInt` column is mapped. It has no row, one pending notification, `handed_over == 1`; the other items are written.
  - `a_generation_change_restarts_the_pass`: after one page, `ctx.generations` gives the listed type `Generation(2)`. The next step replaces the record (`started_at` is now, `unit: 0`) and the completed rows carry generation 2.
  - `a_halted_listed_type_is_set_aside`: customer and product both need a pass; customer is halted after its first page. Product's pass runs to completion; customer's record is still stored; with the halt lifted customer resumes from its saved cursor.
  - `a_list_that_is_not_permitted_is_a_type_error`: `type_errors` holds the listed type with `NotPermitted`; nothing is saved.
  - `a_gap_report_newer_than_the_last_pass_starts_a_backfill`: with `done` at `t(500)` and a gap report detected at `t(900)`, the pass starts with reason `Gap` and sends `BackfillStarted`; after it completes the step is `Idle` although the report is still stored.
  - `a_sweep_is_due_one_interval_after_the_last_pass_started`: `sweep_interval` 1 h; at 59 min the step is `Idle` with `idle_until` at most `PASS_IDLE` away; at 60 min a pass starts with reason `Sweep` and sends `SweepStarted` and, at the end, `SweepCompleted` with its row count.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 -- backfill`. Expected: FAIL to compile, then FAIL.
- [ ] **Step 3: Implement** `mod.rs` (choose, start, complete, report) and `listing.rs` (the page).
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): the backfiller pages a type's list into the target`.

---

### Task 7: Leftovers

**Files:**
- Create: `crates/core/src/engine/backfill/leftovers.rs`
- Modify: `crates/core/src/engine/backfill/mod.rs`

**Interfaces:**
- Consumes: Task 6's `Backfiller`, `PassRecord`; `fetch_entity`; `plan_sighting`, `delete_op` (Task 5); `Target::scan_leftovers`.
- Produces: `pub const LEFTOVER_PAGE: u32 = 100;` and the `Did::Leftovers` unit. No new public types.

**The phase.** `Phase::Leftovers { kind, after }` walks the tables in this order: the listed type, then each child type still in `covers`, in `EntityType` order. Each unit scans one page with `LeftoverScan { table, below_generation: Some(<the type's generation>), fetched_before: Some(started_at), after, limit: LEFTOVER_PAGE }`. A page with no `next` moves the phase to the next table; after the last table the next step completes the pass (Task 6). A child type dropped from `covers` is skipped.

**A page of the listed type (D4).**
1. Scan, then read the rows' tombstones in one call.
2. A row with a `Confirmed` tombstone is not retrieved; it gets `RowOp::Restamp { fetched_at: started_at, generation }`.
3. Every other row is fetched with `fetch_entity` on the Background lane, at most `limits.worker_concurrency` at once, skipping child types not in `covers`.
4. Lock the gate. Read the tombstones again, with the children's, in one call.
5. A live fetch is planned with `plan_sighting` and written with its children.
6. A fetch that is not live (`DeletedStub`, `NotFound`), or that failed with a permanent error other than `Unauthorized` and `NotPermitted`, is handed to the worker: one notification, `Source::Leftover`, `delete_seen: false`. If the row is soft-deleted (`LeftoverRow::deleted`) it is also restamped, so it stops being a leftover.
7. Apply, tombstone revokes, observers (`EntityWritten` per applied op, `Work::Page`), notifications, then save the record with `after` set to the page's last key, `unit + 1`, and `leftovers` plus the rows scanned.

A transient fetch error, `Unauthorized` or `Fenced` fails the step. `NotPermitted` is a type error for the listed type.

**A page of a child type (D5).** Lock the gate first, then scan, so the worker cannot write between the scan and the removal. Read the tombstones. A row with a `Confirmed` tombstone is restamped. Every other row is removed with `delete_op` (`fetched_at: started_at`), and gets `Tombstone::Revocable { at: started_at }` after the write. Observers and the save are as above.

- [ ] **Step 1: Write the failing tests** in `backfill/leftovers.rs`, on Task 6's `World`. Each starts from a completed first pass, changes the world, advances the clock past the sweep interval and runs the sweep.
  - `a_live_entity_the_list_left_out_keeps_its_row_and_children` (Review Focus 2): an invoice with two line items is hidden with `hide_from_lists`. After the sweep the three rows exist with a `fetched_at` after the sweep's start, no notification is pending, the target saw no delete op, and `done.leftovers == 1`.
  - `a_leftover_that_is_gone_is_handed_to_the_worker`: a customer is deleted in `FakeStripe` without a stub. After the sweep its row is still there and one notification is pending. A `Worker` on the same world then rechecks it, and after `delete_recheck_after` removes the row and stores a revocable tombstone.
  - `a_leftover_with_a_confirmed_tombstone_is_restamped_unfetched`: a soft-delete table, a soft-deleted row and a confirmed tombstone. After the sweep the row's generation and `fetched_at` are the sweep's, `deleted_at` is unchanged and no retrieve was made for it.
  - `a_soft_deleted_leftover_that_is_still_gone_is_restamped`: the same with a revocable tombstone and `NotFound`. One retrieve, the row is restamped, and a second sweep does not scan it as a leftover.
  - `a_soft_deleted_leftover_that_is_live_again_is_revived`: a revocable tombstone older than the retrieve, and the object is back. The row is live (`deleted_at` empty) and the tombstone is gone.
  - `child_rows_whose_child_or_parent_is_gone_are_removed`: one line item removed from its invoice, and one invoice deleted with its two line items. After the sweep the three line item rows are gone, each has `Tombstone::Revocable { at: <the sweep's start> }`, and the removed line item's siblings are untouched.
  - `a_child_type_halted_during_the_pass_keeps_its_rows` (Review Focus 5): the line item type is added to `ctx.halted` after the first list page. No line item row is removed, the line item type gets no new `done` record, and the invoice type does.
  - `a_child_mapping_change_during_the_pass_removes_nothing`: `ctx.generations` moves the line item type to `Generation(2)` during the listing. The pass restarts (Task 6); no line item row is removed by the abandoned pass.
  - `a_row_the_worker_wrote_during_the_pass_is_not_a_leftover`: a hidden customer whose row is written by a `Worker` unit between two steps of the sweep. It is not retrieved by the backfiller.
  - `a_leftover_scan_resumes_after_its_saved_key`: 250 hidden customers; a datastore fault fails the save of the second leftover unit. The repeat scans from the first unit's last key, and `done.leftovers == 250`.
  - `a_leftover_that_cannot_be_fetched_is_handed_to_the_worker`: `FakeStripe::script_retrieve` cannot give an error, so a `StripeApi` wrapper answers `Invalid` for one ID. That entity has a pending notification and the pass completes.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 -- leftover child_rows child_type child_mapping`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): a pass settles the rows it did not touch`.

---

### Task 8: Receiver silence (D10)

**Files:**
- Create: `crates/core/src/engine/backfill/silence.rs`
- Modify: `crates/core/src/engine/backfill/mod.rs`

**Interfaces — Produces:**

```rust
// engine/backfill/silence.rs
/// How often the heartbeat history is read.
pub const SILENCE_CHECK_EVERY: Duration = Duration::from_secs(60);
/// The record to store after a check at `now`, given the stored one and the longest
/// silence in `since(..)..=now`. `None`: no change.
pub fn after_check(stored: Option<&SilenceRecord>, now: Timestamp, longest: Duration, threshold: Duration) -> Option<SilenceRecord>;
/// Where the check's window starts: the later of the last detection (or `watch_from`)
/// and `now − 2 × threshold`.
pub fn since(stored: &SilenceRecord, now: Timestamp, threshold: Duration) -> Timestamp;
```

**Behaviour:**
- Silence counts when `stripe.sources.webhooks` is on and both pollers are off. Otherwise the step neither checks nor passes a silence demand to `pass_reason`.
- When it counts, the choosing step checks at most every `SILENCE_CHECK_EVERY` (kept in memory). With no stored record it writes `{ watch_from: now, detected_at: None }` and checks nothing yet. Otherwise it reads `longest_silence(since(..), now)` and, when that exceeds `thresholds.receiver_silence_backfill_after`, stores `detected_at = now`. The read and the write are bounded and fenced like every other.

- [ ] **Step 1: Write the failing tests:**
  - `silence.rs`: `a_silence_past_the_threshold_is_detected`, `a_shorter_silence_changes_nothing`, `the_window_starts_at_the_last_detection` (detected at `t(100)`, threshold 60 h, `now` 10 h later: `since` is `t(100)`), `the_window_is_at_most_two_thresholds_long`.
  - `backfill/mod.rs`:
    - `a_silent_receiver_backfills_when_nothing_polls`: webhooks on, pollers off, threshold 1 h, heartbeats every minute for 2 h and then none. 61 minutes after the last heartbeat a pass starts for every listed type with reason `Silence`. Once they complete, the still-silent receiver starts no further pass until another hour has passed.
    - `silence_is_ignored_while_a_poller_is_on`: the same with `poll_v1` on: no pass, and `longest_silence` is never called.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 -- silen`. Expected: FAIL to compile, then FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): a silent webhook receiver backfills unpolled scopes`.

---

### Task 9: The supervisor runs the backfiller; commands and status

**Files:**
- Modify: `crates/core/src/engine/supervisor.rs`, `supervisor/loops.rs`, `supervisor/session.rs`, `supervisor/session/commands.rs`, `engine/control.rs`, `engine/health.rs`, `engine/status.rs`, `supervisor/tests.rs`, `supervisor/tests/{commands,snapshots}.rs`

**Interfaces:**
- Consumes: `Backfiller`, `BackfillDeps`, `PassContext`, `PassReport`, `Did` (Task 6); `Generations` (Task 3); `Demand`, `PassDone`, `PassReason` (Task 4).
- Produces:

```rust
// engine/health.rs: TaskName gains `Backfiller` ("backfiller").

// engine/status.rs
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TypeStatus {
    pub generation: Generation,
    pub halted: bool,
    /// The pass under way or set aside; on its listed type only.
    pub pass: Option<PassStatus>,
    /// The last completed pass that covered this type.
    pub last_pass: Option<PassDone>,
    /// `None` with sweeps off or before a first pass completed.
    pub next_sweep_at: Option<Timestamp>,
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PassStatus {
    pub reason: PassReason, pub started_at: Timestamp,
    /// "listing" or "leftovers".
    pub phase: &'static str,
    pub rows: u64, pub leftovers: u64,
}
```

**Behaviour:**
- **Stripe stacks:** `Engine::new` bounds the given `StripeApi` once and puts it under the throttle twice, on `Lane::Live` (as today) and `Lane::Background` (`Context::stripe_background`).
- **`backfill_loop`** in `loops.rs`, started with the other loops under `TaskName::Backfiller`. Per step: settings through the gate, the permit, the halted set (with `type_problems`, as the worker does), and the published `Generations`; while their version is not the settings' version it waits `WORKER_IDLE`. Then `Backfiller::step`:
  - `Ok`: health ok; each type error is raised as `backfill/{type}/{kind}` with `ErrorScope::Type`; `Live` takes the report (target stats as for a work report) and the backfiller's `state()`. The next step follows at once, except after `Did::Idle`, which waits until `idle_until`.
  - `Err` with `take_lease_lapsed`: `LoopExit::Lost`. Any other error: `runner.failed`, as for the worker.
- **Commands:** `control_loop` forwards `Backfill` and `SweepNow` to the coordinator; `NOT_BUILT` is removed. The coordinator reads the `Demand`, sets `backfill_all` (`Backfill { kind: None }`), `backfill[<listed type>]` (`Backfill { kind: Some(k) }`, a child type naming its parent) or `sweep` (`SweepNow`) to now, saves it in a fenced write and then answers. A kind that is not mapped is refused with `"{kind} is not mapped"`. Like every state-changing command they are refused with `STANDBY` and `NOT_READY`.
- **D14:** when a `Type` error record is cleared, by a command or by `check_types`, and its type is a child type or `now − first_seen > thresholds.offline_backfill_after`, the coordinator sets `backfill[<listed type>]` to now in the `Demand`, saved before the pipeline state.
- **Status:** `TypeStatus` is filled from `Live` (the generations, and the pass and done records the backfill loop last published). `next_sweep_at` is `last_pass.started_at + sweep_interval`. `convergence_guaranteed` is `settings.schedule.sweep_interval.is_some()` (D15).

- [ ] **Step 1: Write the failing tests** in `supervisor/tests.rs` and `tests/commands.rs`:
  - `the_engine_backfills_every_type_on_first_run`: three customers exist in `FakeStripe` and no event names them. Run to idle: all three have rows, status shows `last_pass` with reason `generation` for customer, `pass: None`, and a `next_sweep_at` one `sweep_interval` after the pass started.
  - `the_backfiller_draws_from_the_background_lane`: a counting `StripeApi` under the engine; `ThrottleStats` shows the list requests on the background bucket.
  - `a_backfill_command_starts_a_pass_for_that_type`: after the first passes, `Backfill { kind: Some(InvoiceLineItem) }` is answered `Ok`, and an invoice pass with reason `backfill` runs; no other type is listed again.
  - `a_backfill_command_for_an_unmapped_type_is_refused`, `backfill_and_sweep_commands_are_refused_on_standby`.
  - `sweep_now_sweeps_every_type`: `SweepNow` is answered `Ok`; every listed type gets a new `last_pass` with reason `sweep`, and the observer saw `SweepStarted` and `SweepCompleted` for each.
  - `a_type_error_from_the_backfiller_halts_only_that_type`: the customer list is `NotPermitted`. `backfill/customer/not_permitted` is raised, customer is halted, product's pass completes.
  - `clearing_a_child_types_error_backfills_its_parent`: a line item type error is raised and cleared at once; an invoice pass with reason `backfill` follows. `clearing_a_fresh_error_of_a_listed_type_backfills_nothing`; `clearing_an_old_error_of_a_listed_type_backfills_it` (the record's `first_seen` is older than `offline_backfill_after`).
  - `a_paused_pipeline_runs_no_pass`: paused before the first pass; no list request is made until `Resume`.
  - `status_says_whether_convergence_is_guaranteed`: true with the default settings, false with `sweep_interval: None`.
  - `a_lapsed_lease_ends_the_backfillers_session_as_lost`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 -- supervisor`. Expected: the new tests FAIL.
- [ ] **Step 3: Implement.** Existing supervisor tests that count Stripe requests, list task names or snapshot the status now also see the backfiller: update their expectations, and where a test is about the live path alone give it settings with `sweep_interval: None` and stored `done` records so that no pass runs.
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): the supervisor runs passes; backfill and sweep commands; pass status`.

---

### Task 10: End to end against the mock

**Files:**
- Create: `crates/stripe-client/tests/engine_backfill.rs`
- Modify: `crates/stripe-client/tests/common/mod.rs`, `crates/stripe-client/tests/engine_live.rs`

**Interfaces — Produces** (test code):

```rust
// common/mod.rs
impl Comparison {
    /// `assert_holds`, and nothing is silently behind, no child row is kept after its
    /// child was removed or its parent deleted.
    pub fn assert_converged(&self);
}
/// The start of the truth log: `Truth::compare(target, BEGINNING)` expects every object.
pub const BEGINNING: Timestamp = Timestamp::MIN_UTC;
```

**Behaviour:**
- `engine_backfill.rs` builds its nodes like `engine_live.rs`'s `Harness` (lease keeper, v1 poller, worker, SQLite store, `HttpStripe` under the throttle, `MemoryTarget`, the mock's faults on), plus a `Backfiller` on the Background lane and the shared gate. Move what both files need into `common/mod.rs` instead of copying it.
- The two tests in `engine_live.rs` that run a whole `Engine` now backfill at start: they compare from `BEGINNING`.

- [ ] **Step 1: Write the failing tests** in `engine_backfill.rs`:
  - `objects_from_before_the_first_start_are_backfilled`: the mock generates for 30 simulated minutes before the node starts. After the first passes and a quiesce, `compare(target, BEGINNING).assert_holds()`, and `expected_live` equals the truth's live objects of the seven types.
  - `after_a_sweep_the_target_equals_the_latest_truth`: the faulty scenario (errors, storms, stale reads), two simulated hours, quiesce, then advance past `sweep_interval` and run until every pass has completed and the notifications have drained. `assert_converged()`. The run must have contained what sweeps exist for: assert that before the sweep the comparison counted at least one row silently behind or one kept child row.
  - `a_mapping_change_rewrites_every_row`: after convergence the customer mapping gains a column. After the new passes every live customer row carries `Generation(2)` and the new column's value; rows of the other types still carry `Generation(1)`.
  - `a_killed_holder_mid_pass_is_resumed_by_the_next`: the first node is dropped after its second list page of invoices. The second node takes the lease and completes the pass; the invoice list requests it makes begin with the saved cursor, not with the first page; `assert_holds()` from `BEGINNING`.
  - `the_engine_backfills_and_sweeps_end_to_end`: a whole `Engine` with a control channel: it reaches `Running`, every type shows a `last_pass`, a `SweepNow` is answered `Ok` and gives every type a newer one, and `assert_converged()` after a final quiesce.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-client -j 4 --test engine_backfill`. Expected: FAIL to compile, then FAIL.
- [ ] **Step 3: Implement** the harness and the comparison. If a test shows a row the engine cannot bring to the latest state, that is a finding: fix it in core with its own unit test, or record it for Task 11 with the count.
- [ ] **Step 4: Run** `cargo test --workspace -j 4`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `test: backfill, sweeps and generations end to end against the mock`.

---

### Task 11: Record the stage in the spec

**Files:**
- Modify: `docs/superpowers/specs/2026-12-02-sync-engine-architecture-design.md`, `CLAUDE.md`

- [ ] **Step 1: Section 12.** Add a group "Decided while building stage 4" with D1 to D16 from the top of this plan, each marked as awaiting confirmation unless the plan's reviewer confirmed it, and with any change made while building.
- [ ] **Step 2: Sections 5, 7 and 9.** Bring the text in line with what was built: rule 3 (the stamp, D7), 7.6 (`Source::Leftover`), 7.11 (the pass fields), 9.1 (one backfiller task, D2), 9.4 (one pass, how leftovers of listed and child types are settled, D4 and D5) and 9.5 (D14).
- [ ] **Step 3: Section 13.** Stage 4 is built.
- [ ] **Step 4: Section 15.** Empty 15.2 except for what was not done, moved to the stage that should pick it up. Add every item the task reports and reviews put off (Global Constraints). Start from this list and drop what turned out to be done:
  - Stage 9: pass state is keyed by scope but only the platform scope is run; a disconnected scope is not skipped by sweeps; a new connected account is not backfilled.
  - Not tied to a stage: a soft-deleted row with a revocable tombstone costs one retrieve the first time a pass meets it; child leftovers of a retrievable child type are removed without a retrieve (D5); a halted listed type keeps its pass record, and its saved cursor may be refused when it resumes (handled once, D12).
- [ ] **Step 5: `CLAUDE.md`.** The `ductkit-core` layout sentence names the backfiller among the engine's parts.
- [ ] **Step 6: Commit** `docs: record what stage 4 decided and left open in the engine design`.
