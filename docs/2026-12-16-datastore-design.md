# Datastore: design

Date: 2026-12-16. Status: draft. Violet decided each open point on 2026-12-16, in the design conversation and in the walk-through of the open decisions. Section 8 lists the points that are still open.

The sync engine must keep a record of its work. The record has these parts:

- the objects that the engine must fetch,
- the position of the event poll,
- the progress of each backfill and sweep,
- the objects that Stripe deleted,
- the version of the mapping that wrote each table.

This design adds the host trait `DataStore`, which holds this record. The host implements it, as it implements `ConfigProvider`, `Relay` and `StripeApi`. The rows of the customer's tables stay in the customer's Postgres, which the engine reaches through the relay. Only the state of the engine is in the store.

The store also gives the engine a lease with a fencing token, so that only one engine writes at a time. It also holds a change log that the host's clients can subscribe to.

> **WARNING:** Five time settings in the engine's config can cause a loss of data with no error, if a value is wrong. Four of them must not be too short: the overlap of the event poll (section 4.7), the stale-read time S (section 4.7), the time T (section 4.6) and the minimum age of a tombstone (section 4.12). S must also be shorter than the overlap. The margin of an old watermark (section 4.7) must be shorter than the 30 days that Stripe keeps events. Nobody has measured the delays of Stripe for these settings yet. Measure them before you choose the values (section 8).

Each decision here has one of these marks:

- **[D]**: Violet decided it on 2026-12-16, in the design conversation or in the walk-through of the open decisions.
- **[A]**: Violet accepted it on 2026-12-16 with no objection, when Claude showed the full shape.
- **[C]**: a call made while writing. Section 9 lists each one.

## 1. Purpose

Violet asked for these properties: **[D]**

1. The engine writes a hint: an account, an object type and an object ID. The hint tells the engine that it must fetch the object and write it.
2. The engine reads the current hints, with a sequence number for each.
3. The engine defers a hint after an error. The store gives it back later.
4. The engine marks a hint as synced.
5. The store holds a hash of the mapping of each table. It also holds the time in the customer's Postgres when that hash became current. With these values, the engine finds the rows that an earlier generation of the mapping wrote.
6. The store holds the cursors and the state of the backfills, and whether each backfill is done.
7. The store holds tombstones. A tombstone prevents eventual consistency from reviving an object after its deletion.
8. The store holds a change log that clients can subscribe to.
9. The store gives a lease. The engine watches it, and stops if it does not hold the lease. While the store renews the lease, the fencing token does not change. The store renews the lease by itself.
10. The main write is one transaction. It can hold defers, marks, log entries and cursor moves together.
11. The host implements the store. The engine reads the time of the customer's Postgres through the relay.
12. Hints carry no snapshot of the object.
13. The store notifies the engine of new hints. A poll is only a fallback.
14. The host can add hints and undefer hints, with no fence.

## 2. Words

- **Key:** one Stripe object, as an account, an object type and an ID (`EntityKey`).
- **Hint:** a note that the engine must fetch the object of a key and write it. The store holds at most one hint for each key.
- **`seq`:** a number that the store gives to a hint. Each new hint for a key gives it a larger `seq`.
- **Due:** a hint whose `next_attempt_at` is now or earlier.
- **Deferred:** a hint that is not suspect, with `attempts > 0`, whose `next_attempt_at` is later than now.
- **404:** in this document, a 404 with the code `resource_missing` from a retrieve (`Fetched::NotFound` of the Stripe client). Another 404, for example for a route that Stripe does not know, gives a `Defer`. It is never proof of a deletion.
- **T:** the shortest time between the first 404 of a suspect hint and a 404 that is proof of a deletion. It is in the engine's config (section 4.6).
- **Suspect:** a hint whose fetch gave a 404, while the key had no tombstone. The object can be deleted, or the read can be stale. The store keeps the time since the first 404 (`suspect_for`).
- **In flight:** a key that a task of the engine holds now. Fetches and scans share one in-memory set of the keys in flight.
- **Lease:** the right to write to the store. One engine holds it at a time.
- **Fencing token:** the number of a lease. Each `commit` sends it, and the store rejects an old one.
- **Generation:** one version of the mapping of one table, with the time when it started.
- **Scan:** a backfill or a sweep. A scan lists all the objects of one type in one account.
- **Tombstone:** a record that Stripe deleted an object. Its time is `deleted_stripe`, a Stripe time. The `deleted_at` column of a row is a different value.
- **Change log:** the list of the writes that the engine made to the customer's tables.
- **`synced_at`:** the system column of the sync mapping that holds the time when the engine wrote the row (`docs/2026-12-11-sync-mapping-design.md`, section 4.2). The mapping can give it any column name. It becomes a required system column (section 8.1). **[D]**
- **Delete a row:** remove the row, or set its `deleted_at`, by the rules of the sync mapping design, section 5. If no row exists, the engine writes nothing, because hints carry no snapshot. **[D]** Today the sync mapping design, section 5, inserts a soft-deleted row from `data.object`. That section will change to match (section 8.1).

## 3. The API **[D]**

The trait and its types are in this section. Section 4 gives the rules of each part.

