# Sync engine stage 3b (workers, supervisor, status, control): implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task by task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A running engine: it turns pending notifications into fetched, guarded target writes, supervises its tasks, halts and pauses, answers control commands and exposes a status snapshot. It is proven against the Stripe mock with core's in-memory target.

**Architecture:**
- **The worker is a batch unit** (`Worker::work_once`): read due records, fetch them concurrently, plan row ops with the pure rules, apply per table, then tombstones, required observers and acknowledgements, in that order.
- **One supervisor** (`Engine`) owns the lease keeper, a control loop, a status refresher and, per held lease, a *session* of poller and worker loops. A failed step is retried with backoff and counted; past the threshold or on a permanent error it becomes a persisted error record that halts a type or the pipeline.
- **Tasks stay step functions** (`tick`, `poll_once`, `work_once`). The supervisor's loops call them, so tests drive every step on a `FakeClock`.
- **Out of scope:** backfill, generations and sweeps (stage 4), the relay and real target drivers (stage 5), webhook ingest (stage 6), Connect scopes (stage 9).

**Tech Stack:** Rust 2024, tokio, serde_json, chrono, async-trait. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-02-sync-engine-architecture-design.md`.
- Rules 3, 4, 5, 6, 7, 8, 9 and 10 (section 5).
- 7.6, 7.8, 7.9, 7.10, 7.11, 9.1, 9.3, 9.5 and 9.7.
- Section 15.1 lists what stages 1 to 3a left for this stage. Every item there is in a task below, or is moved on in Task 12.

Core's existing pieces are binding: `ports/*`, `rules/{delete,guard,lease,notify}.rs`, `state/{keys,tombstones}.rs`, `mapping/project.rs`, `registry.rs`, `settings.rs`, `engine/{lease_keeper,poller,throttle,account}.rs`. The fakes are in `fakes/`.

## Decisions made in this plan

Section 15.1 asks this stage to decide these. Each is a recommendation to confirm when reviewing the plan; Task 12 records them in section 12 of the spec.

| # | Question | Decision |
|---|---|---|
| D1 | Event identity for required observers | The work, not the fetch: `{account}/{type}/{id}#n{seq}#{tag}`, where `seq` is the sequence the record was read at. A crash repeat reads the same sequence. Stage 4 adds a page identity. |
| D2 | Raising the fence bar on acquire | Yes. A session's first act is an empty fenced write to the datastore and an empty fenced `ack` to the notification store. |
| D3 | Local lease expiry | The keeper times the lease on the engine clock only: `deadline = (reading before the lock call) + duration − margin`, `writable_from` from the reading after it. The store's `acquired_at` and `expires_at` are not used for timing. This also removes the empty writable window when the store's clock is ahead. |
| D4 | `CALL_TIMEOUT` as a setting | No, it stays a constant. The bound moves inside the throttle for Stripe calls, so time spent waiting for a token no longer counts against it. |
| D5 | A malformed 200 from `/v1/account` | Does not halt. It is retried like a transient error and counts against the restart threshold. |
| D6 | Worker shape | One batch unit at a time, fetches concurrent up to `worker_concurrency`, applies sequential. Rule 9 holds by construction, with no in-flight set. A slow fetch delays its batch. |
| D7 | Errors raised by validating a settings version | They clear by themselves when a later version validates clean for that type. Every other error is cleared through control. |
| D8 | Rate limits and the halt threshold | A `RateLimited` step failure is reported and waited out, and does not count towards `max_task_restarts`. |

## Global Constraints

- **Every cargo command uses `-j 4`.** Higher job counts crash rustc on this machine.
- `cargo fmt --all` and `cargo clippy --workspace --all-targets -j 4 -- -D warnings` are clean before each commit.
- **Which tests to run:** no task touches `crates/stripe-mock`, so each runs `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. The final check (Task 11, Step 3) runs the full `cargo test --workspace -j 4`.
- `ductkit-core` must not depend on `ductkit-stripe-mock`, not even as a dev-dependency. Tests that need the mock live in `crates/stripe-client/tests/`.
- Engine code reads time only through `Clock`. Tests use `FakeClock`. No test sleeps on real time to wait for the engine; a real-time bound only fails a hung test.
- Every Stripe, datastore, notification, target, observer and lock call is bounded with `engine::bounded` (design 7). `ControlSource::next` and the long-poll in `pending` are waiting calls and are bounded by their own wait.
- Observer events and error messages carry identifiers, types, times, counts and outcomes, never entity data or secret values (design 7.9).
- Order of effects for every entity (rule 6, design 7.9): target write, then tombstone change, then required observers, then acknowledgement.
- Work on branch `feat/engine-live-3b`, created in place from `main` (no worktrees). Commit messages end with the `Co-Authored-By` trailer of the model writing the commit.
- A review finding that is put off is written down in the task's report, with the stage that should pick it up. Task 12 moves every one of them into the spec.

## Review Focus

1. **The process dies between the target write and the acknowledgement.** The next holder repeats the work, the row ends the same, and the events it sends carry the same IDs as the first attempt's (Task 8).
2. **A newer notification arrives while its entity is being processed.** The entity stays pending and is processed again; the older acknowledgement does not clear it (Task 8).
3. **A stale read around a delete:** "not found" for an entity just created, or a live object after its delete event. Nothing is written or removed until the recheck, and a confirmed delete is never written live again (Task 8).
4. **The lease is lost in the middle of a unit.** The target refuses the write past the deadline, the acknowledgement is fenced, and the new holder's first act already fences the old token (Tasks 8 and 9).
5. **One bad entity, one bad type, one bad observer.** A bad entity parks alone. A type-level problem halts that type and the others keep syncing. A required observer that is down stalls acknowledgements and loses nothing (Tasks 8 and 9).

---

### Task 1: Small fixes carried over from 3a

Section 15.1 items: `SeenEvents::insert`, `becomes_due_at`, the poller's paging bound and cursor precision, `lock_timeout`, the malformed account body (D5), throttle fairness, and the call bound around the throttle (D4).

**Files:**
- Modify: `crates/core/src/rules/cursor.rs`, `crates/core/src/rules/notify.rs`
- Modify: `crates/core/src/engine/mod.rs`, `engine/poller.rs`, `engine/throttle.rs`, `engine/account.rs`
- Modify: `crates/stripe-client/src/errors.rs`

**Interfaces — Produces:**

```rust
// engine/mod.rs
/// A `StripeApi` whose every call is bounded by `bound` on `clock`.
pub fn bounded_stripe(inner: Arc<dyn StripeApi>, clock: Arc<dyn Clock>, bound: Duration) -> Arc<dyn StripeApi>;

// engine/poller.rs
/// Pages one poll may read before it gives up.
pub const MAX_PAGES_PER_POLL: u32 = 1000;
```

**Behaviour:**
- `SeenEvents::insert` keeps the first `created` on a duplicate.
- `becomes_due_at` uses checked addition; on overflow the result is `Timestamp::MAX_UTC`.
- **Poller:**
  - A stored cursor's `created` is truncated to whole seconds when read.
  - A page whose `next_cursor` equals the cursor that was sent, or a poll that reaches `MAX_PAGES_PER_POLL`, ends the poll with `Unavailable` ("event list did not advance"). The cursor does not move.
  - The poller no longer wraps its Stripe calls in `bounded`. The caller passes `throttle.stripe(bounded_stripe(http, clock, CALL_TIMEOUT), lane)`. Datastore and publish calls stay bounded in the poller.
- **stripe-client:** a 429 whose error code is `lock_timeout` maps to `Unavailable`, not `RateLimited`.
- **Account:** `AccountError::halts()` is false for `Stripe(e)` with kind `Other`.
- **Throttle:** waiters within a lane are served in arrival order. The module doc says the background share is guaranteed only while a background request is waiting.

- [ ] **Step 1: Write the failing tests:**
  - `cursor.rs`: `a_duplicate_insert_keeps_the_first_created`: insert `"e"` at `t(5)`, then at `t(9)` (returns false); `prune(t(6))` leaves it empty.
  - `notify.rs`: `becomes_due_at_does_not_overflow`: `first_pending_at = MAX_UTC − 1 s`, `now − first_pending_before = 1 day`; the result is `Some(Timestamp::MAX_UTC)`.
  - `poller.rs`:
    - `a_stored_sub_second_cursor_is_read_at_whole_seconds`: store `created = t(100) + 400 ms`; the events request carries `created_gte == t(100)`.
    - `a_list_that_does_not_advance_ends_the_poll`: a test `StripeApi` whose `events` always returns `next_cursor: Some("evt_same")`; `poll_once` is `Err(Unavailable)` after two requests and the stored cursor is unchanged.
    - `time_in_the_throttle_does_not_count_against_the_call_bound`: `events_rps = 0.01` and the stack above. The second poll waits 100 s of fake time for its token and returns `Ok`.
  - `throttle.rs`: `waiters_in_a_lane_are_served_in_arrival_order`: Live at 1/s, five retrieves started one after another; they complete in start order.
  - `account.rs`: `a_malformed_account_body_does_not_halt`: `FakeStripe` fails with `Other`; `halts()` is false.
  - `errors.rs`: `a_429_lock_timeout_is_unavailable`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -p ductkit-stripe-client -j 4`. Expected: the new tests FAIL.
- [ ] **Step 3: Implement.** Update `crates/stripe-client/tests/live_path.rs` to build the Stripe stack as above.
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `fix(core): carried-over poller, throttle and rule fixes`.

---

### Task 2: Pipeline state, error records and task health

**Files:**
- Create: `crates/core/src/state/pipeline.rs`, `crates/core/src/engine/health.rs`
- Modify: `crates/core/src/state/mod.rs`, `crates/core/src/engine/mod.rs`

**Interfaces — Produces:**

```rust
// state/pipeline.rs — stored at keys::PIPELINE_STATE as one JSON value.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PipelineState {
    pub paused: Option<Paused>,
    /// Open error conditions by ID.
    pub errors: BTreeMap<String, ErrorRecord>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Paused { pub reason: String, pub at: Timestamp }
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorScope { Pipeline, Type(EntityType), Notice }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorRecord {
    pub id: String, pub scope: ErrorScope, pub component: String, pub kind: String,
    pub first_seen: Timestamp, pub last_seen: Timestamp, pub count: u64, pub message: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState { Standby, Running, Paused, Halted }

impl PipelineState {
    /// Adds the record, or bumps `count`, `last_seen` and `message`. True if it is new.
    pub fn raise(&mut self, id: &str, scope: ErrorScope, component: &str, kind: &str,
                 message: &str, now: Timestamp) -> bool;
    /// Removes one record, or all with `None`. Returns what was removed.
    pub fn clear(&mut self, id: Option<&str>) -> Vec<ErrorRecord>;
    pub fn halted_types(&self) -> BTreeSet<EntityType>;
    /// For a lease holder: `Halted` beats `Paused` beats `Running`. Never `Standby`.
    pub fn run_state(&self, halt_pipeline_on_type_error: bool) -> RunState;
}

pub struct PipelineStore<'a> { pub store: &'a dyn Datastore }
impl PipelineStore<'_> {
    /// `Default` when the key is missing.
    pub async fn load(&self) -> Result<PipelineState, PortError>;
    pub async fn save(&self, token: FencingToken, state: &PipelineState) -> Result<(), PortError>;
}

// engine/health.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskName { LeaseKeeper, PollerV1, PollerV2, Worker, Control, Settings, Status }
impl TaskName { pub fn as_str(self) -> &'static str; }

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskHealth {
    pub task: TaskName, pub running: bool, pub restarts: u32, pub consecutive_failures: u32,
    pub last_error: Option<String>, pub last_error_at: Option<Timestamp>, pub last_ok_at: Option<Timestamp>,
}
/// What every task reports into. Clones share state.
#[derive(Clone, Default)]
pub struct Health { /* Arc<Mutex<BTreeMap<TaskName, TaskHealth>>> */ }
impl Health {
    pub fn set_running(&self, task: TaskName, running: bool);
    /// Zeroes `consecutive_failures`.
    pub fn ok(&self, task: TaskName, at: Timestamp);
    /// Adds one to `restarts` and `consecutive_failures`; returns the latter.
    pub fn failed(&self, task: TaskName, at: Timestamp, error: &PortError) -> u32;
    pub fn reset(&self, task: TaskName);
    pub fn snapshot(&self) -> Vec<TaskHealth>;
}
```

`run_state`: `Halted` if any record has scope `Pipeline`, or scope `Type(_)` while `halt_pipeline_on_type_error` is set; else `Paused` if `paused` is set; else `Running`. `halted_types` lists every `Type(_)` scope. `Notice` halts nothing.

- [ ] **Step 1: Write the failing tests:**
  - `pipeline.rs`:
    - `raising_twice_counts_and_keeps_first_seen`.
    - `a_type_error_halts_only_its_type`: `run_state(false) == Running`, `halted_types() == {Customer}`, `run_state(true) == Halted`.
    - `halted_beats_paused`.
    - `a_notice_halts_nothing`.
    - `clearing_one_or_all`.
    - `state_round_trips_and_is_fenced`: `save`, `load`, then a `save` with a lower token is `Fenced`; `load` on an empty store is `Default`.
  - `health.rs`: `failures_count_until_an_ok`: two `failed` return 1 and 2; `ok` zeroes the run and keeps `restarts == 2`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 state::pipeline engine::health`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): pipeline state, error records and task health`.

---

### Task 3: Observer fan-out and work-based event IDs

**Files:**
- Create: `crates/core/src/engine/observers.rs`
- Modify: `crates/core/src/ports/observer.rs` (D1), `crates/core/src/engine/mod.rs`

**Interfaces — Produces:**

```rust
// ports/observer.rs
/// The unit of work an entity event belongs to. Stage 4 adds list pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work { Notification(Seq) }
impl Event {
    /// "{account}/{type}/{id}#n{seq}#{tag}". The same after a crash repeat.
    pub fn entity_event_id(key: &EntityKey, work: &Work, tag: &str) -> String;
}

