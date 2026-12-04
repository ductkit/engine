# Sync engine architecture: design

Status: approved · Crates: `crates/core`, `crates/sync`, new `crates/relay`, `crates/agent`, `crates/store-sqlite` · Tested against `crates/stripe-mock`

Section 12 lists every decision. All were made or confirmed in conversation on 2026-12-02.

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
- Stripe objects carry no version, reads can be stale, events can be late, duplicated, reordered or missing, and some changes produce no event at all (`docs/stripe-mock-spec.md` sections 7.4, 8, 9; `docs/superpowers/specs/2026-11-28-sync-hazards-design.md`).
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
3. **Fetch-time guard.** Every fetched object carries `fetched_at`: the engine clock's reading just before the request was sent. A write replaces a row only if its `fetched_at` is newer than the row's. For rows from a list page, `fetched_at` is that of the page request.
4. **A confirmed delete is final.** Stripe never reuses IDs. Once an entity's deletion is confirmed, it is never written as live again.
   - The engine keeps a permanent tombstone (entity key and time) in its datastore for every confirmed delete, whatever the table's delete mode, and checks it before writing. In a soft-delete table the row is also marked with `deleted_at` if it exists; no stub row is inserted for an entity that was never written.
   - A delete is **confirmed** by a deleted stub from Stripe (`deleted: true`), or by a "not found" for an entity that a delete event has named. The registry says which event types are real deletes (`customer.subscription.deleted` is a cancel, not a delete).
   - A "not found" with no delete event is only **provisional**, because a stale read of a just-created entity also returns "not found". The engine writes nothing, and fetches again after a configurable delay. A second "not found" removes or marks the row but stores a revocable tombstone: a later fetch that returns the entity live, with a newer `fetched_at`, restores it.
   - The mirror case is rechecked the same way: a delete event has named the entity but the fetch returns it live, which is almost certainly a stale read. The engine fetches again after the delay and writes what it then finds.
5. **Notification sequence.** The notification store gives each notification a sequence number on receipt and keeps one pending record per entity with the latest sequence. After processing, the engine acknowledges the sequence it started with. The record is cleared only if no newer sequence arrived meanwhile; otherwise the entity is processed again.
6. **Effects before acknowledgements.** A notification is acknowledged, and a cursor advanced, only after the target confirmed the write. Everything is at-least-once and every target operation is idempotent, so a repeat is harmless.
7. **Fenced engine state.** Every write to the datastore and every acknowledgement carries the instance's fencing token. The store rejects a token older than the newest it has seen.
8. **Lease deadline on target writes.** The lock is a lease with an expiry. Every target write carries a deadline of `expiry − margin`, and the database applies the write only if its own clock is before the deadline, in the same atomic statement. The agent also drops requests that arrive past the deadline. A new lease holder waits one margin before its first target write unless the previous holder released cleanly, meaning it released while its lease was still unexpired. A request for the lock while any unexpired lease exists is refused, even from the instance that holds it, which must renew instead. The engine measures the difference between the database clock and its own, and raises an error instead of writing when it exceeds half the margin.
9. **One entity at a time.** Within an instance, operations on one entity never overlap.
10. **Convergence needs sweeps.** The guard does not catch a stale read (a later fetch returning older data), and silent changes produce no notification. Two settings narrow the stale-read window without closing it:
    - **Refetch wait** (on by default, small): a notification is processed only once it is this old, so most of Stripe's read lag has passed. It costs delay, not API calls.
    - **Confirming refetch** (off by default): after the first fetch of an entity that ends in an upsert, whether or not the row changed (a stale read can equal the row), the entity is fetched again after a configurable delay and written if it differs. A confirm that finds a difference is confirmed again; one that finds nothing new ends the chain. A notification that arrives while a confirm is outstanding gets its own confirm. Deletes and skips are not confirmed. It doubles live API calls.
    
    Only the periodic sweep repairs every case. Sweeps are configurable and may be turned off; status then says that convergence is not guaranteed.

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
  - mark deleted: key, `deleted_at`, `fetched_at`, generation;
  - hard delete: key.
  
  Each reports its outcome: inserted, updated, confirmed unchanged, skipped as older, or rejected past deadline. An upsert compares the new snapshot with the stored one inside the same write. If they are equal it still rewrites the mapped columns, `fetched_at` and the generation, and leaves the snapshot and the changed-at column alone. The columns must be rewritten because after a mapping change the snapshot of an unchanged entity is equal while its mapped columns are not.