```rust
use std::collections::HashSet;
use std::time::Duration;
use tokio::sync::watch;

pub type StoreError = Box<dyn std::error::Error + Send + Sync>;

// --- Keys -------------------------------------------------------------------

/// The Stripe account that holds an object: `Platform`, or `Connected(AccountId)`.
/// `AccountId::new` checks the form of the ID (`acct_`, then ASCII letters,
/// digits or `_`). The datastore uses the type of the Stripe client, which gets
/// `PartialOrd` and `Ord` (section 8.1).
pub use ductkit_stripe_client::{Account, AccountId};

/// The type of a Stripe object, for example `checkout.session`. It is always a
/// type that `Resource::from_object` knows.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectType(String);

impl ObjectType {
    /// An error if `Resource::from_object` does not know `object`.
    pub fn new(object: impl Into<String>) -> Result<Self, UnknownObjectType>;
    pub fn as_str(&self) -> &str;
}

/// One Stripe object. It is the key of a hint, a tombstone and a change.
/// The order is (`account`, `object`, `id`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntityKey {
    pub account: Account,
    pub object: ObjectType,
    pub id: String,
}

// --- Times ------------------------------------------------------------------

/// A time from the customer's Postgres (`now()`), read through the relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PgTime(pub chrono::DateTime<chrono::Utc>);

/// A time from the store's own clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct StoreTime(pub chrono::DateTime<chrono::Utc>);

/// A Stripe time (`created`, or the `Date` header of a response), in Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct StripeTime(pub i64);

// --- Hints ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    pub seq: i64,
    pub key: EntityKey,
    /// The number of defers since the key last had no hint.
    pub attempts: u32,
    /// For a suspect hint: the time since the first 404, by the store's clock.
    /// None if the hint is not suspect.
    pub suspect_for: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingHints {
    /// The due hints that the engine can do now (section 4.1), ordered by
    /// (`next_attempt_at`, `seq`).
    pub hints: Vec<Hint>,
    /// The time until the next hint of the same set that is not due (deferred or
    /// suspect) becomes due, by the store's clock. None if no such hint exists.
    pub next_due: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredHint {
    pub key: EntityKey,
    pub seq: i64,
    pub attempts: u32,
    pub last_error: String,
    pub next_attempt_at: StoreTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuspectHint {
    pub key: EntityKey,
    pub seq: i64,
    /// The store's time of the first 404.
    pub suspect_since: StoreTime,
    pub next_attempt_at: StoreTime,
    /// The defers of the hint, for errors that are not a 404.
    pub attempts: u32,
    /// The error of the last defer. None if the hint has no defer.
    pub last_error: Option<String>,
}

// --- The lease --------------------------------------------------------------

/// The number of a lease. Each new lease gets a larger token than each earlier
/// lease, also after a restart of the store. The store never uses a token again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FencingToken(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseState {
    /// Another engine holds the lease.
    Waiting,
    /// This engine holds the lease. The token does not change while the store
    /// renews the lease.
    Held(FencingToken),
    /// This engine held the lease and lost it.
    Lost,
}

// --- The change log ---------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub key: EntityKey,
    pub kind: ChangeKind,
    /// `now()` of the Postgres transaction that wrote the row.
    pub at: PgTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Upsert,
    Delete,
}

// --- Event cursors, scans, generations and accounts -------------------------

/// The position of the event poll of one account (section 4.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventCursor {
    pub watermark: StripeTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ScanKind {
    Backfill(ObjectType),
    Sweep(ObjectType),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanState {
    /// The `starting_after` of the next page. None at the start.
    pub cursor: Option<String>,
    /// The Stripe time when the scan started.
    pub started_stripe: StripeTime,
    /// The Postgres time when the scan started.
    pub started_pg: PgTime,
    pub done: bool,
}

/// A SHA-256 of a canonical form of one resolved table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappingHash(pub [u8; 32]);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    pub hash: MappingHash,
    pub started_at: PgTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountStatus {
    Active,
    Deauthorized,
    Failing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRecord {
    pub id: AccountId,
    pub status: AccountStatus,
    /// The store's time of the last change of `status`.
    pub status_since: StoreTime,
}

// --- Batches ----------------------------------------------------------------

/// The ops of one `commit`.
#[derive(Debug, Clone)]
pub struct Batch(pub Vec<Op>);

#[derive(Debug, Clone)]
pub enum Op {
    AddHint(EntityKey),
    MarkSynced { key: EntityKey, seq: i64 },
    Defer { key: EntityKey, seq: i64, delay: Duration, error: String },
    Suspect { key: EntityKey, seq: i64, recheck_after: Duration },
    Tombstone { key: EntityKey, deleted_stripe: StripeTime },
    PruneTombstones { account: Account, object: ObjectType, before: StripeTime },
    Log(Change),
    SetEventCursor { account: Account, cursor: EventCursor },
    SetScan { account: Account, kind: ScanKind, state: ScanState },
    StartGeneration {
        table: String,
        object: ObjectType,
        accounts: ductkit_sync_mapping::Accounts,
        hash: MappingHash,
        started_at: PgTime,
    },
    /// Adds the account as `Active`. If the account is in the registry, it has no
    /// effect, and the outcome is `Superseded`.
    AddAccount { id: AccountId },
    SetAccount { id: AccountId, status: AccountStatus },
}

/// One outcome for each op, in the order of the batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpOutcome {
    Done,
    /// For `MarkSynced`, `Defer` and `Suspect`: the key got a new hint.
    /// For `AddAccount`: the account is already in the registry.
    Superseded,
}

#[derive(Debug)]
pub enum CommitError {
    /// The token is not the token of the current lease. The store applied nothing.
    Fenced,
    Store(StoreError),
}

// --- The trait --------------------------------------------------------------

#[async_trait::async_trait]
pub trait DataStore: Send + Sync + 'static {
    fn lease(&self) -> watch::Receiver<LeaseState>;
    fn hints(&self) -> watch::Receiver<()>;

    // Reads for the engine. They have no fence.
    async fn pending_hints(&self, limit: usize) -> Result<PendingHints, StoreError>;
    async fn event_cursor(&self, account: &Account) -> Result<Option<EventCursor>, StoreError>;
    async fn scan(&self, account: &Account, kind: &ScanKind) -> Result<Option<ScanState>, StoreError>;
    async fn generation(&self, table: &str) -> Result<Option<Generation>, StoreError>;
    async fn tombstones(&self, keys: &[EntityKey]) -> Result<HashSet<EntityKey>, StoreError>;
    async fn accounts(&self) -> Result<Vec<AccountRecord>, StoreError>;

    // The engine's write path. It is atomic and fenced.
    async fn commit(&self, fence: FencingToken, batch: Batch) -> Result<Vec<OpOutcome>, CommitError>;

    // The host's API. It has no fence. The host can use it while an engine runs.
    async fn add_hints(&self, keys: &[EntityKey]) -> Result<(), StoreError>;
    async fn undefer(&self, keys: &[EntityKey]) -> Result<(), StoreError>;
    async fn deferred(&self, after: Option<&EntityKey>, limit: usize) -> Result<Vec<DeferredHint>, StoreError>;
    async fn suspected(&self, after: Option<&EntityKey>, limit: usize) -> Result<Vec<SuspectHint>, StoreError>;
}
```

