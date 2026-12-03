# Sync engine stage 3a (talking to Stripe): implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task by task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The engine can hold a lease, learn and pin the platform account, call Stripe over HTTP within its rate limits, and poll v1 and v2 events into the notification store. It is proven against the Stripe mock.

**Architecture:**
- **The mock** gains `GET /v1/account`, so the platform has an ID (design rule 2).
- **A new crate `crates/stripe-client`** (`ductkit-stripe-client`) is the default HTTP implementation of core's `StripeApi`.
- **Core gains an `engine` module** with four parts:
  - a `Throttle` (the two token buckets of design 7.1, with live priority and a reserved background share);
  - a `LeaseKeeper` task;
  - platform-account resolution;
  - an `EventPoller` task.
- **The tasks are step functions** (`tick`, `poll_once`) wrapped by thin `run` loops, so tests drive them deterministically on a `FakeClock`.
- **Out of scope:** notification workers, apply, the supervisor, status and control (stage 3b), and backfill (stage 4). A gap is recorded in the datastore for stage 4 to act on.

**Tech Stack:** Rust 2024, tokio, reqwest 0.13, serde_json, chrono, async-trait. The mock's tests use axum.

**Spec:** `docs/superpowers/specs/2026-12-02-sync-engine-architecture-design.md`.
- Rules 2, 6, 7 and 8 (section 5).
- 7.1 (Stripe client), 7.5 (lock), 8 (settings), 9.1, 9.2 (event polling) and 9.7.
- Decisions 10, 14 and 19 (section 12).

Mock behaviour is in `docs/stripe-mock-spec.md`: 7.1 (headers and errors), 7.3 (lists), 7.4 (faults) and 8 (events). Core's existing pieces are binding:
- `ports/stripe.rs`, `ports/lock.rs`, `ports/notify.rs`, `ports/datastore.rs`;
- `rules/lease.rs`, `rules/cursor.rs`;
- `state/keys.rs`, `registry.rs`, `settings.rs`.

The reference fakes are `fakes/{stripe,lock,notify,datastore,clock}.rs`.

## Global Constraints