- The changed-at column is stamped with the database's own clock at the time of the write, not with the engine's fetch time. A row written late (a slow backfill page, a retry) would otherwise carry an old value and be missed by a reader picking up rows newer than its last run.
  - The stamp is taken when the write starts, not when it commits (Postgres's `now()` is the transaction's start time), so a reader can still pass a row's stamp before that row becomes visible. Readers should re-read a small overlap behind their last value, or stop a few seconds short of now. Write batches are kept short so that window stays small.
  - The column means "this copy changed", not "Stripe changed it". Stripe's own times are in the snapshot.
- Timestamps cross this trait at microsecond precision. A driver for a coarser database truncates further.
- **Scan leftovers.** Page through the keys of rows in a table whose generation is below a given one, or whose `fetched_at` is before a given time. Returns keys only.
- **Now.** The database's clock, for the skew check.

All operations are idempotent, so the caller may retry on an unknown outcome, including through a different agent.

Drivers built here are SQLite and Postgres. MySQL and MongoDB come later. Before the trait is frozen, the builder writes a short check, kept with the code, showing how each operation, including the fetch-time guard, the snapshot comparison and the deadline, is expressed as one atomic MongoDB update. If one cannot be, the contract is changed then, not after two drivers depend on it.

One trait serves both sides: the relay client implements it for the engine, and each driver implements it inside the agent. A "direct connection" is an agent running in the same process as the hub.

### 7.4 Datastore

Engine-internal state: event cursors, backfill and sweep progress, tombstones, pipeline state, error records, applied mapping fingerprints and generations.

The trait is a namespaced key-value store: read keys, scan a prefix, and one atomic batch of puts and deletes that carries the fencing token. Typed wrappers live in core. This keeps a new backend (Postgres, a hosted HTTP service) small. Reads are not fenced.

### 7.5 Lock

- Acquire for a pipeline: returns a lease with a fencing token (strictly increasing per acquisition) and an expiry.
- Renew, release.

The engine renews well before expiry. If it cannot renew, it stops all work before `expiry − margin`.

### 7.6 Notification store

Two sides, so webhook ingest can run without the engine.

- **Publish** (not fenced; used by ingest and the event poller): a batch of `{account, type, id, source, observed_at, delete_seen}`. The store assigns the sequence and merges into the entity's pending record. `delete_seen` is set when the source was a real delete event, and stays set on the record once any notification set it (rule 4).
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

### 7.10 Control input

A stream of commands, each answered with a result: pause (with a reason), resume, clear an error or all errors, resync one entity, backfill a type or everything, sweep now, retry parked entities, shut down.

Paused and halted are pipeline state stored in the datastore, so they survive restarts and apply to whichever instance holds the lease.

### 7.11 Status

Not a trait: the engine exposes a snapshot any host can serve. It contains:

- pipeline state (standby, running, paused, halted) and lease details;
- each task's state, restart count and last error;
- applied config version;
- per entity type: generation, backfill progress, last sweep and next sweep, whether halted;
- notification stats (section 7.6);
- event-poll lag for v1 and v2, time of the last webhook;
- Stripe: last successful call, rate-limit usage;
- target: last write, latency, clock skew, connected agents;
- open error conditions;
- whether convergence is guaranteed (rule 10).

## 8. Settings and mappings

Settings contain at least:

- Stripe: key reference, which change sources are on (webhooks, v1 polling, v2 polling);
- Connect: whether connected accounts are synced (off by default); whether their events are polled (on by default; it has an effect only when connected accounts are synced); the share of the events rate limit they may use when polled;
- limits: general API rate, events-polling rate, worker concurrency;
- schedules: polling interval, the settle age for event cursors (section 9.2), sweep schedule (may be off);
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
- the delete mode: hard delete, or soft delete with the name of the `deleted_at` column.

Mappings are validated twice: against the OpenAPI spec (the field path exists on that object and its type fits the column type) and against the real target through `Target::validate`. A failure of either halts that entity type only; other types keep syncing.

