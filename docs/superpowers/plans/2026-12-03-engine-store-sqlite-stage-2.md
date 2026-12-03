# Sync engine stage 2 (SQLite store): implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task by task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A new crate `ductkit-store-sqlite` implements `Datastore`, `Lock`, `NotificationSink` and `NotificationSource` on SQLite, as a file or in memory (the ephemeral variant), and passes core's `contract::datastore::run`, `contract::lock::run` and `contract::notify::run`.

**Architecture:**
- **One type covers all four ports.** `SqliteStore` holds one `rusqlite::Connection` behind `Arc<Mutex<_>>`, and every port method runs on `tokio::task::spawn_blocking`. Clones share the connection.
- **Each port reuses core's rules.** A notification call reads the record row, applies `rules::notify::{merge, ack, apply_defer, apply_park}` in Rust and writes it back, all in one transaction, so the semantics are exactly those of core's `MemoryNotifications`. The fakes in `crates/core/src/fakes/` are the reference behaviour for every port.
- **Writes are serialized.**
  - Every write runs in a `BEGIN IMMEDIATE` transaction, so a fence check and the change it guards are atomic, even across processes sharing the file.
  - File databases use WAL mode, so webhook ingest in another process can publish while the engine reads.
- **One database file serves one pipeline.**
  - The datastore and notification fence bars are per file, as the port docs require ("one store instance serves one pipeline").
  - The lock table is still keyed by pipeline, because the lock contract checks that pipelines are independent.

**Tech Stack:** Rust 2024, tokio, rusqlite (`bundled`), async-trait, chrono, serde_json.

**Spec:** `docs/superpowers/specs/2026-12-02-sync-engine-architecture-design.md`, sections 6 (crates), 7.4 (datastore), 7.5 (lock) and 7.6 (notification store). The port traits are the binding interface: `crates/core/src/ports/{datastore,lock,notify}.rs`. Read their doc comments before any task, and the head of each contract suite in `crates/core/src/contract/`, which lists the extra requirements a store must meet.

## Global Constraints

- **Every cargo command uses `-j 4`.** Higher job counts crash rustc on this machine.
- `cargo fmt --all` and `cargo clippy --workspace --all-targets -j 4 -- -D warnings` are clean before each commit.
- Dependency versions are declared once in the root `[workspace.dependencies]` and referenced with `dep.workspace = true`. Add `rusqlite = { version = "0.43.0", features = ["bundled"] }` there.
- New crate: `cargo new --lib --vcs none --name ductkit-store-sqlite crates/store-sqlite`, then switch its metadata to workspace inheritance.
- `ductkit-store-sqlite` depends on `ductkit-core`. Core's fakes and contract suites come in as a dev-dependency: `ductkit-core = { workspace = true, features = ["test-util"] }`. Nothing depends on `ductkit-stripe-mock`.
- Every port error is a `PortError`:
  - SQLite busy or locked, and I/O errors, map to `Unavailable` (transient).
  - Anything else maps to `Other` (permanent): corruption, constraint and schema errors, a stored value that does not decode, a token or sequence beyond `i64::MAX`.
  - No port method panics on database errors.
- **Storage encodings:**
  - Timestamps are stored as INTEGER microseconds since the Unix epoch. The notify contract needs a microsecond round-trip.
  - `StoreKey`s are stored as BLOB UTF-8 bytes, so ordering and prefixes are byte order.
  - `Seq` and `FencingToken` are stored as INTEGER (i64) and compared in Rust as u64 after reading.
  - `EntityType` is stored with `as_str` and read back with `FromStr`.
- Work on branch `feat/store-sqlite`, created in place from `main` (no worktrees). Commit messages end with the `Co-Authored-By` trailer of the model writing the commit.
- **Out of scope here:**
  - the SQLite and Postgres *target* drivers (stage 5, in `crates/agent`);
  - engine tasks;
  - `GET /v1/account` in the mock;
  - a Postgres datastore.

## Review Focus