- **Every cargo command uses `-j 4`.** Higher job counts crash rustc on this machine.
- `cargo fmt --all` and `cargo clippy --workspace --all-targets -j 4 -- -D warnings` are clean before each commit.
- **Which tests to run:**
  - A task that does not touch `crates/stripe-mock` runs `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. The mock's conformance suite takes about 10 minutes.
  - Task 1, which does touch the mock, and the final check run the full `cargo test --workspace -j 4`.
- Dependency versions are declared once in the root `[workspace.dependencies]` and referenced with `dep.workspace = true`.
- New crate: `cargo new --lib --vcs none --name ductkit-stripe-client crates/stripe-client`, then switch its metadata to workspace inheritance. Add one line for it under Project in `CLAUDE.md`.
- `ductkit-core` must not depend on `ductkit-stripe-mock`, not even as a dev-dependency. Tests that need the mock live in `crates/stripe-client/tests/`.
- **The mock's replay digest stays unchanged.** `default_config_replays_phase_8_run` (`PHASE_8_TRUTH_SHA256`) must stay green with the same constant. The new endpoint and config key only render; they never draw RNG or write truth.
- Engine code reads time only through `Clock`, never `SystemClock` directly. Tests use `FakeClock`.
- Every Stripe request for a connected scope sends `Stripe-Context: <acct>`, never `Stripe-Account` (design rule 2; the mock rejects `Stripe-Account` on v2).
- **Stripe-Version:**
  - Retrieve and list send `Stripe-Version` from the request's `api_version`.
  - Event list requests send none, since the engine reads only event metadata.
  - `GET /v1/account` sends none.
- Work on branch `feat/engine-live-3a`, created in place from `main` (no worktrees). Commit messages end with the `Co-Authored-By` trailer of the model writing the commit.

## Review Focus

1. **An event that becomes visible after a newer one did, within the settle age.** It is still published on a later poll. The cursor never moves past it before it has settled (Task 5).
2. **The same event read on several polls, or on two pages of one poll.** It is published once per process. After a restart the events ahead of the cursor are published again, which is harmless (Task 5).
3. **The lease is lost while a poll is under way,** so the cursor write is `Fenced`. The cursor does not move, and the poller reports `Fenced` and stops. A poller whose lease keeper is on standby, or before `writable_from`, does nothing (Tasks 2 and 5).
4. **Stripe failures each map to the right error:**
   - 429 with `Retry-After`, a 5xx with `Stripe-Should-Retry`, a held or reset connection, and a malformed body;
   - a 404 versus a deleted stub;
   - `account_invalid` versus an ordinary 403.

   Each maps to the right `PortErrorKind` or `Retrieved` variant, and none panics (Task 4).
5. **A key that now belongs to a different account than the one stored on the first run.** Resolution reports a halting mismatch and writes nothing (Task 3).

---

### Task 1: `GET /v1/account` in the mock

**Files:**
- Modify: `crates/stripe-mock/src/config.rs` (key `[api] platform_account`)
- Modify: `crates/stripe-mock/src/api/accounts.rs` and `src/api/mod.rs` (route)
- Modify: `crates/stripe-mock/src/model/account.rs` if the platform account needs its own render function
- Modify: `docs/stripe-mock-spec.md` sections 4 (key), 7.2 (endpoint) and 17 (one decision line)
- Test: `crates/stripe-mock/tests/platform_account.rs`

**Behaviour:**
- **The new key:** `[api] platform_account`, a string. Its default is `acct_1PlatformMock000`, which is `acct_` plus 16 alphanumerics.
  - A value not matching `^acct_[A-Za-z0-9]{16}$` is a config error naming the key.
  - So is a value equal to any connected account's ID; check this wherever connected IDs are known, or document that they cannot collide because of their format.
- **The endpoint:** `GET /v1/account` with no account header returns the platform's `account` object. It conforms to the pinned schema (`assert_conforms`), and its `id` is the configured value.
  - With `Stripe-Context` or `Stripe-Account` naming a connected account, it returns that account, rendered exactly as `GET /v1/accounts/{id}` renders it. This matches real Stripe.
  - The usual header rules (section 7.1) still apply, so a disconnected account gets 403 `account_invalid`.
- The endpoint draws no RNG and writes nothing.

- [ ] **Step 1: Write the failing tests** in `tests/platform_account.rs`:
  - `the_platform_account_is_served`: default config, `GET /v1/account`. Expect 200, `id == "acct_1PlatformMock000"`, `object == "account"`, and the body conforms.
  - `the_platform_account_id_is_configurable`: `[api] platform_account = "acct_ABCDEFGHIJKLMNOP"` is served as the `id`.
  - `a_malformed_platform_account_is_a_config_error`: `"acct_short"` makes `Config::from_toml_str` fail, with an error naming `api.platform_account`.
  - `a_connected_header_returns_that_account`: with `connect = true` and one connected account, `GET /v1/account` with `Stripe-Context: <acct>` equals `GET /v1/accounts/<acct>`.
  - `an_unknown_key_is_401`: a request with a key that isn't configured gets 401.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-mock -j 4 --test platform_account`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the full `cargo test --workspace -j 4`. Expected: PASS, including `default_config_replays_phase_8_run` with the same digest and the conformance suite. fmt, clippy.
- [ ] **Step 5: Commit** `feat(stripe-mock): GET /v1/account serves the platform account`.

---

### Task 2: Lease keeper

**Files:**
- Create: `crates/core/src/engine/mod.rs` and `crates/core/src/engine/lease_keeper.rs`
- Modify: `crates/core/src/lib.rs` (`pub mod engine;`)

**Interfaces — Produces:**

