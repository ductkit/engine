# Sync engine architecture: design

Status: approved · Crates: `crates/core`, `crates/sync`, new `crates/relay`, `crates/agent`, `crates/store-sqlite` · Tested against `crates/stripe-mock`

Section 12 lists every decision. All were made or confirmed in conversation on 2026-12-02, except the later groups, which carry their own dates. The changes made while building stage 4b await confirmation.

## 1. Intent

`ductkit` keeps a copy of a Stripe account's entities in the user's own database. The Stripe mock now reproduces the conditions that break a naive sync, so the engine can be designed against them.

The engine has to run in four settings with the same core:

1. **Fully local.** One process, config from a file or flags, engine state in SQLite.
2. **Local with remote state.** The user runs the engine; only locks, cursors and progress live on a hosted service.
3. **Hosted with an agent.** The hosted service runs the engine; an agent in the user's network writes to their database over an outbound connection.
4. **Fully hosted.** The hosted service runs everything and connects to the database directly.

So everything the engine touches is behind a trait, and every trait is assumed to be a slow, fallible network call.

This repository is the open-source part: the engine core, the agent, the relay, and the fully local build. The hosted control plane and settings 2 to 4 are built elsewhere later, on these traits.

## 2. Goals, non-goals, anti-goals

**Goals**

- One engine instance syncs one pipeline: one Stripe account (with its connected accounts) into one target database.
- Every dependency is pluggable: target, engine datastore, lock, change notifications, secrets, configuration, Stripe client, clock, observer, control input, relay link, relay authentication.
- Several instances can run for one pipeline; exactly one does the work.
- Settings, secrets and connections can change while the engine runs.
- The engine backfills by itself when first started, after being offline too long, and when a mapping changes.
- Transient failures restart the failing part. Persistent failures halt the pipeline until someone clears the error. A pipeline can also be paused without an error.
- The engine's state is always inspectable: what it is doing, how far behind it is, what is wrong.
- The local build uses the real agent and relay code over an in-memory link.

**Non-goals (here)**

- The hosted control plane, tenant management, billing.
- Remote implementations of the datastore, lock and notification traits (setting 2).
- Target drivers other than SQLite and Postgres. MySQL and MongoDB come later; the target contract must not rule them out.
- Creating or altering the user's tables. The user owns all DDL.
- Recomputing mapped columns from the stored snapshot instead of refetching from Stripe. A mapping change always backfills.
- Writing to Stripe.

**Anti-goals**

- An engine-owned table the user must create in their database.
- The relay or agent executing arbitrary SQL. The agent runs a fixed set of operations only.
- Any cloud dependency in the local build.
- A design that only performs when the datastore is in-process, such as a datastore round trip per entity.
- An engine whose state can only be learned from logs.

## 3. Constraints

- Rust, edition 2024, the existing Cargo workspace and its conventions (`CLAUDE.md`).
- Logic lives in libraries; binaries stay thin.
- Stripe objects carry no version, reads can be stale, events can be late, duplicated, reordered or missing, and some changes produce no event at all (`docs/stripe-mock-spec.md` sections 7.4, 8 and 9, preserved at git tag `stripe-mock-v1`; section 14.2 there lists each hazard with the test that pins it. The current mock is `docs/2026-12-06-stripe-mock-v2-design.md`).
- The mock runs on a virtual clock, so the engine must take its clock as a dependency.

## 4. Approaches

For the engine's internal structure:

- **(1) Supervised tasks (picked).** The poller, notification workers, backfiller, sweeper and watchers are async tasks that call the traits. A supervisor restarts them and escalates. It maps directly onto the restart, escalation and status requirements and is the least code. Timing bugs between tasks are harder to reproduce.
- **(2) Pure state machine plus driver.** The core does no I/O and returns commands. Every interleaving is replayable, at roughly double the code, with every flow an explicit state.
- **(3) Everything is a durable job.** Backfill pages, sweeps and refetches are rows in one queue. Resume is uniform, but each step costs a datastore round trip, which is the wrong trade once the datastore is remote.

Picked: (1), with one piece of (2). The rules that are easy to get wrong (section 5) are pure functions with their own tests; tasks only do the I/O around them.

For the relay link: WebSocket over TLS on port 443, because the agent dials out and firewalls often block QUIC's UDP. The protocol runs on an abstract framed duplex stream, so the in-memory link is a drop-in and QUIC can be added later.

## 5. Correctness rules

These are the engine's contract. Each is a pure function or a trait contract, tested directly.

1. **Events are hints.** A webhook or polled event only says "entity X may have changed". The engine always refetches the entity from Stripe and writes what it fetched. Event payloads are never written.
2. **Entity identity is (account, type, id).** For the platform's own objects, `account` is the platform's account ID, never null. The engine reads that ID from `GET /v1/account` at start, which also checks the key; the mock gains that endpoint, and the test verifier maps the mock's null platform scope to it. An optional setting states the expected ID: the engine checks the fetched ID against it, and uses it alone when the key is not permitted to read the account. If neither source gives an ID, the pipeline halts. On first run the engine stores the ID in its datastore; if a later start resolves to a different account, the pipeline halts with a permanent error and writes nothing. Refetches for a connected account send `Stripe-Context`.
3. **Fetch-time guard.** Every fetched object carries `fetched_at`: the engine clock's reading just before the request was sent, which is when the rate limiter lets it through, not when the caller asked, so two fetches of one entity on different lanes are ordered by when they were sent. A write replaces a row only if its `fetched_at` is newer than the row's. For rows from a list page, `fetched_at` is that of the page request.
4. **A confirmed delete is final.** Stripe never reuses IDs. Once an entity's deletion is confirmed, it is never written as live again.
   - Every delete is written to the target as a mark on the entity's row, in its two delete columns (section 8): `deleted_at`, and `delete_confirmed`, which says whether the delete is confirmed or provisional. The mark is the evidence of the delete; the engine keeps no other record of it and reads nothing before it writes. The target decides inside each write (section 7.3): a write of a live entity onto a row with a confirmed delete is skipped, and one onto a row with a provisional delete restores the row only if its `fetched_at` is newer than the row's (rule 3). A delete of an entity the engine never wrote inserts a stub row that carries the mark, so that a list page fetched before the delete and written after it cannot insert the entity as live.
   - A delete is **confirmed** by a deleted stub from Stripe (`deleted: true`), or by a "not found" for an entity that a delete event has named. The registry says which event types are real deletes (`customer.subscription.deleted` is a cancel, not a delete).
   - A "not found" with no delete event is only **provisional**, because a stale read of a just-created entity also returns "not found". The engine writes nothing, and fetches again after a configurable delay. A second "not found" marks the row with a provisional delete and moves the row's `fetched_at` forward to that of the second fetch: a later fetch that returns the entity live, with a newer `fetched_at`, restores it, and a deleted stub, or a "not found" for an entity a delete event has named, confirms it.
   - The mirror case is rechecked the same way: a delete event has named the entity but the fetch returns it live, which is almost certainly a stale read. The engine fetches again after the delay and writes what it then finds.
   - The wait for a recheck is pipeline state in the notification store (section 7.6), not a record of a delete.
5. **Notification sequence.** The notification store gives each notification a sequence number on receipt and keeps one pending record per entity with the latest sequence. After processing, the engine acknowledges the sequence it started with. The record is cleared only if no newer sequence arrived meanwhile; otherwise the entity is processed again.
6. **Effects before acknowledgements.** A notification is acknowledged, and a cursor advanced, only after the target confirmed the write. Everything is at-least-once and every target operation is idempotent, so a repeat is harmless.
7. **Fenced engine state.** Every write to the datastore and every acknowledgement carries the instance's fencing token. The store rejects a token older than the newest it has seen.
8. **Lease deadline on target writes.** The lock is a lease with an expiry. Every target write carries a deadline of `expiry − margin`, and the database applies the write only if its own clock is before the deadline, in the same atomic statement. The agent also drops requests that arrive past the deadline. A new lease holder waits one margin before its first target write unless the previous holder released cleanly, meaning it released while its lease was still unexpired. A request for the lock while any unexpired lease exists is refused, even from the instance that holds it, which must renew instead. The engine measures the difference between the database clock and its own, and raises an error instead of writing when it exceeds half the margin.
9. **One entity at a time.** Within an instance, operations on one entity never overlap.
10. **Convergence needs sweeps.** The guard does not catch a stale read (a later fetch returning older data), and silent changes produce no notification. Two settings narrow the stale-read window without closing it:
    - **Refetch wait** (on by default, small): a notification is processed only once it is this old, so most of Stripe's read lag has passed. It costs delay, not API calls.
    - **Confirming refetch** (off by default): after the first fetch of an entity that ends in an upsert, whether or not the row changed (a stale read can equal the row), the entity is fetched again after a configurable delay and written if it differs. A confirm that finds a difference is confirmed again; one that finds nothing new ends the chain. A notification that arrives while a confirm is outstanding gets its own confirm. Deletes and skips are not confirmed. It doubles live API calls.
    
    Only the periodic sweep repairs every case. Sweeps are configurable and may be turned off; status then says that convergence is not guaranteed. It says the same while a pass could not see every parent's child list (section 9.4).

## 6. Crates

| Crate | Package | Contents |
|-------|---------|----------|
| `crates/core` | `ductkit-core` | Domain types, all traits, the pure rules, settings and mapping validation, the engine (tasks and supervisor), webhook ingest, in-memory fakes of every trait (behind a `test-util` feature) |
| `crates/relay` | `ductkit-relay` | Relay protocol, link trait with in-memory and WebSocket links, hub, the engine-side client that implements `Target` |
| `crates/agent` | `ductkit-agent` | Agent runtime (library) and the `ductkit-agent` binary; target drivers for SQLite and Postgres |
| `crates/store-sqlite` | `ductkit-store-sqlite` | SQLite implementations of the datastore, lock and notification store; in-memory SQLite is the ephemeral variant |
| `crates/sync` | `ductkit-sync` | The `sync` CLI: wires the engine, hub and agent in one process, serves webhooks, status and control |

The engine validates mappings against the vendored OpenAPI specs, of which the one today lives in `crates/stripe-mock/openapi/`. The engine must not depend on the mock crate at runtime. Where the shared spec and schema-reading code move to is left to the builder.

A default HTTP implementation of the Stripe client trait ships in this repository. Every request for an entity type sends the `Stripe-Version` that type's mapping states (section 8), so fetched shapes match what the mapping was validated against. The repository vendors one OpenAPI spec per supported version; today that is one, `2026-11-18.endive`.

## 7. The traits

All are async and object-safe. Calls are batch-oriented. Every error is classed **transient** (retry) or **permanent** (do not retry; raise an error condition). The engine puts a timeout on every call. Exact signatures are left to the builder; the contracts below are not.

### 7.1 Stripe client

- Retrieve one entity in a scope: returns the live object, a deleted stub, "not found", or an error. The last two are kept apart because of rule 4.
- List one page of a type in a scope, with a cursor and filters; list one page of a sub-list.
- List one page of `/v1/events` and of `/v2/core/events`.
- Surfaces rate-limit and retry signals (`429`, `Stripe-Should-Retry`).

The engine wraps it in two token buckets from settings: a general API limit and an events-polling limit. Live refetches take priority over backfill and sweep requests within the general limit. A configurable share is reserved for backfill and sweeps so they cannot starve; capacity that live work does not use goes to them.

### 7.2 Clock

`now` and `sleep`. Production uses the system clock. Tests drive it from the mock's virtual clock.

### 7.3 Target

The engine's view of the user's database. Operations are logical, not SQL, so document stores fit.