**Applying changes while running**

- Limits, schedules, thresholds and secret references apply at once.
- Any change to an entity type's mapping gives that type a new generation, with one exception: a change that only removes columns applies at once with no new generation, since it needs no data. A rename counts as a removal plus an addition and does start one. Generations are per type. The engine stores each applied mapping to detect and classify changes.
- A new type starts at its first generation and is backfilled. A removed type stops syncing; its rows are left alone.

**Generations are in place.** The key stays (account, id). A write overwrites the row and stamps the current generation. When the type's backfill completes, rows still on an older generation are leftovers (section 9.4).

## 9. Engine

### 9.1 Tasks

The supervisor owns these tasks:

- **Lease keeper.** Acquires and renews the lease. Without it the instance is on standby: it serves status and nothing else.
- **Event pollers**, one for v1 and one for v2, each if enabled.
- **Notification workers.**
- **Backfiller.**
- **Sweeper.**
- **Control handler.**

Webhook ingest is not an engine task (section 9.6).

### 9.2 Event polling

- Stripe's event lists are per account: a platform-scope poll never returns a connected account's events. So when Connect is enabled:
  - Connect webhooks are the live source for connected accounts. Sweeps are the safety net.
  - Connected accounts' events are polled as well, **on by default**, behind a setting that can turn it off. A second setting gives the share of the events rate limit that connected accounts may use; the platform scope keeps the rest. Accounts are polled in rotation, the one polled longest ago first, so no account is starved and an outage is caught up in the same order. The choice of which account is next is a separate scheduling policy, so it can be replaced later (for example by one weighted towards active accounts).
  - One full rotation takes the number of accounts divided by the connected accounts' share of the events rate, per stream: at the defaults (5 requests a second, half of them for connected accounts) about 7 minutes for 1,000 accounts and about 11 hours for 100,000. Gap detection for a connected scope has to allow for that (section 15.5).
  - With that polling off, a connected account has no event cursor and so no gap detection of its own. Its changes are lost only if the webhook receiver was unreachable for longer than Stripe keeps retrying (about three days). So two signals backfill every scope: the platform's cursor falling out of retention, and **receiver silence**, a gap in the receiver's heartbeat (section 9.6) longer than a configurable threshold, which defaults to a little under Stripe's retry window. The engine merely being offline does not backfill connected accounts, because a receiver that stayed up kept queueing their notifications.