```rust
// engine/lease_keeper.rs
#[derive(Debug, Clone, PartialEq)]
pub enum LeaseStatus {
    Standby,
    Held { lease: Lease, writable_from: Timestamp, deadline: Timestamp },
}
impl LeaseStatus {
    /// The token, if held and `writable_from <= now < deadline`.
    pub fn token_at(&self, now: Timestamp) -> Option<FencingToken>;
}

pub struct LeaseKeeper { /* lock, clock, pipeline, holder, status tx */ }
impl LeaseKeeper {
    pub fn new(lock: Arc<dyn Lock>, clock: Arc<dyn Clock>, pipeline: PipelineId, holder: String) -> Self;
    pub fn status(&self) -> tokio::sync::watch::Receiver<LeaseStatus>;
    /// One step. Takes the lease settings at call time (they apply at once, design 8).
    /// Returns how long to sleep before the next step.
    pub async fn tick(&mut self, lease: &LeaseSettings) -> Duration;
    /// `tick` in a loop until `shutdown` resolves, then `release`s a held lease.
    pub async fn run(self, settings: Arc<dyn ConfigProvider>, shutdown: impl Future<Output = ()> + Send);
    pub async fn release(&mut self);
}
```

**Behaviour.** Use `rules::lease::{write_deadline, first_write_not_before}`.
- **Standby:**
  - `acquire(ttl = lease.duration)`.
  - `Some(lease)` → `Held`, with `writable_from = first_write_not_before(acquired_at, margin, previous_released_cleanly)` and `deadline = write_deadline(expires_at, margin)`. The next tick is at `duration / 3`.
  - `None` or an error → stay on standby. Retry after `duration / 4`.
- **Held:**
  - If `now >= deadline`, publish `Standby` first; a renew may still win the lease back.
  - Otherwise `renew`. On success, update `expires_at` and `deadline` and tick again after `duration / 3`.
  - `Fenced` → `Standby`, retry after `duration / 4`.
  - A transient error keeps `Held` and retries after `duration / 10`.
  - The work deadline is never extended without a successful renew.
- **`run`:**
  - It reads `settings.current().await?.settings.lease` on every tick. If settings can't be read, it keeps the last lease settings it had, and stays on standby if it never had any.
  - It sleeps on the clock between ticks, and on shutdown calls `release` and publishes `Standby`.

- [ ] **Step 1: Write the failing tests** (unit tests in `lease_keeper.rs`). Use `FakeClock`, core's `MemoryLock` and `LeaseSettings { duration: 30 s, margin: 5 s }`:
  - `a_free_lock_is_taken_and_writable_after_a_clean_start`: after one tick the status is `Held`, `writable_from == acquired_at` (a new pipeline counts as clean), and `deadline == acquired_at + 25 s`. `token_at(now)` is `Some`.
  - `after_an_unclean_handover_the_new_holder_waits_one_margin`:
    - Keeper A holds the lease; let it expire without a release.
    - Keeper B's tick takes over with `writable_from = acquired_at + 5 s`.
    - `token_at` is `None` before that and `Some` after it.
  - `renewals_keep_the_lease_and_move_the_deadline`: tick at 0 s, 10 s and 20 s. The token is unchanged, the deadline grows, and the tick returns 10 s.
  - `a_failing_renew_goes_to_standby_at_the_deadline`:
    - Make `MemoryLock` fail transiently: `faults().fail_next(100, PortError::new(PortErrorKind::Unavailable, "down"))`.
    - Before the deadline the status stays `Held` and `tick` returns 3 s.
    - At or past the deadline the status is `Standby` and `token_at` is `None`.
  - `a_taken_over_lease_is_fenced_to_standby`: A holds the lease and expires; B acquires; A's next tick is `Standby`.
  - `release_on_shutdown_is_a_clean_handover`: `release()`, then a new keeper acquires with `writable_from == acquired_at`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 engine::lease_keeper`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): lease keeper task`.