## 4. Behaviour

### 4.1 Hints **[D]**

The store holds at most one hint for each key. A new hint for a key with a hint does not add a row. It gives the hint a new `seq`. This is "coalescing".

`MarkSynced`, `Defer` and `Suspect` use compare-and-set on `seq`. Each one has an effect only if its `seq` is the current `seq` of the key. Else the outcome is `Superseded`. So when a new hint arrives during a fetch of its key, the hint stays due, and the engine fetches the key again. This is the main protection against a stale read.

| Event | `seq` | `next_attempt_at` | `attempts` |
| --- | --- | --- | --- |
| A key with no hint gets a hint | new | now | 0 |
| A key with a hint (due, deferred or suspect) gets a hint | new | now | no change. A suspect hint stays suspect, and its clock does not change. |
| `Defer` with the current `seq` | no change | store time + `delay` | + 1. A suspect hint stays suspect, and its clock does not change. |
| `Defer` with an old `seq` | no change | no change | no change (`Superseded`) |
| `Suspect` with the current `seq`, the hint is not suspect | no change | store time + `recheck_after` | no change. The store starts the clock of `suspect_for`. |
| `Suspect` with the current `seq`, the hint is suspect | no change | store time + `recheck_after` | no change. The clock does not change. |
| `Suspect` with an old `seq` | no change | no change | no change (`Superseded`) |
| `MarkSynced` with the current `seq` | the store removes the hint, also its suspect state | | |
| `MarkSynced` with an old `seq` | no change | no change | no change (`Superseded`) |
| `undefer` of a key with a hint | no change | the earliest value | no change. A suspect hint stays suspect. |
| `undefer` of a key with no hint | no effect | | |

The rules for `Op::AddHint` and for `add_hints` are the same. If two keys get `undefer`, `seq` sets their order, not the time of the `undefer`.

A hint retries forever. The store has no state for a hint that always fails. The engine increases `delay` with `attempts`, up to a maximum. **[D]** `Defer` takes a delay, not a time, so that only the store's clock decides when the hint is due. **[A]**

`pending_hints(limit)` returns at most `limit` due hints, ordered by (`next_attempt_at`, `seq`). It claims nothing, so it can return a hint again while the hint's key is in flight. **[D]** The engine skips the keys in flight. **[A]** If all the hints that it reads are in flight, the engine cannot see the hints after them. So the engine reads its concurrency plus the size of the set of keys in flight. Scans also put keys in the set, so the set can be larger than the concurrency. **[C]**

`pending_hints` and `next_due` skip the hints of a connected account whose status is not `Active` (section 4.9). Else these hints stay at the start of the queue and block the other hints. **[D]** They do not skip the hints of a connected account that is not in the registry. When the engine sees such a hint, it sends one request for the account. If the request succeeds, the engine commits `AddAccount`. `AddAccount` has no effect if another task added the account in the meantime, for example as `Deauthorized`. If it fails, the engine defers the hint and does not add the account. So a wrong ID in `add_hints` gives a deferred hint, not an account in the registry. **[C]**

Sometimes the store cannot read a stored hint, for example because `ObjectType::new` or `AccountId::new` rejects a stored value (section 5). Then the store skips that hint and reports the problem in its own logs. One bad row must not stop the queue. **[C]**

### 4.2 Notifications of hints

`hints()` gives a `watch` channel of `()`. **[D]** The store sends on it after each commit that makes a hint due now. These are `Op::AddHint`, `add_hints`, `undefer`, and `SetAccount` to `Active`. The last one makes skipped hints visible again. **[C]** The store sends only when the commit is visible to `pending_hints`. **[D]** It sends with `send_replace(())`. It does not use `send`, because `send` does not mark a change when no receiver exists. **[A]**

The store does not send for the other ops. A deferral or a suspect wait that ends causes no commit, so it causes no send. `next_due` covers both.

The engine's loop: **[C]**

1. Call `mark_unchanged` (or `borrow_and_update`) on the receiver.
2. Call `pending_hints`. Start the work for the keys that are not in flight. Remember if the read skipped a key that is in flight, or skipped hints because no slot was free.
3. Wait for the first of these:
   - `changed()` on the receiver,
   - `next_due`,
   - the poll interval,
   - if step 2 skipped a hint: a key leaves the set of keys in flight.
4. Go to step 1.

Step 1 is before step 2. A hint that arrives during the read marks the channel again, so the engine does not lose that wake-up. A hint for a key in flight gets `Superseded` at the end of the fetch, and no op notifies. The last item of step 3 covers this case. The poll interval is a fallback for a store that does not notify. It is in the engine's config.

`tokio::sync::Notify` cannot replace the `watch` channel. A `watch` channel keeps the "not seen" state. With `notify_waiters`, the engine loses a send that occurs between steps 2 and 3. **[C]**

### 4.3 The lease and the fence **[D]**

The store gets the lease, renews it and reports it on `lease()`. The engine does not renew it.

1. The engine waits until the state is `Held(token)`. While the state is `Waiting`, the engine does no work. So a second engine can wait as a standby, and the engine also waits while a store that just started gets the lease. The `CancellationToken` of `Engine::start` stops the wait. **[D]**
2. The engine watches the channel. If the state changes from `Held(token)`, the engine stops with the reason `LeaseLost`. It does not wait for the lease again. **[D]**
3. Each `commit` sends the token. If the token is not the token of the current lease, the store applies nothing and returns `CommitError::Fenced`. The engine then stops with the reason `LeaseLost`.

After a loss, the host can start a new engine. So each lease starts with a new engine and no old in-memory state. **[D]**

Each new lease gets a larger token than each earlier lease. The store never uses a token again, also after a restart. **[C]**

The fence protects only the store. An engine that lost the lease can still write a row to the customer's Postgres before it sees `Lost`. This window is acceptable. **[D]** A later hint or the next sweep corrects that row.

The reads and the host's API have no fence.

### 4.4 Batches **[D]**

`commit` is the only write path of the engine. A batch is a value, not an open transaction. So the store applies it in one round trip. It holds no transaction open while the engine waits for Stripe or for the relay. **[C]**