// engine/observers.rs
/// Events a best-effort observer may have waiting before new ones are dropped.
pub const BEST_EFFORT_BUFFER: usize = 1024;

/// Clones share state. `new` spawns one forwarding task per best-effort observer.
#[derive(Clone)]
pub struct Observers { /* .. */ }
impl Observers {
    pub fn new(pipeline: PipelineId, clock: Arc<dyn Clock>,
               observers: Vec<(Delivery, Arc<dyn Observer>)>) -> Self;
    /// Stamps `at` and the pipeline.
    pub fn event(&self, id: String, kind: EventKind) -> Event;
    /// Entity events. Returns once every required observer accepted the batch, each call
    /// bounded by `CALL_TIMEOUT`; the first failure is returned. Best-effort observers
    /// get the batch through their buffer either way.
    pub async fn deliver(&self, events: Vec<Event>) -> Result<(), PortError>;
    /// An event about the engine itself, ID "engine#{at micros}#{n}". Sent like `deliver`;
    /// a required observer's failure is ignored (design 7.9).
    pub async fn notice(&self, kind: EventKind);
    /// Events dropped for best-effort observers since start.
    pub fn dropped(&self) -> u64;
}
```

The old `entity_event_id(key, fetched_at, tag)` is replaced; update its test.

- [ ] **Step 1: Write the failing tests** (`RecordingObserver`, `FakeClock`):
  - `observer.rs`: `entity_event_ids_follow_the_work`: equal for the same key, `Work::Notification(Seq(7))` and tag; different for `Seq(8)`, and for another tag. The string for `cus_1` is `"acct_1/customer/cus_1#n7#written"` (use the account `rules::testutil::key` gives).
  - `observers.rs`:
    - `a_required_observer_is_waited_for`: `deliver` returns `Ok` and the observer holds the events in order.
    - `a_failing_required_observer_fails_the_delivery`: `faults().fail_next(1, Unavailable)`; `deliver` is `Err(Unavailable)`, and a best-effort observer beside it still receives the batch.
    - `a_stuck_best_effort_observer_never_blocks`: its `faults().hold()`; 2000 single-event `deliver` calls all return; `dropped() > 0`; after `release()` it holds at most `BEST_EFFORT_BUFFER + 1` events.
    - `a_notice_ignores_a_required_failure`: `notice` returns with the required observer failing.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 observer`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): observer fan-out and work-based event ids`.

---

### Task 4: Lease keeper: local expiry, error reporting and edge cases

Section 15.1: local lease expiry (D3), the empty writable window, the extra `duration / 4` wait, silent lock errors, the timed-out grant, and the keeper's missing docs.

**Files:**
- Modify: `crates/core/src/engine/lease_keeper.rs`

**Interfaces:**
- Consumes: `Health`, `TaskName::LeaseKeeper` (Task 2).
- Produces:

```rust
/// What a unit of work needs from the lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permit { pub token: FencingToken, pub deadline: Timestamp }
impl LeaseStatus {
    /// `Some` under the same condition as `token_at`.
    pub fn permit_at(&self, now: Timestamp) -> Option<Permit>;
}
impl LeaseKeeper {
    pub fn with_health(self, health: Health) -> Self;
}
```

**Behaviour:**
- **Timing (D3).** For `acquire` and `renew`, read `before = clock.now()` ahead of the lock call and `after` when it returns.
  - `deadline = write_deadline(before + duration, margin)`.
  - On acquire, `writable_from = first_write_not_before(after, margin, lease.previous_released_cleanly)`.
  - The lease's own `acquired_at` and `expires_at` are not used for timing.
- **A `Fenced` renew** publishes `Standby` and tries `acquire` in the same tick.
- **Reporting.** A lock error other than `Fenced` goes to `health.failed(LeaseKeeper, ..)`, whatever its class. A successful acquire or renew, and an `Ok(None)` acquire, call `health.ok`.
- **Docs to add:**
  - `tick` must not be cancelled: a lease granted during a dropped call is lost to an unclean expiry.
  - Before any settings were read, `run` retries at `LeaseSettings::default().duration / 4`.
  - A lock call that timed out may still have been granted. The keeper then gets `None` from `acquire` until that lease expires, and takes over after it as an unclean handover.

- [ ] **Step 1: Write the failing tests** (`LeaseSettings { duration: 30 s, margin: 5 s }`):
  - `a_lock_clock_ahead_of_the_engine_still_gives_a_writable_window`: the `MemoryLock` runs on a `FakeClock` one hour ahead of the keeper's. After one tick `token_at(engine now)` is `Some` and `deadline == engine now + 25 s`.
  - `a_slow_grant_shortens_the_window`: hold the lock's faults, start the tick at `t0`, advance 2 s, release. `deadline == t0 + 25 s` and `writable_from == t0 + 2 s`.
  - `a_fenced_renew_acquires_again_in_the_same_tick`: A holds and expires; B acquires and releases cleanly; A's next single tick ends `Held` with a higher token.
  - `a_grant_that_timed_out_is_recovered_after_the_lease_expires`: a test `Lock` that grants in the inner `MemoryLock` and then never returns. The tick times out to `Standby`. Later ticks stay `Standby` until 30 s have passed, then one is `Held` with `writable_from` a margin after it.
  - `lock_errors_reach_health`: a permanent `Invalid` from `acquire` gives `consecutive_failures == 1` and a `last_error`; the next good tick zeroes it.
  - `permit_at_matches_token_at`.
  - Existing tests keep passing: with the keeper and `MemoryLock` on one clock the old and new timing agree.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 engine::lease_keeper`. Expected: the new tests FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `fix(core): lease keeper times the lease on its own clock and reports lock errors`.