---

### Task 3: Throttle and platform-account resolution

**Files:**
- Create: `crates/core/src/engine/throttle.rs` and `crates/core/src/engine/account.rs`
- Modify: `crates/core/src/engine/mod.rs`

**Interfaces — Produces:**

```rust
// engine/throttle.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane { Live, Background }

/// Rate limits from `Limits`, enforced on the engine clock. Clones share state.
#[derive(Clone)]
pub struct Throttle { /* clock, buckets */ }
impl Throttle {
    pub fn new(clock: Arc<dyn Clock>, limits: &Limits) -> Self;
    /// Takes effect at once (design 8).
    pub fn set_limits(&self, limits: &Limits);
    /// A `StripeApi` whose retrieve/list draw from `lane` and whose events/account draw
    /// from the events bucket.
    pub fn stripe(&self, inner: Arc<dyn StripeApi>, lane: Lane) -> Arc<dyn StripeApi>;
}

// engine/account.rs
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AccountError {
    #[error("stripe: {0}")] Stripe(PortError),            // transient or permanent per its class
    #[error("store: {0}")] Store(PortError),
    #[error("key belongs to {fetched}, settings expect {expected}")]
    Mismatch { expected: AccountId, fetched: AccountId }, // halts
    #[error("the key may not read its account and no expected_account is set")]
    Unknown,                                              // halts
    #[error("pipeline was first run for {stored}, key now belongs to {now}")]
    Changed { stored: AccountId, now: AccountId },        // halts
}
impl AccountError { pub fn halts(&self) -> bool; }

/// Design rule 2. Needs a writable lease: stores the ID on first run with `token`.
pub async fn resolve_platform_account(
    stripe: &dyn StripeApi,
    store: &dyn Datastore,
    expected: Option<&AccountId>,
    token: FencingToken,
) -> Result<AccountId, AccountError>;
```

**Throttle behaviour:**
- **General bucket R = `api_rps`, split into two buckets:**
  - **Live** has rate `R × (1 − backfill_reserved_share)`.
  - **Background** has rate `R × backfill_reserved_share`.
  - Each has a burst of one second of its rate, with a minimum capacity of one token.
- **How a request takes a token:**
  - A request takes from its own lane's bucket first.
  - Otherwise it borrows from the other lane's bucket, but only while that lane has no waiter. This lets unused capacity flow either way, while Background is guaranteed its share.
  - Otherwise it waits on the clock for the earliest refill.
- **Events:** `events()` and `account()` draw from a separate events bucket at `events_rps`.
- **Rate limited by Stripe:** an `Err` with kind `RateLimited { retry_after }` from the inner client blocks every bucket until `now + retry_after`, or 1 s when it is `None`. The error is still returned to the caller.
- **Rates of zero or less:** settings validation already forbids them (`settings.rs`). The throttle treats any such rate as 1 per second rather than panicking.

**Account behaviour (rule 2):**
- `stripe.account()` returns `Ok(id)`:
  - if `expected` is `Some(e)` and `e != id`, return `Mismatch`;
  - otherwise the resolved ID is `id`.
- It returns `Err` of kind `NotPermitted`: use `expected` if set, otherwise return `Unknown`.
- Any other `Err` is `Stripe(e)`.
- Then read `keys::PIPELINE_ACCOUNT`. If a stored ID differs, return `Changed` and write nothing. If none is stored, write it with `token` (JSON string). `Store(e)` wraps datastore errors, including `Fenced`.
- `halts()` is true for `Mismatch`, `Unknown` and `Changed`, and for `Stripe` or `Store` errors of permanent class other than `Fenced`.