The store applies all the ops of a batch or none of them. The only exceptions are the compare-and-set of `MarkSynced`, `Defer` and `Suspect`, and `AddAccount`. An old `seq`, or an account that is in the registry, gives `Superseded`, not an error. The other ops still apply. `commit` returns one outcome for each op, in the order of the batch.

Examples of batches:

- One page of events: `AddHint` and `Tombstone` for the events that are not in the set of hinted events, and the second hints of the set (section 4.7). If a page has no event to hint, the engine commits no batch for that page.
- The end of an event walk: `SetEventCursor` (section 4.7).
- The end of a fetch: `MarkSynced` and `Log`, or `Defer`, or `Suspect`.
- One page of a scan: `SetScan`, with the ops for the rows of the page.

### 4.5 The order of writes **[A]**

The rows are in the customer's Postgres, and the state is in the store. No transaction covers both. So the engine uses this order:

1. Write the row through the relay.
2. Commit the batch with `MarkSynced` and `Log`.

If the engine stops between the two steps, the hint stays due. The engine fetches the object and writes the row again. This is safe because the write is idempotent. The other order is not safe: the log can then show a change that is not in the database.

### 4.6 Deletions and tombstones

The engine writes a tombstone only when it has clear proof of a deletion: **[C]**

- a `*.deleted` event, with `deleted_stripe` = the `created` of the event,
- a `deleted: true` object from a fetch, with `deleted_stripe` = the `Date` header of the response,
- a 404 for a suspect hint with `suspect_for` of T or more, with `deleted_stripe` = the `Date` header of that response. **[D]**

A 404 is not clear proof. A stale read can give a 404 for a live object, for example soon after Stripe creates it (`docs/2026-12-06-stripe-mock-v2-design.md`, section 10, "stale read"). The read can be stale also when the row is in the table. Most types that Stripe can delete give a 404 after the deletion, not a `deleted: true` object. Examples are `product`, `invoice` and `invoice_item`. So a 404 needs a rule. The engine uses the suspect state of the hint (section 4.1). **[D]**

T is in the engine's config.

> **WARNING:** T must be longer than the longest stale read of Stripe. If T is too short, a stale read gives a tombstone for a live object. The engine then deletes the row of that live object, and reports no error. While the tombstone stays, each hint for that object deletes the row again. After `PruneTombstones` removes the tombstone, the next hint or sweep writes the row again. Nobody has measured the stale reads of Stripe yet (section 8).

After a 404, the engine does these steps:

1. Check `tombstones([key])`. If the key has a tombstone, the 404 is proof. Delete the row, and commit `MarkSynced`, with `Log(Delete)` if a row changed.
2. Else, if the hint is suspect and `suspect_for` is T or more, the 404 is proof. Commit `Tombstone`, delete the row, and commit `MarkSynced`, with `Log(Delete)` if a row changed.
3. Else, commit `Suspect`. Its `recheck_after` is T minus `suspect_for`, or T for a hint that is not suspect. Change nothing in the table.

If a later fetch finds the object, the engine writes the row and commits `MarkSynced`. This removes the hint, and so the suspect state also ends. An error that is not a 404 gives a `Defer`, and the suspect clock continues.

A new hint for a suspect key keeps the clock. Else each new event or each sweep starts the time T again, and a 404 never becomes proof.

Step 2 writes the tombstone and deletes the row in two writes, as in section 4.5. The task that holds the key writes this tombstone, so it needs no `AddHint` (the rule below).

A stale read can also revive a deleted object. Examples are a fetch soon after the deletion, and a scan that listed the object before the deletion. So the engine checks `tombstones(keys)` before it writes a row. It does not write a row for a key with a tombstone. It deletes that row instead. **[A]**

The check and the row write are not in one transaction, and the event poll writes tombstones from its own task. This rule makes the design safe: **[C]**

> Each `Op::Tombstone` for a key goes in the same batch as an `Op::AddHint` for that key. The only exception is a tombstone that the task that holds the key writes.

Example: a fetch reads a stale object and checks `tombstones()`, which finds nothing. Then the event poll commits `Tombstone(K)` and `AddHint(K)`. Then the fetch writes the stale row. The `AddHint` gave K a new `seq`, so the `MarkSynced` of the fetch gets `Superseded`. The next fetch of K sees the tombstone and deletes the row. One engine holds the lease (section 4.3), so no other engine can write the row between these steps.

A deletion that the host reports through `add_hints` needs no tombstone API. The fetch gives a `deleted: true` object or a 404 that becomes proof, or the event poll gives the deletion event. If the fetch gives a stale object, the deletion event writes the tombstone later. **[C]**

The flow of a deletion event:

1. The batch of the event page has `AddHint` and `Tombstone`.
2. The engine gets the hint. It sees the tombstone, and deletes the row.
3. The engine commits `MarkSynced` and `Log(Delete)`. If the delete changed no row, the engine commits `MarkSynced` with no `Log`. **[C]**

### 4.7 The event cursor **[D]**

Stripe can list an event later than a newer event (`docs/2026-12-06-stripe-mock-v2-design.md`, section 9.3, and section 10, "visibility lag" and "late tail"). So the cursor is a time, not an event ID.

Stripe lists events newest first. One poll is a walk over pages from the newest event down to the lower bound. **[C]**

> **WARNING:** The overlap must be longer than the longest delay before Stripe lists an event (mock design, section 10: "visibility lag" and "late tail"). If Stripe lists an event later than the overlap, the engine does not see the event, and reports no error. The example value of 5 minutes is not measured (section 8).

1. Read the watermark. The lower bound is `created[gte] = watermark - overlap`. The overlap is in the engine's config, for example 5 minutes.
2. For each page, commit the hints of the events that are not in the set of hinted events (below), and the second hints of the set. After the commit succeeds, update the set. Do not move the watermark. If the commit of a page fails, stop the walk, and do not commit `SetEventCursor`.
3. At the end of the walk, commit `SetEventCursor`. The new watermark is the larger of two values. The first value is the newest `created` of the walk. The second value is the Stripe time at the start of the walk, from the `Date` header of the first page. So a walk with no events also moves the watermark, and a quiet account does not start a backfill.