---

### Task 5: `CachingSecrets` under concurrent workers

Section 15.1: no single-flight, a slow older fetch overwriting a newer value, a late older version clearing the rejected mark.

**Files:**
- Modify: `crates/core/src/caching.rs`

**Behaviour:** provider `get` calls for one reference are serialized (an async mutex per reference). A caller that waited looks in the cache again before it calls the provider. With no overlapping fetches of one reference, the two ordering bugs cannot occur. A version reported rejected while a fetch of it is in flight is not cached when that fetch returns.

- [ ] **Step 1: Write the failing tests** (`StaticSecrets`, `FakeClock`):
  - `concurrent_gets_at_expiry_call_the_provider_once`: hold the provider's faults, start 8 `get`s of one expired reference, release. All 8 return the value and `gets() == 1`.
  - `gets_of_different_references_do_not_wait_for_each_other`: with reference A's fetch held by a test `Secrets` wrapper, a `get` of B completes.
  - `a_rejection_reported_during_a_fetch_is_not_cached_by_it`: hold a fetch that will return version v; `report_rejected(v)`; release. The next `get` calls the provider again (`gets() == 2`).
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 caching`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `fix(core): single-flight secret refresh`.

---

### Task 6: Settings gate

Design 7.8, and section 15.1: validate on a version change, carry on with the last valid version, call `Throttle::set_limits`, and surface settings errors.

**Files:**
- Create: `crates/core/src/engine/settings_gate.rs`
- Modify: `crates/core/src/engine/mod.rs`

**Interfaces:**
- Consumes: `Health`, `TaskName::Settings` (Task 2); `Observers` (Task 3); `Throttle`.
- Produces:

```rust
/// The settings the engine works under, and the types they cannot serve.
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedSettings {
    pub settings: Arc<VersionedSettings>,
    /// Problems confined to one type's mapping. Those types are halted (Task 9).
    pub type_problems: BTreeMap<EntityType, Vec<SettingsProblem>>,
}