- [ ] **Step 1: Write the failing tests** (unit tests; `FakeClock`, core's `FakeStripe` and `MemoryDatastore`).
  - **Throttle tests:**
    - `live_calls_are_spaced_at_the_live_rate`: `api_rps = 10`, share 0.2, so Live runs at 8/s.
      - After the burst, 16 Live retrieves need about 2 s of fake time.
      - Run them concurrently. A driver task advances the clock 10 ms at a time until all have finished, and records the fake time spent.
    - `background_keeps_its_share_under_live_load`: with continuous Live demand, Background still completes about 2/s, within ±1 over 5 s.
    - `idle_capacity_flows_to_the_other_lane`: with no Live demand, Background runs at about 10/s.
    - `a_429_pauses_every_bucket`:
      - `FakeStripe` faults return `RateLimited { retry_after: Some(3 s) }` once.
      - The next call of any lane does not reach the inner client before fake time + 3 s. Use `FakeStripe::requests()` to check.
    - `new_limits_apply_at_once`: `set_limits` from 1/s to 100/s shortens the next waits.
  - **Account tests:**
    - `the_fetched_account_is_stored_on_first_run`.
    - `a_mismatch_with_expected_halts`.
    - `not_permitted_falls_back_to_expected`.
    - `not_permitted_without_expected_is_unknown`.
    - `a_changed_account_halts_and_writes_nothing`: store `acct_A`, have the key return `acct_B`, expect `Changed`, and the stored value is still `acct_A`.
    - `a_transient_stripe_error_does_not_halt`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 engine::`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): throttle with live priority and platform account resolution`.

---

### Task 4: HTTP Stripe client

**Files:**
- Create: crate `crates/stripe-client`, with `src/lib.rs`, `src/errors.rs` and `src/events.rs`
- Modify: root `Cargo.toml` (`ductkit-stripe-client` path dependency), `CLAUDE.md`
- Test: `crates/stripe-client/tests/against_mock.rs`. Its dev-dependencies are `ductkit-stripe-mock`, `ductkit-core` with `test-util`, and `tokio`.

**Interfaces — Produces:**

```rust
pub struct HttpStripeConfig {
    pub base_url: String,          // "https://api.stripe.com" in production; the mock's api_url() in tests
    pub key: SecretRef,
    pub request_timeout: Duration, // default 30 s
}
pub struct HttpStripe { /* reqwest::Client, config, secrets */ }
impl HttpStripe {
    pub fn new(config: HttpStripeConfig, secrets: Arc<dyn Secrets>) -> Result<Self, PortError>;
}
impl StripeApi for HttpStripe { .. }
```

**Behaviour:**
- **The key** is fetched with `secrets.get(&config.key)` on every request (design 9.7; the caching wrapper sits in front). On a 401 the client calls `secrets.report_rejected` with that secret's version, then returns `Unauthorized`.
- **Requests:**
  - `account()` is `GET /v1/account`.
  - `retrieve` uses `registry::info(kind).retrieve`. `Retrieve::None` is `Invalid`.
  - `list` uses `registry::info(kind).list`:
    - **`TopLevel`:** its path and params, plus `limit` and `starting_after = cursor`.
    - **`OfParent`:** the path with `{parent}` replaced. A missing `parent_id` is `Invalid`.
    - `next_cursor` is the last item's `id` when `has_more` is true.
  - **v1 events:** `GET /v1/events` with `limit`, `created[gte]` (unix seconds) and `starting_after`.
  - **v2 events:** `GET /v2/core/events` with `limit` and `created[gte]` (RFC 3339) on the first page. On later pages the cursor is the `page` token taken from `next_page_url`, sent as `page=…` alone.
- **Event hints:**
  - **v1:** `object` and `object_id` come from `data.object.object` and `data.object.id`. `account` is the `account` field.
  - **v2:** `object` and `object_id` come from `related_object.type` and `.id`. `account` is `context`.
  - An event with no related object is left out of `events` (the v2 `v2.core.account.*` events).
  - `created` becomes a `Timestamp`.
- **Retrieve outcomes:**
  - 200 with `deleted: true` is `DeletedStub`.
  - 200 otherwise is `Live`.
  - 404 with code `resource_missing` is `NotFound`.
- **Error mapping** (`errors.rs`, one function from status, headers and body to `PortError`):

  | Response | `PortErrorKind` |
  |---|---|
  | 401 | `Unauthorized` |
  | 403 with code `account_invalid` | `AccountDisconnected` |
  | other 403 | `NotPermitted` |
  | 429 | `RateLimited { retry_after }`, from `Retry-After` seconds if present |
  | 5xx, or `Stripe-Should-Retry: true` | `Unavailable` |
  | other 4xx | `Invalid` |
  | reqwest timeout | `Timeout` |
  | connect or reset error | `Unavailable` |
  | a body that is not the expected JSON | `Other` |

  The error message includes `Request-Id` when present.
- **TLS:** the workspace's `reqwest` has default features off. This crate enables reqwest's rustls TLS feature; check its exact name in reqwest 0.13's manifest and record it in the report.

- [ ] **Step 1: Write the failing tests:**
  - **Unit tests in `errors.rs`,** one per table row.
  - **In `tests/against_mock.rs`,** each starting the mock with `MockStripe::start` and the `sk_test_mock` key, with a fake `Secrets` from core's fakes holding that key:
    - `account_returns_the_platform_id`: `acct_1PlatformMock000`.
    - `retrieve_live_deleted_and_missing`:
      - Live for an existing customer.
      - `DeletedStub` for a customer deleted through the mock's control action.
      - `NotFound` for `cus_nope`.
    - `list_pages_through_customers`: limit 2 pages through every customer exactly once, compared with the mock's state.
    - `subscription_items_list_per_parent`: `OfParent` with `parent_id`.
    - `v1_and_v2_events_page_and_filter_by_created`:
      - After the mock generates history, paging `created_gte = T` through both streams returns every event visible at or after `T`, exactly once.
      - The v1 and v2 counts match.
    - `connected_scope_sends_stripe_context`: with `connect = true`, a connected customer is retrieved in `Scope::Connected`. A disconnected account gives `AccountDisconnected`.
    - `faults_map_to_transient_errors`:
      - With `[api]` fault rates forcing 429, the client returns `RateLimited` and the call never panics.
      - With 5xx forced, it returns `Unavailable`.
      - With a reset forced, it returns `Unavailable`.
      - With a timeout forced and `request_timeout = 1 s`, it returns `Timeout` within 3 s.
      - Use the mock's fault config keys from its spec section 4 `[api]`.
    - `an_unknown_key_reports_the_rejection`: with a bad key, the result is `Unauthorized` and the fake `Secrets` recorded one `report_rejected`.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-client -j 4`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(stripe-client): HTTP implementation of StripeApi`.

---

### Task 5: Event poller

**Files:**
- Create: `crates/core/src/engine/poller.rs`
- Modify: `crates/core/src/state/keys.rs` (add `gap_report`), `crates/core/src/engine/mod.rs`

**Interfaces — Produces:**

```rust
// state/keys.rs
/// `gap/{account|platform}` — a scope that needs a backfill (read by stage 4).
pub fn gap_report(scope: &Scope) -> StoreKey;

// engine/poller.rs
/// Stored at `keys::event_cursor(scope, stream)` as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CursorRecord { pub created: Option<Timestamp>, pub polled_at: Timestamp }
/// Stored at `keys::gap_report(scope)` as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GapReport { pub detected_at: Timestamp, pub last_polled_at: Timestamp, pub stream: EventStream }

#[derive(Debug, Clone, PartialEq)]
pub struct PollReport { pub published: usize, pub cursor: Option<Timestamp>, pub gap: bool }

pub struct EventPoller { /* stream, scope, platform account, stripe, notifications sink, store, clock, seen: SeenEvents */ }
impl EventPoller {
    pub fn new(stream: EventStream, platform: AccountId, stripe: Arc<dyn StripeApi>,
               sink: Arc<dyn NotificationSink>, store: Arc<dyn Datastore>, clock: Arc<dyn Clock>) -> Self;
    /// One poll of the platform scope. `None` token: does nothing and returns `Ok(None)`.
    pub async fn poll_once(&mut self, token: Option<FencingToken>, settings: &Settings)
        -> Result<Option<PollReport>, PortError>;
    /// Sleeps `settings.schedule.poll_interval` between polls; takes the token from the
    /// lease status at each poll; stops on shutdown or a `Fenced` error.
    pub async fn run(self, lease: watch::Receiver<LeaseStatus>, settings: Arc<dyn ConfigProvider>,
                     shutdown: impl Future<Output = ()> + Send) -> Result<(), PortError>;
}
```

**Behaviour:** only the platform scope; connected-account polling is stage 9. `EVENT_RETENTION` is a constant, 30 days.
1. Read the `CursorRecord`.
2. **No record yet:** write `CursorRecord { created: Some(now), polled_at: now }` and publish nothing. Events from before the first start are covered by the first backfill (stage 4).
3. **Gap check:** if `now − polled_at > min(thresholds.offline_backfill_after, EVENT_RETENTION)`:
   - write `GapReport` and reset the cursor to `{ created: Some(now), polled_at: now }`, both in one fenced `write`;
   - return `gap: true`;
   - clear `seen`, and publish nothing.
4. **Read events:** page `events(created_gte = cursor.created, limit 100)` until `next_cursor` is `None`.
5. **Publish:**
   - Take each hint whose `object` maps through `registry::by_object` to a type in `settings.mappings`, and that `seen.insert` reports new.
   - Publish a `Notification`:
     - `key`: the hint's `account`, or `platform` if it is `None`; the kind; the `object_id`;
     - `source`: `PollV1` or `PollV2`;
     - `observed_at`: the hint's `created`;
     - `delete_seen`: `registry::is_delete_event(kind, event_type)`.
   - Publish in one batch per page, before moving on.
   - Hints for other objects are skipped, but their `created` still counts for the cursor.
6. **Advance:**
   - `new = rules::cursor::advance_cursor(cursor.created, all created, now, settle_age)`.
   - Write `CursorRecord { created: new, polled_at: now }` with the token, then `seen.prune(new)`.
   - This write comes only after every publish (rule 6).
7. **Errors:**
   - `Fenced` from the write is returned as is, so `run` stops.
   - Stripe and store errors are returned too; `run` logs them and retries after the interval.

- [ ] **Step 1: Write the failing tests** (unit tests; `FakeClock`, `FakeStripe`, `MemoryNotifications`, `MemoryDatastore`; settings from the stage 1 test helpers, with mappings for customer and invoice):
  - `the_first_poll_starts_the_cursor_at_now`.
  - `events_become_notifications_for_mapped_types`:
    - Push `customer.updated` for `cus_1` (platform, `account: None`), `invoice.paid` for `in_1`, and `payment_intent.created` (unmapped).
    - Notifications are pending for `(platform, customer, cus_1)` and `(platform, invoice, in_1)` only.
    - Their `source` is `PollV1`, their `observed_at` is the event's `created`, and `delete_seen` is false.
  - `a_delete_event_sets_delete_seen`: `customer.deleted`.
  - `the_cursor_waits_for_the_settle_age`:
    - `settle_age = 10 s`; events at now − 20 s and now − 2 s.
    - The cursor becomes now − 20 s.
    - The young event is published at once and not again on the next poll.
  - `a_late_visible_event_is_still_published` (Review Focus 1):
    - Poll with an event at t = 100.
    - Push an event with `created` t = 95 that became visible only now, while the cursor is still at or below 95 because of the settle age.
    - The next poll publishes it.
  - `a_restart_republishes_unsettled_events` (Review Focus 2): a new `EventPoller` on the same store publishes the young event again. That is expected; assert it happens once.
  - `a_lost_lease_does_not_move_the_cursor` (Review Focus 3):
    - Raise the store's fence bar with a higher token first.
    - `poll_once` returns `Err(Fenced)`.
    - The stored cursor is unchanged, and the notifications published before the write remain.
  - `no_token_no_work`: `poll_once(None, ..)` returns `Ok(None)` and makes no Stripe request (`FakeStripe::requests()` is empty).
  - `an_old_cursor_is_a_gap`:
    - The stored `polled_at` is now − (`offline_backfill_after` + 1 s).
    - The result has `gap: true`, a `GapReport` is stored, the cursor resets to now, and nothing is published.
  - `v2_events_use_the_v2_source`: stream `V2`, so `source` is `PollV2`.
- [ ] **Step 2: Run** `cargo test -p ductkit-core -j 4 engine::poller`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --workspace -j 4 --exclude ductkit-stripe-mock`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(core): event poller with settle-age cursor and gap reports`.

---

### Task 6: End to end against the mock

**Files:**
- Test: `crates/stripe-client/tests/live_path.rs` (add `ductkit-store-sqlite` as a dev-dependency)

**What it proves:** the 3a pieces together, against the mock:
- the HTTP client behind the throttle;
- the lease keeper on a SQLite store;
- account resolution;
- the v1 and v2 pollers.

They run on the mock's virtual clock, with event visibility lag on.

**Clock:**
- A test helper `Lockstep { mock: MockStripe, clock: FakeClock }`. Its `advance(d)` calls `mock.advance_to(mock.now() + d)`, then `clock.advance(d)`.
- Start the `FakeClock` at the mock's start time, converted from `SimTime`.
- The engine clock and the mock's clock then agree, which the settle age needs (design 14: how the clock is driven is left to the builder; this is the ruling).

- [ ] **Step 1: Write the failing tests:**
  - `polling_sees_every_change_once_settled`:
    - Config: platform only; `[events]` visibility lag and same-second shuffle on; customers, products, prices, subscriptions and invoices being generated; mappings for those five types.
    - A `SqliteStore` in memory.
    - One `LeaseKeeper` tick, then `resolve_platform_account`, which equals `acct_1PlatformMock000`.
    - Over 2 simulated hours in 30 s steps: tick the keeper, run `poll_once` for v1, `ack` every pending record (the fenced engine side) and collect its key.
    - Then quiesce the mock (generation off) and poll for settle age + lag more.
    - **Assert:** the set of collected keys equals the set of `(platform, type, id)` named by every truth-log event of those types. Read it from the mock's control API or event list.
    - **Assert:** the stored cursor is at most now − settle age.
  - `v2_polling_agrees_with_v1`: the same run polling v2 collects the same key set.
  - `a_second_instance_stays_on_standby`:
    - Two lease keepers on one `SqliteStore` file. Only the first is `Held`.
    - The second's `poll_once(status.token_at(now))` does nothing.
  - `rate_limits_hold_under_polling`: with `events_rps = 2`, the mock's request log, or a counting `StripeApi` wrapper, shows at most 2 event requests per simulated second after the burst.
- [ ] **Step 2: Run** `cargo test -p ductkit-stripe-client -j 4 --test live_path`. Expected: FAIL if anything in Tasks 1–5 disagrees with the mock. Fix it in the owning task's code, with a regression test there.
- [ ] **Step 3: Run** the full `cargo test --workspace -j 4`. Expected: PASS. fmt, clippy.
- [ ] **Step 4: Commit** `test(stripe-client): live path end to end against the mock`.

---

## After this plan

Stage 3b builds the notification workers, the fetch, project and apply path (rules 3, 4, 8 and 9), the supervisor, status and control. Its tasks are driven by the `LeaseKeeper` status and these pollers, and it is verified end to end with core's fake target. Stage 4 reads the `GapReport`s and adds the receiver-silence check of design 9.2.