The overlap reads some events again at each poll, and a walk that stops reads its events again. A repeated `AddHint` has a cost. It gives the key a new `seq`, so a fetch in flight gets `Superseded` and the engine fetches the object again. It also makes a deferred key due now (section 4.1), so the delays of `Defer` have no effect while the event is in the overlap. **[C]**

So the engine keeps a **set of hinted events** in memory, for each account. It holds the ID and the `created` of each event, and a flag that tells if the event had its second hint. **[D]**

- It adds the ID of an event only after the commit of the page of that event succeeds.
- The age of an event is the Stripe time of the page (its `Date` header) minus the `created` of the event. **[C]**
- For an event that is not in the set, the engine commits `AddHint`, and `Tombstone` for a `*.deleted` event. The event gets the flag at once if its age is S or more, because its first fetch is already late enough. A `*.deleted` event also gets the flag at once, because its tombstone already protects the row from a stale read (section 4.6). **[C]**
- If an event in the set has no flag and its age is S or more, the engine commits one more `AddHint`. After the commit of the page succeeds, it sets the flag. This is the **second hint**. It corrects a fetch that read a stale version of the object soon after the event. **[D]**
- The engine skips each other event in the set. So an event gives at most two `AddHint`s while its ID is in the set, and a `*.deleted` event gives one `AddHint` and one `Tombstone`.
- After each commit of `SetEventCursor` succeeds, it removes the events with `created` earlier than the new `watermark - overlap`. This is the lower bound of the next walk. So after a walk, the set holds the events of about one overlap. During a walk, it holds the events of that walk.
- The walk of the `*.deleted` events for an old watermark uses the same set.
- The set belongs to the event poll of the account. When the work of the account stops, the set goes away. When the work starts again, the set is empty. **[C]**

S is the stale-read time, in the engine's config. **[D]** Set S = 0 to turn off the second hint. Then each event gives one hint. With S > 0, most events cost two fetches, because the engine sees most events soon after their `created`.

> **WARNING:** S must be shorter than the overlap. Else the event leaves the walk before its second hint. S must also be longer than the longest time during which a retrieve from Stripe gives a stale version of an object. If S is too short, a stale row stays until the next event or sweep, and the engine reports no error (section 8).

The set is not in the store. After a restart, or after a new lease, the set is empty. Then the first walk of each account hints the events of one overlap again. **[D]** This is safe. A repeated hint only causes one more fetch, and it makes a deferred key due now one time. **[C]**

Stripe keeps events for 30 days. If the watermark is older than a margin under this retention, the engine missed events. The margin is in the engine's config, for example 29 days. An event near the edge of 30 days can leave the list during the walk, so the margin is smaller than 30 days. Then the engine starts a backfill of the account. **[D]** for the backfill, **[C]** for the margin.

The scans of an account start only after the event poll checks the watermark of the account. If the watermark is too old or missing, the scans also wait for the steps below. So no scan with an old `ScanState` runs while the engine resets the scans. **[C]**

The steps for an old watermark occur only at the start of the work of an account. If a later poll finds an old watermark, the engine stops the work of the account and starts it again. The design of the engine's work gives the signal between the event poll and the scans of an account (section 8). **[C]**

The watermark moves forward only in step 3 and in the first case below. **[C]**

- **The watermark is too old, or missing.** An account with no event cursor (`event_cursor` returns None) is a new account. In both cases, the engine does these steps:
  1. Walk the events that Stripe still keeps (lower bound: now minus the margin), only for the `*.deleted` events. For each one, commit `Tombstone` and `AddHint`. So the deletions of the last 29 days still give tombstones.
  2. Start a new backfill of each object type of the account. All these backfills use one `started_stripe`. Also start each sweep of the account again from its start. Each new `ScanState` has the cursor None and the new start times. So no scan has a `started_stripe` earlier than the new watermark.
  3. In the batch with these `SetScan` ops, set the watermark to the smaller of two values, minus the overlap. The first value is `started_stripe`. The second value is the Stripe time at the start of the walk of step 1, from the `Date` header of its first page. So the walk of step 1 and the event poll leave no gap.

  So the event poll covers the time of the scans, and the old watermark does not start a backfill again.
- **Any other backfill**, for example after `StartGeneration` (section 4.10). The engine sets the watermark to the smaller of the current watermark and `started_stripe` minus the overlap. So the watermark never moves forward, and the engine does not lose the events of the other types.

### 4.8 Scans **[D]**

A scan lists all the objects of one type in one account. A backfill and a sweep work in the same way. A backfill that is `done` tells that the first sync of that type in that account is complete. Sweeps repeat.

A scan finds deleted objects with "mark, then check with hints":

1. At the start, the engine reads `now()` through the relay, and stores it in `started_pg`. It also stores the Stripe time in `started_stripe`.
2. Each row that the scan writes gets `synced_at = now()` in Postgres.
3. When the scan is done, the engine finds the rows of that table and account with `synced_at` earlier than `started_pg`. It skips the rows with `deleted_at` set. It adds a hint for each of the other rows. **[C]** for the rows with `deleted_at`.
4. The fetch of each hint decides. A deletion (section 4.6) gives a tombstone, the delete of the row and `Log(Delete)`. A found object gives an upsert.

The engine does not delete a row only because a scan did not list it. Some Stripe lists hide objects by default, for example the canceled subscriptions without `status=all`.

The event watermark of the account must be at `started_stripe` or earlier. Else the event poll misses the events between the watermark and the start of the scan. Section 4.7 gives the rules. **[C]**

The scan needs the `synced_at` system column. The sync mapping makes it required (section 8.1). **[D]** For a type that gives a 404 after a deletion, the hint of step 3 becomes suspect, and a second 404 after T is proof (section 4.6).

This design does not decide whether a scan writes the rows of a page directly or adds hints for them. Both work with the current ops. This belongs to the design of the engine's work.

### 4.9 Accounts **[D]**

The store holds a registry of the connected accounts. The engine keeps it. It adds the accounts from the list of accounts, from the events and from the hints (section 4.1), with `Op::AddAccount`. It sets their status with `Op::SetAccount`. The store sets `status_since` when the status changes. **[C]** The platform account is not in the registry, because it is always there. **[C]**