/// The `ConfigProvider` every engine task reads through.
pub struct SettingsGate { /* .. */ }
impl SettingsGate {
    pub fn new(inner: Arc<dyn ConfigProvider>, clock: Arc<dyn Clock>, throttle: Throttle,
               observers: Observers, health: Health) -> Self;
    /// The version in force. Changes only when a new version is applied.
    pub fn applied(&self) -> watch::Receiver<Option<Arc<AppliedSettings>>>;
    /// The provider's current version and its problem count, while it is a rejected one.
    pub fn rejected(&self) -> Option<(SettingsVersion, u32)>;
}
#[async_trait]
impl ConfigProvider for SettingsGate { /* current() */ }
```

**Behaviour of `current()`:**
1. Call `inner.current()`, bounded by `CALL_TIMEOUT`. An error goes to `health.failed(Settings, ..)` and is returned; callers keep the settings they last had, as they do today.
2. The version in force: return it. `health.ok`.
3. A version already rejected: return the version in force, or `Invalid` if there has never been one.
4. A new version: `Settings::validate()`.
   - `SettingsProblem::Mapping { kind, .. }` and `MissingParentMapping { kind, .. }` are type problems. Any other problem rejects the version.
   - **Rejected:** remember it, `notice(ConfigRejected { version, problems })` once, then as step 3.
   - **Applied:** it becomes the version in force with its `type_problems`; `throttle.set_limits(&settings.limits)`; `notice(ConfigApplied { version })`; publish on `applied()`.
5. Validation runs once per version.

- [ ] **Step 1: Write the failing tests** (`StaticConfig`, `RecordingObserver` as best-effort, `FakeClock`; `StaticConfig::set` gives a new version):
  - `an_unchanged_version_is_validated_once`: three `current()` calls emit one `ConfigApplied`.
  - `an_invalid_version_keeps_the_last_valid_one`: set `limits.api_rps = 0.0`. `current()` returns the earlier version; one `ConfigRejected { problems: 1 }` over several calls; `rejected()` is `Some`. A valid version after it is applied and `rejected()` is `None`.
  - `a_first_version_that_is_invalid_is_an_error`: `Err(Invalid)`, and `applied()` holds `None`.
  - `a_mapping_problem_is_confined_to_its_type`: the customer mapping gets a column with path `no_such_field`. The version is applied and `type_problems` has only `Customer`.
  - `new_limits_reach_the_throttle`: from `api_rps = 1.0` to `1000.0`; after `current()`, ten retrieves through `throttle.stripe(.., Live)` finish without the clock advancing.
  - `a_provider_error_surfaces_and_is_recorded`: `Err(Unavailable)` is returned and `Health` shows one failure for `Settings`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 engine::settings_gate`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): settings gate validates each version and keeps the last valid one`.

---

### Task 7: Worker: fetch and plan

**Files:**
- Create: `crates/core/src/engine/worker/mod.rs`, `worker/fetch.rs`, `worker/plan.rs`
- Modify: `crates/core/src/engine/mod.rs`

**Interfaces — Produces:**

```rust
// worker/mod.rs
/// The generation every type is on until stage 4 builds generations.
pub const FIRST_GENERATION: Generation = Generation(1);
/// Items per page when a child list is paged.
pub const CHILD_PAGE_LIMIT: u32 = 100;

// worker/fetch.rs
#[derive(Debug, Clone, PartialEq)]
pub struct FetchedRow { pub key: EntityKey, pub object: serde_json::Value, pub fetched_at: Timestamp }
#[derive(Debug, Clone, PartialEq)]
pub enum Fetch {
    Live { row: FetchedRow, children: Vec<FetchedRow> },
    DeletedStub { fetched_at: Timestamp },
    NotFound { fetched_at: Timestamp },
}
pub async fn fetch_entity(stripe: &dyn StripeApi, clock: &dyn Clock, platform: &AccountId,
                          key: &EntityKey, settings: &Settings) -> Result<Fetch, PortError>;

// worker/plan.rs
#[derive(Debug, Clone, PartialEq)]
pub enum TombstoneChange { Keep, Put(Tombstone), Revoke }
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Ops in order: the entity's own op first, then its children.
    Write { ops: Vec<(EntityKey, RowOp)>, tombstone: TombstoneChange },
    /// Write nothing; look again after `schedule.delete_recheck_after`.
    Recheck,
    /// Nothing to do; acknowledge.
    Skip,
}
pub fn plan(record: &PendingRecord, tombstone: Option<Tombstone>, fetch: &Fetch,
            settings: &Settings, generations: &BTreeMap<EntityType, Generation>)
            -> Result<Step, ProjectError>;