1. **A scan prefix with SQL wildcard characters (`%`, `_`) or non-ASCII text, or a key equal to the prefix.** `scan` returns exactly the keys whose bytes start with the prefix, in byte order. It uses a byte range, never `LIKE` (Task 2).
2. **Another process publishes while the engine long-polls `pending`.** Another process means another connection to the same file. The long-poll wakes within about 100 ms, not when `wait` runs out (Task 4).
3. **The database is busy beyond the busy timeout,** because another connection holds a write lock. The call fails with a transient `Unavailable` and changes nothing. It never panics and never returns a permanent error (Tasks 1 and 2).
4. **A file written by a newer schema version** (`user_version` above this build's). `open` fails with a permanent error naming both versions and writes nothing (Task 1).
5. **A restart.** All of these survive closing and reopening the file:
   - data and the fence bars;
   - lock tokens;
   - the last assigned sequence;
   - pending records.

   A reopened store still rejects old tokens, still issues greater tokens and sequences, and still holds the pending records (Tasks 2–4).

---

### Task 1: Crate, connection, schema and error mapping

**Files:**
- Modify: `Cargo.toml` (workspace dep `rusqlite`; `ductkit-store-sqlite = { path = "crates/store-sqlite" }`)
- Create: `crates/store-sqlite/Cargo.toml`, `crates/store-sqlite/src/lib.rs`, `src/schema.rs`, `src/error.rs`, `src/codec.rs`
- Test: unit tests in those files; `crates/store-sqlite/tests/open.rs`
- Modify: `CLAUDE.md` (Project list: one line for `crates/store-sqlite`)

**Interfaces — Produces:**

```rust
// lib.rs
pub struct StoreOptions {
    pub busy_timeout: Duration,        // default 5 s
    pub heartbeat_retention: Duration, // default 7 days (Task 4 uses it)
}
impl Default for StoreOptions { .. }

#[derive(Clone)]
pub struct SqliteStore { /* Arc<Mutex<Connection>>, Arc<dyn Clock>, StoreOptions, wake: Arc<tokio::sync::Notify> */ }

impl SqliteStore {
    /// Creates the file if missing, sets WAL and the busy timeout, migrates to SCHEMA_VERSION.
    pub fn open(path: &Path, clock: Arc<dyn Clock>, options: StoreOptions) -> Result<Self, PortError>;
    /// The ephemeral variant: a private in-memory database (no WAL).
    pub fn open_in_memory(clock: Arc<dyn Clock>, options: StoreOptions) -> Result<Self, PortError>;
    /// Runs `f` on the connection in a blocking task. Every port method goes through this.
    pub(crate) async fn with_conn<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, PortError> + Send + 'static,
    ) -> Result<T, PortError>;
}

// schema.rs
pub const SCHEMA_VERSION: i64 = 1;
pub(crate) fn migrate(conn: &mut Connection) -> Result<(), PortError>;

// error.rs
pub(crate) fn port_error(e: rusqlite::Error) -> PortError;   // classification above

// codec.rs
pub(crate) fn ts_to_db(t: Timestamp) -> i64;                 // micros
pub(crate) fn ts_from_db(micros: i64) -> Result<Timestamp, PortError>;
pub(crate) fn u64_to_db(v: u64, what: &str) -> Result<i64, PortError>; // > i64::MAX -> Other naming `what`
pub(crate) fn u64_from_db(v: i64, what: &str) -> Result<u64, PortError>; // < 0 -> Other
```

**Schema v1** (one migration, run in a transaction, then `PRAGMA user_version = 1`):

| Table | Columns | Notes |
|-------|---------|-------|
| `meta` | `name TEXT PRIMARY KEY, value INTEGER NOT NULL` | rows `fence_datastore`, `fence_notifications`, `last_seq` |
| `kv` | `key BLOB PRIMARY KEY, value BLOB NOT NULL` | `WITHOUT ROWID` |
| `leases` | `pipeline TEXT PRIMARY KEY, holder TEXT, token INTEGER, acquired_at INTEGER, expires_at INTEGER, released INTEGER` | the row stays after release; it carries the last token |
| `notifications` | `account TEXT, kind TEXT, id TEXT, seq INTEGER, first_pending_at INTEGER, last_observed_at INTEGER, delete_seen INTEGER, recheck INTEGER, attempts INTEGER, deferred_until INTEGER NULL, parked TEXT NULL, last_error TEXT NULL`, `PRIMARY KEY (account, kind, id)` | index on `(parked, first_pending_at, seq)` |
| `heartbeats` | `receiver TEXT, at INTEGER` | index on `at` |

- [ ] **Step 1: Write the failing tests.**
  - `tests/open.rs`:
    - `open_creates_a_file_at_the_current_schema_version`: open a temp file; `PRAGMA user_version` read through a second raw `rusqlite::Connection` is `SCHEMA_VERSION`, and `PRAGMA journal_mode` is `wal`.
    - `reopening_an_existing_file_keeps_it`: open, drop, open again; both succeed.
    - `a_newer_schema_is_refused`: set `user_version = SCHEMA_VERSION + 1` with a raw connection; `open` fails, `class() == Permanent`, and the message contains both version numbers. The file's `user_version` is unchanged afterwards.
    - `open_in_memory_needs_no_file`.
  - Unit tests in `error.rs`:
    - `SQLITE_BUSY` and `SQLITE_LOCKED` map to `Unavailable`;
    - `SQLITE_CONSTRAINT` and `SQLITE_CORRUPT` map to `Other`.

    Build each from `rusqlite::Error::SqliteFailure(ffi::Error::new(code), None)`.
  - Unit tests in `codec.rs`:
    - `ts_from_db(ts_to_db(t)) == t` for a timestamp with nonzero microseconds;
    - `u64_to_db(u64::MAX, "seq")` is `Other` and names `seq`;
    - `u64_from_db(-1, "token")` is `Other`.

  Temp files: use `tempfile = "3.27.0"` as a dev-dependency, declared in the root workspace deps.
- [ ] **Step 2: Run** `cargo test -p ductkit-store-sqlite -j 4`. Expected: FAIL (missing items).
- [ ] **Step 3: Implement** as specified. `with_conn` maps a panicked blocking task to `Other`. Set the busy timeout with `Connection::busy_timeout`.
- [ ] **Step 4: Run** `cargo test --workspace -j 4`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(store-sqlite): crate, schema v1, connection and error mapping`.

---

### Task 2: Datastore

**Files:**
- Create: `crates/store-sqlite/src/datastore.rs`
- Test: `crates/store-sqlite/tests/datastore.rs`

**Interfaces:**
- Consumes: Task 1's `with_conn`, `port_error`, `u64_to_db`/`u64_from_db`, the `kv` and `meta` tables.
- Produces: `impl Datastore for SqliteStore`.

**Behaviour:**
- **`write`:**
  - It runs in one `BEGIN IMMEDIATE` transaction and reads `fence_datastore`.
  - A lower token fails with `Fenced` and changes nothing, even for an empty batch. Otherwise it stores the token as the new bar and applies the ops in order.
  - Fence semantics match `MemoryDatastore::write`.
- **`scan`:**
  - It queries `key >= lower AND key < upper ORDER BY key LIMIT ?`, binding byte strings, where `lower` is the later of `prefix` and just after `after`.
  - `upper` is the prefix's bytes with trailing `0xFF` bytes removed and the last remaining byte incremented. There is no upper bound when the prefix is empty or all `0xFF`.
  - "After `after`" is strict: use `key > after` when `after >= prefix`.
- **`get`:** returns one entry per key in input order; a duplicate key gets a duplicate entry.

- [ ] **Step 1: Write the failing tests** in `tests/datastore.rs`:
  - `sqlite_datastore_passes_the_contract` (`#[tokio::test(flavor = "multi_thread", worker_threads = 4)]`): `contract::datastore::run(&store, FencingToken(1))` on a file store. A second test does the same on `open_in_memory`.
  - `a_failed_batch_changes_nothing`: a mid-batch failure, which the contract suite says each store must test itself. The port gives no way to provoke one, so the store gets a hidden fault hook, `#[doc(hidden)] pub fn fail_writes_after(&self, n: Option<usize>)`. It must be `pub` because integration tests cannot see `#[cfg(test)]` items. Once set, `write` applies `n` ops inside its transaction, then rolls back and returns `Other`.
    - Set `fail_writes_after(Some(2))`, then write a batch of three `Put`s with a valid token.
    - Expected: `write` errs, and the first two keys are still absent.
    - The fence bar is unchanged: a write with the previous bar's token still succeeds.
  - `scan_uses_byte_prefixes`: put keys `a%b/1`, `a_b/1`, `axb/1`, `é/1`, `é/2`, `é`, `f`.
    - `scan("a%b/")` returns only `a%b/1`.
    - `scan("a_b/")` returns only `a_b/1`.
    - `scan("é")` returns `é`, `é/1`, `é/2` in that order.
    - `scan("")` returns all seven in byte order.
  - `a_busy_database_is_transient`: open with `busy_timeout = 100 ms`. Hold `BEGIN EXCLUSIVE` on a raw second connection.
    - `write` fails with class `Transient` within 2 s.
    - After the raw connection rolls back, the same write succeeds.
  - `state_survives_reopen`: write with token 5, drop, reopen. The key is readable, `write(FencingToken(4))` is `Fenced`, and `write(FencingToken(5))` succeeds.
- [ ] **Step 2: Run** `cargo test -p ductkit-store-sqlite -j 4 --test datastore`. Expected: FAIL.
- [ ] **Step 3: Implement** `datastore.rs`.
- [ ] **Step 4: Run** `cargo test --workspace -j 4`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(store-sqlite): datastore with fenced batches and byte-prefix scans`.

---

### Task 3: Lock

**Files:**
- Create: `crates/store-sqlite/src/lock.rs`
- Test: `crates/store-sqlite/tests/lock.rs`

**Interfaces:**
- Consumes: Task 1's `with_conn`, the clock and the `leases` table.
- Produces: `impl Lock for SqliteStore`.

**Behaviour:** the same as `MemoryLock` (`crates/core/src/fakes/lock.rs`), with time from the store's `Clock`.
- Each call is one `BEGIN IMMEDIATE` transaction.
- **`acquire`:**
  - It returns `None` while a row is unreleased and unexpired.
  - Otherwise the token is the stored token + 1, or 1 for a new pipeline.
  - `previous_released_cleanly` is the row's `released` flag, or `true` for a new pipeline.
- **`renew`** succeeds only for the stored token while unreleased and unexpired; otherwise it is `Fenced`.
- **`release`** sets `released` only for the stored token while unexpired, and is `Ok` in every case.

- [ ] **Step 1: Write the failing tests** in `tests/lock.rs`:
  - `sqlite_lock_passes_the_contract`: a `FakeClock` (core `test-util`) passed as the store's clock, and `contract::lock::run(&store, |d| { let c = clock.clone(); async move { c.advance(d) } })`. Run it once on a file store and once in memory.
  - `two_stores_on_one_file_share_the_lock`: two `SqliteStore::open` on the same path with one shared `FakeClock`.
    - Store A acquires `p`, then B's acquire is `None`.
    - After A's lease expires (advance past TTL), B acquires with a greater token and `previous_released_cleanly == false`.
  - `concurrent_acquires_across_stores_grant_one_lease`: 8 tasks over 4 store instances on one file each try to acquire `p`. Exactly one gets `Some`.
  - `tokens_survive_reopen`: acquire and release, drop, reopen, acquire. The token is greater than the first one.
- [ ] **Step 2: Run** `cargo test -p ductkit-store-sqlite -j 4 --test lock`. Expected: FAIL.
- [ ] **Step 3: Implement** `lock.rs`.
- [ ] **Step 4: Run** `cargo test --workspace -j 4`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(store-sqlite): lease lock with fencing tokens`.

---

### Task 4: Notification store

**Files:**
- Create: `crates/store-sqlite/src/notify.rs`
- Test: `crates/store-sqlite/tests/notify.rs`

**Interfaces:**
- Consumes: Task 1's `with_conn`, `wake`, the codecs and the `notifications`, `heartbeats` and `meta` tables; core's `rules::notify::{merge, ack, AckOutcome, is_due, apply_defer, apply_park, becomes_due_at}`.
- Produces: `impl NotificationSink for SqliteStore`, `impl NotificationSource for SqliteStore`.

**Behaviour.** The reference is `MemoryNotifications` (`crates/core/src/fakes/notify.rs`).
- **`publish`:**
  - It runs in one transaction. For each item in order it increments `last_seq`, reads the entity's row, applies `merge` and upserts the row.
  - After the commit it calls `wake.notify_waiters()`.
- **`ack`, `defer`, `park` and `unpark`:**
  - The fence check uses `fence_notifications`, exactly as `Datastore::write` does.
  - They read each row, apply the core rule, then write the row back, or delete it on `AckOutcome::Cleared`.
  - Sequences in items are compared as u64 in Rust, so `Seq(u64::MAX)` needs no conversion.
- **`pending`:**
  - **Due records:** SQL selects rows with `parked IS NULL AND first_pending_at <= ? AND (deferred_until IS NULL OR deferred_until <= ?)`, minus the excluded kinds and accounts. The order is `first_pending_at, seq`. Rust then skips `exclude_keys` and stops at `limit`.
  - **`next_due_at`:** SQL selects the remaining unparked, not-due rows, again minus the excluded kinds and accounts, ordered by their due time in microseconds: `max(first_pending_at + (now − before), coalesce(deferred_until, 0))`. Rust skips `exclude_keys` and takes the first.
- **Long-poll:**
  - If nothing is due and `wait > 0`, register on `wake` before the first look, as the fake does.
  - Then loop until `wait` runs out. Each round waits for `wake` or 50 ms, whichever comes first, then reads `PRAGMA data_version`. Look again only if `wake` fired or `data_version` changed. Return as soon as a look finds due records.
  - This polling is how a publish from another connection or process wakes the engine. The query's `now` is fixed, so a look can only find new records through a publish.
  - Never hold the connection mutex while waiting.
- **`heartbeat`** inserts `(receiver, at)`, then deletes rows older than `at − heartbeat_retention`.
- **`longest_silence`** reads the heartbeats in `since..=now` in order and returns the same result as the fake.
  - A `since` older than the retention can report a longer silence than really happened. That causes at most an unneeded backfill.
  - Document this on `StoreOptions::heartbeat_retention`.
- **`stats`:** one aggregate query.

- [ ] **Step 1: Write the failing tests** in `tests/notify.rs`:
  - `sqlite_notifications_pass_the_contract`: `contract::notify::run(&store, FencingToken(1))` on a file store, then a second run on the same store from `FencingToken(1 + contract::notify::TOKENS_PER_RUN)`. A separate test does the same in memory.
  - `a_publish_from_another_connection_wakes_pending`.
    - Store A runs `pending` with `wait = 5 s` and nothing due.
    - 200 ms later, store B (same file) publishes one due notification.
    - A returns that record, and `pending` takes less than 1.5 s in total.
  - `pending_returns_after_wait_when_nothing_is_published`: with `wait = 300 ms` and nothing due, it returns an empty page after at least 300 ms and less than 1.5 s.
  - `old_heartbeats_are_pruned`: with `heartbeat_retention = 60 s`, heartbeat at t(0) and t(1000). A raw count of the `heartbeats` table is 1.
  - `pending_records_and_sequences_survive_reopen`:
    - Publish twice for one entity, then drop the store and reopen it.
    - `pending` returns the record with its sequence.
    - A new publish for another entity gets a greater sequence.
    - `ack(FencingToken(0))` after an earlier `ack(FencingToken(3))` is `Fenced`.
- [ ] **Step 2: Run** `cargo test -p ductkit-store-sqlite -j 4 --test notify`. Expected: FAIL.
- [ ] **Step 3: Implement** `notify.rs`.
- [ ] **Step 4: Run** `cargo test --workspace -j 4`. Expected: PASS. fmt, clippy.
- [ ] **Step 5: Commit** `feat(store-sqlite): notification store with cross-process long-poll`.

---

## After this plan

Stage 3 builds the engine's live path (polling, notifications, fetch, apply, supervisor, status, control) on these ports. It is verified against the mock with a fake target, and it adds `GET /v1/account` to the mock.