| Status | Meaning | What the engine does |
| --- | --- | --- |
| `Active` | The engine can read the account. | It runs the event poll, the scans and the hints of the account. |
| `Deauthorized` | The platform cannot read the account (`account.application.deauthorized`). | It stops all the work of the account: its hints, its event poll and its scans. |
| `Failing` | The requests of the account fail, for example with `AccountInvalid`. | It stops all the work of the account. After a delay in the engine's config, it sends one request. If the request succeeds, it sets `Active` and inserts the account into the `KeySet`. **[C]** |

An `account.application.authorized` event sets `Active`. **[C]**

The engine fills the `KeySet` of the `DynamicSupervisor` of the accounts with the `Active` accounts of the registry. So the key set stays the same across restarts. The engine commits each `AddAccount` and `SetAccount` first. It changes the `KeySet` only after the commit. If the engine stops between the two steps, the next start reads the registry, so the `KeySet` is correct again. When the child of an account stops because the account is not valid, the engine sets its status. If `AddAccount` returns `Superseded`, the engine reads the status in the registry, and inserts the account into the `KeySet` only if it is `Active`. One task of the engine does each sequence of a registry commit and the change of the `KeySet`. So two such sequences for one account cannot mix, for example an `AddAccount` and a `SetAccount` to `Deauthorized`. **[C]** (`docs/2026-12-14-supervisor-design.md`, section 8.1, has the `KeySet` in memory only. This section adds the registry as its source.)

The engine keeps the rows and the state of a deauthorized account. It deletes nothing. If the account becomes `Active` after more than the margin of section 4.7, its watermark is too old. Then the steps of section 4.7 correct the rows. For an object that Stripe deleted before the margin, the check of the backfill (section 4.8) adds a hint, and the suspect state of section 4.6 finds the deletion. A later version can add a host call to purge an account (`purge_account`), with no change to the rest of this design.

### 4.10 Generations **[D]**

The store holds one generation for each table: a hash of the resolved table and the Postgres time when it started. The hash is for one table, not for the whole mapping. So a change to one table does not cause a backfill of all the tables.

The hash is a SHA-256 of a canonical form of the resolved table. It must stay the same across builds and Rust versions, so it does not use `std::hash::Hash`. **[C]**

At the start, the engine compares the hash of each table with `generation(table)`. If the hash is different, the engine does these steps:

1. Read `now()` through the relay.
2. Commit `StartGeneration` with that time.

`StartGeneration` sets the generation of the table. It also removes the backfill state of the table's object type. The `accounts` of the table decide the accounts: the platform account, or all the connected accounts. So the backfill starts again.

An earlier generation wrote each row with `synced_at` earlier than `started_at`. The new backfill writes such a row again, or its check with hints (section 4.8) finds it. The check skips soft-deleted rows, so a soft-deleted row keeps the values of its earlier generation. **[C]**

`StartGeneration` carries the object type and the accounts of the table, because the store does not know the mapping. **[C]**

### 4.11 The change log **[D]**

The engine writes a `Log(Change)` only after the write to the customer's Postgres succeeds. It writes it in the same batch as `MarkSynced`. A change has these parts:

- the key,
- `Upsert` or `Delete`,
- `at`: `now()` of the Postgres transaction that wrote the row, for example from `RETURNING now()`. So `at` is equal to the `synced_at` of the row.

The store gives each entry a position in commit order. A subscriber reads the log by position, so it must not skip an entry that commits late. For example, a Postgres `bigserial` alone does not give commit order. **[C]**

The subscription API belongs to the host. It is not part of the trait. The engine only writes to the log.

### 4.12 Retention **[D]**

The retention of the change log belongs to the host, which knows its subscribers. The trait says nothing about it.

A tombstone must stay while a stale read can still revive its object. The engine removes tombstones with `Op::PruneTombstones { account, object, before }`. The store then removes the tombstones of that account and type with `deleted_stripe` earlier than `before`. > **WARNING:** The minimum age must be longer than the longest stale read of Stripe. If it is too short, the engine removes a tombstone while a stale read can still return the object. Then the engine writes the deleted object again, and reports no error (section 8).

The engine chooses `before` so that both of these conditions are true:

1. `before` is not later than the `started_stripe` of each scan of that account and type that is not `done`.
2. `before` is earlier than now minus a minimum age. The minimum age covers Stripe's eventual consistency, for example 1 day. It is in the engine's config, and it must be at least T.

A small periodic task of the engine sends these ops. **[C]**

The store removes a hint when `MarkSynced` succeeds, so synced hints need no retention.

## 5. The host's API **[D]**

These calls have no fence. The host can use them while an engine runs.

- `add_hints(keys)`: the same as `Op::AddHint` for each key. For example, the host can use it for its webhook endpoint. It is safe because a new hint only gives the key a new `seq`. A fetch in flight then gets `Superseded`, and the engine fetches the key again.
- `undefer(keys)`: makes each key due before all other hints. `seq` and `attempts` do not change, so a fetch in flight can still mark the key synced.
- `deferred(after, limit)`: the deferred hints after `after`, in the order of `EntityKey`. It does not list the suspect hints.
- `suspected(after, limit)`: the suspect hints after `after`, in the order of `EntityKey`. **[D]** So an operator sees the possible deletions apart from the failures.

`ObjectType::new` checks each type with `Resource::from_object`, and the field of `ObjectType` is private. So the host gets an error at once for an unknown type. It does not get a hint that the engine defers forever. The store makes an `ObjectType` from a stored value with the same `ObjectType::new`. If a later version removes a type from `Resource`, the store does not give the engine that hint (section 4.1).

`Account::Connected` holds an `AccountId`. **[D]** The host makes it with `AccountId::new`, which returns an error for an ID with a wrong form. The store makes an `AccountId` from a stored value with the same check. Neither check tells if the account exists. A hint for an account that the platform cannot reach stays deferred (section 4.1).

## 6. Engine and store, step by step

The start of the engine:

1. Wait for `LeaseState::Held(token)`, as a standby (section 4.3).
2. Check the generation of each table (section 4.10).
3. Read the registry (`accounts`), and start the work of the platform and of each `Active` account. For each account, the event poll checks the watermark before the scans start (section 4.7).

Then the work runs these loops, each with the token:

- the event poll of each account (section 4.7),
- the hint loop (section 4.2), with the fetches and the writes of sections 4.5 and 4.6,
- the scans (section 4.8),
- the removal of tombstones (section 4.12),
- the retry of each `Failing` account (section 4.9).

If the engine loses the lease, it stops all the work and returns, with the reason `LeaseLost` (section 4.3).

## 7. Tests

### 7.1 The contract of the store

Each store implementation must pass the same contract tests. The first implementation is an in-memory store. **[C]** The tests cover:

- each row of the table of section 4.1;
- a batch in which an op gets `Superseded`, and the other ops still apply;
- a batch that fails, with no op applied;
- `Fenced` for an old token, with no op applied;
- the lease: the token stays the same across renewals, `Lost` after a loss, and a larger token for each new lease;
- the order of `pending_hints`, `undefer` at the start of the queue, and `next_due`, also for a suspect hint;
- the skip of the hints of an account that is not `Active`, and no skip for an account that is not in the registry;
- a stored hint that the store cannot read, which does not stop the queue;
- the notification of section 4.2 for each op that makes a hint due, only after the commit is visible, and no notification for the other ops;
- `deferred(after, limit)`: its order and its pages;
- `AddAccount` (`Superseded` for an account in the registry), `SetAccount`, `accounts()` and `status_since`;
- the rows of `Suspect` in the table of section 4.1, `suspect_for`, and `suspected(after, limit)`; a suspect hint is not in `deferred`;
- `AddHint`, `Defer`, `undefer` and `MarkSynced` on a suspect hint;
- the round trip of the event cursor, of the scan state and of the generation;
- `tombstones(keys)`;
- `StartGeneration`, which removes the backfill state for the right accounts only;
- `PruneTombstones`, which removes only the tombstones before `before`;
- the positions of the change log in commit order, also with a commit that ends late;
- `ObjectType::new` with a known and an unknown type, and a stored `AccountId` with a wrong form.

### 7.2 The engine

The design of the engine's work will add these tests:

- the standby at the start, and the stop with `LeaseLost` after `Lost` or `Fenced` (section 4.3);
- the hint loop: no lost wake-up for a hint that arrives during a read, and for a hint of a key in flight (section 4.2);
- the order of writes, with a stop between the row write and the commit (section 4.5);
- the tombstone race of section 4.6, with a stale fetch;
- a tombstone only on clear proof of a deletion, a 404 with a tombstone that deletes the row, and a 404 from a stale read that changes nothing (section 4.6);
- the suspect state: a first 404 gives `Suspect`, a second 404 after T is proof, a found object ends the state, and a new hint keeps the clock (section 4.6);
- a deletion that changes no row, with no `Log` (section 4.6);
- the event walk: a stop after page 1 of a backlog of three pages, then a new start, with no event missed (section 4.7);
- the set of hinted events: a key that fails, with an event in the overlap, keeps its `Defer` delay across many polls, except one time for the second hint; an event in the set gives exactly one second `AddHint` when its age is S or more, and no more; with S = 0, an event gives one `AddHint`; an event whose age is S or more when the engine first sees it gets no second hint; a `*.deleted` event gets no second hint; the second hint corrects a stale fetch soon after an event; a page commit that fails with a second hint sets no flag, and the next walk sends the second hint; a page commit that fails stops the walk with no `SetEventCursor`; the set removes the IDs before `watermark - overlap`; after a restart, the first walk hints the overlap again; a page commit that fails adds no IDs, and the next walk hints those events; the `*.deleted` walk of an old watermark fills the set, and the first normal walk after it skips those events (section 4.7);
- a watermark older than the margin: the walk of the `*.deleted` events, the new scans of all types, and no scan with an earlier `started_stripe` than the watermark; an account with no event cursor; and a quiet account that starts no backfill (section 4.7);
- a backfill after `StartGeneration` that does not move the watermark forward (section 4.7);
- a scan with an old `ScanState` that does not start before the check of the watermark, and a later poll that finds an old watermark (section 4.7);
- the new watermark of the old-watermark case: the smaller of `started_stripe` and the start of the walk, minus the overlap (section 4.7);
- the `KeySet` after an `AddAccount` that returns `Superseded`, with the status `Active` and with `Deauthorized` (section 4.9);
- a hint for a connected account that is not in the registry, with a request that succeeds and one that fails (section 4.1);
- the check with hints at the end of a scan, with a list that hides objects, and with soft-deleted rows (section 4.8);
- the status changes of an account (section 4.9);
- `before` of `PruneTombstones` with a scan that is not done (section 4.12).

The in-memory store and the contract tests are a later step. **[C]**

## 8. Not decided here

- The crate of the trait, and how `Engine::new` takes the store.
- The other events of the store for the observer, if the engine needs them.
- The values of the overlap (section 4.7), of S (section 4.7), of T (section 4.6), of the minimum age of a tombstone (section 4.12) and of the margin (section 4.7). If a value is wrong, the engine loses data with no error. Before you choose them, measure the delays of Stripe, for example with the Stripe CLI against a sandbox:
  - for the overlap: the longest time between the `created` of an event and the first time that the list of events shows it;
  - for S: the longest time, after the `created` of the event of a change, during which a retrieve gives a version of the object from before that change. If a retrieve is never stale, set S = 0;
  - for T and for the minimum age of a tombstone: the longest time during which a fetch gives a 404 for an object that exists, for example soon after its creation, or returns an object after its deletion. The minimum age must be at least T.

  Measure for the platform and for a connected account. A sandbox that is not a Connect platform cannot measure a connected account. Test mode can also differ from live mode. A measured maximum is a sample, not a limit, so add a safety factor to it. The margin of an old watermark must be shorter than the 30 days that Stripe keeps events. The difference between 30 days and the margin must be longer than the longest walk of the event poll.
- Whether a scan writes the rows of a page directly or adds hints (section 4.8).
- The signal for each account from the event poll to the scans, which tells that the check of the watermark is done (section 4.7). In the supervisor design, section 8.1, these are separate tasks.
- A change of the mapping while the engine runs. This design covers only the start (section 4.10).
- The design of the engine's work: the concurrency, the delays of `Defer`, the scheduling of sweeps, and the query of `synced_at` in section 4.8.
- `purge_account` (section 4.9).
- `PgTime` needs the `with-chrono-0_4` feature of `tokio-postgres` in the engine.