```

**`fetch_entity`:**
- Scope is `Platform` when `key.account == *platform`, else `Connected(key.account)`.
- A type whose registry entry is `Retrieve::None` is `Invalid` ("fetched through its parent").
- `fetched_at` is `clock.now()` read just before the request is made (rule 3). The request carries the `api_version` of the type's mapping.
- **Children** of a live object, for each type in `registry::children(kind)` that has a mapping:
  - The embedded list is `object[embedded_field]`. If it is an object with `has_more` not true, and the child's mapping states the same `api_version` as the parent's, the children are its `data`, with the parent's `fetched_at`.
  - Otherwise page `list { kind: child, parent_id, limit: CHILD_PAGE_LIMIT, api_version: child's }` from the start. Each row's `fetched_at` is the reading before its page request. A `next_cursor` equal to the cursor sent is `Unavailable`.
  - A missing or null embedded field with the same version means no children.
  - A child's key is the parent's account, the child type, and the child object's `id`.
- An error from a child list is returned as it is. Listing the children of a parent deleted in between returns `Invalid` (section 15.1); the caller treats it like any failed attempt, and the next attempt sees the delete.

**`plan`:** call `rules::delete::decide_delete` with `delete_seen` and `is_recheck = record.recheck` from the record, then:

| Decision | Step |
|---|---|
| `WriteLive { revive }` | `Write`: `Upsert` of the entity (`project_row`, snapshot = the object, `revive`), then an `Upsert` (`revive: false`) per child; tombstone `Revoke` if `revive`, else `Keep` |
| `ConfirmDelete` | `Write`: the delete op; tombstone `Put(Confirmed { at: fetched_at })` |
| `ProvisionalDelete` | `Write`: the delete op; tombstone `Put(Revocable { at: fetched_at })` |
| `RecheckLater` | `Recheck` |
| `Ignore` | `Skip` |

The delete op is `HardDelete` for `DeleteMode::Hard`, and `MarkDeleted { deleted_at: fetched_at, fetched_at, generation }` for `Soft`. The generation of a type is its entry in `generations`, or `FIRST_GENERATION`. `table` is `TableRef::from(mapping)` and the `RowKey` is the key's account and ID.

- [ ] **Step 1: Write the failing tests:**
  - `fetch.rs` (`FakeStripe`, `FakeClock`, `with_mappings`):
    - `a_live_entity_is_fetched_at_the_time_of_the_request`.
    - `a_deleted_stub_and_a_missing_entity_are_told_apart`.
    - `embedded_children_come_with_the_parent`: a subscription whose `items` is `{ data: [si_1, si_2], has_more: false }`. Two children with the parent's `fetched_at`; `requests()` holds no `list`.
    - `a_truncated_list_is_paged`: `has_more: true` with 150 items stored. 150 children, two `list subscription_item` requests, each row's `fetched_at` at or after the parent's.
    - `a_child_on_another_api_version_is_listed`: `has_more: false`, but the child's mapping states another version; there is a `list` request.
    - `an_unmapped_child_type_is_not_fetched`: only `Subscription` is mapped; `children` is empty.
    - `another_account_is_fetched_in_its_scope`: an object stored under `Scope::Connected(acct_2)` is found for a key with account `acct_2`.
    - `a_type_without_retrieve_is_invalid`: `InvoiceLineItem`.
  - `plan.rs` (pure):
    - one test per table row, for hard and soft delete modes;
    - `a_confirmed_tombstone_skips_whatever_was_fetched`;
    - `a_revived_entity_drops_its_tombstone`;
    - `children_follow_their_parent_in_order`;
    - `a_value_that_does_not_fit_its_column_is_a_project_error`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 engine::worker`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): worker fetch through parents and row planning`.

---

### Task 8: Worker: the unit of work

**Files:**
- Create: `crates/core/src/engine/worker/unit.rs`
- Modify: `crates/core/src/engine/worker/mod.rs`, `crates/core/src/ports/notify.rs` (`Source::Confirm`)

**Interfaces:**
- Consumes: `fetch_entity`, `plan`, `Step`, `TombstoneChange` (Task 7); `Permit` (Task 4); `Observers`, `Work`, `Event::entity_event_id` (Task 3); `Tombstones`; `rules::lease::skew_ok`.
- Produces:

```rust
// ports/notify.rs: enum Source gains
    /// The engine's own confirming refetch (rule 10).
    Confirm,

// worker/unit.rs
pub const WORK_BATCH: u32 = 64;
pub const APPLY_BATCH: usize = 100;
pub const ENTITY_BACKOFF_BASE: Duration = Duration::from_secs(5);
pub const ENTITY_BACKOFF_MAX: Duration = Duration::from_secs(900);
pub const SKEW_CHECK_EVERY: Duration = Duration::from_secs(10);

pub struct WorkerDeps {
    /// Already throttled on the Live lane and bounded.
    pub stripe: Arc<dyn StripeApi>,
    pub source: Arc<dyn NotificationSource>,
    pub sink: Arc<dyn NotificationSink>,
    pub store: Arc<dyn Datastore>,
    pub target: Arc<dyn Target>,
    pub observers: Observers,
    pub clock: Arc<dyn Clock>,
    pub platform: AccountId,
}
pub struct WorkContext<'a> {
    pub settings: &'a Settings,
    pub halted: &'a BTreeSet<EntityType>,
    pub generations: &'a BTreeMap<EntityType, Generation>,
    /// The long-poll wait for `pending`; zero under a virtual clock.
    pub wait: Duration,
}
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkReport {
    pub read: usize, pub rows_written: usize, pub acked: usize, pub rechecks: usize,
    pub deferred: usize, pub parked: usize,
    /// Problems confined to a type; its records were left as they were.
    pub type_errors: Vec<(EntityType, PortError)>,
    pub next_due_at: Option<Timestamp>,
    pub last_apply: Option<Duration>, pub skew: Option<chrono::TimeDelta>,
}
pub struct Worker { /* deps, last skew check */ }
impl Worker {
    pub fn new(deps: WorkerDeps) -> Self;
    /// One batch. `None` permit: does nothing and returns `Ok(None)`.
    pub async fn work_once(&mut self, permit: Option<Permit>, ctx: &WorkContext<'_>)
        -> Result<Option<WorkReport>, PortError>;
}
```

**Behaviour of one unit.** `now` is read once at the start.
1. **Read.** `pending` with `first_pending_before = now − schedule.refetch_wait`, `limit = WORK_BATCH`, `wait = ctx.wait`, `exclude_kinds = ctx.halted`.
2. **Unmapped types.** A record whose type has no mapping is acknowledged without a fetch (design 8: a removed type stops syncing).
3. **Tombstones.** One `Tombstones::get` for the rest. A record with a `Confirmed` tombstone is acknowledged without a fetch.
4. **Fetch** the others with `fetch_entity`, at most `limits.worker_concurrency` at once (a `tokio::sync::Semaphore`).
5. **Plan** each fetched entity.
6. **Per-entity failures.** None of these stops the unit.

   | Failure | What happens to the record |
   |---|---|
   | Fetch error of transient class, or `Invalid`, `Other`, `AccountDisconnected` | deferred with `DeferReason::Error` until `now + min(BASE × 2^attempts, MAX)`; parked instead when `attempts + 1 >= thresholds.max_entity_attempts` |
   | `ProjectError` | parked at once: "column {column}: {path} is {found}, expected {expected:?}" |
   | A type with `Retrieve::None` | parked at once: "fetched through its parent" |
   | Fetch error `NotPermitted` | left as it is; `(kind, error)` goes into `type_errors` |
   | Fetch error `Unauthorized` | the unit returns the error |

7. **Skew** (rule 8). If there are ops and the last check is older than `SKEW_CHECK_EVERY`: read the clock, call `target.now()`, read the clock again, and compare the target's time with the midpoint using `skew_ok(.., lease.margin)`. If it fails the unit returns `Unavailable` ("target clock differs from the engine's by ..") and writes nothing.
8. **Apply.** Group the ops by table, keeping their order, in batches of at most `APPLY_BATCH`, each with `deadline = permit.deadline`.
   - A `PastDeadline` outcome ends the unit with `Fenced`.
   - A target error of permanent class puts every type in that batch into `type_errors`; those entities are left as they are.
   - A target error of transient class ends the unit with that error.
   - An entity is **complete** when every batch holding one of its ops succeeded. Every other outcome (`SkippedOlder`, `SkippedDeleted`, `Unchanged`, `NotFound`, ..) counts as success.
9. **Tombstones.** One fenced `store.write` with the puts and deletes of the complete entities.
10. **Confirming refetch** (rule 10). If `schedule.confirm_refetch_after` is `Some(d)`: for each complete entity whose own op gave `Inserted` or `Updated`, publish `Notification { source: Confirm, observed_at: now + d − refetch_wait, delete_seen: false }`. It is published before the acknowledgement, so the acknowledgement of the older sequence leaves the entity pending and due after `d`.
11. **Observers.** One `observers.deliver` with, for the record's `Work::Notification(seq)`:
    - `EntityFetched` (tag `fetched`) per fetched entity;
    - `EntityWritten` (tag `written`) per applied op, under that row's own key;
    - `EntityDeferred` (tag `deferred{attempts}`) and `EntityParked` (tag `parked`).

    An error ends the unit with that error, before anything is acknowledged.
12. **Settle.** `ack` the complete, skipped and unmapped records with the sequence each was read at. `defer` the rechecks (`DeferReason::Recheck`, until `now + schedule.delete_recheck_after`) and the failures. `park` the rest.
13. Any `Fenced` from the datastore or the notification store ends the unit with `Fenced`.

Rule 9 holds because a unit holds one record per entity and applies sequentially (D6). When a child row gets two ops in one unit (its own record and its parent's), they are in one batch in order and the fetch-time guard decides.

- [ ] **Step 1: Write the failing tests** (`FakeClock`, `FakeStripe`, `MemoryNotifications`, `MemoryDatastore`, `MemoryTarget`, `RecordingObserver` as required; a `World` helper builds them with `with_mappings` and `refetch_wait = 2 s`):
  - **The path:**
    - `a_notified_entity_is_fetched_written_and_acked`: the row holds the snapshot, `fetched_at` and `FIRST_GENERATION`; `stats().pending == 0`.
    - `the_refetch_wait_holds_a_young_notification`: nothing is read until 2 s have passed; `next_due_at` says when.
    - `subscription_items_are_written_with_their_subscription`.
    - `a_record_of_an_unmapped_type_is_acked_unfetched`.
    - `a_halted_type_is_left_pending`.
    - `fetches_respect_worker_concurrency`: 20 records, `worker_concurrency = 4`, `FakeStripe` held; `faults().calls() == 4` until released.
  - **Deletes** (Review Focus 3):
    - `a_deleted_stub_removes_the_row_and_leaves_a_confirmed_tombstone`, for a hard-delete and a soft-delete table.
    - `a_confirmed_tombstone_is_acked_without_a_fetch`: `requests()` stays empty and the row is not written.
    - `a_bare_not_found_is_rechecked_before_anything_is_removed`: the first unit writes nothing and defers by `delete_recheck_after`; the second removes the row and stores a `Revocable` tombstone.
    - `a_live_fetch_revives_a_provisional_delete`: the row is back and the tombstone is gone.
    - `a_delete_event_with_a_live_fetch_is_rechecked`: `delete_seen` with `Live` (use `script_retrieve`) writes nothing the first time, and writes what the recheck finds.
  - **Failures** (Review Focus 5):
    - `a_transient_fetch_error_defers_with_backoff`: after one failure the record is due again 5 s later, after two 10 s later; with `max_entity_attempts = 3` the third parks it.
    - `a_projection_error_parks_one_entity_and_the_rest_are_written`.
    - `not_permitted_is_a_type_error_and_the_record_stays`: `attempts` is still 0.
    - `a_permanent_target_error_is_a_type_error`: the type's table is missing from the `MemoryTarget`; the other type in the batch is written and acked.
    - `unauthorized_ends_the_unit`.
  - **Order of effects** (Review Focus 1, 2 and 4):
    - `a_failed_apply_acks_nothing`: a transient target fault; the record is still pending with the same sequence.
    - `a_failing_required_observer_acks_nothing`: the row is written, the record is pending; the next unit sends events with the same IDs and then acks.
    - `a_repeat_after_a_crash_sends_the_same_event_ids`: run a unit with the notification store's `ack` failing, then a fresh `Worker` on the same stores. The `written` event IDs of both runs are equal, and the second outcome is `Unchanged`.
    - `a_newer_notification_during_processing_keeps_the_entity_pending`: hold the fetch, publish again, release. After the unit the record is pending with the newer sequence, and the next unit processes it.
    - `a_write_past_the_lease_deadline_is_refused`: `permit.deadline` at the target clock's `now`. The unit is `Err(Fenced)`, there is no row and no ack.
    - `a_fenced_ack_ends_the_unit`.
    - `clock_skew_past_half_the_margin_stops_the_unit`: the `MemoryTarget` runs on a clock 3 s ahead with `margin = 5 s`. `Err(Unavailable)`, no row.
    - `a_stalled_holder_cannot_write_after_a_takeover` (design 11): keepers A and B on one `MemoryLock`, workers on shared stores. A fetches version 1; hold the target; advance past A's lease; B takes over and writes version 2; release. A's unit is `Err(Fenced)` and the row is version 2.
  - **Confirming refetch:**
    - `a_changed_write_is_fetched_again_after_the_delay`: with `confirm_refetch_after = 10 s`, the entity is pending again and due 10 s after the write; `FakeStripe` then returns a newer object and the row is updated.
    - `an_unchanged_confirm_schedules_nothing_more`.
    - `no_confirm_when_the_setting_is_off`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 engine::worker::unit`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): notification worker unit with guarded apply, tombstones and acks`.

---

### Task 9: Supervisor

**Files:**
- Create: `crates/core/src/engine/supervisor.rs`
- Modify: `crates/core/src/engine/mod.rs`, `crates/core/src/engine/poller.rs` (remove `EventPoller::run` and its tests; the supervisor's loop replaces it), `crates/core/src/lib.rs` (re-exports)

**Interfaces:**
- Consumes: everything from Tasks 1 to 8.
- Produces:

```rust
pub struct EngineDeps {
    pub lock: Arc<dyn Lock>,
    pub clock: Arc<dyn Clock>,
    /// Unthrottled and unbounded; the engine wraps it.
    pub stripe: Arc<dyn StripeApi>,
    pub sink: Arc<dyn NotificationSink>,
    pub source: Arc<dyn NotificationSource>,
    pub store: Arc<dyn Datastore>,
    pub target: Arc<dyn Target>,
    pub config: Arc<dyn ConfigProvider>,
    pub control: Option<Arc<dyn ControlSource>>,
    pub observers: Vec<(Delivery, Arc<dyn Observer>)>,
}
pub struct EngineOptions {
    pub pipeline: PipelineId,
    pub holder: String,
    /// The worker's long-poll wait; zero under a virtual clock.
    pub long_poll: Duration,
}
pub const TASK_BACKOFF_BASE: Duration = Duration::from_secs(1);
pub const TASK_BACKOFF_MAX: Duration = Duration::from_secs(60);
pub const WORKER_IDLE: Duration = Duration::from_secs(1);
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

pub struct Engine { /* .. */ }
impl Engine {
    pub fn new(deps: EngineDeps, options: EngineOptions) -> Self;
    /// Runs until `shutdown` resolves or a `Shutdown` command arrives (Task 10).
    pub async fn run(self, shutdown: impl Future<Output = ()> + Send);
}
```

**Structure.** One coordinator loop owns the `PipelineState` and decides what runs. The lease keeper, the control loop (Task 10), the status refresher (Task 10) and the session's loops are spawned tasks that report to it. How they report is the implementer's choice.

**Always running:** `LeaseKeeper::run` (with `Health`, reading settings through the `SettingsGate`). On standby nothing else touches Stripe, the target, or a fenced call.

**A session** starts when `permit_at(now)` is `Some`; while the lease is held but not yet writable, the coordinator sleeps on the clock until `writable_from`. In order:
1. **Fence (D2).** `store.write(token, &[])` and `source.ack(token, &[])`.
2. `notice(LeaseAcquired { token })`, and `PipelineStarted` on the process's first session.
3. **Account.** `resolve_platform_account` with `stripe.expected_account`. An error with `halts()` raises a `Pipeline` error `account/{mismatch|unknown|changed}`. Any other error is a failed step (below) and the session start is retried.
4. **State.** `PipelineStore::load`.
5. **Types.** For the settings in force:
   - each entry of `type_problems` raises a `Type` error `settings/{type}`;
   - `target.validate(mappings)`: each report with problems raises a `Type` error `target/{type}`.

   Both are redone whenever `SettingsGate::applied()` changes, and an error of either kind is cleared when the new version is clean for that type (D7).
6. **Work.** While `run_state` is `Running`: a loop for the worker, and one for each poller whose source is on in the settings read for that unit (a poller whose source is off idles for `poll_interval`).

**A session ends** when the lease status no longer gives this token a permit, when a step returns `Fenced`, or on shutdown. Its loops are stopped, and `notice(LeaseLost)` is sent unless it was a shutdown. The next session starts from step 1, so a poller stopped by `Fenced` runs again once the lease is held.

**A loop** repeats: read settings through the gate, take the permit, run one step (`poll_once` or `work_once`).
- **`Ok`:** `health.ok`. The poller sleeps `schedule.poll_interval` and sends `EventGapDetected` for a report with `gap`. The worker continues at once if it read records, else it sleeps until the earlier of `next_due_at` and `now + WORKER_IDLE`.
- **`Err(Fenced)`:** the session ends.
- **`RateLimited` (D8):** `notice(RateLimited { retry_after_ms })`, recorded in `Health` as the last error without counting, then sleep `retry_after` or 1 s.
- **Any other error:** `n = health.failed(..)`; `notice(TaskRestarted { task, restarts })`. A permanent class, or `n > thresholds.max_task_restarts`, raises a `Pipeline` error `{task}/{kind}`. Otherwise sleep `min(TASK_BACKOFF_BASE × 2^(n−1), TASK_BACKOFF_MAX)`.
- **The worker's `type_errors`** raise a `Type` error `worker/{type}/{kind}` each.
- **A panic** in a loop is a failed step with the message "panicked", and the loop is started again.

**Error IDs.** `{task}` is `TaskName::as_str()` (`poller_v1`, `worker`, ..), `{type}` is `EntityType::as_str()`, and `{kind}` is the `PortErrorKind` variant's name in snake case without its fields (`unavailable`, `not_permitted`, `rate_limited`). The record's `component` is the part before the first `/`.

**Raising and clearing.** A raise changes the `PipelineState`, saves it with the session's token, then `notice(ErrorRaised)`, and `notice(Halted)` when the run state became `Halted`. When the run state leaves `Running` the session's loops are stopped; the lease, control and status carry on (design 9.5). A halted type is passed to the worker in `WorkContext::halted`; the pollers keep publishing for it.

**Shutdown.** Stop the session's loops, letting a unit under way finish for up to `SHUTDOWN_GRACE`. Only then signal the keeper, which releases the lease. `run` returns after the release.

- [ ] **Step 1: Write the failing tests.** A `Rig` helper builds an `Engine` over the fakes with `long_poll = 0`, spawns `run`, and has `until(cond)`, which advances the `FakeClock` one second at a time, yielding in between, until `cond` holds or 10 simulated minutes pass (as `engine::testutil::finish` does).
  - `a_started_engine_syncs_a_notified_entity`: put a customer and push its `customer.updated`; the row appears.
  - `a_second_instance_stays_on_standby`: two engines on one `MemoryLock`, each with its own `FakeStripe`; the second's `requests()` stays empty.
  - `the_new_holder_fences_the_old_token_before_any_work` (Review Focus 4): shut the first engine down and let the second take over with nothing pending. A `store.write` and a `source.ack` with the first token are both `Fenced`.
  - `a_lost_lease_stops_work_and_a_new_one_resumes_it`: the lock fails until the deadline passes; an event pushed meanwhile is not synced; after the lock recovers it is. The observer holds `LeaseLost` and then a second `LeaseAcquired`.
  - `a_failing_poller_is_retried_then_halts_the_pipeline`: `events` fails with `Unavailable` for ever and `max_task_restarts = 3`. There are three `TaskRestarted`, then `Halted`; the stored `PipelineState` holds a `Pipeline` error `poller_v1/unavailable`; no further Stripe request is made.
  - `a_permanent_error_halts_at_once`: `Unauthorized` from `events`.
  - `rate_limits_do_not_halt`: ten `RateLimited` in a row, then success; the pipeline is still running and the observer holds `RateLimited` events.
  - `a_type_error_halts_only_that_type`: a test `StripeApi` answering `NotPermitted` for customer retrieves. An invoice still syncs; the customer record stays pending; the state holds `worker/customer/not_permitted`. With `halt_pipeline_on_type_error = true` the same run ends `Halted`.
  - `a_missing_table_halts_its_type_at_start`: no customer table in the `MemoryTarget`; error `target/customer`; invoices sync.
  - `a_fixed_mapping_clears_its_own_error` (D7): create the table and set a new settings version; the error is gone and the customer syncs.
  - `a_changed_account_halts_and_writes_nothing`.
  - `a_halted_pipeline_stays_halted_after_a_restart`: a new `Engine` on the same stores makes no Stripe request.
  - `a_panicking_step_is_restarted`: a test `StripeApi` that panics on the first `events` call.
  - `shutdown_stops_work_before_the_release`: hold the target while a unit applies, signal shutdown, release the target. `run` returns, the row is written, and the next `acquire` on the lock reports `previous_released_cleanly`.
  - `a_required_observer_outage_stalls_and_then_recovers` (Review Focus 5): with the required observer failing, rows are written and nothing is acked; when it recovers the backlog drains.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 engine::supervisor`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): engine supervisor with sessions, restarts and halting`.

---

### Task 10: Control handler and status snapshot

**Files:**
- Create: `crates/core/src/engine/status.rs`, `crates/core/src/engine/control.rs`
- Modify: `crates/core/src/engine/supervisor.rs`, `engine/throttle.rs` (stats), `engine/mod.rs`, `crates/core/src/lib.rs`

**Interfaces — Produces:**

```rust
// engine/throttle.rs
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ThrottleStats {
    pub last_ok_at: Option<Timestamp>,
    pub last_rate_limited_at: Option<Timestamp>,
    /// Set while a 429 blocks the buckets.
    pub blocked_until: Option<Timestamp>,
}
impl Throttle { pub fn stats(&self) -> ThrottleStats; }

// engine/status.rs
pub const STATUS_REFRESH: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusSnapshot {
    pub at: Timestamp,
    pub pipeline: PipelineId,
    pub holder: String,
    pub state: RunState,
    pub paused: Option<Paused>,
    pub lease: Option<LeaseInfo>,
    pub tasks: Vec<TaskHealth>,
    pub config: ConfigStatus,
    pub types: BTreeMap<EntityType, TypeStatus>,
    pub notifications: Option<NotificationStats>,
    pub polling: PollingStatus,
    /// `None` until webhook ingest exists (stage 6).
    pub last_webhook_at: Option<Timestamp>,
    pub stripe: ThrottleStats,
    pub target: TargetStatus,
    pub errors: Vec<ErrorRecord>,
    pub observer_drops: u64,
    /// False until sweeps exist (stage 4); rule 10.
    pub convergence_guaranteed: bool,
}
pub struct LeaseInfo { pub token: FencingToken, pub writable_from: Timestamp, pub deadline: Timestamp }
pub struct ConfigStatus { pub applied: Option<SettingsVersion>, pub rejected: Option<SettingsVersion>, pub rejected_problems: u32 }
pub struct TypeStatus { pub generation: Generation, pub halted: bool }
pub struct PollingStatus { pub settle_age_ms: u64, pub v1: Option<PollStatus>, pub v2: Option<PollStatus> }
pub struct PollStatus { pub cursor: Option<Timestamp>, pub polled_at: Timestamp, pub lag_ms: u64 }
pub struct TargetStatus { pub last_write_at: Option<Timestamp>, pub last_apply_ms: Option<u64>,
                          pub skew_ms: Option<i64>, pub agents: Vec<String> }

/// Clones share state. Works on standby.
#[derive(Clone)]
pub struct StatusHandle { /* .. */ }
impl StatusHandle { pub fn snapshot(&self) -> StatusSnapshot; }

// engine/supervisor.rs
impl Engine { pub fn status(&self) -> StatusHandle; }
```

Every status struct derives `Debug, Clone, PartialEq, Serialize`. `snapshot()` is synchronous and reads only memory.

**Status sources:**
- `state` is `Standby` without a session, else `PipelineState::run_state`.
- `polling` comes from each poller's last `PollReport`; `lag_ms` is `now − cursor`.
- `target` comes from the worker's `WorkReport` (`last_apply`, `skew`) and the time of its last unit that wrote rows. `agents` is empty until stage 5.
- `notifications` is refreshed by a status task every `STATUS_REFRESH` with `source.stats()`, on standby too. A failure is recorded in `Health` under `Status` and keeps the last value.
- `types` has one entry per mapped type.

**Control** (design 7.10). The control loop calls `control.next()`; an error is recorded in `Health` under `Control` and retried with the task backoff. The reply is sent only after the change is saved; if the save fails, the reply is the error and nothing changes.

| Command | With the lease | On standby |
|---|---|---|
| `Pause { reason }` | sets `paused` (replacing an earlier reason), saves, stops the session's loops, `notice(Paused)`; `Ok` | `Err("standby: this instance does not hold the lease")` |
| `Resume` | clears `paused`, saves, `notice(Resumed)`; `Ok` even if not paused. A halted pipeline stays halted | same error |
| `ClearError { error_id: Some(id) }` | unknown ID: `Err("no such error: {id}")`. Otherwise removes it, saves, `notice(ErrorCleared)`, resets `Health` for every task, and work resumes if nothing else halts | same error |
| `ClearError { error_id: None }` | clears every record the same way; `Ok` when there were none | same error |
| `Resync { key }` | the type must be mapped, else `Err("{type} is not mapped")`; a `Retrieve::None` type is `Err("resync its parent")`; otherwise publishes `Notification { source: Control, observed_at: now, delete_seen: false }` | same error |
| `RetryParked` | `source.unpark(token, None)`; `Ok` | same error |
| `Backfill { .. }`, `SweepNow` | `Err("not available: backfill and sweeps are not built yet")` | same error |
| `Shutdown` | replies `Ok`, then the engine shuts down as it does for the `shutdown` future | the same |

- [ ] **Step 1: Write the failing tests** (the `Rig` of Task 9, with `control_channel()`):
  - **Control:**
    - `pause_stops_work_and_resume_continues`: while paused an event is not synced and the lease is still held; after `Resume` it is. The observer holds `Paused` and `Resumed`.
    - `a_pause_survives_a_restart`.
    - `clearing_an_error_resumes_a_halted_pipeline`: halt it as in Task 9, fix the fault, `ClearError`; work resumes and the stored state has no errors.
    - `clearing_an_unknown_error_is_refused`.
    - `clearing_a_type_error_drains_its_backlog`.
    - `resync_fetches_the_entity_again`: no event; the row appears.
    - `resync_of_a_line_item_is_refused`.
    - `retry_parked_processes_parked_entities`.
    - `backfill_and_sweep_are_refused_for_now`.
    - `commands_on_standby_are_refused`: the second instance refuses `Pause`.
    - `a_failed_save_is_reported_and_changes_nothing`: the datastore fails once; `Pause` replies `Err`, and work goes on.
    - `the_shutdown_command_ends_run`.
  - **Status:**
    - `a_standby_snapshot`: `state == Standby`, `lease == None`, and `notifications` is filled after `STATUS_REFRESH`.
    - `a_running_snapshot`: after syncing one customer: `Running`; the lease token; `config.applied`; a `Customer` entry with `FIRST_GENERATION` and `halted: false`; `polling.v1` with a cursor; `target.last_write_at`; `stripe.last_ok_at`; `convergence_guaranteed == false`.
    - `a_halted_snapshot_lists_the_error`.
    - `a_rate_limit_shows_in_stripe_stats`.
    - `the_snapshot_serializes_without_entity_data`: the JSON of a running snapshot does not contain the customer's email.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 engine::`. Expected: the new tests FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): control handler and status snapshot`.

---

### Task 11: End to end against the mock

**Files:**
- Create: `crates/stripe-client/tests/common/mod.rs` (move `Lockstep`, `http` and the settings helper out of `live_path.rs`; add the truth comparison)
- Modify: `crates/stripe-client/tests/live_path.rs` (use `common`)
- Test: `crates/stripe-client/tests/engine_live.rs`

**Setup.** The HTTP client behind `bounded_stripe` and the throttle, a `SqliteStore` in memory for the datastore, lock and notifications, core's `MemoryTarget` on the lockstep clock with a table per mapping, and mappings for all seven types. The mock runs with `nested_list_page_size = 2`, so embedded lists are cut short. `api_rps` is high enough that no step waits on the throttle (the test drives steps one at a time).

**Driving.** Each simulated step of 5 s: `keeper.tick`, `poller.poll_once`, then `worker.work_once` until it reads nothing. A final phase quiesces the mock and keeps stepping for the settle age, the visibility lag, the delete recheck delay and the longest entity backoff.

**Comparison.** Copy the way `crates/stripe-mock/tests/reference_consumer/truth.rs` compares a synced object with the truth log (another crate's test code cannot be imported). The expected set is every object of a mapped type with a truth-log entry at or after the engine's first poll; earlier objects need a backfill (stage 4).
- A live object's row snapshot equals its latest state.
- A deleted object has no row (hard-delete tables).
- The target holds no row outside the expected set.
- **Children:** every child the truth holds under an expected parent has an equal row. A child row whose child was removed, or whose parent was deleted, is tolerated and counted; sweeps remove those (stage 4).

- [ ] **Step 1: Write the failing tests:**
  - `the_target_matches_the_truth_after_quiesce`: 2 simulated hours with visibility lag, same-second shuffle, 429s and 5xx on, stale reads off. The comparison holds, and nothing is parked.
  - `rows_never_regress_without_stale_reads`: in the same run, after every step, each row's truth version (the highest version whose state equals the row) is at least what it was.
  - `the_refetch_wait_covers_stale_reads`: `stale_read = { probability = 0.3, max_lag = "2s" }` and `refetch_wait = 5 s`. No row regresses, and the comparison holds.
  - `a_confirming_refetch_repairs_a_stale_write`: stale reads with `max_lag = "5s"`, `refetch_wait = 0`, `confirm_refetch_after = 10 s`. The comparison holds 30 s after quiesce. The same seed with the confirming refetch off leaves at least one row behind the truth, which shows the test bites; pick a seed where it does.
  - `a_killed_holder_is_repeated_by_the_next` (design 11): instance A applies a unit and is dropped before it acknowledges; B takes over on the same store. The comparison holds, and the `written` event IDs B sends for that unit equal A's.
  - `the_engine_runs_end_to_end`: a whole `Engine::run` with `long_poll = 0`. A pump task advances the lockstep clocks 250 ms at a time, yielding in between. Within 60 s of real time: a customer created through `mock.create_customer` has a row; its update shows; its delete removes the row; `StatusHandle::snapshot()` says `Running`; a `Shutdown` command ends `run`.
  - Each run prints the largest `stats().pending` it saw. Put the number in the task report; Task 12 needs it.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-client -j 4 --test engine_live`. Expected: FAIL if anything in Tasks 1 to 10 disagrees with the mock. Fix it in the owning task's code, with a regression test there.
- [ ] **Step 3: Run** the full `cargo test --workspace -j 4`. Expected: PASS. fmt, clippy.
- [ ] **Step 4: Commit** `test(stripe-client): engine live path end to end against the mock`.

---

### Task 12: Bring the spec up to date

**Files:**
- Modify: `docs/superpowers/specs/2026-12-02-sync-engine-architecture-design.md`
- Modify: `CLAUDE.md` (the `ductkit-core` layout line gains `engine`: the lease keeper, throttle, pollers, worker, supervisor, status and control)

- [ ] **Step 1: Section 13.** Say that stage 3b is built.
- [ ] **Step 2: Section 12.** Add a group "Decided while building stage 3b" with D1 to D8 from the top of this plan, each marked as awaiting confirmation unless the plan's reviewer confirmed it, and with any change made while building.
- [ ] **Step 3: Section 15.1.** Check each item against the code. Delete the ones that are done. Nothing may remain under 15.1: an item that is not done moves to the stage that should pick it up, with the reason.
  - The four `pending` items of the SQLite store move to 15.6, with the backlog size Task 11 printed, unless that size showed a problem that was fixed here.
- [ ] **Step 4: Add what this stage deferred.** Start from this list, drop what turned out to be done, and add every item the task reports and reviews put off (Global Constraints).
  - **15.2 (stage 4):**
    - A child row whose child was removed from its parent, and the child rows of a deleted parent, stay until a sweep. The live path cannot find them: the target has no query by parent.
    - Generations are the constant `FIRST_GENERATION`; `WorkContext::generations` is the seam.
    - A type halted for longer than the offline threshold is only drained when its error is cleared; design 9.5 wants it backfilled.
    - A pipeline paused or halted for longer than the offline threshold relies on the poller's gap report when it resumes.
    - `Backfill` and `SweepNow` are refused.
    - Status has no backfill or sweep progress, and `convergence_guaranteed` is always false.
    - `Work` needs a variant for a list page, so backfill events have a stable identity.
  - **15.3 (stage 5):** `TargetStatus::agents` is always empty.
  - **15.4 (stage 6):** `last_webhook_at` is always `None`, and nothing emits `NotificationReceived`.
  - **15.5 (stage 9):** an `AccountDisconnected` answer defers and then parks the entity; the scope is not marked disconnected. Records naming a connected account are fetched in that scope whether or not Connect is on.
  - **15.6 (not tied to a stage):**
    - `CALL_TIMEOUT` is a constant (D4).
    - One slow fetch delays its whole batch (D6); a worker pool with in-flight exclusions is the alternative.
    - A confirming refetch delays a real notification for the same entity by up to `confirm_refetch_after`.
    - A rate-limit episode counts as attempts against `max_entity_attempts`, so a long one can park entities.
- [ ] **Step 5: Check** that every 15.1 item named in this plan's tasks is gone from the spec or has moved, and that no `(overdue)` mark remains on an item this stage fixed.
- [ ] **Step 6: Commit** `docs: record what stage 3b decided and left open in the engine design`.

---

## After this plan

Stage 4 builds backfill, generations and sweeps on `Worker`'s planning and apply path. It reads the pollers' `GapReport`s, adds the receiver-silence check, and takes its items from section 15.2 of the spec.