- Cursors, gap detection and backfill state are keyed by scope.
- Each poller keeps a cursor per scope in the datastore. The event lists are eventually consistent: an event can become visible after a newer one did. So the cursor advances only to the newest event that is at least a **settle age** old (a setting, in seconds, measured from the event's `created` against the engine clock). Younger events are still acted on at once, but stay ahead of the cursor and are read again on later polls until they have aged past it.
- The poller drops event IDs it has already acted on, so a re-read publishes nothing new. That set is held in memory only: after a restart or failover the events ahead of the cursor are published once more, which is harmless because notifications only cause a refetch.
- An event that becomes visible later than the settle age is missed by polling. Webhooks and sweeps cover it; status reports the configured settle age so the trade-off is visible.
- For each event it publishes a notification for the entity the event names, in the event's account.
- The cursor advances only after the notifications are published.
- If a scope's cursor has fallen out of Stripe's retention window, or the engine was offline longer than the configured threshold, the poller reports a gap for that scope and it is backfilled.

### 9.3 Notification processing

For each pending record: fetch the entity (rate limited), build the row from the mapping, check tombstones where needed, apply through the target, then acknowledge with the sequence it started from. Writes are grouped into small batches per table. A transient failure defers the entity with backoff; repeated failure parks it.

An entity type with no retrieve endpoint of its own (discounts, line items) is fetched through its parent. A registry in core records, per type: how to retrieve and list it, which scopes it lives in, its parent if any, and which event types name it.

The first build covers seven types. Five are the ones the reference consumer compares: customer, product, price, subscription and invoice. Two exercise the awkward structural cases from the start, so the registry is proven against them: subscription item (an embedded list that is cut short and needs its sub-list paged) and invoice line item (no endpoint of its own; fetched through its invoice). The remaining types follow in a later stage.

### 9.4 Backfill, generations and sweeps

A backfill pages each type's list in each scope and writes rows straight from the pages. Progress is saved per page, so it resumes after a restart. Event polling is running before a backfill starts, so changes made during it arrive as notifications.

A backfill starts when:

- a type has no completed backfill for its current generation (first run, new type, mapping change);
- a poller reports a gap for a scope;
- the platform's cursor fell out of retention, or the webhook receiver was silent past its threshold (every scope; section 9.2);
- Connect is enabled and a connected account is new to the engine (connected accounts are backfilled exactly like the platform account);
- a control command asks.

A **sweep** is the same pass on a schedule, without a generation change.

When a connected account disconnects (its requests return `account_invalid`), the engine marks that scope disconnected, stops all work for it, leaves its rows untouched and emits an observer event. This is not an error and halts nothing. Sweeps skip the scope, so its rows are never leftovers. Status lists disconnected scopes. A scope that reconnects is backfilled like a new one.

After either pass, **leftovers** are rows the pass did not touch: rows on an older generation after a backfill, or rows with `fetched_at` before the sweep began. Each leftover is retrieved from Stripe before anything is removed, because a list can omit an entity that still exists. A live one is written normally. A deleted one is handled per rule 4 and the table's delete mode. A leftover the engine already holds a confirmed tombstone for is not retrieved: its row, which can only be a soft-deleted one, is restamped with the new generation and fetch time and kept.

### 9.5 Errors, pausing and halting

- A task that fails is restarted with backoff (1 s, doubling to 60 s). Its failures are counted and timed: a streak of failures starts at the first and ends at the next success. A streak does not span a period in which the task was not running.
- When a task fails again after failing continuously for the threshold (`halt_failing_task_after`, 10 minutes by default), or on a permanent error, the affected entity type is halted if the problem is confined to one type (schema mismatch, missing key permission). Otherwise the pipeline is halted. A setting makes any type-level halt stop the whole pipeline instead, for users who need their tables to move together.
- A halted type's notifications keep collecting, merged per entity. When its error is cleared it drains them, or is backfilled if it was halted longer than the offline threshold.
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
- acknowledgements and tombstone checks are batched;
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
- Hard deletes stay, made safe by lease deadlines and datastore tombstones.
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
4. *(confirmed)* Leftovers are retrieved from Stripe before removal, except those with a confirmed tombstone.
5. *(confirmed)* Observers are required (accepted before acknowledgement, resent after a crash) or best-effort (buffered, dropped when behind, drops counted).
6. *(confirmed)* A problem confined to one entity type halts that type, not the pipeline, unless a setting asks for a full halt.
7. *(confirmed)* Live refetches take priority over backfill within the rate limit, with a reserved share for backfill and sweeps.
8. *(confirmed)* First build covers seven entity types: the reference consumer's five, plus subscription item and invoice line item.
9. *(confirmed)* Target drivers in this repository: SQLite and Postgres, with a written check that the contract fits MongoDB before it is frozen.
10. *(confirmed)* A default HTTP Stripe client ships here. Each mapping states a vendored API version; requests for that type use it, and changing it starts a new generation.
11. *(confirmed)* A paused or halted pipeline keeps its lease, so control commands are still recorded through fenced writes.
12. *(confirmed)* Only a deleted stub, or a "not found" backed by a delete event, is a final delete. A bare "not found" is rechecked after a delay and stays revocable (rule 4).
13. *(confirmed)* Tombstones live in the datastore for soft-delete tables too.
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
9. *(confirmed)* The worker's effects go in this order: target write, tombstone, required observers, the confirming-refetch publish, acknowledgement. Observers come before the confirm publish, so a repeat after an observer failure reads the same sequence and sends the same event IDs.
10. *(confirmed)* The confirming refetch (rule 10) covers every first fetch of an entity that ends in a complete upsert, not only writes that changed the row, because a stale read can equal the row. A confirm that finds a difference is confirmed again; a confirm that finds nothing new ends the chain. A notification that arrives while a confirm is outstanding gets its own confirm. To tell these apart, `NotificationSink::publish` returns the sequences it assigned, and the worker keeps the sequence of each outstanding confirm in memory for one session. Deletes, skips and entities with a confirmed tombstone are not confirmed. A failed confirm publish fails the unit before the acknowledgement, so the repeat confirms.
11. *(confirmed)* A session starts in this order: settings read through the gate, fence writes, notices, load pipeline state, save any state change still unsaved, type checks, then account resolution only when the run state is running, just before the loops start. A halted or paused pipeline makes no Stripe call (section 9.5).
12. *(confirmed)* A session-start failure is a failed step of a task named `session` (error ID `session/{kind}`), counted, backed off and halted like a loop step. `TaskRestarted` is sent only when the step will be retried, not on the failure that halts.
13. *(confirmed)* A halted pipeline stops its loops at the end of every coordinator pass, including while a session step is waiting to retry or a state save keeps failing.
14. *(confirmed)* A settings read failure inside a loop that is not `Fenced` is reported by the settings gate only; the loop keeps its last settings.
15. *(confirmed)* A deferral event carries the new attempt count in its tag (`deferred{n}`). A delete recheck is reported as an entity-deferred event tagged `recheck`.
16. *(confirmed)* A child entity type that is halted is skipped like an unmapped child, so it does not block its parent.
17. *(confirmed)* State-changing control commands go through the coordinator and are answered after the loops have stopped or started. A failed save changes nothing. Commands that need the lease are refused on standby and before the pipeline state is loaded.
18. *(confirmed)* `NotificationSink::publish` returns the sequences it assigned, one per item in batch order, strictly increasing. This widens the port; the fake, the SQLite store and the contract suite follow it.
19. *(confirmed)* The end-to-end comparison follows the reference consumer: a row may sit at any state from its last announced change onward, because Stripe makes silent changes that only sweeps repair (rule 10, section 15.2).
20. *(confirmed)* A unit keeps the token it started with, and takes a fresh permit for it from the lease keeper just before each target call (the skew check and every apply batch), so a unit may outlast the window it started with while the keeper renews. If the lease no longer gives that token a permit, the unit ends and the session ends as lost, not fenced: the keeper keeps the token and may still win the lease back.
21. *(confirmed)* A `PastDeadline` answer from the target is a transient failure of the unit, retried with a fresh permit, not a fence. Only a store's `Fenced` ends a session as fenced.
22. *(confirmed)* A session that ends fenced makes the lease keeper give its token up: it stops renewing it without a release, since another holder may exist and the lock has no unclean release, and acquires again once the lease expires, for a higher token or not at all. The fenced token is not used for a new session, and the session's health shows the reason meanwhile.
23. *(confirmed)* A type whose mapping has a problem in the settings in force is never worked, whatever the error records say: the worker skips it like a halted type. Clearing an error through control checks the types again, so a `settings/{type}` or `target/{type}` record whose problem remains comes back, and the `settings/{type}` records are raised even when the target's check fails.
24. *(confirmed)* Children written through a parent are checked against their tombstones (rule 4), with one read per unit: a child with a confirmed tombstone, or a revocable one no older than its read, is not written; one with an older revocable tombstone is written as revived and its tombstone dropped.
25. *(confirmed)* If a loop is aborted when its stop grace runs out, the lease is not released cleanly, because the aborted unit's write may still land before its deadline: it is left to expire and the next holder waits one margin. A stop cuts short only a long-poll that is still waiting; a unit that has read records runs to its end or to the grace.
26. *(confirmed)* `ErrorScope` is stored in snake_case, externally tagged: `"pipeline"`, `"notice"`, `{"type": "customer"}`.
27. *(confirmed by the user, 2026-12-03)* A task halts on time, not on a count: a failing step halts its type or the pipeline once the task has been failing continuously for `halt_failing_task_after` (default 10 minutes; zero halts on the first counted failure), measured on the engine clock from the first failure of the streak. Earlier failures are retried with backoff and a `TaskRestarted` notice. This replaces `max_task_restarts`, which halted after about half a minute of outage. Session start steps follow the same rule; permanent errors halt at once. A streak does not span a period in which the task was not running: it starts clean with each session, each start of the loops, and each time the pipeline stops or starts running, and a fenced session's reason is shown in status without starting one.

**Open, not blocking**

Nothing at present. The last open question, connected-account polling, was settled on 2026-12-04: it is on by default when Connect is enabled, and accounts are polled in rotation (section 9.2). Weighting towards active accounts, or polling only to catch up after an outage, were the alternatives; either can replace rotation later through the scheduling policy.

## 13. Build order

Each stage gets its own plan. Stage 3 was split in two: 3a (lease keeper, throttle, account resolution, HTTP Stripe client, event poller) and 3b (the rest). Stages 1, 2, 3a and 3b are built. Section 15 lists what they left open and which stage picks it up.

1. Core types, traits, rules, fakes, settings and mapping validation.
2. SQLite store.
3. Engine live path: polling, notifications, fetch, apply, supervisor, status, control. Verified against the mock with a fake target. Built in stages 3a and 3b.
4. Backfill, generations, sweeps.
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

## 15. Deferred from stages 1, 2, 3a and 3b

These items were put off in the plans and reviews of stages 1, 2, 3a and 3b. The stage 1 to 3a items were checked against the code on 2026-12-03 (branch `feat/engine-live-3a`, commit `9163ecd`); stage 3b's were added when it was built (branch `feat/engine-live-3b`, commit `c003eb2`). Each is listed under the stage that should pick it up. The plan for that stage takes its items from here and deletes them when done. Items that were deferred and have since been fixed are not listed.

An item marked **(overdue)** was assigned to a stage that is already built, or is required of code that is already built, and was missed there.

### 15.1 Stage 3b (notification workers, apply, supervisor, status, control)

Built; nothing is left here. Every item the earlier stages assigned to 3b is done (the decisions are in section 12) or has moved to the stage named below:

- the four `pending` items of the SQLite store, to 15.6 (the largest backlog the end-to-end runs reached was 9 pending records, so nothing showed a problem);
- the call timeout staying a constant, to 15.6;
- the listing of a deleted parent's children, to 15.2.

### 15.2 Stage 4 (backfill, generations, sweeps)

- **Act on gap reports.** The poller writes `gap/{scope}` and nothing reads it.
- **Keep the earliest gap.** A second gap report for a scope overwrites the first and loses its `last_polled_at`. The v1 and v2 pollers share the key, and `GapReport.stream` records only the last writer. Read the existing report and keep the earlier time.
- **Receiver silence** (section 9.2). The heartbeat and `longest_silence` exist; nothing checks them.
- **Events from before the first start.** The first poll starts the cursor at now and publishes nothing, on the assumption that the first backfill covers everything earlier.
- **Gap detection measures from the last poll, not from the cursor.** A cursor that is old while polls were recent reports no gap. That was judged safe in 3a; confirm it when the backfill trigger is built.
- **A typed wrapper for applied mappings** (`keys::applied_mapping`), which generations need.
- **A heartbeat stamped in the far future prunes real heartbeats** in the SQLite store. Clamp the prune bound to the store's clock.
- **Silent changes.** Stripe objects can change without an event (seen in the end-to-end runs: a customer's `next_invoice_sequence`, subscription items' periods); only sweeps repair them. The end-to-end comparison therefore accepts a row at any state from its last announced change onward, and counts such rows (56 in the two-hour faulty runs, 24 in the stale-writes run, 21 in the killed-holder run). Once sweeps exist the comparison should require the latest state.
- **Child rows without a parent.** A child row whose child was removed from its parent, and the child rows of a deleted parent, stay until a sweep: the target has no query by parent, so the live path cannot find them (3 orphaned rows in the killed-holder run). Listing the children of a deleted parent returns `Invalid`, not "not found"; on the live path that can only happen when the parent is deleted between its retrieve and its child list, and is then an entity failure (deferred, then parked). Backfill must expect it.
- **`fetched_at` is read before the throttle wait** (`worker/fetch.rs`), not just before the request is sent as rule 3 requires. That is harmless while the worker is the only fetcher, but a background fetch racing a live one could write older data under a newer stamp. A precondition of backfill: the stamp moves to after the throttle grants the call.
- **Children of a halted child type** are not written while it is halted (the type is skipped like an unmapped child, so it does not block its parent). A sweep or resync after the halt clears must bring them.
- **Generations** are the constant `FIRST_GENERATION`; `WorkContext::generations` is the seam.
- **A type halted for longer than the offline threshold** is only drained when its error is cleared; section 9.5 wants it backfilled.
- **A pipeline paused or halted for longer than the offline threshold** relies on the poller's gap report when it resumes.
- **`Backfill` and `SweepNow` commands are refused** until this stage.
- **Status has no backfill or sweep progress** (`TypeStatus` fields, sweep times), and `convergence_guaranteed` is always false.
- **`Work` needs a variant for a list page,** so backfill events have a stable identity (section 12, stage 3b decision 1).

### 15.3 Stage 5 (relay, agent, target drivers, local wiring)

- **`RowOp` repeats a full `TableRef` in every op** and the column names in every upsert. Group ops by table before the drivers and the relay encoding depend on the shape.
- **Each driver's tests implement the contract suite's `RowInspector`,** because the target port has no row read.
- **The default settings are invalid.** Webhooks default to on and signing secrets to empty, which validation rejects, so a minimal settings file fails. Decide the default when the settings file format is set.
- **`MemoryTarget` gaps that would hide driver bugs:**
  - a batch naming a missing table applies its earlier ops before failing;
  - a leftover scan with limit 0 returns a `next` that never advances.
- **The contract suite's `Validate` block sends one invalid mapping per call,** never several together.
- **`TargetStatus::agents` is always empty.**

### 15.4 Stage 6 (webhook ingest)

- **`SecretValue` compares with `==`, which is not constant-time.** It matters as soon as ingest compares signatures or secrets.
- **Which value is used when a secret has several.** The Stripe client takes the first, and the secrets port defines no order. Ingest checks every value (section 9.6); state the rule on the port.
- **`last_webhook_at` is always `None`** in status, and nothing emits `NotificationReceived`.

### 15.5 Stage 9 (Connect)

- **Polling connected accounts.** The poller reads only the platform scope. The setting (`connect.poll_events`) is on by default but nothing reads it yet, and neither the rotation nor the scheduling policy it sits behind exists in code.
- **Gap detection against the rotation.** A gap is measured from a scope's last poll. When one full rotation takes longer than the offline threshold, every connected account would report a gap, and be backfilled, on each turn. The threshold for a connected scope must allow for the rotation's length.
- **What real Stripe returns for a revoked connected account.** The client maps the mock's 403 `account_invalid` to `AccountDisconnected`. This is unverified against Stripe; if it is wrong, a revoked account shows up as a rejected key or an invalid request.
- **An `AccountDisconnected` answer** defers the entity and then parks it; the scope is not marked disconnected (decision 15). Records naming a connected account are fetched in that scope whether or not Connect is on.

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
- **`NotPermitted` on a child list halts the parent type,** not the child type.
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
- **The MongoDB fit check (`docs/target-mongodb-fit.md`) is on paper only.** Nothing was run against a server, and the upsert deadline relies on a pipeline expression that aborts. Verify it when MongoDB is designed (section 12, stage 1 change 10).
- **The contract lock suite's TTL is a fixed 30 s (overdue).** The stage 1 review assigned the parameter to stage 2, whose tests used a fake clock instead. Make it a parameter before a lock that runs on real time has to pass it.

Documentation:

- Settings fields have no doc comments.
- `DeleteInput` and `ExistingRow` fields are undocumented.
- The schema index cuts a `$ref` cycle to an object with no fields, so a path below it reports an unknown field. This is stated nowhere.
- The notification port says sequences are strictly increasing, but not that this holds across a cleared record, which the contract suite's race probe assumes.
- `fail_writes_after` in the SQLite store does not say that clones share it.
- Building the Stripe client's rustls backend (`aws-lc-sys`) may need extra tooling on other Windows machines. Unchecked.

Test gaps:

- **Core types and rules:**
  - the serde string of `EntityType` is checked for `Customer` only;
  - `FakeClock` has no test with several sleepers;
  - no registry test asserts a retrieve or list path;
  - `SeenEvents::prune` is untested with an entry exactly at the bound;
  - `Tombstones::get` is not shown to make one datastore call.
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
  - target: the row lookup helper scans the whole table on every check.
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