### 8.1 Later changes to other documents and code

These changes follow from the decisions of this design. A later step makes them.

- **The sync mapping design and `crates/sync-mapping`:**
  - `synced_at` becomes a required system column (section 4.2 of that design). `check_mapping` gives an error for a table without it, and the DDL includes it.
  - Section 5 of that design: if no row exists, the engine writes nothing for a deletion. It does not insert a soft-deleted row from `data.object`.
- **`crates/stripe-client`:** `Account` gets `PartialOrd` and `Ord`, so that `EntityKey` has an order. `Fetched::NotFound`, `Page` and `Object` give the `Date` header of the response as a `StripeTime`. Sections 4.6 and 4.7 use this value. Today `Object::fetched_at` is the local time of arrival, and the local clock can differ from Stripe's clock.
- **`crates/engine` and the supervisor design:** `Stopped` gets the reason `LeaseLost`, and `Engine::start` waits for the lease. That change also decides what `Engine::start` returns after `LeaseLost`, and after a cancel during the wait: `Ok` or `Err(Escalation)`.

## 9. Decisions

Decided by Violet on 2026-12-16 **[D]**:

1. The store is a host trait. The rows stay in the customer's Postgres. The engine reads the Postgres time through the relay.
2. `Account` is `Platform` or `Connected`, with the ID of the account (decision 23 gives the type).
3. Coalescing, and compare-and-set on `seq` for `MarkSynced` and `Defer` (decision 21 adds `Suspect`).
4. `pending_hints` claims nothing. The engine can read the same hints twice, and defers a hint after an error.
5. A change log that clients can subscribe to. A change has the key, `Upsert` or `Delete`, and the Postgres time. The engine writes it only after a successful write to the database.
6. A lease that the store renews and the engine watches. It has a fencing token that does not change while the engine holds the lease.
7. One write path: an atomic batch of ops in `commit`.
8. Hints carry no snapshot.
9. The write window after the loss of the lease is acceptable.
10. Generations for each table.
11. A hint retries forever. `undefer` puts a key at the start of the queue. `deferred` lists the deferred keys.
12. A `watch` channel of `()` notifies the engine of new hints. A poll is the fallback.
13. `add_hints` and `undefer` have no fence.
14. A new hint for a deferred key makes it due now, and keeps `attempts`.
15. `ObjectType` is a string, checked at the edge with `Resource::from_object`.
16. `EventCursor` is a time watermark with an overlap. An old watermark starts a backfill. (Decision 26 adds the set of hinted events.)
17. Scans find deleted objects with "mark, then check with hints".
18. A registry of the accounts in the store, which the engine keeps.
19. The engine keeps the rows and the state of a deauthorized account, and stops its work.
20. The engine removes a tombstone when no scan needs it. The retention of the change log belongs to the host.
21. A 404 with no tombstone makes the hint suspect, on the same hint (`Op::Suspect`, `suspect_for`, `suspected`). A second 404 after T is proof. A new hint keeps the clock.
22. `synced_at` becomes a required system column of the sync mapping.
23. `Account::Connected` holds an `AccountId`, checked at the edge. The datastore uses the `Account` of the Stripe client.
24. For a deletion with no row, the engine writes nothing.
25. The engine waits for the lease as a standby at the start, and stops with `LeaseLost` on a loss.
26. The engine keeps a set of hinted events in memory, for each account, so that the overlap and a repeated walk do not add the same hints again. After a restart, the set is empty, and the first walk hints one overlap again.
27. An event gets a second hint when its age is S or more, so that the second hint corrects a stale fetch soon after the event. S is in the engine's config. Set S = 0 to turn this off.

Accepted by Violet on 2026-12-16 with no objection, when Claude showed the full shape **[A]**:

1. `Hint` has no source.
2. `Defer` takes a delay, not a time (section 4.1).
3. `undefer` keeps `attempts`, and `MarkSynced` removes the hint (section 4.1).
4. The engine keeps a set of the keys in flight and checks `tombstones` before a row write (sections 4.1 and 4.6).
5. The row write is before the commit with `MarkSynced` and `Log` (section 4.5).
6. The store sends with `send_replace` after the commit is visible (section 4.2).

Calls made while writing **[C]**:

1. A batch is a value, not an open transaction (section 4.4).
2. `SetAccount` to `Active` also notifies. The engine's loop wakes when a key that it skipped leaves the set of keys in flight (section 4.2).
3. The engine reads its concurrency plus the size of the set of keys in flight (section 4.1).
4. The store does not skip a hint for an account that is not in the registry. The engine sends one request for the account, and commits `AddAccount` only if the request succeeds. `AddAccount` has no effect for an account in the registry (sections 4.1 and 4.9).
5. The store skips a stored hint that it cannot read (section 4.1).
6. Tokens increase and are never used again (section 4.3).
7. A tombstone needs clear proof of a deletion: a `*.deleted` event, a `deleted: true` object, or a 404 that the suspect state makes proof. A 404 for a key with a tombstone is proof. The tombstone time is `deleted_stripe`. A delete that changes no row gives no `Log` (section 4.6).
8. Each `Tombstone` goes with an `AddHint` of its key (section 4.6).
9. The scans of an account start only after the check of its watermark. The event walk moves the watermark only at its end, also with no events. The overlap must be longer than the delay of Stripe's event list. An old watermark uses a margin of 29 days. For an old or missing watermark, the engine walks the `*.deleted` events that Stripe still keeps, starts all the scans of the account again, and moves the watermark forward. Another backfill never moves it forward (section 4.7).
10. The check of a scan skips the rows with `deleted_at` set, so soft-deleted rows keep their earlier generation (sections 4.8 and 4.10).
11. The status changes of an account, the registry as the source of the `KeySet`, and `SetAccount` before the change of the `KeySet` (section 4.9).
12. The hash of a table is a SHA-256 of a canonical form. `StartGeneration` carries the object type and the accounts of the table (section 4.10).
13. The positions of the change log are in commit order (section 4.11).
14. A periodic task of the engine removes tombstones (section 4.12).
15. The times use `chrono`, which the workspace already uses.
16. The in-memory store and the contract tests are a later step (section 7).