- **Validate.** Given the mappings, report whether each table and column exists with a compatible type. Read-only.
- **Apply.** A batch of row operations with a deadline. Each is one of:
  - upsert: table, key, mapped column values, snapshot, `fetched_at`, generation;
  - mark deleted: table, key, `deleted_at`, `fetched_at`, generation, and whether the delete is confirmed;
  - restamp: table, key, `fetched_at`, generation.
  
  Each reports its outcome: inserted, updated, confirmed unchanged, deleted, skipped as older, skipped as deleted, not found, or rejected past deadline. Each op decides from the row it finds, inside its own atomic write, so the engine reads no delete state before it writes (rule 4):
  - An **upsert** inserts when there is no row. It is skipped as deleted when the row has a confirmed delete, whatever the op's `fetched_at`, and skipped as older when its `fetched_at` is not newer than the row's (rule 3). It restores a row with a provisional delete: always an update, even with an equal snapshot, which clears `deleted_at` and sets `delete_confirmed` false. An insert and an update write every column and set changed-at. On a live row, an upsert compares the new snapshot with the stored one inside the same write: if they differ it updates the row. If they are equal it still rewrites the mapped columns, `fetched_at` and the generation, and leaves the snapshot and the changed-at column alone. The columns must be rewritten because after a mapping change the snapshot of an unchanged entity is equal while its mapped columns are not.
  - A **mark** applies whatever its `fetched_at`. On a missing row it inserts a **stub**: the key, `deleted_at` and `fetched_at` from the op, the generation, `delete_confirmed`, changed-at where mapped, and the snapshot as JSON `null`. The op names no mapped column and the stub sets none: each is whatever the table gives an unset column, which is null unless the user's table defines a default (in a document store the field is absent). On a live row the mark sets `deleted_at` and `delete_confirmed`. A confirmed mark on a row with a provisional delete sets `delete_confirmed` and keeps `deleted_at`. These three report "deleted" and set changed-at. Any other mark on a deleted row leaves `deleted_at`, `delete_confirmed` and changed-at alone and reports "confirmed unchanged". In every case `fetched_at` only moves forwards and the generation is set.
  - A **restamp** moves an existing row's `fetched_at` forwards to the op's, sets the generation, changes nothing else and reports "confirmed unchanged"; with no row it reports "not found". A pass uses it to settle a leftover without changing what it holds (section 9.4).

  Because a stub sets no mapped column and its snapshot is JSON `null`, every mapped column and the snapshot column must accept null; Validate reports one that does not.
- The changed-at column is stamped with the database's own clock at the time of the write, not with the engine's fetch time. A row written late (a slow backfill page, a retry) would otherwise carry an old value and be missed by a reader picking up rows newer than its last run.
  - The stamp is taken when the write starts, not when it commits (Postgres's `now()` is the transaction's start time), so a reader can still pass a row's stamp before that row becomes visible. Readers should re-read a small overlap behind their last value, or stop a few seconds short of now. Write batches are kept short so that window stays small.
  - The column means "this copy changed", not "Stripe changed it". Stripe's own times are in the snapshot.
- Timestamps cross this trait at microsecond precision. A driver for a coarser database truncates further.
- **Scan leftovers.** Page through the keys of rows in a table whose generation is below a given one, or whose `fetched_at` is before a given time, leaving out rows with a confirmed delete. Returns each row's key and whether it has a (provisional) delete.
- **Remove deleted.** Removes at most a given number of rows of a table whose `deleted_at` is set and before a given cut-off, under a deadline, and returns how many it removed. The condition is checked on each row atomically with that row's removal, so a row restored, or not deleted, at that moment stays. The condition must be part of the removing statement itself, not only of a statement that chose the candidates. The call is not atomic across rows: one that fails may have removed some qualifying rows, and a repeat counts only those left. The removing statement checks the deadline against the database's clock when it starts: a statement that starts at or after the deadline removes nothing and fails as transient (`Unavailable`). This is the only operation that removes a row; a delete marks its row and never removes it. The engine calls it only for the optional removal of long-deleted rows (sections 8 and 9.4).
- **Now.** The database's clock, for the skew check.

All operations are idempotent, so the caller may retry on an unknown outcome, including through a different agent.

Drivers built here are SQLite and Postgres. MySQL and MongoDB come later. Before the trait is frozen, the builder writes a short check (its findings are in section 16) showing how each operation, including the fetch-time guard, the snapshot comparison and the deadline, is expressed as one atomic MongoDB update; the removal of deleted rows needs atomicity per row only. If one cannot be, the contract is changed then, not after two drivers depend on it.

One trait serves both sides: the relay client implements it for the engine, and each driver implements it inside the agent. A "direct connection" is an agent running in the same process as the hub.

### 7.4 Datastore

Engine-internal state: event cursors, backfill and sweep progress, pipeline state, error records, applied mapping fingerprints and generations. It holds no record of deletes: the target row is that record (rule 4).

The trait is a namespaced key-value store: read keys, scan a prefix, and one atomic batch of puts and deletes that carries the fencing token. Typed wrappers live in core. This keeps a new backend (Postgres, a hosted HTTP service) small. Reads are not fenced.

### 7.5 Lock

- Acquire for a pipeline: returns a lease with a fencing token (strictly increasing per acquisition) and an expiry.
- Renew, release.

The engine renews well before expiry. If it cannot renew, it stops all work before `expiry − margin`.

### 7.6 Notification store

Two sides, so webhook ingest can run without the engine.

- **Publish** (not fenced; used by ingest and the event poller, and by the engine for a resync command, a confirming refetch, and a row a backfill or sweep cannot settle itself, with source `Leftover`; section 9.4): a batch of `{account, type, id, source, observed_at, delete_seen}`. The store assigns the sequence and merges into the entity's pending record. `delete_seen` is set when the source was a real delete event, and stays set on the record once any notification set it (rule 4).
- **Pending** (engine): up to N due records, each with its entity and current sequence, plus the time the next record becomes due. The query can exclude entity types, accounts and individual entities, so halted types, disconnected accounts and entities already being processed do not crowd out the rest. The long-poll wakes only on a publish; the engine sleeps on its own clock until the next-due time.
- **Acknowledge** (fenced): a batch of `(entity, sequence)`; clears per rule 5.
- **Defer** (fenced): a batch; retry an entity later, recording the attempt and error. Each item carries the sequence the engine started from and is ignored if a newer notification has arrived since. A new notification makes an error-deferred record due at once, but does not shorten the wait of a record deferred for a delete recheck (rule 4).
- **Park** (fenced): a batch, with sequences like defer. After too many attempts the record is set aside with its error. It stays visible in status and can be retried by a control command. One bad entity never halts the pipeline.
- **Stats:** pending count, oldest pending age, parked count.
- **Receiver heartbeat** (not fenced): record that a receiver is alive; read the longest silence since a given time.

There is no claim or visibility timeout: only the lease holder processes, and in-flight tracking is in its memory.

### 7.7 Secrets

Resolve a secret reference to its current value or values, with a version. Settings contain references, never values. Several values may be current at once (webhook signing secrets during rotation).

The engine holds no secret between uses: it asks the trait every time it needs one, for example for each Stripe request. Caching and refreshing belong to the implementation. When a secret is rejected (Stripe answers 401, a signature matches none of the values), the engine reports the rejected reference and version back through the trait, so the implementation can refresh, and then asks again. A secret still rejected after that is a permanent error.

The agent uses the same trait for the database credentials, which never leave it. The engine holds the Stripe key and signing secrets, which never reach the agent.

### 7.8 Configuration provider

- Current settings with a version.

The engine does not cache settings. It asks the trait at the start of every unit of work (a poll, a batch of notifications, a backfill or sweep page) and uses that one answer for the whole unit, so a unit never mixes two versions. Caching and refreshing belong to the implementation. A change therefore takes effect at the next unit of work, with no watcher in the engine.

When the version differs from the one last applied, the engine validates the new settings. If they are invalid it carries on with the last valid version, which it keeps for this purpose only, and raises an error condition. Validation results are remembered per version, so an unchanged version costs nothing. Section 8 covers what settings contain and how changes apply.

### 7.9 Observer

Receives engine events. Events carry identifiers, types, times, counts and outcomes, never entity data.

Events include: pipeline started, lease acquired or lost, paused, resumed, halted; error raised or cleared; component restarted; config applied or rejected; secret rotated or rejected; notification received (with source); entity fetched; entity written (inserted, updated, skipped as older, deleted); entity deferred or parked; backfill started, progressed, completed; sweep started, completed (with counts); event-poll gap detected; rate limited; agent connected or disconnected.

Several observers may be attached. Each is registered as **required** or **best-effort**.

- **Required** (audit, billing). The engine hands over each batch of events and waits for the observer to accept it before it acknowledges the notifications, or saves the backfill or sweep progress, that the batch describes. This extends rule 6: target write, then required observers, then acknowledgement. After a crash the work is repeated and its events are sent again, so no processed entity goes unreported. Each event has a stable ID so a consumer can drop repeats. While a required observer is unavailable, syncing waits; this is a transient error like any other and escalates the same way.
- **Best-effort** (logging, metrics). Events go through a bounded buffer and are dropped when the observer falls behind. Drops are counted in status. A best-effort observer never slows the engine.

Events about the engine itself rather than about an entity (task restarted, lease lost) are sent to required observers the same way but are not tied to an acknowledgement, so those can be lost in a crash.

A limit that no design removes: the target write and the event are separate steps. If the process dies between them, the repeat finds the row already current and reports "confirmed unchanged", not the original "inserted" or "updated". A durable outbox in the datastore would not change that, and is out of scope; it could be added later as an observer implementation to keep syncing through an observer outage.

A further limit, for a pass's page of leftovers (section 9.4): its rows are found by a scan that its own target write changes, so if the unit fails after that write, the repeat does not find the rows it wrote, restamped or marked, and their `EntityWritten` events are not sent at all. "No processed entity goes unreported" does not hold for that case.

### 7.10 Control input

A stream of commands, each answered with a result: pause (with a reason), resume, clear an error or all errors, resync one entity, backfill a type or everything, sweep now, retry parked entities, shut down.

Paused and halted are pipeline state stored in the datastore, so they survive restarts and apply to whichever instance holds the lease.

### 7.11 Status

Not a trait: the engine exposes a snapshot any host can serve. It contains:

- pipeline state (standby, running, paused, halted) and lease details;
- each task's state, restart count and last error;
- applied config version;
- per entity type: generation, whether halted, the pass under way on a listed type (reason, start, phase shown as "listing" or "leftovers", rows written, leftovers scanned), the last completed pass that covered the type (backfill or sweep, with its reason, start, end and counts), and when the next scheduled sweep is due;
- notification stats (section 7.6);
- event-poll lag for v1 and v2, time of the last webhook;
- Stripe: last successful call, rate-limit usage;
- target: last write, latency, clock skew, connected agents;
- open error conditions;
- whether convergence is guaranteed (rule 10): true when scheduled sweeps are on and no type's last pass left child rows unsettled (`children_unseen`, section 9.4).

## 8. Settings and mappings

Settings contain at least:

- Stripe: key reference, which change sources are on (webhooks, v1 polling, v2 polling);
- Connect: whether connected accounts are synced (off by default); whether their events are polled (on by default; it has an effect only when connected accounts are synced); the share of the events rate limit they may use when polled;
- limits: general API rate, events-polling rate, worker concurrency;
- schedules: polling interval, the settle age for event cursors (section 9.2), sweep schedule (may be off), and the removal of deleted rows (below; off by default);
- stale-read settings (rule 10): the refetch wait, and whether and when to do a confirming refetch;
- lease duration and margin; the offline threshold that forces a backfill of a polled scope; the receiver-silence threshold that forces a backfill of every scope;
- error thresholds: how long a task may keep failing before it halts (`halt_failing_task_after`, a duration, 10 minutes by default), and how many attempts an entity gets before it is parked;
- webhook signing secret references and timestamp tolerance;
- one mapping per entity type to sync.

**A mapping** names:

- the table;
- the Stripe API version, which must be one whose spec is vendored. The mapping is validated against that spec and the type is fetched at that version. Types may state different versions. Changing it is a mapping change and starts a new generation, so the table is refetched in the new shape. A version the engine does not vendor fails validation;
- the columns: for each, the path of the field in the entity, the column name and its type;
- the key columns for account and ID;
- the `fetched_at` column (required): when the engine fetched the version in the row. The guard and sweeps use it, so it moves on every refetch, changed or not;
- a changed-at column (optional): updated only when a write actually changes the row's snapshot, so readers can use it to pick up changes incrementally;
- the generation column;
- the snapshot column, holding the whole entity;
- the two delete columns (rule 4): the `deleted_at` column, a timestamp, null while the row is live; and the `delete_confirmed` column, a boolean, true once the delete is confirmed and false while the row is live or its delete provisional. Every delete marks the row in these columns, and a delete of an entity never written inserts a stub row (section 7.3), so the mapped columns and the snapshot column must accept null. A mapping has no other way of recording a delete.

**Removing deleted rows.** A deleted row stays in its table, marked, unless `schedule.remove_deleted_rows_after` is set. That setting is off by default and, when set, at least one hour. With it set, the engine removes rows whose `deleted_at` is older than that period (section 9.4). It is not a way of deleting: every delete has marked its row first, and the row stays visible, marked as deleted, until the period has passed. Readers must therefore filter on the `deleted_at` column whether or not the setting is on. When the setting is on, `Settings::warnings` returns a warning (`SettingsWarning::DeletedRowsStayVisible`) for every place that shows the settings; stage 5 shows it in `sync`. Its text, with the period in place of `{after}`:

> schedule.remove_deleted_rows_after is set: a deleted row is removed only once it has been deleted for {after}. Until then it stays in the table, marked as deleted. Keep filtering on the deleted_at column in every query.

A row can be marked deleted by mistake: a provisional delete, such as a child row its parent's list left out, is undone when a later pass sees the entity live, and with sweeps on that is the next sweep. A removal period shorter than the sweep interval can remove such a row first, and then it is absent, not marked, until the next sweep lists it again (or, for an entity the list omits, until it changes). So when both are set and `schedule.remove_deleted_rows_after` is shorter than `schedule.sweep_interval` (one hour against the default of a day, say), `Settings::warnings` also returns `SettingsWarning::RemovalBeforeNextSweep`. Its text, with the period in place of `{after}` and the interval in place of `{sweep_interval}`:

> schedule.remove_deleted_rows_after ({after}) is shorter than schedule.sweep_interval ({sweep_interval}): a row marked deleted by mistake can be removed before the next sweep has checked it again. Set the period to at least the sweep interval.

Mappings are validated twice: against the OpenAPI spec (the field path exists on that object and its type fits the column type) and against the real target through `Target::validate`. A failure of either halts that entity type only; other types keep syncing.

**Applying changes while running**

- Limits, schedules, thresholds and secret references apply at once.
- Any change to an entity type's mapping gives that type a new generation, with one exception: a change that only removes columns applies at once with no new generation, since it needs no data. A rename counts as a removal plus an addition and does start one. Generations are per type. The engine stores each applied mapping to detect and classify changes.
- A new type starts at its first generation and is backfilled. A removed type stops syncing; its rows are left alone. A type removed and added again gets a new generation.
- A type whose mapping has a problem (a `settings/{type}` or `target/{type}` error) keeps its applied mapping and generation until the problem is cleared.

**Generations are in place.** The key stays (account, id). A write overwrites the row and stamps the current generation. When the type's backfill completes, the rows it did not write that are still on an older generation are leftovers (section 9.4), except rows with a confirmed delete: the leftover scan leaves them out, so after a mapping change they keep their older generation, their old mapped columns and their snapshot (section 15.6). A row's generation therefore says which mapping wrote it only while the row is live or provisionally deleted.

## 9. Engine

### 9.1 Tasks

The supervisor owns these tasks:

- **Lease keeper.** Acquires and renews the lease. Without it the instance is on standby: it serves status and nothing else.
- **Event pollers**, one for v1 and one for v2, each if enabled.
- **Notification workers.**
- **Backfiller.** It runs every backfill and every sweep, one pass at a time (section 9.4). A separate sweeper would only take turns with it. When the setting is on, it also removes long-deleted rows (section 9.4).
- **Control handler.**

The worker and the backfiller share one lock, the unit gate, so they never write at the same time (rule 9). The worker holds it from reading its records to settling them; the backfiller holds it from planning its write to saving its progress, and never during a Stripe call. A page of a child type's leftovers makes no Stripe call and holds it from its scan to its save. The removal of deleted rows does not take it: the target checks each row's condition as it removes it.

Webhook ingest is not an engine task (section 9.6).

### 9.2 Event polling

- Stripe's event lists are per account: a platform-scope poll never returns a connected account's events. So when Connect is enabled:
  - Connect webhooks are the live source for connected accounts. Sweeps are the safety net.
  - Connected accounts' events are polled as well, **on by default**, behind a setting that can turn it off. A second setting gives the share of the events rate limit that connected accounts may use; the platform scope keeps the rest. Accounts are polled in rotation, the one polled longest ago first, so no account is starved and an outage is caught up in the same order. The choice of which account is next is a separate scheduling policy, so it can be replaced later (for example by one weighted towards active accounts).
  - One full rotation takes the number of accounts divided by the connected accounts' share of the events rate, per stream: at the defaults (5 requests a second, half of them for connected accounts) about 7 minutes for 1,000 accounts and about 11 hours for 100,000. Gap detection for a connected scope has to allow for that (section 15.5).
  - With that polling off, a connected account has no event cursor and so no gap detection of its own. Its changes are lost only if the webhook receiver was unreachable for longer than Stripe keeps retrying (about three days). So two signals backfill every scope: the platform's cursor falling out of retention, and **receiver silence**, a gap in the receiver's heartbeat (section 9.6) longer than a configurable threshold, which defaults to a little under Stripe's retry window. The engine merely being offline does not backfill connected accounts, because a receiver that stayed up kept queueing their notifications. Stage 4 runs the platform scope only, so receiver silence counts there only while no event poller is on; with a poller on, the cursor already detects gaps (section 12, stage 4 decision 10). Connected scopes are stage 9's (section 15.5).
- Cursors, gap detection and backfill state are keyed by scope.
- Each poller keeps a cursor per scope in the datastore. The event lists are eventually consistent: an event can become visible after a newer one did. So the cursor advances only to the newest event that is at least a **settle age** old (a setting, in seconds, measured from the event's `created` against the engine clock). Younger events are still acted on at once, but stay ahead of the cursor and are read again on later polls until they have aged past it.
- The poller drops event IDs it has already acted on, so a re-read publishes nothing new. That set is held in memory only: after a restart or failover the events ahead of the cursor are published once more, which is harmless because notifications only cause a refetch.
- An event that becomes visible later than the settle age is missed by polling. Webhooks and sweeps cover it; status reports the configured settle age so the trade-off is visible.
- For each event it publishes a notification for the entity the event names, in the event's account.
- The cursor advances only after the notifications are published.
- If a scope's cursor has fallen out of Stripe's retention window, or the engine was offline longer than the configured threshold, the poller reports a gap for that scope and it is backfilled.

### 9.3 Notification processing

For each pending record: fetch the entity (rate limited), decide by rule 4, build the row or the delete mark from the mapping, apply through the target, then acknowledge with the sequence it started from. Writes are grouped into small batches per table. The order of effects is: target write, required observers, the confirming-refetch publish, acknowledgement (rule 6, section 7.9). A transient failure defers the entity with backoff; repeated failure parks it.

The worker reads and keeps no delete state, and has no datastore: whether a write restores a deleted row, is skipped for a confirmed delete, or leaves a mark as it is, is the target's decision inside the write (section 7.3). A record for an entity whose delete is already confirmed is therefore fetched like any other, and the target skips its write.

An entity type with no retrieve endpoint of its own (discounts, line items) is fetched through its parent. A registry in core records, per type: how to retrieve and list it, which scopes it lives in, its parent if any, and which event types name it.

The first build covers seven types. Five are the ones the reference consumer compares: customer, product, price, subscription and invoice. Two exercise the awkward structural cases from the start, so the registry is proven against them: subscription item (an embedded list that is cut short and needs its sub-list paged) and invoice line item (no endpoint of its own; fetched through its invoice). The remaining types follow in a later stage.

### 9.4 Backfill, generations and sweeps

A backfill and a sweep are one kind of **pass**; only the reason differs, and with it the observer events. A pass covers one listed type in one scope and the mapped child types under it, which have no pass of their own. It pages the listed type's list and writes rows straight from the pages, each parent with its whole child list. Only an embedded list object counts as the whole child list: a parent whose embedded list field is absent or `null` has its children listed from their own endpoint, never taken as having none. Then it settles the leftovers (below) and completes. Progress is saved per unit (a list page, a page of leftovers, the completion), so a pass resumes after a restart and a repeated unit sends the same event IDs. Every unit keeps one order of effects, with no exception: target write, required observers, the hand-over of entities to the worker, the save (rule 6, section 7.9). A repeated page of leftovers may send fewer events (below, and section 7.9). The backfiller runs one pass at a time. It resumes a stored pass first; otherwise it starts a pass for a type never done or on a new generation, listed types in a fixed order; otherwise, of the types with another reason, the one whose group's last pass started longest ago, so a type whose pass outlasts the sweep interval does not starve the others.

Event polling is running before a pass starts, so changes made during it arrive as notifications: no pass starts in a scope before every poller that is on has its event cursor there.

A type needs a pass when:

- it has no completed pass for its current generation (first run, new type, mapping change);
- a poller reported a gap for the scope;
- the webhook receiver was silent past its threshold while no poller is on (section 9.2);
- Connect is enabled and a connected account is new to the engine (connected accounts are backfilled exactly like the platform account; stage 9);
- a control command asks, or an error is cleared (section 9.5);
- the sweep interval has run out since its last pass started, or a sweep command asks. That pass is a **sweep**.

The triggers are times, not flags: a gap report, a silence detection or a command stores when it happened, and a type needs a pass when the earliest start among its group's last completed passes is before it. Gap reports and demands are never deleted.

A list cursor that Stripe refuses (its object was deleted) restarts the listing once, in the same pass. A second refusal is an error of the type, and the pass is dropped, so that once the error is cleared a new pass starts from the first page. A row that cannot be written from a page (a value that does not fit its column, or a child list that fails because the parent was deleted meanwhile) is handed to the notification worker, which defers and parks it like any other; the page goes on.

When a connected account disconnects (its requests return `account_invalid`), the engine marks that scope disconnected, stops all work for it, leaves its rows untouched and emits an observer event. This is not an error and halts nothing. Sweeps skip the scope, so its rows are never leftovers. Status lists disconnected scopes. A scope that reconnects is backfilled like a new one. This is stage 9's and not built yet (section 15.5).

After the listing, **leftovers** are the rows of a covered table that the pass did not touch: rows with a generation below the type's current one, or with `fetched_at` before the pass started. The scan leaves out rows with a confirmed delete, so they cost a pass nothing; a leftover that is marked deleted has a provisional delete. Leftovers are settled table by table, the listed type first.

- **Leftovers of the listed type** are retrieved from Stripe before anything is marked, because a list can omit an entity that still exists.
  - A live one is written like a page row, with its children; if its row has a provisional delete, the write restores it (rule 4). One that cannot be written (a value that does not fit its column) is handed to the notification worker, which parks it, whether its row is live or provisionally deleted.
  - A live row that is not live in Stripe (a deleted stub or "not found") is handed to the notification worker as a notification with source `Leftover`, and the worker applies rule 4 with its recheck.
  - A row with a provisional delete is settled by the pass itself. A deleted stub confirms its delete. "Not found" restamps it with the pass's start and generation: it stays provisionally deleted and stops being a leftover of this pass.
  - A retrieve that fails with a permanent error hands a live row to the worker and leaves a provisionally deleted one as it is. Neither is restamped, so a repeat of the unit retrieves it again.
- **Leftovers of a child type** are not retrieved. Each gets one provisional delete mark, live and provisionally deleted rows alike, dated (`deleted_at`) at the time of its page, with the pass's start as its fetch time (`fetched_at`, the evidence); on a row already marked, the target keeps the row's own `deleted_at` (section 7.3). Dating the mark at the page, not at the pass's start, keeps a long pass from marking a row that is already past the removal period (section 8). The pass wrote each parent's whole child list, so absence from it is the evidence. For subscription items, which do have a retrieve endpoint, this departs from "each leftover is retrieved". A page of a child type's leftovers keeps the usual order of effects.
- That evidence is missing when a parent was handed to the worker for a reason other than being gone: a value that does not fit its column, a child list that failed, or a retrieve that failed with a permanent error. The pass then marks and restamps no child row. The child types still get their completion record, so their stale rows wait for a later pass; the record of every covered type says so (`children_unseen`), and status shows it with the type's last pass.
- When the target refuses some ops of a unit, the unit is not saved and is repeated; before it returns, it sends the events of the applied ops.

**Removing deleted rows.** When `schedule.remove_deleted_rows_after` is set (section 8), the backfiller removes the rows that have been deleted for longer than that period. It is not a way of deleting: every delete has already marked its row, and the row has stayed visible as deleted for the whole period. The removal runs at the start of a backfill step, before the step chooses a pass or goes on with the one in hand, so also while a pass is in hand. It is due whenever the backfill loop starts (with each session, and again when the loops start after a pause or a halt, or the loop after a panic) and then once an hour (`REMOVE_DELETED_EVERY`). A step in which the removal is due and some type is mapped and not halted makes the removal calls and then ends, even if no row was removed; it does no pass work. After the same clock-skew check as any target write (rule 8), it makes one `remove_deleted` call (section 7.3) for each mapped type that is not halted, in `EntityType` order, each under a fresh permit and its lease deadline, removing at most 1,000 rows (`REMOVE_DELETED_LIMIT`) whose `deleted_at` is older than the period. A table that returned the limit makes the removal due again at once, unless a call failed. The removal is optional, so it never halts a type or the pipeline: a `remove_deleted` call that fails, transiently or not, neither fails the step nor is its type's error. The other types go on, the removal is next due an hour later, and pass work goes on meanwhile. The backfill loop raises each failed call as an error record of scope `Notice`, `remove_deleted/{type}/{kind}`, which halts nothing and shows in status with the other records; the next removal that succeeds for the type clears it, as does any removal step once the type is no longer mapped (a halted type keeps it, since its cause may still be there), or it can be cleared through control. A type shows one such record, for how its removal fails now: when its call fails, its removal records of every other kind are cleared, and the record of the current kind is raised again, counting up and keeping its first-seen time. A call that fails with `Fenced` is the one exception: it is not an error of the removal but a sign that this instance has lost its lease, so it fails the step, the removal stays due, and the backfill loop ends as for any fenced write. A failed clock-skew check, or a permit that has lapsed before a call, still fails the step, as before any target write. A removal step that does not fail is not counted as a success of the backfiller: it does not end the backfiller's failure streak (section 9.5), so pass steps that keep failing halt the pipeline (`backfiller/{kind}`) after `halt_failing_task_after` even while the hourly removal succeeds. The time spent in removal steps counts towards an open streak (section 15.6). Nor does it replace the pass state that status shows when the backfiller has not loaded that state yet, as after a restart of the loops, when the removal comes first. No observer event is sent for a removed row: its delete was announced when the row was marked.

### 9.5 Errors, pausing and halting

- A task that fails is restarted with backoff (1 s, doubling to 60 s). Its failures are counted and timed: a streak of failures starts at the first and ends at the next success. A streak does not span a period in which the task was not running.
- When a task fails again after failing continuously for the threshold (`halt_failing_task_after`, 10 minutes by default), or on a permanent error, the affected entity type is halted if the problem is confined to one type (schema mismatch, missing key permission). Otherwise the pipeline is halted. A setting makes any type-level halt stop the whole pipeline instead, for users who need their tables to move together.
- A halted type's notifications keep collecting, merged per entity. A pass over a halted listed type is set aside and resumes when the type does; a halted child type drops out of its parent's pass, and its rows are left as they are. When a type's error is cleared it drains its notifications. Clearing also asks for a backfill of the type's listed type when the type is a child type, because the live path skipped its rows while it was halted, or when the error was first seen longer ago than the offline threshold. This holds whether the error is cleared through control or clears itself.
- A halted or paused pipeline keeps its lease keeper, control handler and status running and does no other work.
- Each error is a record with an ID, kind, component, first and last time seen, count and message. Clearing it through control resumes the work.

### 9.6 Webhook ingest

A library function in core that needs only the secrets and notification-publish traits, so it can run on an API server while the engine runs in a worker.

- It verifies the signature against every current signing secret, within the timestamp tolerance, on the raw body.
- It accepts both snapshot and thin payloads and extracts the entity, type and account.
- It answers success only after the notification is published.
- While it is able to accept webhooks, the receiver records a heartbeat through the notification store at a regular interval. With several receivers, any one counts. The engine reads the heartbeat history to detect receiver silence (section 9.2). In the local build the receiver and engine are one process, so receiver silence and engine downtime coincide.

Stripe disabling the endpoint after repeated failures is not detectable this way. Sweeps cover it, and status shows the time of the last webhook.

### 9.7 Latency

Because every trait may be remote:

- settings and secrets are fetched through their traits on every use, so those implementations are expected to answer from their own cache. Core ships a caching wrapper (a time limit, refresh on a reported rejection) that any provider can be put behind, so a remote provider does not have to write its own;
- progress is saved per page or per batch, never per entity;
- acknowledgements are batched, and no delete state is read before a write;
- waiting calls long-poll;
- the only per-entity remote call is the Stripe fetch.

## 10. Relay and agent

### 10.1 Shape

```
engine ── Target (relay client) ──► hub ──► agent ── Target (driver) ──► database
```

The hub has two faces, engines and agents, and both attach over a **link**: a framed duplex stream. Links in this repository: in-memory and WebSocket.

### 10.2 Protocol

- A handshake carries the protocol version, the peer's credentials and, for an agent, its driver kind.
- Requests and responses are matched by ID and correspond to the target operations in section 7.3, plus heartbeat and an orderly "going away" message.
- Every request carries its deadline.
- Frame size is limited; large batches are split by the client.

The encoding is left to the builder, but the version is negotiated in the handshake so it can change.

### 10.3 Hub extension points

The hub is generic over:

- **Authenticator:** turns handshake credentials into an identity and the route it may use. The local build accepts everything. A hosted build checks tenant credentials.
- **Route key:** opaque to the hub. Locally there is one route. Hosted, it is a tenant and pipeline.
- **Registry:** which agents are connected for which route. Several agents may serve one route for high availability; the hub picks a healthy one and may retry a request on another, which is safe because operations are idempotent.
- **Policy hook:** limits per route, such as request rate and frame size.

Several engine instances may attach for the same route; the lease decides which one's writes succeed.

### 10.4 Agent

- Configured with the relay address, its credential and the database connection, the last two through the secrets trait.
- Dials out, reconnects with backoff and jitter, and serves requests through its driver.
- Executes only the fixed operations. Table and column names are validated and quoted; values are always bound parameters. It may be given an allow-list of tables.
- Sees entity data but never Stripe credentials.

### 10.5 Local build

`sync` starts the hub, one agent and the engine in one process, joined by in-memory links, with SQLite for the datastore, lock and notification store. It serves the webhook endpoint and, on loopback, status and control. Settings come from a file and flags; secrets from environment variables or files.

## 11. Testing

- Each rule in section 5 has direct unit tests.
- Core ships in-memory fakes of every trait, with injectable delay and failure.
- End-to-end tests run the engine against the in-process mock on the virtual clock, with faults on. A verifier compares the target with the mock's latest-state subscription. After quiesce and a sweep the target equals the truth, with every fault on. "A row never regresses" is asserted in runs with stale reads off, and in runs with stale reads on where the refetch wait is set above the mock's maximum stale lag. In other runs rule 10 allows a stale read to move a row backwards until the next sweep. A further test shows the confirming refetch repairing a stale write without a sweep.
- Failover tests run two instances on one lock and stall or kill the holder mid-write.
- Relay tests inject dropped, delayed and duplicated frames on the link.
- Postgres driver tests need a real server and are opt-in; everything else runs with SQLite.

## 12. Decisions

**Decided in conversation**

- One engine per pipeline.
- Supervised tasks.
- Sweeps are user-configurable.
- Fetch-time guard on upserts.
- Notifications cleared by store-assigned sequence.
- The Stripe client and clock are passed in.
- The user owns all DDL; no engine table in the target.
- Control inputs exist.
- Deletes mark the row; nothing else records them (stage 4b). *(This line replaced, on 2026-12-04, the first design, in which a delete was recorded as a tombstone in the engine's datastore, and a mapping could choose to remove a deleted entity's row outright, made safe by lease deadlines and those tombstones; see "Deletes are kept in the target row" below.)*
- Generations are in place.
- WebSocket for the relay link.
- The relay supports both in-memory single-route use and authenticated multi-tenant use.
- Scope of this repository (section 1).
- The engine fetches settings and secrets through their traits every time it uses them; caching and refreshing are the implementations' job.
- Event cursors advance only to the newest event at least a configurable settle age old.
- Connect is opt-in. Connected accounts sync live through webhooks and are backfilled like the platform account. Their events are also polled, behind a setting, with a configurable share of the events rate limit. The polling was first decided as off by default and changed to on by default on 2026-12-04.

**Proposed while writing, then confirmed one by one**

1. *(confirmed)* Two timestamp columns: a required `fetched_at` for the guard and sweeps, and an optional changed-at column that moves only when the snapshot changes.
2. *(confirmed)* The datastore trait is a fenced key-value store with typed wrappers in core.
3. *(confirmed)* Any mapping change bumps that type's generation, except a change that only removes columns; generations are per type.
4. *(confirmed)* Leftovers are retrieved from Stripe before they are taken as deleted, except those with a confirmed tombstone. *(Stage 4b replaced the tombstone part: the leftover scan leaves out rows with a confirmed delete.)*
5. *(confirmed)* Observers are required (accepted before acknowledgement, resent after a crash) or best-effort (buffered, dropped when behind, drops counted).
6. *(confirmed)* A problem confined to one entity type halts that type, not the pipeline, unless a setting asks for a full halt.
7. *(confirmed)* Live refetches take priority over backfill within the rate limit, with a reserved share for backfill and sweeps.
8. *(confirmed)* First build covers seven entity types: the reference consumer's five, plus subscription item and invoice line item.
9. *(confirmed)* Target drivers in this repository: SQLite and Postgres, with a written check that the contract fits MongoDB before it is frozen.
10. *(confirmed)* A default HTTP Stripe client ships here. Each mapping states a vendored API version; requests for that type use it, and changing it starts a new generation.
11. *(confirmed)* A paused or halted pipeline keeps its lease, so control commands are still recorded through fenced writes.
12. *(confirmed)* Only a deleted stub, or a "not found" backed by a delete event, is a final delete. A bare "not found" is rechecked after a delay and stays revocable (rule 4).
13. *(confirmed)* Tombstones live in the datastore for soft-delete tables too. *(Replaced by stage 4b: the target row is the only record of a delete.)*
14. *(confirmed)* The platform's account ID comes from `GET /v1/account` (the mock gains that endpoint), with an optional setting as check and fallback. The ID is stored on first run and a later mismatch halts the pipeline.
15. *(confirmed)* A disconnected connected account stops quietly and keeps its rows.
16. *(confirmed)* Two settings narrow the stale-read window: a refetch wait (on, small) and a confirming refetch (off). "Never regresses" is tested with stale reads off, and with them on when the wait exceeds the mock's stale lag.

17. *(confirmed)* When connected-account polling is on, accounts are polled in rotation. Confirmed again on 2026-12-04, when the polling became on by default: the account polled longest ago goes first.
18. *(confirmed)* With it off, every scope is backfilled when the platform's cursor falls out of retention or the webhook receiver's heartbeat shows a silence past a threshold.
19. *(confirmed)* The event poller's set of already-seen event IDs is held in memory only.

**Changed while building stage 1 (2026-12-02), confirmed 2026-12-03**

These came out of code review after the design was approved. Each corrects or extends the text above, and all were confirmed on 2026-12-03. Confirming item 2 also added reader guidance to section 7.3: the stamp is taken when the write starts, so readers re-read a small overlap.

1. An upsert with an unchanged snapshot still rewrites the mapped columns (section 7.3). The approved wording would have left new columns empty after a mapping change.
2. The changed-at column uses the database's clock at write time (section 7.3).
3. Timestamps cross the target trait at microsecond precision (section 7.3).
4. Defer and park are batch calls that carry a sequence; pending takes exclusions and returns the next-due time (section 7.6).
5. A new notification does not shorten a delete recheck's wait (section 7.6).
6. A delete event followed by a live fetch is rechecked before anything is written (rule 4).
7. A lock request is refused while any unexpired lease exists, the holder's own included; a release after expiry is not a clean handover (rule 8).
8. The settings cache serves the last settings only through transient provider errors; permanent errors surface (section 9.7).
9. Settings reject a secret reference that looks like a secret value (`sk_`, `rk_`, `whsec_`).
10. A MongoDB target would declare its fields in a collection schema validator, so the same validation contract applies to every driver. To revisit when MongoDB is designed.

**Decided while building stage 3b (2026-12-03), confirmed 2026-12-04**

These answer the questions section 15.1 left to stage 3b (1 to 8), and record what changed while building (9 to 19) and in the fixes after the final review (20 to 27). Decision 27 was confirmed on 2026-12-03 and the rest on 2026-12-04.

1. *(confirmed)* Event identity for required observers is that of the work, not the fetch: `{account}/{type}/{id}#n{seq}#{tag}`, where `seq` is the sequence the record was read at. A crash repeat reads the same sequence, so a consumer can drop it. Stage 4 adds an identity for a list page.
2. *(confirmed)* The fence bar is raised when a session starts, which is when the lease becomes writable: at once after a clean handover, one margin after acquire after an unclean one. The session's first act is an empty fenced write to the datastore and an empty fenced `ack` to the notification store, so the previous holder's token stops working from then on.
3. *(confirmed)* The lease keeper times the lease on the engine clock only: the deadline is the reading before the lock call plus the duration, less the margin, and `writable_from` comes from the reading after it. The store's own times are not used, which also removes the empty writable window when the store's clock is ahead.
4. *(confirmed)* `CALL_TIMEOUT` stays a constant. The bound sits inside the throttle for Stripe calls, so time spent waiting for a token does not count against it. Account resolution's Stripe call is bounded the same way.
5. *(confirmed)* A malformed 200 from `/v1/account` does not halt; it is retried like a transient error and counts towards the halt threshold.
6. *(confirmed)* The worker is one batch unit at a time: fetches run concurrently up to `worker_concurrency`, applies are sequential, so rule 9 holds by construction. A slow fetch delays its batch.
7. *(confirmed)* An error raised by validating a settings version clears by itself when a later version validates clean for that type. Every other error is cleared through control, which also resets the consecutive-failure counts and failure streaks.
8. *(confirmed)* A `RateLimited` step failure is reported and waited out. It is neutral to the halt threshold: it neither starts a failure streak nor ends one.
9. *(confirmed)* The worker's effects go in this order: target write, tombstone, required observers, the confirming-refetch publish, acknowledgement. Observers come before the confirm publish, so a repeat after an observer failure reads the same sequence and sends the same event IDs. *(Stage 4b removed the tombstone step: target write, required observers, the confirming-refetch publish, acknowledgement.)*
10. *(confirmed)* The confirming refetch (rule 10) covers every first fetch of an entity that ends in a complete upsert, not only writes that changed the row, because a stale read can equal the row. A confirm that finds a difference is confirmed again; a confirm that finds nothing new ends the chain. A notification that arrives while a confirm is outstanding gets its own confirm. To tell these apart, `NotificationSink::publish` returns the sequences it assigned, and the worker keeps the sequence of each outstanding confirm in memory for one session. Deletes, skips and entities with a confirmed tombstone are not confirmed. A failed confirm publish fails the unit before the acknowledgement, so the repeat confirms. *(Stage 4b replaced the tombstone part: an entity with a confirmed delete is fetched and its write skipped by the target, so it is a skip and is not confirmed.)*
11. *(confirmed)* A session starts in this order: settings read through the gate, fence writes, notices, load pipeline state, save any state change still unsaved, type checks, then account resolution only when the run state is running, just before the loops start. A halted or paused pipeline makes no Stripe call (section 9.5).
12. *(confirmed)* A session-start failure is a failed step of a task named `session` (error ID `session/{kind}`), counted, backed off and halted like a loop step. `TaskRestarted` is sent only when the step will be retried, not on the failure that halts.
13. *(confirmed)* A halted pipeline stops its loops at the end of every coordinator pass, including while a session step is waiting to retry or a state save keeps failing.
14. *(confirmed)* A settings read failure inside a loop that is not `Fenced` is reported by the settings gate only; the loop keeps its last settings.
15. *(confirmed)* A deferral event carries the new attempt count in its tag (`deferred{n}`). A delete recheck is reported as an entity-deferred event tagged `recheck`.
16. *(confirmed)* A child entity type that is halted is skipped like an unmapped child, so it does not block its parent.
17. *(confirmed)* State-changing control commands go through the coordinator and are answered after the loops have stopped or started. A failed save changes nothing. Commands that need the lease are refused on standby and before the pipeline state is loaded.
18. *(confirmed)* `NotificationSink::publish` returns the sequences it assigned, one per item in batch order, strictly increasing. This widens the port; the fake, the SQLite store and the contract suite follow it.
19. *(confirmed)* The end-to-end comparison follows the reference consumer: a row may sit at any state from its last announced change onward, because Stripe makes silent changes that only sweeps repair (rule 10, section 9.4).
20. *(confirmed)* A unit keeps the token it started with, and takes a fresh permit for it from the lease keeper just before each target call (the skew check and every apply batch), so a unit may outlast the window it started with while the keeper renews. If the lease no longer gives that token a permit, the unit ends and the session ends as lost, not fenced: the keeper keeps the token and may still win the lease back.
21. *(confirmed)* A `PastDeadline` answer from the target is a transient failure of the unit, retried with a fresh permit, not a fence. Only a store's `Fenced` ends a session as fenced.
22. *(confirmed)* A session that ends fenced makes the lease keeper give its token up: it stops renewing it without a release, since another holder may exist and the lock has no unclean release, and acquires again once the lease expires, for a higher token or not at all. The fenced token is not used for a new session, and the session's health shows the reason meanwhile.
23. *(confirmed)* A type whose mapping has a problem in the settings in force is never worked, whatever the error records say: the worker skips it like a halted type. Clearing an error through control checks the types again, so a `settings/{type}` or `target/{type}` record whose problem remains comes back, and the `settings/{type}` records are raised even when the target's check fails.
24. *(confirmed)* Children written through a parent are checked against their tombstones (rule 4), with one read per unit: a child with a confirmed tombstone, or a revocable one no older than its read, is not written; one with an older revocable tombstone is written as revived and its tombstone dropped. *(Replaced by stage 4b: the target weighs each child's write against its row's mark (rule 4, section 7.3), and nothing is read first.)*
25. *(confirmed)* If a loop is aborted when its stop grace runs out, the lease is not released cleanly, because the aborted unit's write may still land before its deadline: it is left to expire and the next holder waits one margin. A stop cuts short only a long-poll that is still waiting; a unit that has read records runs to its end or to the grace.
26. *(confirmed)* `ErrorScope` is stored in snake_case, externally tagged: `"pipeline"`, `"notice"`, `{"type": "customer"}`.
27. *(confirmed by the user, 2026-12-03)* A task halts on time, not on a count: a failing step halts its type or the pipeline once the task has been failing continuously for `halt_failing_task_after` (default 10 minutes; zero halts on the first counted failure), measured on the engine clock from the first failure of the streak. Earlier failures are retried with backoff and a `TaskRestarted` notice. This replaces `max_task_restarts`, which halted after about half a minute of outage. Session start steps follow the same rule; permanent errors halt at once. A streak does not span a period in which the task was not running: it starts clean with each session, each start of the loops, and each time the pipeline stops or starts running, and a fenced session's reason is shown in status without starting one.

**Decided while building stage 4 (2026-12-04), confirmed 2026-12-05**

Items 1 to 16 are the stage 4 plan's decisions D1 to D16, each recorded with any change made while building. Items 17 to 22 were decided while building, and items 23 to 28 in the fixes after the whole-branch review. The user confirmed all of them on 2026-12-05, with one change (item 15).

1. *(confirmed)* A backfill and a sweep are one pass. Its leftovers are the rows of a covered table with a generation below the current one, or with `fetched_at` before the pass started (section 9.4).
2. *(confirmed)* One task, the backfiller, runs every pass, one at a time, listed types in `EntityType` order. Section 9.1 listed a backfiller and a sweeper; they would only take turns. Amended by item 25: `EntityType` order holds only among stored passes and among generation passes.
3. *(confirmed)* A pass over a listed type covers the mapped child types under it. A child type has no pass of its own.
4. *(confirmed)* Each leftover of a listed type is retrieved, on the background lane of the rate limiter. A live one is written like a page row, with its children. One that is not live is handed to the notification worker as a notification with source `Leftover`, which applies rule 4 with its recheck. A row with a confirmed tombstone is restamped without a retrieve. Changed while building: a soft-deleted leftover is restamped only when its retrieve was not live, not when the retrieve failed. A restamp after a failed retrieve hid the row from a repeat of the unit, so a failed save lost item 5's flag and the repeat deleted the children of a parent it had not seen. A leftover whose retrieve fails with a permanent error is handed over and stays a leftover. *(Stage 4b replaced the tombstone parts: a row with a confirmed delete is not a leftover at all, and a row with a provisional delete is settled by the pass itself (section 9.4).)*
5. *(confirmed)* The leftovers of a child type are deleted without a retrieve, with a revocable tombstone dated at the pass's start, because their parent was listed or retrieved in the pass with its whole child list. This departs from "each leftover is retrieved" for subscription items, which do have a retrieve endpoint. Changed while building, narrowed: a pass deletes child leftovers only when it saw every parent's child list. The pass record's `children_unseen` is set when a parent is handed to the worker for a reason other than being gone (a projection error, a failed child list, a permanent retrieve error). With it set the pass deletes and restamps no child row, and the child types still get their completion record, so their stale rows wait for a later pass. The plan's version deleted live child rows on weak evidence, against rule 4. The cost: child rows of children really deleted stay until the first pass in which every parent could be written. *(Stage 4b replaced the tombstone part: each such row gets one provisional delete mark, and no tombstone is written. The mark was dated at the pass's start; after the stage's whole-branch review it is dated at the time of its page, with the pass's start as its fetch time.)*
6. *(confirmed)* Rule 9 between the worker and the backfiller is one lock, the unit gate. The worker holds it from reading its records to settling them; the backfiller holds it from reading tombstones to saving progress, not during its Stripe calls (section 9.1). *(Since stage 4b, which removed the tombstones, the backfiller holds it from planning its write.)*
7. *(confirmed)* `fetched_at` is the engine clock's reading when the rate limiter lets the request through, not when the caller asked (rule 3).
8. *(confirmed)* Generations are published with the settings version they were computed for, and a loop skips its step while the two differ. A type removed from the settings and added again gets a new generation.
9. *(confirmed)* Passes are triggered by times, not flags: a type needs a pass when its group's last completed pass started before the newest demand (gap, silence, command) or is older than the sweep interval. Gap reports and demands are never deleted.
10. *(confirmed)* Receiver silence backfills a scope only when no event poller is on for it, and at most once per threshold. With a poller on, the cursor already detects gaps. As built, silence counts only when webhooks are on and both pollers are off.
11. *(confirmed)* No pass starts before the scope has an event cursor for every poller that is on (section 9.4).
12. *(confirmed)* A list page request that carries a cursor and fails as invalid (the cursor's object was deleted) restarts the listing once, keeping the pass's start time. A second refusal is a type error. Amended by item 24: it also drops the pass.
13. *(confirmed)* Event identity for a page: `{account}/{type}/{id}#p{pass start in µs}.{unit}#{tag}`, so a repeated unit sends the same IDs. A pass's own events (started, completed) are `{account}/{type}#p{pass start in µs}#{tag}`.
14. *(confirmed)* Clearing a type error asks for a backfill of the type's listed type when the type is a child type (the live path skipped it while halted), or when the error is older than `offline_backfill_after` (section 9.5).
15. *(confirmed)* `convergence_guaranteed` in status is true when `schedule.sweep_interval` is set and no mapped type's last pass has `children_unseen` (item 27). Changed at confirmation: it was true whenever sweeps were on, but a parent that stays unwritable keeps every pass from deleting child rows (item 5), so sweeps alone do not promise convergence.
16. *(confirmed)* A row that cannot be written from a page (a projection error, or a child list that fails as invalid because the parent was deleted meanwhile) is handed to the worker as a notification, which defers and parks it like any other. The page goes on.
17. *(confirmed)* A pass record has a third phase, `Done`, between the last page of leftovers and the completion. Status shows it as "leftovers".
18. *(confirmed)* A type with a `settings/{type}` or `target/{type}` error keeps its applied mapping. If its stored record is marked removed, it is reconciled against no mapping, so it stays removed and its generation does not move; reconciling it against its own mapping would have bumped it. Applying mappings runs again after an error is cleared, not only when the settings version changes, so a type whose target error is cleared under the same version gets its new generation.
19. *(confirmed)* The rows and leftovers counts in each covered type's completion record are those of the whole pass, since the pass record keeps one count of each.
20. *(confirmed)* A pass over a listed type that is halted keeps its record and resumes when the type does; one over a type no longer mapped is deleted.
21. *(confirmed)* `Backfill` and `SweepNow` are accepted while the pipeline is paused or halted. The pass runs once it runs again.
22. *(confirmed)* Item 14 applies to every type error, whatever component raised it. It asks for no pass when the listed type is no longer mapped.
23. *(confirmed)* A page of a child type's leftovers writes the revocable tombstones of the rows it deletes before it deletes them, an exception to the order of effects (rule 6) for that unit only, because its own delete takes the rows out of the scan a repeat would use. The listed type's page of leftovers keeps the usual order: revoking a tombstone before the write that revives its soft-deleted row would, if the write failed, leave that row deleted with nothing to revive it, since a sighting without a tombstone is not written over a deleted row. When the target refuses some ops of any unit, the unit drops the tombstones of the rows the applied ops revived and sends their events before returning without a save. The events of a leftovers unit that fails after its target write are not sent on the repeat (section 7.9). The user accepted this loss on 2026-12-05; saving the pending events with the progress record was the alternative. *(Stage 4b replaced the tombstone parts: with no tombstones, the ordering exception and the tombstone cleanup are gone, and every unit keeps the usual order of effects. A unit whose ops the target refuses in part still sends the events of the applied ops before it returns, and the loss of events on a repeat remains.)*
24. *(confirmed)* A second refused list cursor in one pass drops the pass record (fenced) before the type error is reported, so that once the error is cleared a new pass starts from the first page. Keeping the record resumed the same refused cursor every time.
25. *(confirmed)* The backfiller chooses, in this order: a stored pass (in `EntityType` order); a type never done or on a new generation (in `EntityType` order); then, of the types with another reason (gap, silence, command, sweep), the one whose group's earliest last start is oldest. A type whose pass outlasts the sweep interval no longer starves the types after it.
26. *(confirmed)* An embedded child list that is absent or `null`, or an object without a `data` array, is not "no children": the children are listed from their own endpoint. Since item 5 a pass takes a child's absence as evidence that its row is deleted.
27. *(confirmed)* `children_unseen` is carried into the completion record of every covered type (`PassDone`), and status shows it with the type's last pass. There is no observer event for it.
28. *(confirmed)* A demand stamped at the same instant as a pass's start asks for no pass: the comparison stays strictly later. A pass that started at T makes every fetch at or after T, so it satisfies a demand stamped at T; a child type cleared from a halt at T and not yet in that pass's coverage is still picked up, because its own done record is older.

**Deletes are kept in the target row (decided by the user, 2026-12-04 and 2026-12-05; built as stage 4b, 2026-12-05)**

The engine stopped keeping tombstones in its datastore. A deleted entity's row, kept in the target, is the record of its deletion, and there is one way to delete: the row is marked. This replaced the first group's earlier line on deletes, which recorded each delete as a tombstone in the datastore, and item 13 of "Proposed while writing, then confirmed one by one" ("Tombstones live in the datastore for soft-delete tables too"). It is built as stage 4b (section 13), and rule 4 and sections 7.3, 7.4, 8 and 9 describe it.

Items 1, 3 (for confirmed deletes), 7 and 9 are the user's decisions. The rest were settled while planning stage 4b, and the user confirmed them with the plan on 2026-12-05. Where building changed an item, the item says so in a sentence that starts "Changed while building:", and where the whole-branch review of the stage changed one, "Changed after the whole-branch review:"; those changes await confirmation.

1. *(decided)* Every delete is written to the target as a mark on the row. Every mapping names two reserved columns: `deleted_at`, and `delete_confirmed`, which says whether the delete is confirmed or provisional (rule 4). A mapping has no delete mode.
2. *(confirmed)* The target decides inside the write, in one atomic statement, so the engine reads no delete state before it writes and the upsert carries no "revive" flag. An upsert of a live sighting inserts when there is no row; is skipped when the row has a confirmed delete; is skipped as older when its `fetched_at` is not newer than the row's (rule 3); restores a row with a provisional delete; and otherwise updates as before. A provisional delete sets the row's `fetched_at` to that of its evidence, so rule 3 alone decides which sighting restores it.
3. *(decided)* A delete of an entity the engine never wrote inserts a stub row: its key and the reserved columns, with every mapped column null. Without it, a list page fetched before the delete and written after it would insert the entity as live until the next sweep. Mapped columns must therefore allow nulls, and target validation reports one that does not. Provisional deletes get a stub for the same reason; the datastore held a revocable tombstone in that case too. Changed while building: *(awaiting confirmation)* a stub sets no mapped column. The mark op carries only the reserved columns, so the target inserts the key, the reserved columns and the snapshot as JSON `null`, and each mapped column is whatever the table gives an unset column: null, unless the user's table defines a default, in which case the stub shows the default; in a document store the field is absent. Widening every mark with the list of mapped columns would have cost payload for a rare case. The plan's version (its decision D3) set every mapped column null, which a real driver could not do without that list.
4. *(confirmed)* A delete mark on a live row marks it. A confirmed mark on a row with a provisional delete confirms it, and moves changed-at, since a column the user can see changed. Any other mark on a deleted row leaves `deleted_at` and the marker alone. In every case `fetched_at` only moves forwards and the generation is set.
5. *(confirmed)* The cost of not reading first: a notification for an entity with a confirmed delete is fetched before the target skips the write (the tombstone let the worker acknowledge it unfetched), and a "not found" for a row with a provisional delete is rechecked once more before the target answers "unchanged". Both are rare: they need an event about an entity already deleted.
6. *(confirmed)* Passes. The leftover scan leaves out rows with a confirmed delete, so they cost a sweep nothing. A leftover of a listed type with a provisional delete is retrieved: live, it is written and so restored; a deleted stub confirms it; "not found" restamps it. It is not handed to the worker. A leftover of a child type gets one provisional mark dated at the pass's start, with no tombstone write, so the ordering exception of stage 4 decision 23 is gone. Changed while building: *(awaiting confirmation)* a provisionally deleted leftover that Stripe returns live but that cannot be projected (a value that does not fit its column) is handed to the worker, which parks it (stage 4 decision 16), and the pass sets `children_unseen`. "Not handed to the worker" covers the rows the pass settles itself; a write that cannot be made must be parked so the user sees it, and a list page already hands the same row over. It costs one extra worker fetch per such row per pass. A provisionally deleted leftover whose retrieve fails is left as it is, not handed over. Changed after the whole-branch review: *(awaiting confirmation)* a child type's leftover is marked with `deleted_at` at the time of its page, and `fetched_at` stays the pass's start. Dated at the pass's start, a row marked by the child phase of a pass that started longer ago than `schedule.remove_deleted_rows_after` was due for removal at once, and was removed seconds after it was marked, against the warning's promise. A repeated unit keeps the first mark's date, since a second mark keeps `deleted_at`.
7. *(decided)* Removing deleted rows is a separate, optional setting, `schedule.remove_deleted_rows_after`, off by default. When set, the engine removes rows whose `deleted_at` is older than that period. It is not a way of deleting and is never called one: rows are still marked first and stay visible as deleted until the period has passed, so readers must filter on `deleted_at` whether or not the setting is on. The settings carry that warning wherever they are shown (`Settings::warnings`), and this document repeats it in section 8.
8. *(confirmed)* The period is at least one hour. After a row is removed nothing records its delete, so the period must outlast every race the mark guards against: a stale read, or a fetched object or list page written after the delete, all of which last minutes at most because a fetched page is written at once or dropped. Changed after the whole-branch review: *(awaiting confirmation)* the period does not always outlast such a race: it is measured from the row's `deleted_at`, and a confirm keeps the date of an earlier provisional mark, so a row provisionally marked by mistake and confirmed later can be removed moments after the delete that confirmed it, and a page read before that delete and written after the removal inserts the entity as live until the next sweep (section 15.6). The backfiller removes expired rows once an hour through a new target operation that takes the table, a cut-off time and a limit, under the lease deadline like any write. No observer event is sent for a removed row; its delete was announced when it was marked. Changed while building: *(awaiting confirmation)* the operation, `Target::remove_deleted`, checks its condition and the deadline on each row atomically with that row's removal, so a row restored at that moment stays; it is not atomic across rows, and a call that fails may have removed some rows. The plan's doc comment for it had promised one atomic statement per call, which MongoDB does not give (its removal is atomic per document); what correctness needs is the check on each row. The removal runs at the start of a backfill step, also while a pass is in hand, after the same clock-skew check as any target write (rule 8; section 9.4). Changed after the whole-branch review: *(awaiting confirmation)* a failing removal call halts nothing, and the deadline is checked when the removing statement starts. A failing call was a failed step when transient, so a removal that kept timing out (a large table with no index on `deleted_at`) stopped every pass and, after `halt_failing_task_after`, halted the pipeline, again after each clearing; and a type error when permanent (a database role without the right to remove rows), which halted the type's live syncing. Now each failed call is a `Notice` record (`remove_deleted/{type}/{kind}`), the other types go on, and the removal is tried again an hour later while pass work goes on. The next successful call for the type clears the record, and so does a removal step once the type is no longer mapped; a halted type keeps it. A failure of another kind clears the type's earlier record and raises its own, and a removal step does not end the backfiller's failure streak. A call that fails with `Fenced` is not a failed removal but the loss of the lease: it fails the step, and the backfill loop ends as for any fenced write. The deadline is checked when the removing statement starts, not on each row: a statement that starts at or after the deadline removes nothing and fails with `Unavailable`. That is what MongoDB gives (section 16), and it is enough, since each row removed still meets its own condition.
9. *(decided)* Nothing in this document or the engine's code names the older outright removal once stage 4b is built; the stage's plan removes every mention. The Stripe mock keeps its own use of the phrase, which describes how Stripe itself deletes an object.
10. *(confirmed)* Tombstones already in a datastore are not migrated. No target driver exists yet, so no pipeline has run against a real database; the old keys are simply never read.
11. *(decided)* The reason for the change: the row and its tombstone were two records in two stores, and keeping them in step cost an ordering exception (stage 4 decision 23), a cleanup when the target refuses some ops, a datastore read before each write, and one case with no fix (a revive whose tombstone revoke fails, an item of section 15.6, since removed). With one record these go away.

Changed while building: *(awaiting confirmation)* the notification worker no longer has a datastore at all. It read the datastore only for tombstones, so with them gone it reads and writes no engine state there (section 9.3).

The recheck of a provisional "not found" (rule 4) is unchanged; it is pipeline state, not a tombstone.

**Open, not blocking**

Nothing at present. The last open question, connected-account polling, was settled on 2026-12-04: it is on by default when Connect is enabled, and accounts are polled in rotation (section 9.2). Weighting towards active accounts, or polling only to catch up after an outage, were the alternatives; either can replace rotation later through the scheduling policy.

## 13. Build order

Each stage gets its own plan. Stage 3 was split in two: 3a (lease keeper, throttle, account resolution, HTTP Stripe client, event poller) and 3b (the rest). Stages 1, 2, 3a, 3b, 4 and 4b are built. Section 15 lists what they left open and which stage picks it up.

1. Core types, traits, rules, fakes, settings and mapping validation.
2. SQLite store.
3. Engine live path: polling, notifications, fetch, apply, supervisor, status, control. Verified against the mock with a fake target. Built in stages 3a and 3b.
4. Backfill, generations, sweeps.
   - 4b. Deletes kept in the target row; datastore tombstones and the delete mode removed; optional removal of long-deleted rows (section 12, "Deletes are kept in the target row"). It changes the worker (stage 3b), the backfiller (stage 4) and the target contract, and comes before stage 5 so that no driver is built against the old contract. Built.
5. Relay protocol, hub, in-memory link, agent, SQLite and Postgres drivers, local wiring in `sync`.
6. Webhook ingest.
7. WebSocket link, the standalone agent binary, authenticator and registry extension points.
8. Remaining entity types.
9. Connect: connected-account scopes, their backfill, Connect webhooks, and per-account event polling in rotation.

## 14. Left to the builder

- Exact trait signatures and error types.
- Encoding of relay frames.
- Default values for lease duration, margin, settle age, thresholds and batch sizes.
- The settings file format and CLI flags.
- Where the shared OpenAPI reading code lives.
- How the engine clock is driven from the mock's virtual clock in tests.

## 15. Deferred from stages 1, 2, 3a, 3b, 4 and 4b

These items were put off in the plans and reviews of stages 1, 2, 3a, 3b, 4 and 4b. The stage 1 to 3a items were checked against the code on 2026-12-03 (branch `feat/engine-live-3a`, commit `9163ecd`); stage 3b's were added when it was built (branch `feat/engine-live-3b`, commit `c003eb2`), stage 4's when it was built (branch `feat/engine-backfill-4`, commit `0c58d6d`), before its whole-branch review, and stage 4b's when it was built (branch `feat/engine-deletes-4b`, commit `cdcd760`), before its whole-branch review, with the review's findings added after it. Each is listed under the stage that should pick it up. The plan for that stage takes its items from here and deletes them when done. Items that were deferred and have since been fixed are not listed.

An item marked **(overdue)** was assigned to a stage that is already built, or is required of code that is already built, and was missed there.

### 15.1 Stage 3b (notification workers, apply, supervisor, status, control)

Built; nothing is left here. Every item the earlier stages assigned to 3b is done (the decisions are in section 12) or has moved to the stage named below:

- the four `pending` items of the SQLite store, to 15.6 (the largest backlog the end-to-end runs reached was 9 pending records, so nothing showed a problem);
- the call timeout staying a constant, to 15.6;
- the listing of a deleted parent's children, to 15.2 (done in stage 4).

### 15.2 Stage 4 (backfill, generations, sweeps)

Built; nothing is left here. Every item the earlier stages assigned to stage 4 is done (the decisions are in section 12). The items stage 4 itself put off are listed under the stages below and in 15.6.

Stage 4b (deletes kept in the target row) is built too. It made moot the items about tombstones; the items it put off are listed under the stages below and in 15.6.

### 15.3 Stage 5 (relay, agent, target drivers, local wiring)

- **`RowOp` repeats a full `TableRef` in every op** and the column names in every upsert. Group ops by table before the drivers and the relay encoding depend on the shape.
- **Each driver's tests implement the contract suite's `RowInspector`,** because the target port has no row read.
- **The default settings are invalid.** Webhooks default to on and signing secrets to empty, which validation rejects, so a minimal settings file fails. Decide the default when the settings file format is set.
- **`MemoryTarget` gaps that would hide driver bugs:**
  - a batch naming a missing table applies its earlier ops before failing;
  - a leftover scan with limit 0 returns a `next` that never advances.
- **The contract suite's `Validate` block sends one invalid mapping per call,** never several together.
- **`TargetStatus::agents` is always empty.**
- **Each driver needs its own concurrency test for `remove_deleted`.** The contract suite runs one call at a time, so a driver that checks the condition only in a statement that chose the candidates (`DELETE … WHERE key IN (SELECT … WHERE deleted_at < $1 LIMIT n)` with no condition in the outer statement) passes it, yet removes a row restored between the two. The port requires the condition in the removing statement itself; test it with a restore that lands between the choice and the removal.
- **Validate does not report a mapped column that refuses null but has a default,** nor, for MongoDB, a field whose `bsonType` excludes null. A stub gets the default there, but an upsert that writes an explicit null (a field Stripe leaves null) would fail. The gap predates stage 4b.

### 15.4 Stage 6 (webhook ingest)

- **`SecretValue` compares with `==`, which is not constant-time.** It matters as soon as ingest compares signatures or secrets.
- **Which value is used when a secret has several.** The Stripe client takes the first, and the secrets port defines no order. Ingest checks every value (section 9.6); state the rule on the port.
- **`last_webhook_at` is always `None`** in status, and nothing emits `NotificationReceived`.

### 15.5 Stage 9 (Connect)

- **Polling connected accounts.** The poller reads only the platform scope. The setting (`connect.poll_events`) is on by default but nothing reads it yet, and neither the rotation nor the scheduling policy it sits behind exists in code.
- **Gap detection against the rotation.** A gap is measured from a scope's last poll. When one full rotation takes longer than the offline threshold, every connected account would report a gap, and be backfilled, on each turn. The threshold for a connected scope must allow for the rotation's length.
- **What real Stripe returns for a revoked connected account.** The client maps the mock's 403 `account_invalid` to `AccountDisconnected`. This is unverified against Stripe; if it is wrong, a revoked account shows up as a rejected key or an invalid request.
- **An `AccountDisconnected` answer** defers the entity and then parks it; the scope is not marked disconnected (decision 15). Records naming a connected account are fetched in that scope whether or not Connect is on.
- **Passes run in the platform scope only.** Pass state, demands and gap reports are keyed by scope, but the backfiller and the coordinator use a fixed `Scope::Platform` (a `SCOPE` constant in both `backfill/mod.rs` and `session/commands.rs`).
- **A disconnected scope is not skipped by sweeps,** since no scope is marked disconnected yet (section 9.4).
- **A new connected account is not backfilled.**
- **Receiver silence for connected scopes.** It counts only while no event poller is on (stage 4 decision 10), and the poller covers the platform scope only. With Connect on, silence must backfill every scope whose events are not polled (section 9.2).

### 15.6 Not tied to a stage

Behaviour:

- **The call timeout is a constant.** `engine::CALL_TIMEOUT` (60 s) bounds every Stripe, datastore, notification, target, observer and lock call. It stays a constant (stage 3b decision 4).
- **One slow fetch delays its whole batch** (stage 3b decision 6). A worker pool with in-flight exclusions is the alternative.
- **A confirming refetch delays a real notification** for the same entity by up to `confirm_refetch_after`.
- **A rate-limit episode counts as attempts** against `max_entity_attempts`, so a long one can park entities. (A failed step of a loop does not count it; an entity's own deferrals do.)
- **Outstanding-confirm marks live in memory for one session,** and a mark is dropped when the unit that read its record fails. After a restart, a takeover or a failed unit each outstanding confirm costs one extra fetch.
- **An event ID is reused by a delete recheck's second pass** at the same sequence (`…#n{seq}#fetched`), so a consumer that drops repeats drops the second fetch's events.
- **If the acknowledgement fails after a confirm was published,** the repeat fetches without the confirm delay and ends the chain.
- **A lease lost and regained more often than the halt threshold keeps a failing task from halting,** because failure streaks start clean with each session.
- **Defer, recheck and confirm times are computed from the unit's start,** so they are early by up to the long-poll.
- **`Resume` when not paused still sends a `Resumed` notice.**
- **Rule 10's "differs" looks at the entity's own row only,** so a change confined to a child row does not extend a confirm chain.
- **The settings gate sends its notice while holding its internal lock,** so a required observer that is down can delay settings reads by up to the call timeout. A control reply likewise waits for its notices.
- **After a lost lease, a unit under way gets the shutdown grace** to stop. It writes nothing more to the target, since it takes a fresh permit before each target call, and its store writes are still fence-guarded.
- **While halted by a session error, the failing session step is retried every 60 s** (`TASK_BACKOFF_MAX`).
- **A settings version that turns `halt_pipeline_on_type_error` on** while a type error already exists stops the loops without a `Halted` notice.
- **`ErrorRaised` and `Halted` notices are sent even when saving the state failed.** A raise consumed while a loop was being cancelled is lost in memory, and one left queued by an aborted loop of an earlier session would be applied to the next.
- **Status reports `Running`, not standby,** while a session's pipeline state is not loaded yet, and lease commands (and `Resync`, `RetryParked`, which need no state) are refused as "not ready" in that window.
- **Throttle fairness.** Waiters within a lane are served in arrival order, but draws from the events bucket are not.
- **Settings accept an infinite rate.** `api_rps` and `events_rps` reject NaN and non-positive values but not `+inf`. JSON cannot carry it, so only settings built in code are affected.
- **Passes (stage 4), cost:**
  - a row with a provisional delete is a leftover of every pass, not only the first: the listed type's is retrieved each pass and, while Stripe still answers "not found", restamped, and a child type's is marked again (its `deleted_at` kept). Each also costs an `EntityWritten` (unchanged) event per pass. Rows with a confirmed delete cost a pass nothing (stage 4b);
  - child leftovers of a child type that has a retrieve endpoint (subscription items) are marked deleted without a retrieve (stage 4 decision 5);
  - the status snapshot clones the whole pass state after every backfill step.
- **Passes (stage 4), behaviour:**
  - a listed type halted mid-pass keeps its pass record. Its saved list cursor may be refused when it resumes; that is handled once (decision 12), and a second refusal in the same pass is a type error and drops the pass (decision 24), so the pass's work so far is redone;
  - the events of a page of leftovers that fails after its target write are not sent on the repeat (decision 23, section 7.9);
  - a parent the list omits, written by the worker during the pass while its child type was halted, with the halt cleared before the backfiller's next step, leaves the child type covered: the parent row is fresh but its child rows are stale, and they are marked with a provisional delete (restored at the next sighting). A guard: on entering a child phase, reload the demand and treat a demand for the listed type newer than the pass start as `children_unseen`;
  - a worker unit that began before a generation bump keeps its context through the long-poll, so it can write a row with the old generation and projection after the new pass has passed that key; the row stays until its next event or sweep. Re-checking the published generations under the gate before applying would close this;
  - a pass in hand that restarts for a generation change does not check that every poller has its cursor (decision 11);
  - a failed start is repeated with a new start time, so the "started" event IDs differ between attempts: the observers are told before the save, so a failed save sends a second "started" with another ID, and the first never completes;
  - a pass's `rows` counts every op applied, children and unchanged rows included, and every covered type's completion record gets the pass's totals (decision 19);
  - a pass in hand does not reload the pass state, so a demand or gap report that arrives meanwhile is seen only once it completes;
  - a command does not wake the backfill loop: the pass it asks for starts up to `PASS_IDLE` (10 s) later, or after the pass in hand;
  - while receiver silence counts, a failing heartbeat read or silence-record write fails the whole choosing step, so no pass starts meanwhile. Decide whether to fail or skip the check;
  - silence is checked only while no pass is in hand, so a silence that begins and ends within one pass longer than twice the threshold can be missed;
  - the v1 and v2 pollers merge the gap report with a read and then a write, not atomically, so two pollers under one token could interleave and drop a stream from `streams`;
  - the worker reads the time before it waits on the unit gate, so after a wait its defer, recheck and confirm times are early and its skew check can be skipped once;
  - the worker's wait on the unit gate has no bound and ignores a stop; it relies on backfill units being short;
  - the worker looks for newly published generations every `WORKER_IDLE` (1 s) instead of waking on them;
  - the fetch stamp is set even when the call fails (judged harmless in review);
  - status keeps showing the last session's generations and passes on standby;
  - status computes a type's next sweep from that type's own last pass, while the backfiller uses the earliest start in its group, so a child type can show a later time than the real one.
- **Passes (stage 4), code tidiness:**
  - `state` depends on `engine`: `state::generations` imports `FIRST_GENERATION` (move it next to `Generation` in `ids`) and `state::passes` imports `engine::poller::GapReport`;
  - the coordinator's `has_type_error` could also look at `type_problems` directly;
  - `Covered` has no `Debug`; `PassStore::load` uses `expect("length checked")`; a closure in `backfill/mod.rs` has a redundant type annotation; the backfiller's discarded `take_lease_lapsed()` call has no comment saying why.
- **Deletes kept in the target row (stage 4b), behaviour:**
  - children of a parent whose sighting the target skips are still written. A page fetched at t=10 holds a draft invoice never written, with a line item; the invoice is deleted, and the worker inserts a confirmed stub for it at t=12; the page's write skips the invoice (its delete is confirmed) but inserts the line item as live. The next sweep marks the line item deleted, as a child leftover;
  - rows with a confirmed delete keep their old generation and their old mapped columns and snapshot after a mapping change, because the leftover scan leaves them out (section 8). A reader that filters on the generation, or reads the mapped columns of deleted rows, sees the old shape there.
- **Removing deleted rows (stage 4b), behaviour:**
  - a removal that keeps failing halts nothing (section 9.4). The user sees a `Notice` record, `remove_deleted/{type}/{kind}` (for example `remove_deleted/customer/timeout` for a removal that times out on a large table with no index on `deleted_at`, or `remove_deleted/customer/not_permitted` for a database role that may not remove rows), in status and as an `ErrorRaised` event; its count and last-seen time move on each hourly attempt that fails with the same kind. An attempt that fails with another kind clears it (an `ErrorCleared` event) and raises that kind's record, so a type shows one record, for how its removal fails now. Deleted rows of that type stay in the table meanwhile, still marked. Once the cause is fixed, the next hourly removal for the type succeeds and clears the record (an `ErrorCleared` event); once the type is no longer mapped, the next removal step clears it. A halted type is not asked, so its record stays until the type runs again and its removal succeeds, or until it is cleared through control; with the setting turned off no removal step runs, so every such record stays until it is cleared through control. Clearing it through control only hides it until the next attempt if the cause is still there. Nothing retries sooner than the hour, short of a new start of the backfill loop (a new session, a resume or a cleared halt);
  - a large first removal starves passes: a table that returns the limit makes the removal due again at once, and such a step does no pass work, so with many expired rows (when the setting is first turned on over a long history, say) passes wait until every table returns less than the limit;
  - the time spent in removal steps counts towards an open failure streak of the backfiller, because a removal step does not end one: a pass step that fails once just before a removal backlog longer than `halt_failing_task_after`, and once more just after it, halts the pipeline with `backfiller/{kind}` though no pass step ran in between;
  - status does not show how many rows a removal removed (`PassReport::rows_removed`);
  - a removal does not count as the target's last write in status;
  - the period is measured from the row's `deleted_at`, and a confirm keeps the date of an earlier provisional mark, not the time of the confirming evidence. With a period of one hour: at T0 a row is provisionally marked by mistake (its entity is live); at T0+59m50s a list page reads the entity live; at T0+59m55s the entity is deleted and the worker confirms the mark, whose `deleted_at` stays T0; at T0+60m the removal removes the row; at T0+60m05s the page is written, finds no row and inserts the entity as live. The next sweep repairs it: the entity is no longer listed, so its row is a leftover and is marked deleted again (for a listed type, after a retrieve finds it deleted). With sweeps off nothing repairs it, since a deleted entity sends no further event. It needs a mistaken provisional mark that stood for the whole period, and a sighting read before the delete and written after the removal.
- **SQLite store:**
  - `SQLITE_FULL`, `SQLITE_CANTOPEN` and `SQLITE_READONLY` are classed permanent;
  - `open` switches to WAL outside a transaction, which can hit `BUSY` when two first opens race;
  - `open` takes a write lock even when the file is already at the current schema, so it contends with writers and fails on a read-only database;
  - the lock validates the ttl before it reads the lease, so an invalid ttl returns `Invalid` where the answer would have been `None` or `Fenced`;
  - a returned `Lease` keeps nanoseconds while the stored times are microseconds;
  - NULL lease columns are not handled.
- **`pending` in the SQLite store.** The end-to-end runs never held more than 9 pending records, so no backlog size has shown a problem; revisit with a large one:
  - it sorts every not-due row on each look to find `next_due_at`;
  - one look is several statements, not one read snapshot;
  - the wait can run past `query.wait` behind another connection's write;
  - one undecodable row fails every call.
- **HTTP Stripe client:**
  - redirects are followed;
  - the response body has no size cap;
  - the malformed-body error is built eagerly, with a clone of the data.
- **Fakes:**
  - `FakeStripe` with limit 0 returns an empty page and no cursor even when items remain;
  - its list order comes from the map type, not an explicit sort;
  - `Faults::check` counts the call and pops the queued error in two steps.
- **Mock `GET /v1/account`:**
  - a connected read is never stale (deliberate, but unlike `GET /v1/accounts/{id}`);
  - `expand[]` is ignored;
  - the platform account's `created` is fixed and can be later than a configured clock start.
- **Registry `info()` is a table search that can panic,** not a `match` the compiler checks.
- **`MappingProblem` and `ProjectError` have no `Display`;** both, and `SettingsProblem`, serialize but do not deserialize.
- **A Postgres datastore** is in no stage. Section 7.4 expects one to be small; stage 2 left it out.
- **The MongoDB fit check (section 16) is on paper only.** Nothing was run against a server, and the upsert deadline relies on a pipeline expression that aborts. Verify it when MongoDB is designed (section 12, stage 1 change 10).
- **The contract lock suite's TTL is a fixed 30 s (overdue).** The stage 1 review assigned the parameter to stage 2, whose tests used a fake clock instead. Make it a parameter before a lock that runs on real time has to pass it.

Documentation:

- Settings fields have no doc comments.
- `DeleteInput` and `ExistingRow` fields are undocumented.
- The schema index cuts a `$ref` cycle to an object with no fields, so a path below it reports an unknown field. This is stated nowhere.
- The notification port says sequences are strictly increasing, but not that this holds across a cleared record, which the contract suite's race probe assumes.
- `fail_writes_after` in the SQLite store does not say that clones share it.
- Building the Stripe client's rustls backend (`aws-lc-sys`) may need extra tooling on other Windows machines. Unchecked.
- Stage 4:
  - `shut_down` in the end-to-end harness (`stripe-client/tests/common/mod.rs`) names the wrong parameter in its doc.

Test gaps:

- **Core types and rules:**
  - the serde string of `EntityType` is checked for `Customer` only;
  - `FakeClock` has no test with several sleepers;
  - no registry test asserts a retrieve or list path;
  - `SeenEvents::prune` is untested with an entry exactly at the bound;
- **Schema index:**
  - `lookup` is untested past an array, past a mixed field, and with a trailing dot;
  - the codegen test keeps its own copy of `INDEXED_OBJECTS`.
- **Mappings and settings:**
  - validation is untested for `EmptyName` and `ThroughScalar`, and no test shows that an unsupported version skips the field checks;
  - `project_row` is untested for Boolean, Double and Json columns;
  - no test puts `api_rps`, `events_rps`, `worker_concurrency` or `backfill_reserved_share` out of range, or sets a zero lease margin;
  - duration parsing is untested for a missing number, a negative value, an overflow and an empty string.
- **Contract suites:**
  - datastore: "reads take no token" asserts nothing that could fail, and the suite leaves its keys behind;
  - **(overdue)** datastore `scan` is untested with limit 0 anywhere, and with `%` or `_` in keys only in the SQLite store's own tests, not in the shared suite. The stage 1 review assigned both to stage 2;
  - `in_parallel`'s panic on a current-thread runtime is untested;
  - notifications: the unknown-entity ack does not check that no record was created and has no mixed batch, the race probe compares the final sequence only with sequences it observed, and "publish and heartbeat take no token" cannot fail;
  - target: the row lookup helper scans the whole table on every check;
  - target: the changed-at check cannot see a move while the clock stands still. The memory target has its own test with a moving clock; a driver does not.
- **Fakes and caching:**
  - no test injects a fault into `MemoryNotifications`;
  - `FakeStripe` is untested for line items under an invoice and for the `events v1` request string;
  - the caching wrappers are untested at exactly the ttl, for a rejection dropping only the reported reference, for errors not being cached in `CachingSecrets`, and for the config cache surviving a permanent error.
- **SQLite store:**
  - untested: the scan upper bound for a prefix ending in `0xFF`, the fault hook with `n` at or past the batch length, a renew with an out-of-range ttl, `now + ttl` overflow, and token overflow;
  - `next_due_at` with `exclude_keys` is tested at whole seconds only;
  - two tests have wall-clock bounds that can flake under load: the cross-connection wake (1.5 s) and the renew that must not wait behind other ports (0.5 s);
  - `tokio` is listed under both dependencies and dev-dependencies.
- **Lease keeper and throttle:**
  - no test takes one keeper past expiry, through a `Fenced` renew, to an unclean re-acquire;
  - no test is dedicated to a shutdown during the keeper's sleep;
  - the throttle is untested for a 429 without `Retry-After` (the 1 s default) and for `account()` drawing from the events bucket.
- **Stripe client and live path:**
  - no test captures request headers: `Stripe-Version` on retrieve and list and absent on events and `/v1/account`, `Stripe-Context` on connected scopes, `Stripe-Account` never;
  - no end-to-end 429 test checks the `Retry-After` value;
  - the events paging test relies on the mock clock sitting on whole seconds;
  - the late-visible event test asserts only an upper bound on the cursor;
  - the live-path tests do not assert that the run contains an out-of-order event, compare key sets (so duplicate publishes are invisible), count requests in fixed one-second buckets, and reuse a token bound early in the rate test.
- **Mock:**
  - `/v1/account` is untested without a header when Connect is on;
  - `an_unknown_key_is_401` ends with an unrelated assertion.
- **Generations, passes and the unit gate (stage 4):**
  - no test for a list that does not advance, or the lease lapsing during a page; refused ops are tested in a list page only, not in a page of leftovers;
  - the `Writer` test does not show that the permit is fresh for each batch;
  - a `fetch.rs` test orders two spawned calls with one `yield_now`;
  - one `reconcile` test covers two cases;
  - `FakeStripe::hide_from_lists` is keyed by ID only;
  - no throttle test counts requests per lane when a lane borrows from the other's bucket;
  - the test of decision 14 for a child type stores the error record before the start rather than raising and clearing it, and no test answers `Backfill` or `SweepNow` with "not ready";
  - the SQLite store's `concurrent_first_opens_all_succeed` failed once and passed on rerun. Not investigated; the race of two first opens listed under Behaviour is a possible cause.
- **End to end with passes (stage 4):**
  - the first test's `live_keys` equality is close to circular, a property of the mock;
  - the mapping-change test does not call `assert_converged` after its generation pass;
  - in the interrupted-pass test, node B reuses node A's generations instead of applying mappings itself, and the mock is quiesced before A starts, so an interrupted pass never meets concurrent changes;
  - the sweep test runs on seed 11; seeds 3, 7 and 23 were run once by hand after the whole-branch review and converged, but are not part of the suite;
  - `stripe-client/tests/common/mod.rs` is about 1,500 lines; split the harness into `common/harness.rs`.
- **End to end with deletes (stage 4b):**
  - the date of a child type's provisional mark (the time of its page, stage 4b decision 6) is not checked end to end;
  - no test restores a row that a sweep itself marked, because the mock never lists a deleted item again; the subscription-item test shows a restore through a provisional mark written onto a live item's row instead;
  - `a_subscription_item_removed_and_seen_again_is_restored` depends on seed 11;
  - the check that rows are not removed before the period is coarse: it looks one hour in, with the setting at two hours.

## 16. MongoDB fit check: findings

The check section 7.3 asks for was written against the stage 4b `Target` contract (validate, upsert, mark deleted, restamp, remove deleted, scan leftovers). The document itself went with the code it described; these are the findings that hold for any contract shaped like that one. **Nothing was run against a server.** A MongoDB driver must pass the contract suite before any of this is trusted.

- **Result.** Every operation can be one atomic command on one document. The removal of deleted rows is one removing command, atomic per document and not across documents.
- **Layout.** One collection per mapped table, one document per row, reserved and mapped columns as top-level fields, and a unique index on `{ account, id }`, which also gives the scan order. Without the index, validate reports the key as not unique.
- **A write that decides.** An upsert, or a delete mark that may insert a stub, is one `findOneAndUpdate` with `upsert: true`, `returnDocument: "before"` and an update pipeline whose `$switch` has one branch per decision, in the order of the engine's own decision function. The driver feeds the returned pre-image to that same function to get the outcome, so nothing is added to the user's document. A document just created by the upsert is recognized by its missing `fetched_at`.
- **The deadline of a write that may insert cannot go in the filter.** If the filter fails because of the deadline, MongoDB tries to insert, and either creates the row or fails with a duplicate key. The deadline is therefore the first branch of the pipeline, which raises an error when `$$NOW` (the server's time for the command) is at or past it: `$toInt` of a string that is not a number (code 241), carrying a marker the driver matches. A write error aborts the command, the insert included.
  - **The string must not be a constant.** The optimizer folds constant expressions, and `$switch` optimizes every branch's `then`, so a literal would raise the error on every upsert. Build it from `$$NOW` (`$concat` with `$toString`).
  - **The driver's tests need the pair:** a past-deadline write on a missing key leaves the collection empty, and a before-deadline write on the same key inserts. The first alone would pass while every upsert was refused.
  - **This is the least certain part.** If it does not hold, the fallback is a multi-document transaction (needs a replica set) or a change to the contract.
- **A write that never inserts** (restamp) takes the deadline in its filter, as `$expr: { $lt: ["$$NOW", D] }`. "No match" then means not found or past the deadline; the driver asks the server for its time to tell them apart. Both mean nothing changed, and the only error is a conservative "past deadline".
- **Removal.** `deleteMany` takes no limit. The driver reads up to `limit` candidate `_id`s, then removes them in one `deleteMany` that repeats the whole condition and the deadline, so a document restored in between stays. `$$NOW` is fixed for the command: the deadline is checked when it starts, not on each document. A part-way failure can leave some documents removed. An index on `deleted_at` keeps the read from scanning the collection.
- **Snapshots are stored as a canonical JSON string** (keys sorted recursively, numbers as serde_json writes them). `$eq` on embedded documents is sensitive to key order and treats `1` and `1.0` as equal; the engine's comparison does the opposite on both. The stored snapshot is then not queryable as a sub-document.
- **Dates have millisecond precision.** The driver truncates each timestamp before it builds the command and before it feeds the same value to the decision function, so both sides compare the same values.
- **Values inside a pipeline are wrapped in `$literal`,** so a string starting with `$` is not read as a field path.
- **A concurrent first insert of one key** loses on the unique index (E11000). The driver re-runs the identical command once, which idempotence makes safe.
- **`fetched_at` only moves forwards** (`$max`), and a changed-at column is written as `$$NOW`, the server's clock at the write.
- **Validate.** MongoDB has no column catalogue, so the user creates a `$jsonSchema` validator naming the reserved and mapped fields (their equivalent of DDL). The driver reads it with `listCollections` and the indexes with `listIndexes`. With no validator every column is missing; a `bsonType` that cannot hold the mapped type is incompatible; and a snapshot field that excludes null, or a mapped field listed in `required`, refuses the stub a delete writes.
