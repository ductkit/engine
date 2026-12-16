# Supervisor: design

Date: 2026-12-14. Status: approved. Violet decided each open point on 2026-12-14, and approved the last calls of draft 3 on the same day.

The engine will run many tasks: the event poll, the sweep, and one task for each connected account. Today nothing decides what happens when one of these tasks fails. Nothing makes sure that the tasks stop in a known order. This design adds a supervision tree, as in Erlang/OTP, in a new crate `ductkit-supervisor`.

A parent starts its children, sees how each child ends, and decides to restart the child or to fail. When the parent stops, it stops its children in an order that it chooses. A dynamic supervisor runs one identical child for each key of a set, for example for each connected account. The compiler and `clippy` check that each task belongs to a parent, or to a resource, or has a written reason (section 9).

The design also changes the API of the engine. `Engine::new` takes the host's observer. `Engine::start` does all the other steps (section 8.2). It makes the queue of the events, runs the tree, sends `Started` and `Stopped`, drains the queue, and returns the result.

Every decision here is marked as one of:

- **[D]** decided or approved by Violet on 2026-12-14, in the design conversation, in the walk-through of the open decisions, or after the implementation.

Section 12 lists all of them in one place.

## 1. Purpose

Violet asked for these properties: **[D]**

1. The engine is a tree of parents and children, as in an Erlang program.
2. When a child fails, its parent sees if the error is recoverable.
3. If the error is not recoverable, the parent fails too. Then its own parent sees the error, and so on, up to the root.
4. The parent chooses and controls the order in which its children stop.
5. The compiler and the tools enforce the structure. It is not only a convention.
6. The code is in its own crate.
7. A dynamic supervisor adds and removes identical copies of a child, for example one for each connected account.
8. A supervisor never stops a child that it needs on its own. If it cannot revive a child, it escalates. Its behaviour does not depend on the number of its children.
9. The host makes an engine from its implementations, and calls `start`. The host cannot forget a step, because `start` does each step itself.

The observer design (`docs/2026-12-13-observer-design.md`, section 7) gives the order of a routine shutdown and of a fatal error. First the work stops. Then the pool and the Stripe client close at the same time. Then the engine sends `Stopped` as a barrier. The supervisor does the first step. It also turns a failure of the work into the fatal error of section 7.2 of the observer design. The order of that section does not change.

## 2. Requirements

1. The crate is `crates/supervisor` (package `ductkit-supervisor`). **[D]**
2. A child is a function that the supervisor calls to start the child, and again to restart it. Each start gets a new state, as in Erlang. **[D]**
3. Each child error has a severity: recoverable or fatal. The error type of the child gives it, through the trait `Classify`. **[D]**
4. The parent decides what to do with each failure: restart the child, restart it after a delay (a cool-down), or escalate. No action discards a child. A default rule uses the severity, and does not use the cool-down. A child spec can replace the default rule. **[D]**
5. A supervisor limits the restarts. A restart counts until the child has a stable run. A start is stable after a time with no failure, or when the child reports progress. When a child restarts too many times with no stable run, the rule of the child decides again, and can give only `Escalate` or a cool-down (section 6.2). In a `Supervisor`, one limit counts the restarts of all its children together by default, and a child can have its own limit. In a `DynamicSupervisor`, each child has its own limit by default. **[D]**
6. When a supervisor escalates, it first stops its other children in its shutdown order. Then it returns the error to its parent. **[D]**
7. A cancel from the parent stops the children in the shutdown order. Then the supervisor returns `Ok`. **[D]**
8. The shutdown order is one of three: the reverse of the start order, all at the same time, or stages that the parent gives. **[D]**
9. Each child has a shutdown time limit. After the limit, the supervisor aborts the task of the child, and waits until it ends. **[D]**
10. When the root returns, no task of the tree runs. **[D]**
11. A dynamic supervisor runs one child for each key of a `KeySet`, from one template. The `KeySet` is the only source of truth for its children. Code that holds a `KeySet` calls `insert` and `discard`. The supervisor starts a child for each new key and stops the child of each removed key. **[D]**
12. The supervisor sends a `SupervisorEvent` for each start, end, restart and escalation, with `send`, to an `Emitter<SupervisorEvent>` of `ductkit-observer`. **[D]**
13. `clippy` refuses each call that starts a task or a thread, except at the places that have an explicit `#[expect]` with a reason (section 9.2). **[D]**
14. `Engine::new(config, observer, relay, stripe)` and `Engine::start(self, cancel) -> Result<(), Escalation>`. `start` makes the emitter, drains the queue with no time limit, and consumes the engine. **[D]**

**Not in this design**

- The work of the sync engine. The engine is still scaffolding. Section 8 gives the shape of the tree for the time when the engine gets its work.
- A change to the tasks that the pool, the Stripe client and the limiter start inside themselves. They stay behind their `TaskTracker` and `close_and_wait` (section 7).
- A change to the existing calls of `tokio::spawn` in the relay, the relay transport, the relay client, the agent and the Stripe mock. They get an `#[expect]` with a reason (section 9.2). A later design can move them into the tree.
- A store of the state of a child across restarts. A child that needs state across restarts keeps it outside, for example in the database.

## 3. The crate

| Crate | Package | Contents |
|---|---|---|
| `crates/supervisor` | `ductkit-supervisor` | `Supervisor`, `DynamicSupervisor`, `SupervisorConfig`, `RestartLimit`, `Stability`, `Backoff`, `ShutdownOrder`, `ChildSpec`, `ChildTemplate`, `KeySet`, `Key`, `ChildContext`, `ChildPath`, `Lifetime`, `Classify`, `Severity`, `ChildFailure`, `Action`, `Escalation`, `SupervisorEvent`, `FailureSummary`, `FailureKind`. |

It depends on `ductkit-observer`, `tokio` (`rt`, `sync`, `time`, `macros`), `tokio-util` (`rt`, for `CancellationToken` and `TaskTracker`), `rand` (for the jitter of the backoff) and `tracing`. Its tests also use `thiserror` (section 12.1). It does not depend on another crate of the workspace. It knows nothing about Stripe or the relay. **[D]**

```
ductkit-observer      (no workspace dependencies)
ductkit-supervisor    -> ductkit-observer
```

`ductkit-engine` gets the dependency, and re-exports the public items of the crate, now, with this crate (section 8.3). **[D]**

## 4. Words

| Word | Meaning | Erlang/OTP |
|---|---|---|
| Child | One unit of work that a supervisor starts, watches and stops. It runs in its own Tokio task. | Child process |
| Child spec | The name of a child, the function that starts it, and its settings. | Child specification |
| Template | The function and settings of the children of a dynamic supervisor. Each child gets its key. | The child spec of `simple_one_for_one` |
| Supervisor | A value that owns a set of children and runs them. A supervisor can itself be a child of another supervisor. | Supervisor |
| Dynamic supervisor | A supervisor whose children come from one template and a set of keys. | `simple_one_for_one`, `DynamicSupervisor` (Elixir) |
| Node | A place in the tree: a supervisor, a dynamic supervisor, or a function that runs one of them and owns resources (section 7). | — |
| Root | The supervisor that has no parent. In the engine, it runs inside `Engine::start`. | The top supervisor of an application |
| Escalate | Stop the other children, then return the error to the parent. | The exit of the supervisor |
| Recoverable | A new start of the child can work. | — |
| Fatal | A new start of the child cannot work. | — |
| Resource | An object with tasks of its own and a `close_and_wait`: the pool, the Stripe client, the limiter. A node owns it and closes it in its own code (section 7). | — |
| Health child | A child next to the work that watches a resource, and reports its state in events. It does not fail (section 7.1). | — |
| Key set | The set of keys of a dynamic supervisor, behind the handle `KeySet<K>`. It is the only source of truth for the children of the supervisor (section 5.6). | — |
| Stable | A start of a child that reported progress, or that ran for `stable_after` with no failure. A nested supervisor is stable when the children that it needs are stable. A stable start sets the restart count of the child to zero (section 6.2). | — |
| Cool-down | A restart after a long delay that a rule chooses: `Action::RestartAfter` (section 6.2). | — |

Three words name the end of a child that did not fail. Each has one meaning:

| Word | Meaning | Event |
|---|---|---|
| Done | A child with `Lifetime::UntilDone` returned `Ok`. | `ChildDone` |
| Stopped | The supervisor cancelled the child, and the child ended. | `ChildStopped` |
| Aborted | The child did not end in its time limit, and the supervisor aborted it. | `ChildAborted` |

A child that fails gets `ChildFailed`. A supervisor never stops a child that it needs on its own. A child stops for good only when it is done, when its key leaves the key set, or when its supervisor stops.

A failure of one child changes only that child (`one_for_one` in Erlang). A group of children that must restart together goes into a nested supervisor. When the nested supervisor escalates, its parent restarts the whole group (section 6.3). This gives the effect of `one_for_all`. **[D]**

## 5. The API

### 5.1 Errors and their severity **[D]**

```rust
/// What a new start can do for an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// A new start of the child can work. Example: the connection to the agent was lost.
    Recoverable,
    /// A new start cannot work. Example: Stripe refused the API key.
    Fatal,
}

/// Gives the severity of an error. Each error type of a child implements it.
pub trait Classify {
    fn severity(&self) -> Severity;
}

impl Classify for std::convert::Infallible {
    fn severity(&self) -> Severity { match *self {} }
}
```

`Severity` is not `#[non_exhaustive]`, so each `match` on it handles both values. Each error type of a child gives the severity of each of its variants with an exhaustive `match`, with no `_` arm. Then a new variant does not compile until it gets a severity. `Infallible` implements `Classify` for a child that cannot fail. **[D]**

The severity is the opinion of the child. The parent makes the decision (section 5.4).

### 5.2 The child spec **[D]**

```rust
/// How long a child runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifetime {
    /// The child runs until its parent cancels it. If it returns `Ok` before the cancel,
    /// this is a failure: `ChildFailure::ExitedEarly`. Example: the event poll.
    UntilCancelled,
    /// The child runs until its work is done. If it returns `Ok`, it is done, and the
    /// supervisor does not start it again. Example: the backfill of one resource.
    UntilDone,
}

pub struct ChildSpec { /* ... */ }

impl ChildSpec {
    /// Makes a spec. The supervisor calls `start` for the first start and for each restart.
    ///
    /// Panics if `name` is empty or contains `/`.
    pub fn new<F, Fut, E>(name: impl Into<String>, lifetime: Lifetime, start: F) -> Self
    where
        F: Fn(ChildContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
        E: Classify + std::error::Error + Send + Sync + 'static;

    /// The time that the child gets to stop after its cancel. Default: 10 seconds.
    pub fn shutdown_timeout(self, timeout: Duration) -> Self;

    /// The stage of the child for `ShutdownOrder::Stages` (section 6.4). Default: 0.
    pub fn stop_stage(self, stage: u32) -> Self;

    /// A restart limit for this child only (section 6.2). By default, the child uses the
    /// limit of its supervisor.
    pub fn restart_limit(self, limit: RestartLimit) -> Self;

    /// When a start of this child becomes stable (section 6.2). Default: `Stability::AfterRun`.
    pub fn stability(self, stability: Stability) -> Self;

    /// Replaces the default rule of section 5.4.
    pub fn on_failure(self, rule: impl Fn(&ChildFailure) -> Action + Send + Sync + 'static) -> Self;
}
```

The bound `E: Classify` is the check of the compiler for requirement 3. A child whose error type has no severity does not compile.

The supervisor joins the names with `/` to make a `ChildPath` (section 5.3), so a name cannot hold `/`. The names are written in the code, so a bad name is a mistake of the programmer, and `new` panics.

### 5.3 The context of a child **[D]**

```rust
/// What a child gets at each start. Only a supervisor can make it.
pub struct ChildContext { /* private fields */ }

impl ChildContext {
    /// Completes when the parent cancels this child.
    pub fn cancelled(&self) -> WaitForCancellationFuture<'_>;
    /// A child token of the cancel of this child. A child gives it to a function, or to a
    /// nested supervisor. If the child cancels it, only the holders of this token see it.
    pub fn token(&self) -> CancellationToken;
    /// The path of this child, for example `engine/accounts/acct_123`.
    pub fn path(&self) -> &ChildPath;
    /// 0 for the first start, 1 for the first restart, and so on.
    pub fn attempt(&self) -> u32;
    /// Reports progress that lasts (section 6.2): the saved cursor of the child moved past
    /// the point where this start began, or a request from the saved cursor gave no data
    /// after it. Call it only after all the work for that request is done, including each
    /// write of its results. Do not call it for a part of the work that each start does
    /// again: then a failure that stays never escalates. A child with no cursor can call it
    /// after a round that each start does in full, if a failure that stays fails the first
    /// round. The first call makes the current start stable, with each `Stability`. Later
    /// calls cost little and have no effect.
    pub fn progress(&self);
}

/// The names from the root to a child, joined with `/`. `Display` writes the path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChildPath(Arc<str>);
```

`ChildContext` has no public constructor. A child gets it only from its supervisor. A nested supervisor needs it (section 5.5). The context also holds the task tracker of the tree (section 6.5).

When the child sees the cancel, it stops its work and returns `Ok(())`. Each request in progress stops or completes. The child finishes or drops each permit, and drops each `PooledSession`. This is step 2.1 of section 7.1 of the observer design, for one child.

The cancel of a child is not a child token of the cancel of its supervisor. The supervisor cancels each child itself, in its shutdown order. With child tokens, a cancel of the supervisor gets to all children at the same time, and the supervisor cannot keep its order.

### 5.4 Failures and actions **[D]**

```rust
/// How a child failed. `Display` writes one line, for example `panicked: index out of bounds`.
#[derive(Debug, Clone)]
pub enum ChildFailure {
    /// The child returned an error.
    Error { severity: Severity, error: Arc<dyn std::error::Error + Send + Sync + 'static> },
    /// The task of the child panicked. The message is the panic payload, if it is a string.
    Panicked { message: String },
    /// A child with `Lifetime::UntilCancelled` returned `Ok` before its cancel.
    ExitedEarly,
    /// A restart exceeded a restart limit (section 6.2): the child restarted `restarts` times
    /// with no stable run. `last` is the failure that asked for the restart.
    TooManyRestarts { restarts: u32, last: Box<ChildFailure> },
}

/// What the supervisor does after a failure. No action discards the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Start the child again after the backoff, if the restart limit allows it.
    Restart,
    /// Start the child again after this delay (a cool-down). The restart limit does not
    /// count it (section 6.2).
    RestartAfter(Duration),
    /// Stop the other children, and return the failure to the parent.
    Escalate,
}
```

The default rule:

| Failure | Action |
|---|---|
| `Error` with `Severity::Recoverable` | `Restart` |
| `Error` with `Severity::Fatal` | `Escalate` |
| `Panicked` | `Escalate` |
| `ExitedEarly` | `Restart` |
| `TooManyRestarts` | `Escalate` |

`ChildFailure::default_action` gives the action of this table:

```rust
impl ChildFailure {
    /// The action of the default rule for this failure.
    pub fn default_action(&self) -> Action;
}
```

A child spec can replace this rule with `on_failure`. A rule that changes only some cases calls `default_action` for the other cases, so it does not copy the table (section 8.4). The rule gets the failure. It can read the type of the error with `downcast_ref`.

No default gives `RestartAfter`. A rule chooses it, for example for a part that must never stop the tree, such as an exporter of metrics. **[D]**

For `TooManyRestarts`, a rule can give only `Escalate` or `RestartAfter`. If a rule gives `Restart`, the supervisor uses `Escalate` instead and logs `tracing::warn!`. Otherwise the limit has no effect. **[D]**

A rule cannot remove a child. To stop a child of a dynamic supervisor for good, code removes its key from the key set (section 5.6). **[D]**

A panic escalates by default. In Erlang, each process has its own memory, so a restart starts from a clean state. In Rust, a child shares memory with other tasks through `Arc`. A panic can leave that memory in a state that a restart does not repair. So a panic is fatal, unless the rule of the parent says otherwise.

### 5.5 The supervisor **[D]**

```rust
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// The limit for the children that have no limit of their own. In a
    /// `DynamicSupervisor`, it is the default limit of each child, counted for each child
    /// alone (section 5.6).
    /// Default: 5 restarts with no stable run; with `Stability::AfterRun`, a start is stable
    /// after 10 minutes with no failure.
    pub restart_limit: RestartLimit,
    /// Default: 100 ms, doubled for each restart of the same child since its last run of
    /// `stable_after` with no failure, at most 5 seconds.
    pub backoff: Backoff,
    /// `None` (the default) gives `ShutdownOrder::Reverse` for `Supervisor`, and
    /// `ShutdownOrder::Parallel` for `DynamicSupervisor`.
    pub shutdown_order: Option<ShutdownOrder>,
    /// If true, `run` returns `Ok` when each child is done, and no restart waits. Default: false. Only for `Supervisor`: `DynamicSupervisor::nested` panics
    /// if it is true, because an empty set of keys is a normal state, not the end of the work.
    pub exit_when_done: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartLimit {
    /// The number of restarts with no stable run that the limit allows.
    pub max_restarts: u32,
    /// The run time with no failure after which a start with `Stability::AfterRun` is stable.
    pub stable_after: Duration,
}

/// When a start of a child becomes stable (section 6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stability {
    /// At the first call of `ChildContext::progress`, or after `stable_after` of run time
    /// with no failure.
    #[default]
    AfterRun,
    /// At the first call of `ChildContext::progress`. The run time has no effect.
    OnProgress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff { pub initial: Duration, pub max: Duration }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownOrder {
    /// Stop one child, wait until it ends, then the next one. The last child that started
    /// stops first, as in Erlang.
    Reverse,
    /// Cancel all children at the same time, and wait for all of them.
    Parallel,
    /// Stop the children of stage 0 at the same time, and wait for them. Then stage 1, and
    /// so on (`ChildSpec::stop_stage`).
    Stages,
}

#[must_use = "a supervisor does nothing until you call `run`"]
pub struct Supervisor { /* ... */ }

impl Supervisor {
    /// Makes the root supervisor. Only the engine calls it (section 9.2).
    ///
    /// Panics if `name` is empty or contains `/`.
    pub fn root(name: &str, config: SupervisorConfig, events: Emitter<SupervisorEvent>) -> Self;

    /// Makes a supervisor inside a child. Its path is the path of `parent`.
    pub fn nested(parent: &ChildContext, config: SupervisorConfig, events: Emitter<SupervisorEvent>) -> Self;

    /// Adds a child. The children start when `run` starts, in the order of the calls.
    ///
    /// Panics if a child of this supervisor already has the name.
    pub fn child(self, spec: ChildSpec) -> Self;

    /// Starts the children and watches them.
    ///
    /// Returns `Ok(())` after `cancel` is cancelled and each child has ended. With
    /// `exit_when_done`, it also returns `Ok(())` when each child is done.
    /// Returns `Err` after a failure escalates and each other child has ended.
    pub async fn run(self, cancel: CancellationToken) -> Result<(), Escalation>;
}

impl Default for SupervisorConfig { /* the defaults above */ }
```

The children start in `run`, not before. So a `Supervisor` that is never run holds no task.

`run` takes `self`, so one supervisor runs one time. A parent that restarts a nested supervisor makes a new one in the function of its child spec.

Without `exit_when_done`, `run` returns only after a cancel or an escalation. A supervisor with no children waits for the cancel. With `exit_when_done`, a nested supervisor can hold a group of work that ends, for example "backfill each resource, then stop". Its parent then sees `Ok` from it, as from any child. **[D]**

### 5.6 The dynamic supervisor **[D]**

```rust
/// The keys of a dynamic supervisor. It is the only source of truth for its children.
/// A clone is a second handle to the same set.
#[derive(Clone)]
pub struct KeySet<K> { /* an Arc that holds a watch::Sender<BTreeMap<K, u64>> and an AtomicU64 counter */ }

impl<K: Key> KeySet<K> {
    pub fn new() -> Self;
    /// Adds a key. A key that was not in the set gets a new generation. Returns false if the set already has it.
    pub fn insert(&self, key: K) -> bool;
    /// Removes a key. The supervisor stops its child. Returns false if the set does not have it.
    pub fn discard(&self, key: &K) -> bool;
    /// Replaces the whole set, for example after a full list of the connected accounts.
    /// A key that stays keeps its generation.
    pub fn replace(&self, keys: BTreeSet<K>);
    /// A copy of the keys now.
    pub fn keys(&self) -> BTreeSet<K>;
}

impl<K: Key> Default for KeySet<K> { /* KeySet::new */ }

/// The children of a dynamic supervisor: one function for each key.
pub struct ChildTemplate<K> { /* ... */ }

impl<K: Key> ChildTemplate<K> {
    pub fn new<F, Fut, E>(lifetime: Lifetime, start: F) -> Self
    where
        F: Fn(K, ChildContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
        E: Classify + std::error::Error + Send + Sync + 'static;

    /// The same settings as on `ChildSpec`, for each child. `restart_limit` has a
    /// default here: the limit of the supervisor, counted for each child alone.
    pub fn shutdown_timeout(self, timeout: Duration) -> Self;
    pub fn restart_limit(self, limit: RestartLimit) -> Self;
    pub fn stability(self, stability: Stability) -> Self;
    pub fn on_failure(self, rule: impl Fn(&K, &ChildFailure) -> Action + Send + Sync + 'static) -> Self;
}

/// A key of a dynamic child. `Display` gives the name of the child.
pub trait Key: Clone + Ord + fmt::Display + Send + Sync + 'static {}
impl<T: Clone + Ord + fmt::Display + Send + Sync + 'static> Key for T {}

#[must_use = "a supervisor does nothing until you call `run`"]
pub struct DynamicSupervisor<K> { /* ... */ }

impl<K: Key> DynamicSupervisor<K> {
    /// Makes a dynamic supervisor inside a child. It runs one child for each key in
    /// `keys`, and follows each change of `keys`.
    pub fn nested(
        parent: &ChildContext,
        config: SupervisorConfig,
        events: Emitter<SupervisorEvent>,
        keys: &KeySet<K>,
        template: ChildTemplate<K>,
    ) -> Self;

    /// The same contract as `Supervisor::run`.
    pub async fn run(self, cancel: CancellationToken) -> Result<(), Escalation>;
}
```

The key set is the only source of truth for the children of a dynamic supervisor. Each key in the set has a child that runs or waits for a restart, unless the child is done or its key is rejected. Otherwise the supervisor has escalated. No rule and no limit removes a child while its key stays in the set. **[D]**

Code that holds a clone of the `KeySet` changes the set. The owner of the set is outside the dynamic supervisor, usually a node higher in the tree. So when the dynamic supervisor restarts, the new one reads the set and starts a child for each key again, and a restart loses no child. **[D]**

When code finds that the thing of a key no longer exists, for example an account that the platform lost, it calls `discard` on the key. The code can be another child, for example `event-poll`, or the child of the key itself. A child that discards its own key then waits for its cancel and returns `Ok(())`. The supervisor sees the change of the set and stops the child as a removed key, with `ChildStopped`. **[D]**

`KeySet` holds a `watch::Sender` of a map from each key to its generation. The supervisor subscribes to it. A `watch` channel holds the whole set, not the changes one by one. So a supervisor that reads late still gets the correct set. **[D]**

Each `insert` of a key that is not in the set gives the key a new generation, from a counter of the `KeySet`. All clones share the sender and the counter, so no two inserts give the same generation. The supervisor compares the keys and their generations with its children. A key with a new generation is a removed key and a new key. So a `discard` and an `insert` of the same key with no read between them still stop the old child and start a new one. Without the generation, the supervisor sees no change, and a child that discarded its own key waits for its cancel with no end. **[D]**

All methods change the set with `send_if_modified`, which changes the value also when no receiver exists. `watch::Sender::send` does not change the value when no receiver exists: it keeps the old value. `send_if_modified` also notifies the receivers only when the set changed. So a key that code inserts while `accounts` restarts is not lost. **[D]**

When the set changes, the supervisor compares the new set with its children:

| Case | What the supervisor does |
|---|---|
| A new key | It starts a child for the key. |
| A removed key, and its child runs | It cancels the child. The child ends as in a shutdown (section 6.4), with one end event (section 10). |
| A removed key, and its child waits for a restart | It drops the restart, and sends `ChildStopped`. |
| A removed key, and its child is done | It forgets the key. |
| A key that is removed and added again while its old child stops, or a key with a new generation | It stops the old child, if it runs. It starts the new child after the old child has ended. The new child starts with a count of 0 (section 6.2). |
| A key whose child is done, and that stays in the set | It does not start the child again. A new start comes only if the key leaves the set and comes back, or when the dynamic supervisor itself restarts. |
| Each clone of the `KeySet` is dropped | It keeps its children, and waits for the cancel. |

The name of a child is the `Display` of its key. Its path is the path of the dynamic supervisor, `/`, and the name. The supervisor rejects a key whose name is empty or holds `/`. It also rejects a key whose name is the same as the name of another key:

- A child that runs, or that waits for a restart, keeps its name. The new key is rejected.
- Among new keys with the same name, the first key in `Ord` order gets the name.
- At each change of the set, the supervisor checks each rejected key again. When the other key leaves the set, the rejected key can start.

For a rejected key, the supervisor starts no child. It sends `KeyRejected` with the path of the supervisor and the name, and logs `tracing::error!`. It sends `KeyRejected` one time while the key stays in the set. The key comes from data, not from the code, so the supervisor does not panic. **[D]**

The restart limit of a template child counts the restarts of that child alone, by default. When a child exceeds its own limit, the rule decides on `TooManyRestarts`. The default rule escalates, so the dynamic supervisor escalates, and stops its other children first. The `Escalation` has the path of that child. A dynamic supervisor has no limit of its own, and its behaviour does not depend on the number of its children. **[D]**

The order of `ShutdownOrder::Reverse` is the reverse of the start times of the children. With `ShutdownOrder::Stages`, each template child is at stage 0, so it is the same as `Parallel`.

The first read of the set uses `borrow_and_update`. When each clone of the `KeySet` is dropped, `watch::Receiver::changed` returns `Err`, and the supervisor turns that branch of its loop off.

Erlang's `simple_one_for_one` gets each new child through a call of `start_child`. Here `KeySet::insert` and `KeySet::discard` replace the calls. A dynamic supervisor has no handle to start or stop a child. **[D]**

### 5.7 Escalation **[D]**

```rust
/// The error that a supervisor returns to its parent.
/// `Display` ("{path}: {failure}") and `Error` are written by hand (section 12.1).
#[derive(Debug, Clone)]
pub struct Escalation {
    /// The child that failed first, at the bottom of the tree.
    pub path: ChildPath,
    /// The failure of that child.
    pub failure: ChildFailure,
}

impl Classify for Escalation {
    fn severity(&self) -> Severity { /* section 6.3 */ }
}
```

`Escalation::source` gives the error inside `ChildFailure::Error`, if there is one. So a reader of the error chain gets the error of the child. The derive of `thiserror` cannot give this `source()`, so the crate writes `Display` and `Error` by hand.

An escalation does not wrap another escalation. When a supervisor escalates a `ChildFailure::Error`, it looks for an `Escalation` in the error and in its `source()` chain, with `downcast_ref`. If it finds one, it returns that `Escalation` as it is. So at the root, `path` and `failure` name the child at the bottom, and the text holds the path one time. **[D]**

The chain lets a child wrap the `Escalation` of its nested supervisor in its own error type, for example to add a variant for a configuration that is not valid (`StackError`, section 8.4). The variant must give the `Escalation` as its source: `#[source]` or `#[from]` with a message of its own. `#[error(transparent)]` does not work. It forwards `source()` to the source of the `Escalation`. So the chain does not hold the `Escalation` itself. The documentation of `Escalation` says this. **[D]**

The severity of the wrapping error comes from its own `Classify`. A wrapping type gives `e.severity()` for the `Escalation`, so the table of section 6.3 applies. Only the direct parent uses this `Classify`. The levels above get the `Escalation` that the parent found in the chain, so they use the severity of the failure at the bottom. If a wrapping type gives another severity, the levels above do not see that change.

When the supervisor finds an `Escalation` in the chain, it builds the `FailureSummary` of the failure itself: its `message` is the `Display` of the `Escalation`, whatever the wrapping error says. So the event `ChildFailed` of the parent always has the path and the cause, and the wrapping error can have a short message, for example `#[error("the work escalated")]`. **[D]**

`TooManyRestarts` is different. When a nested supervisor exceeds the limit of its parent, the failure of the parent is `TooManyRestarts`, and its `last` holds the `Escalation` of the nested supervisor. The new `Escalation` has the path of the nested supervisor, because that child exceeded the limit. Its text holds two different paths: for example, `engine/accounts: too many restarts (5 with no stable run), last: engine/accounts/acct_1: ...`. In `TooManyRestarts`, `restarts` is the `max_restarts` of the limit that the restart exceeded. **[D]**

`Escalation` implements `Classify` and `Error`. So a function that runs a nested supervisor returns its `Result<(), Escalation>` as a child (section 6.3).

## 6. Behaviour

### 6.1 The loop of `run` **[D]**

1. `run` starts each child, in the order of `child` (or of the keys). For each child, it makes a new `CancellationToken` and a `ChildContext`. The supervisor sends `ChildStarted`. Then it spawns a task on a `tokio::task::JoinSet`, so `ChildStarted` comes before each event of a nested supervisor of the child. The task calls the function of the spec, and awaits its future. So a panic in the function is a panic of the task, not of `run`.
2. It waits with a `tokio::select!` with `biased;`, for these branches, in this order:
   1. `cancel` is cancelled. It goes to step 4.
   2. A task ends (`JoinSet::join_next_with_id`). This branch is off while the `JoinSet` is empty, because `join_next` on an empty set completes at once. It goes to step 3.
   3. The time limit of a child that stops comes (section 6.4).
   4. The time of a restart comes. It starts the child again, as in step 1, with `attempt` plus 1.
   5. The key set changes (only for `DynamicSupervisor`). It applies the table of section 5.6.
   6. A start of a child becomes stable: its `stable_after` deadline comes, or it reported progress, or its nested supervisor became stable (section 6.2). The supervisor sets the count of the child to 0, and sends `ChildStable`.

   After each step that changes the state of a child (steps 1, 2.4, 2.5, 2.6 and 3), the supervisor checks if it is itself stable now. So a supervisor with no children, or with only rejected keys, tells its context at its start. Examples are a removed key, a done child, a rejected key and a `RestartAfter`. If it became stable, it tells its own context. **[D]**
3. A task ended. Before it handles an end that it did not cause, the supervisor reads the progress flag of the start, and can send `ChildStable` first (section 6.2).
   - The supervisor cancelled the child before (a removed key). The end follows the rule of the shutdown: `Ok(())` gives `ChildStopped`; an error or a panic gives `ChildFailed` with `action: None`; an aborted child has already got its `ChildAborted`, and gets no second event.
   - `Ok(())` from a child with `Lifetime::UntilDone`: `ChildDone`.
   - Each other end gives a `ChildFailure`. The supervisor applies the rule of section 5.4, and the limit of section 6.2. It sends `ChildFailed` with the action of the rule. `Restart` and `RestartAfter` go to section 6.2. `Escalate` goes to step 4 with that failure.

   If `exit_when_done` is true, and each child is now done, and no restart waits, the supervisor returns `Ok(())`.
4. Shutdown: the supervisor drops each restart that waits, and sends `ChildStopped` for it. It stops the children that still run, in the shutdown order (section 6.4). It does not read the key set again.
5. It sends `Escalated` before it returns an `Err`. It returns `Ok(())` for a cancel, or `Err(Escalation)` for an escalation.

The `biased;` order makes the result certain when a cancel and a failure are both ready: the cancel wins. A cancel that comes during the shutdown of an escalation does not change the result: `run` still returns the `Err`. A failure that comes during the shutdown does not change the result either. The supervisor sends `ChildFailed` for it with `action: None`, logs it with `tracing::warn!`, and does not restart the child.

The loop keeps each stop, each time limit, each restart time and each `stable_after` time as state in the supervisor, with a deadline. It never awaits one child or one timer in a branch. So no branch blocks the others, and `select!` can drop a branch with no loss.

The first call of `progress` sets a flag of the start, and sends the number of the start on an unbounded channel of the supervisor. Later calls read the flag and do nothing more, so they cost little. The supervisor ignores the number of an old start. A channel keeps each message when `select!` drops its branch. The supervisor reads only the starts that changed. A nested supervisor tells its context in the same way. **[D]**

### 6.2 Restarts **[D]**

A restart limit has `max_restarts` and `stable_after`. It counts the restarts of a child since the last stable run of that child, not the restarts in a time window. Violet decided this on 2026-12-14, after the review of draft 3 (section 8.1). **[D]**

The reason: a window does not combine across the levels of a tree. Each level below uses its own restarts and backoffs before it escalates. So the failures come to the level above more slowly than its window can count them, and a failure that stays never reaches the root. With a count since the last stable run, a cause that stays escalates at each level after a known number of failures, whatever their speed.

**Stable runs**

Each start of a child is unstable until it becomes stable. A start becomes stable when the child calls `ChildContext::progress`. A start of a child with `Stability::AfterRun` (the default) also becomes stable when it runs for `stable_after` with no failure. `Stability::OnProgress` turns the timer off: only `progress` makes the start stable. This is for a child whose failures can take longer than `stable_after`, for example a request that times out after its retries. **[D]**

`progress` is for progress that lasts. A child that saves a cursor calls `progress` in two cases:

- The saved cursor moves past the point where this start began.
- A request from the saved cursor succeeds and gives no data after the cursor. Then the child is caught up.

The child calls `progress` only after it has done all the work for that request, including each write of its results. A new start continues from the saved cursor. So a failure that stays, at the same place, gives no progress. The child neither moves its cursor nor is caught up, so its count grows until it escalates. Some parts of the work are done again at each start, for example the first page. A child that calls `progress` after such a part makes a failure that stays look like a stable child. Then it never escalates. **[D]**

A child that calls `progress` keeps one cursor, and does only the work of that cursor. Work with more than one cursor uses one child for each cursor, as `backfill` does in section 6.3. Other work, for example a periodic task, goes in another child. Otherwise progress on one cursor hides a failure that stays in the other work. **[D]**

A child with no cursor can call `progress` after a round that each start does in full, if a failure that stays fails the first round of each start. The toy worker of section 8.4 is an example. **[D]**

A child that runs a nested supervisor gets its stability from the nested supervisor. `Supervisor::nested` and `DynamicSupervisor::nested` use the stability of the context that they get. Then the `Stability` of that spec, and a call of `progress` on that context, have no effect. The nested supervisor is stable at a moment when all of these are true: **[D]**

- Each of its children that runs has a stable start.
- No child waits for a restart after `Restart`, unless the child is in a cool-down.
- The supervisor does not stop, and no failure of a child waits for its action.

These children do not keep it unstable: a child that is done, a rejected key, and a child in a cool-down. A child is in a cool-down from its first `RestartAfter` until one of its starts becomes stable. This includes its fast restarts after `Restart` in that time. A key that comes back starts outside a cool-down. A rule chose the cool-down, so the parent accepts that child as it is. A supervisor with no children is stable at once. **[D]**

When a start becomes stable, the count of the child becomes 0, and the supervisor sends `ChildStable`. A failure after that starts a new count. When a nested supervisor becomes unstable again later, its parent does not change the count: the parent counts only failures. **[D]**

A start never becomes stable after its cancel. **[D]**

When the task of a start that the supervisor did not cancel ends, the supervisor first reads the progress flag of that start. If the flag is set, and the start is not stable yet, the start became stable before its end. The supervisor then sends `ChildStable` before it applies the failure. The supervisor marks each start that is stable, cancelled or ended. It ignores a later message or `stable_after` deadline for that start. So each start gets at most one `ChildStable`. When the `stable_after` deadline and the end of the same start are both ready, the end wins. **[D]**

So a nested supervisor is stable only when each child that it needs is stable. This applies decision 1 of the walk-through to each level: a supervisor that cannot revive a child is not stable, and its parent does not set its count to 0. A child that the engine needs, but that takes hours for one complete round, must call `progress` after each smaller step of progress that lasts, for example each saved page. Otherwise it keeps its supervisor unstable for hours, and failures of that supervisor many hours apart add up. **[D]**

**The count**

Each limit keeps a count for each of its children: the restarts of that child since its last stable start. **[D]**

- The limit of the supervisor counts the restarts of each child that has no limit of its own. Its count is the sum of the counts of these children.
- A child with its own limit counts only in that limit.
- Each child of a dynamic supervisor has its own limit by default (section 5.6).

When the rule gives `Restart`:

- If the count of the limit is less than `max_restarts`, the supervisor adds 1 to the count of the child, and sends `ChildRestarting { delay, attempt }`. It starts the child again after the delay.
- If not, the supervisor applies the rule again, to `ChildFailure::TooManyRestarts`. It sends a second `ChildFailed` with that failure and the new action. The rule can give only `Escalate` (the default) or `RestartAfter` (section 5.4). So the first `ChildFailed` has the action of the rule (`Restart`), and the second one has the action that the supervisor does.

With the defaults (5 restarts, `stable_after` 10 minutes), the first five failures with no stable run restart the child. The sixth failure exceeds the limit. The number 5 is the number of decision 6, with the new meaning. **[D]**

When the rule gives `RestartAfter(delay)`, the supervisor sends `ChildRestarting { delay, attempt }`, and starts the child again after the delay. The delay is at least `backoff.initial`, so `RestartAfter(Duration::ZERO)` does not make a tight loop. `ChildRestarting` holds the real delay. The limit does not count this restart, and the count of the child becomes 0. A child that fails again and again then restarts in a cycle: a few fast restarts, then a cool-down. In a shared limit, a child in a cool-down counts its restarts alone, with the same `max_restarts`. Its restarts are not in the sum, so they do not make another child exceed the limit. **[D]**

The backoff of a child is `min(max, initial * 2^n)`. The supervisor waits a random time between half of the backoff and the backoff. With the defaults, the longest delay before the limit is 1.6 seconds, for a child with no stable start.

Here `n` is the number of restarts of the child since its last start that ran for `stable_after` with no failure. A call of `progress` does not set `n` to 0. The supervisor measures this run time in both modes of `Stability`. So a child that makes progress that lasts and then fails, again and again, never exceeds its limit. After its backoff reaches `backoff.max`, it restarts at most one time in 2.5 seconds. Each start moves its work forward, or finds that no work waits, so the supervisor revives it. **[D]**

**The time to the root**

With `max_restarts` N at each level, a cause that keeps each start unstable reaches the root after at most (N + 1) failures at each level. In a tree of depth d, this is (N + 1)^d failures at the bottom, if each level restarts the level below. So the time to the root has an upper limit: the number of failures, times the run time of a failed start plus its backoff. Section 8.1 gives the numbers for the engine.

The child retries a short error itself. Examples: the Stripe client retries a request, and the pool opens a new session. A restart is for a child that failed and cannot continue with its current state. It is not a retry of one request.

### 6.3 Nested supervisors and severity across levels **[D]**

A nested supervisor is a child whose function runs a supervisor:

```rust
ChildSpec::new("backfill", Lifetime::UntilDone, move |ctx| {
    let events = events.clone();
    async move {
        Supervisor::nested(&ctx, SupervisorConfig { exit_when_done: true, ..Default::default() }, events)
            .child(backfill(Resource::Customer))
            .child(backfill(Resource::Invoice))
            .run(ctx.token())
            .await
    }
})
```

The parent cancels the nested supervisor as one child, in the order of the parent. The nested supervisor then stops its own children in its own order.

When the nested supervisor escalates, its parent sees `ChildFailure::Error`, with the `Escalation` as the error. Its severity comes from the failure at the bottom:

| Failure at the bottom | Severity | Default action of the parent |
|---|---|---|
| `Error` with `Fatal` | `Fatal` | `Escalate` |
| `Error` with `Recoverable` (a rule escalated it) | `Recoverable` | `Restart` |
| `Panicked` | `Fatal` | `Escalate` |
| `ExitedEarly` (a rule escalated it) | `Recoverable` | `Restart` |
| `TooManyRestarts` | `Recoverable` | `Restart` (the whole nested supervisor) |

So, with the default rules, a fatal error climbs level by level to the root, and each level stops its children on the way. Too many restarts restart the nested supervisor in its parent, as in Erlang. The parent counts that restart in its own limit. The rule of a child spec can change this at each level.

The time limit of a nested supervisor must be longer than the time limits of its own children. Otherwise its parent aborts it before its children have stopped in order. Section 6.5 keeps the tree correct also then, but without the order.

### 6.4 Shutdown of the children **[D]**

| Order | What the supervisor does |
|---|---|
| `Reverse` | For each child, from the last start to the first, it cancels the child and waits until the child ends. A restarted child counts as started at its restart. |
| `Parallel` | It cancels all children, and waits until all of them end. |
| `Stages` | For each stage, from the lowest number, it cancels the children of the stage, and waits until all of them end. |

Each child has its own time limit, `shutdown_timeout`, from its cancel. After the limit, the supervisor aborts the task (`AbortHandle::abort`), sends `ChildAborted`, and logs `tracing::error!`. An abort takes effect when the task next returns `Pending` from a poll, or before its next poll. Then Tokio drops its future, so each `Drop` runs.

After an abort, the supervisor waits until the `JoinSet` gives the end of the task. A task that blocks in synchronous code does not see the abort. Then the supervisor waits until the task ends, with no limit. It logs `tracing::error!` with the path of the child every 10 seconds. The host's time limit for the process is the last limit. **[D]**

While the supervisor waits for one child, it also gets the ends of other children. They do not start a restart.

### 6.5 The task tracker of the tree **[D]**

The root makes one `tokio_util::task::TaskTracker` for the whole tree. Each `ChildContext` holds it. Each supervisor spawns each child as `join_set.spawn(tracker.track_future(future))`. So the tracker counts each task of the tree, at each level, until Tokio drops its future.

Before the root's `run` returns, it closes the tracker and waits for it. While it waits, it logs `tracing::error!` every 10 seconds with the number of tasks that still run, as in section 6.4. This matters after an abort. The abort of a nested supervisor drops its `run` future and its `JoinSet`, and the `JoinSet` aborts the grandchildren. Nothing in the nested supervisor waits for them. The tracker of the tree does. So when the root's `run` returns, no task of the tree runs. No grandchild can then hold a permit or a session while the engine closes the client and the pool, or send an event after `Stopped`. The tasks of a resource are not tasks of the tree. When a parent aborts a node that owns resources, a `SessionClosed` can come after `Stopped` (section 9.3).

A nested supervisor that returns normally has joined each of its children. So for a nested supervisor, the rule is less strong: each of its children has ended, except the children of an aborted subtree. The root waits for those.

### 6.6 A dropped `run` future **[D]**

A parent must await `run` until it completes. If something drops the future of `run` before that, the `JoinSet` aborts the task of each child. There is no order and no time limit. The `Drop` of the state of the supervisor logs `tracing::error!` with the number of children that it aborted. For a nested supervisor, the tracker of the tree still counts these tasks (section 6.5).

### 6.7 Panics **[D]**

A panic in a child does not stop the supervisor. The `JoinSet` gives a `JoinError` with `is_panic`, and the supervisor makes `ChildFailure::Panicked`. This needs `panic = "unwind"`. The crate has `#[cfg(panic = "abort")] compile_error!(...)`, so a build with `panic = "abort"` fails, in this workspace and in a host workspace.

## 7. Resources

The pool, the Stripe client and the limiter are not children. They are not one future. They have tasks of their own, behind a `TaskTracker`, and a `close_and_wait`. A node of the tree owns them. It makes them before it runs its supervisor, and closes them in its own code after `run` returns. **[D]**

```rust
let result = work.run(ctx.token()).await;                      // the children stop first
tokio::join!(pool.close_and_wait(), client.close_and_wait());   // then the resources
```

The order is plain code in the node. It is the same for a cancel and for an escalation. `run` returns only after each child has ended, so the node closes a resource only after each child that uses it. This is the order of section 7.1 of the observer design.

To restart a resource, put the node that owns it in a child. The function of the child spec makes the resources, runs a nested supervisor, and closes the resources. A restart of the child then gives new resources. In the engine, this child is `stack` (section 8). **[D]**

The crate has no trait for resources, and the supervisor does not close resources. The orders between resources differ (the pool and the client close at the same time), and plain code shows them best. **[D]** The compiler does not check that a node closes each resource. The tests of `stack` check the order of the events (section 12.1).

### 7.1 The health of a resource **[D]**

A resource has no failure of its own. A broken pool shows only in the error of a `get`, and a broken client only in the error of a request. If no work runs, nothing sees the problem.

So a supervisor can add a health child next to the node that owns a resource, or next to its work. A health child watches the resource and reports its state in events. It does not fail. The host decides what to do from the events. The engine has a health child for the relay:

```rust
/// Sends `AgentsLost` when the list of agents becomes empty, and `AgentsBack` when an
/// agent comes back. It never fails.
fn relay_health(relay: Arc<dyn Relay>, events: Emitter<RelayEvent>) -> ChildSpec {
    ChildSpec::new("relay-health", Lifetime::UntilCancelled, move |ctx| {
        let (relay, events) = (relay.clone(), events.clone());
        async move {
            let mut agents = tokio::select! {
                biased;
                _ = ctx.cancelled() => return Ok(()),
                agents = relay.agents() => agents,
            };
            let mut lost = false;
            loop {
                let count = agents.borrow_and_update().len();
                if count == 0 && !lost {
                    events.send(RelayEvent::AgentsLost);
                    lost = true;
                } else if count > 0 && lost {
                    events.send(RelayEvent::AgentsBack { agents: count });
                    lost = false;
                }
                tokio::select! {
                    biased;
                    _ = ctx.cancelled() => return Ok::<(), Infallible>(()),
                    changed = agents.changed() => {
                        if changed.is_err() {
                            // The host changed its relay, for example after a new secret.
                            // Ask again after 1 second.
                            tokio::select! {
                                biased;
                                _ = ctx.cancelled() => return Ok(()),
                                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                            }
                            agents = tokio::select! {
                                biased;
                                _ = ctx.cancelled() => return Ok(()),
                                agents = relay.agents() => agents,
                            };
                        }
                    }
                }
            }
        }
    })
}
```

`Relay::agents` is the list of the agents that are connected now (`ductkit-relay-proto`). The child sends one `AgentsLost` when the list becomes empty, and one `AgentsBack` when it is not empty again. Its error type is `Infallible`, so it cannot fail. **[D]**

If the list is empty at the start of the child, it sends `AgentsLost` at once. The child is a child of the root, next to `stack` (section 8.1). So it starts one time for each run of the engine, and a restart of `stack` does not send `AgentsLost` again. Each call of `relay.agents()` is in a `select!` with the cancel, so a slow relay does not delay the shutdown. **[D]**

`RelayEvent` gets the variants `AgentsLost` and `AgentsBack { agents: usize }`. The pool does not send them. The engine gives the health child `events.map(Event::Relay)`, as it does for the pool. So the host reads all facts about the relay as `Event::Relay(..)`. **[D]**

The health child sends with `send`, as the supervisor does: these events are for the host's decisions and logs, not for billing. **[D]**

When the sender of the list is dropped, the child asks the relay for the list again after 1 second. A dropped sender is normal when the host changes its `RelayClient`, for example after a new secret.

A missing agent is never fatal. A new pool cannot bring back an agent that the customer stopped, and the agent often comes back by itself, for example after maintenance. So the engine waits, and the host decides from the events, for example to tell the customer after some time. **[D]**

The health child is the only place that sees a missing agent. The work does not escalate `ConnectError::NoAgents`. It tries again in its next round (section 8.4). So the engine waits for an agent with no limit, with or without work. **[D]**

Other outages have other limits. When an agent is connected but cannot reach the Postgres of the customer (SQLSTATE 08001 or 08006), each `get` returns an error of a resource, and `stack` restarts. These errors have an SQLSTATE, so the pool does not retry them, and each `get` fails at once. At the sixth failure, the root escalates. If Postgres refuses the connection, the engine stops after some seconds. If Postgres does not answer, the agent waits 5 seconds for each attempt, and the engine stops after about 35 seconds.

The Stripe client has no health child. A request is the only way to know that Stripe answers, and the work sends requests all the time. A request of a health child uses the rate limit of the account.

## 8. The engine

### 8.1 The shape of the tree **[D]**

When the engine gets its work, the tree is:

```
Engine::start                        the queue of the events, Started and Stopped, the drain;
│                                    owns the KeySet of the accounts
└── Supervisor::root "engine"        ShutdownOrder::Reverse
    ├── relay-health                 UntilCancelled (section 7.1)
    └── stack                        owns RelayPool and StripeClient (with its Limiter)
        └── Supervisor::nested "work"    ShutdownOrder::Stages
            ├── event-poll           UntilCancelled, stage 0; inserts and discards account keys
            ├── sweep                UntilCancelled, stage 0
            └── accounts             DynamicSupervisor<AccountId>, stage 1, ShutdownOrder::Parallel
                ├── acct_1           one copy of the template
                └── acct_2           one copy of the template
```

- `stack` makes the pool and the client at each start, and closes them after its `work` supervisor returns. So a restart of `stack` gives a new pool and a new client (section 7).
- A child of `work` that gets an error of a resource escalates, by the rule of its spec. Then the root restarts `stack`. A fatal error climbs to the root, and the engine stops. When `stack` exceeds the limit of the root, the engine stops too. Section 8.4 shows each case.
- `Engine::start` owns the `KeySet` of the accounts, outside `stack`. So the set survives each restart of `stack`, of `accounts` and of `event-poll`.
- `event-poll` sees the new and the removed connected accounts, and calls `insert` and `discard`.
- An account child that gets `AccountInvalid` calls `discard` on its own key, then waits for its cancel and returns `Ok(())` (section 5.6). Only the key set removes a child.
- The rule of the account template gives `Escalate` for an error of a resource, as each child of `work` does. The rule of `accounts` in `work` also gives `Escalate` when the bottom of its `Escalation` is an error of a resource. So an error of a resource in an account restarts `stack`. **[D]** In a nested account child, each resource child escalates an error of a resource. The template rule then gives `Escalate` when the bottom of its `Escalation` is an error of a resource. **[D]**
- A panic of an account child escalates, by the default rule. **[D]**
- `accounts` stops after the other children of `work` (stage 1). This is an example of an order that the parent chooses.
- `event-poll`, `sweep` and the account template use `Stability::OnProgress`. Each one keeps one cursor, and saves it after each page. It calls `ctx.progress()` when the saved cursor moves past the point where the start began. It also calls it when a request from the saved cursor gives no data after it (it is caught up, section 6.2). So a start is stable only after progress that lasts. A new account, and an idle account, become stable soon after they start. Each one does only the work of its cursor. **[D]**
- A child of `work` that does more than one resource runs a nested supervisor with one child for each resource. Examples are a `sweep` of many resources, and an account child that syncs many resources. Each resource child uses `Stability::OnProgress` and keeps the cursor of its resource. The `Stability` of the template of that child then has no effect (section 6.2). **[D]**

Some causes are not errors of a resource, for example a storm of 429 answers. Such a shared cause behaves in the same way for any number of accounts. One account with a recoverable error that stays, for example data that Stripe refuses, behaves in the same way too. No start of that account becomes stable, so no count above it becomes 0:

1. The account child fails and restarts five times. The five backoffs take between 1.55 and 3.1 seconds in total, plus the run time of each attempt.
2. At its sixth failure, the child is over its own limit. So `accounts` escalates with `TooManyRestarts`. Its severity is recoverable (section 6.3), so `work` restarts `accounts`. `accounts` is not stable, so `work` does not set its count to 0. The limit of `work` is shared, so it counts this restart together with the restarts of `event-poll` and `sweep`.
3. At the sixth escalation of `accounts`, `work` is over its limit and escalates. Such a cycle of `stack` takes between about 11 and 22 seconds, plus the run times. The root then restarts `stack`, with a new pool and a new client.
4. `stack` is not stable either. At its sixth failure, the root is over its limit and escalates. `start` returns `Err(Escalation)` with the path `engine/stack` and `TooManyRestarts` (section 5.7). The chain of `last` holds the escalation of `engine/stack/accounts` (a nested supervisor has the path of its parent, section 5.5), and below it the error of the account.

With the defaults, and an account child with one resource, the engine stops about 67 to 133 seconds after the first failure. The average is about 100 seconds, plus the run times. **[D]**

An account child that runs a nested supervisor adds one level. Then the engine takes about six times as long to stop: about 7 to 13 minutes after the first failure, and about 10 minutes on average, plus the run times. These numbers follow from the defaults.

This has three effects:

- The engine stops, and the host gets the error. A cause that stays never makes the engine rebuild `stack` with no end.
- Before it stops, the engine makes about five new `stack` nodes, each with a new client. Each new client loses the state of its limiter.
- One account with an error that stays stops the engine. This applies decision 1 of the walk-through: a supervisor that cannot revive a child that it needs fails.

Two things change this. Code that knows that an account is lost calls `discard` on its key (section 5.6). A template rule with `RestartAfter` for `TooManyRestarts` lets each account cool down alone. A child in a cool-down does not keep `accounts` unstable (section 6.2), and `accounts` does not fail, so nothing above it restarts. Violet decided that the cool-down is not the default (decision 1 of the walk-through). So this design does not select it, and the design of the engine selects one of the two. **[D]**

### 8.2 `Engine::new` and `Engine::start` **[D]**

```rust
impl Engine {
    pub fn new(
        config: Arc<dyn ConfigProvider>,
        observer: Arc<dyn Observer<Event>>,
        relay: Arc<dyn Relay>,
        stripe: Arc<dyn StripeApi>,
    ) -> Self;

    /// Runs the engine until `cancel` is cancelled, or until a failure escalates to the
    /// root. When it returns, the observer has each event. It consumes the engine.
    pub async fn start(self, cancel: CancellationToken) -> Result<(), Escalation> {
        let (events, drain) = Emitter::new(self.observer.clone());
        events.send_and_wait(Event::Started).await;

        let accounts = KeySet::new();
        let root = Supervisor::root("engine", SupervisorConfig::default(), events.map(Event::Supervisor))
            .child(relay_health(self.relay.clone(), events.map(Event::Relay)))
            .child(stack(Deps::new(&self, &events, &accounts).await));
        let result = root.run(cancel).await;   // stack has closed the pool and the client,
                                               // unless the root aborted it (section 9.3)

        let reason = match &result {
            Ok(()) => StopReason::Cancelled,
            Err(e) => StopReason::Failed { error: e.to_string() },
        };
        events.send_and_wait(Event::Stopped { reason }).await;   // observer design 7.1, step 3
        drop(events);              // the root and its specs were dropped in `run`
        drain.wait().await;        // no time limit: the observer decides how long it retries
        result
    }
}
```

The host does only this:

```rust
let engine = Engine::new(config, Arc::new(DbObserver { db }), relay, stripe);
let result = engine.start(cancel).await;   // on SIGTERM: cancel.cancel()
```

- `start` makes the emitter and the queue, so the host cannot hold a handle that keeps the queue open. **[D]**
- `start` drains the queue before it returns, with no time limit. The host's observer decides how long it retries a write, and what to do with an event that it cannot write. This is the rule of section 7.2 of the observer design. **[D]**
- `start` takes `self`, so one engine runs one time. To run again, the host makes a new engine from the same parts. **[D]**
- `start` makes no resource itself. Each error, also a configuration that is not valid, comes from a child of the tree, as an `Escalation`. So `start` returns `Result<(), Escalation>`. **[D]**
- `start` sees the cancel only while the root runs. After a cancel that comes before, the root starts its children, then stops them at once. `Started`, `Stopped` and the drain wait for the observer, also after a cancel. **[D]**
- A host that drops the future of `start` gets no `Stopped` and no drain. The tree is then aborted with no order (section 6.6). **[D]**
- `Event` gets the variant `Supervisor(SupervisorEvent)`. The supervisor events of the whole tree go through the same queue as the other events, so they are before `Stopped`.

The host is the parent of the root. It decides what to do with the error. For example, it stops the process with an error code, so that `systemd` or Kubernetes starts it again.

### 8.3 What changes now, and what changes later **[D]**

The implementation of this design changes the engine now, together with the new crate:

- `ductkit-engine` depends on `ductkit-supervisor`, and re-exports its public items.
- `Engine::new` takes `Arc<dyn Observer<Event>>`, and `start(self, cancel)` returns `Result<(), Escalation>`. `start` makes the queue, sends `Started`, runs a root with no children until the cancel, sends `Stopped`, and drains the queue.
- `Event` gets `Supervisor(SupervisorEvent)`.
- `RelayEvent` gets `AgentsLost` and `AgentsBack { agents: usize }`.
- The `clippy.toml` of section 9, with an `#[expect]` for each existing call, the `#[expect]` on the `Supervisor::root` of the engine, and the `#[allow]` of each test target.
- The rule of section 9.4 in `CLAUDE.md`, and the documents in the first table of section 13.
- New tests of the engine:
  - `start` sends `Started`, then `Stopped { reason: Cancelled }`, and returns `Ok(())` after a cancel.
  - When `start` returns, the observer has each event, with no step of the host.
  - With an observer that is slow to write `Stopped`, `start` returns only after the write.
  - A token that is already cancelled still gives `Started` and `Stopped`.

When the engine gets its first work, that change does the rest:

- `stack`, with the pool and the client.
- The `work` supervisor and the `KeySet` of the accounts.
- A test of a fatal failure: `start` sends `Stopped { reason: Failed }` and returns `Err(Escalation)`.
- A test with a fake child that holds a permit and a session. After a cancel, the events come in this order: the end of each child, each `SessionClosed`, `Stopped`.
- Tests for the rows of the table of section 8.4, with a fake relay and a scripted Stripe adapter.
- The documents in the second table of section 13.

The engine got `relay-health`, and then `stack` with an empty `work` supervisor, before its first work (section 12.1).

### 8.4 An example: toy work with the real emitter, pool and client **[D]**

This example uses the real APIs of `ductkit-observer`, `ductkit-relay-pool` and `ductkit-stripe-client`. It has toy work in the place of the work of the engine. Two workers each take a session, run `SELECT 1`, list one customer, and fail at random 10% of the time.

The example assumes things that the engine does not have yet. The engine design decides them:

- `Config` has the fields `stripe` (a `ClientConfig`) and `postgres`. (Done: section 12.1.)
- `Deps::new` reads `ConfigProvider::subscribe` (async) and gives a `Deps`. (The engine builds `Deps` in `start`.)
- `Deps::postgres` is a `watch::Receiver<tokio_postgres::Config>` (now a `SessionConfig`, see section 12.1). To make it from the `Config` channel, the engine needs a forward of the values. Section 9.2 does not allow a forward task. So the engine design must choose: `PoolConfig` takes a selector, as `StripeClient::follow` does, or the forward runs as a child of `work`. (Violet chose the selector: `PoolConfig::follow`, section 12.1. `Deps` holds the `Config` channel, not a `postgres` channel.)

```
Engine::start                          the queue, Started and Stopped, the drain
└── Supervisor::root "engine"          restart limit 5 with no stable run
    ├── relay-health                   section 7.1
    └── stack                          owns RelayPool + StripeClient
        └── Supervisor::nested "work"   ShutdownOrder::Parallel
            ├── worker-a               toy work
            └── worker-b               toy work
```

What happens in each case:

| Case | Error | Severity | Error of a resource | `work` | The root |
|---|---|---|---|---|---|
| The toy work fails. | `WorkError::Toy` | Recoverable | No | Restarts that worker only. | — |
| The children of `work` fail 6 times together, with no stable run. | `TooManyRestarts` | Recoverable (section 6.3) | — | Escalates. | Restarts `stack`. |
| The list of agents becomes empty. | — | — | — | `get` finds no agent, and the workers try again in their next round. | — |
| An agent comes back. | — | — | — | The work continues. | — |
| `get` fails for another reason, after the retries of the pool. | `WorkError::Pool` | Recoverable | Yes | Escalates. | Restarts `stack`: a new pool and a new client. |
| A request gets no response, after the retries of the client. | `WorkError::Stripe` (`Transport`, `TimedOut`) | Recoverable | Yes | Escalates. | Restarts `stack`. |
| A retry budget is exhausted, and its last error is `Transport` or `TimedOut`. | `WorkError::Stripe(RetryBudgetExhausted)` | Recoverable | Yes | Escalates. | Restarts `stack`. |
| A retry budget is exhausted, and its last error is another one, for example a 429. | `WorkError::Stripe(RetryBudgetExhausted)` | Recoverable | No | Restarts the worker. | — |
| Postgres refuses the login (SQLSTATE class 28), or the database does not exist (3D000). | `WorkError::Pool` | Fatal | Yes (no effect: the error is fatal) | Escalates. | Escalates: the engine stops. |
| Stripe refuses the API key. | `WorkError::Stripe(Unauthorized)` | Fatal | — | Escalates. | Escalates: the engine stops. |
| The Stripe configuration is not valid at the start of `stack`. | `StackError::Config` | Recoverable | — | — | Restarts `stack` with the current configuration. If it stays not valid, the restart limit stops the engine (the row "`stack` fails 6 times"). |
| A change of the Stripe configuration is not valid: the client fails (Stripe client design, section 9.3). | `StackError::Config` | Recoverable | — | A request of a worker returns `ClientError::ConfigInvalid`: the worker restarts (not an error of a resource). `stack` sees `StripeClient::failed` and stops `work` first. | `stack` closes the pool and the client, and fails. Restarts `stack` with the current configuration. |
| `stack` fails 6 times with no stable run. | `TooManyRestarts` | — | — | — | Escalates: the engine stops. |

In the two rows about agents, `relay-health` sends `AgentsLost` or `AgentsBack`.

So the tree first rebuilds a resource that fails. If the resource fails too often, or with a fatal error, the engine stops, and the host decides. A missing agent never stops the engine.

**The host**

```rust
let engine = Engine::new(config, Arc::new(DbObserver { db }), relay, stripe);
let result = engine.start(cancel).await;   // on SIGTERM: cancel.cancel()
if let Err(error) = result {
    tracing::error!(%error, "the engine stopped");
    std::process::exit(1);                 // systemd or Kubernetes starts it again
}
```

`Engine::start` is the code of section 8.2. When it returns, the observer has each event.

**The child `stack`: it owns the resources**

```rust
#[derive(Clone)]
struct Deps {
    relay: Arc<dyn Relay>,
    stripe: Arc<dyn StripeApi>,
    config: watch::Receiver<Config>,
    events: Emitter<Event>,
    accounts: KeySet<AccountId>,   // for the accounts of section 8.1; the toy work does not use it
}

fn stack(deps: Deps) -> ChildSpec {
    ChildSpec::new("stack", Lifetime::UntilCancelled, move |ctx| {
        let deps = deps.clone();                       // the supervisor calls this at each start
        async move {
            // New resources at each start.
            let pool = deps.relay.clone().make_pool(PoolConfig::follow(
                deps.config.clone(),
                |c: &Config| &c.postgres,
                deps.events.map(Event::Relay),
            ));
            let client = match StripeClient::follow(
                deps.stripe.clone(),
                deps.config.clone(),
                |c: &Config| c.stripe.clone(),
                deps.events.map(Event::StripeClient),
            ) {
                Ok(client) => client,
                Err(e) => {
                    pool.close_and_wait().await;       // close what exists
                    return Err(StackError::Config(e));
                }
            };

            let config = SupervisorConfig { shutdown_order: Some(ShutdownOrder::Parallel), ..Default::default() };
            let work = Supervisor::nested(&ctx, config, deps.events.map(Event::Supervisor))
                .child(toy_worker("worker-a", &pool, &client))
                .child(toy_worker("worker-b", &pool, &client));

            // 1. The work stops: after a cancel, an escalation, or a failure of the client.
            let stop = ctx.token().child_token();
            let run = work.run(stop.clone());
            tokio::pin!(run);
            let (result, invalid) = tokio::select! {
                biased;
                error = client.failed() => { stop.cancel(); ((&mut run).await, Some(error)) }
                // A worker that escalates the failure can end `work` first: check the client
                // again, so that the error of the configuration is the cause.
                result = &mut run => (result, now_or_never(client.failed())),
            };
            tokio::join!(pool.close_and_wait(), client.close_and_wait());   // 2. then the resources
            match invalid {                     // the same order for each cause
                Some(e) => Err(StackError::Config(e)),
                None => result.map_err(StackError::Work),
            }
        }
    })
    // Longer than the 10 s limit of the workers (in parallel), plus the close of the
    // resources (each session closes in 1 s or less).
    .shutdown_timeout(Duration::from_secs(30))
}

#[derive(Debug, thiserror::Error)]
enum StackError {
    #[error("the Stripe configuration is not valid: {0}")]
    Config(ConfigError),
    // Not `transparent`: the supervisor finds the `Escalation` in the source chain, and uses
    // its text in the events (section 5.7).
    #[error("the work escalated")]
    Work(#[source] Escalation),
}

impl Classify for StackError {
    fn severity(&self) -> Severity {
        match self {
            // The host can correct the configuration before the restart. The restart limit
            // of the root stops the engine if it stays not valid. (It was Fatal before the
            // change of 2026-12-16.)
            StackError::Config(_) => Severity::Recoverable,
            StackError::Work(e) => e.severity(),        // the table of section 6.3
        }
    }
}
```

**The toy worker**

```rust
fn toy_worker(name: &str, pool: &RelayPool, client: &StripeClient) -> ChildSpec {
    let (pool, client) = (pool.clone(), client.clone());
    ChildSpec::new(name, Lifetime::UntilCancelled, move |ctx| {
        toy_work(ctx, pool.clone(), client.clone())
    })
    .stability(Stability::OnProgress)                 // stable after one complete round (section 6.2)
    .on_failure(|failure| match failure {
        // An error of a resource: let `stack` make a new pool and a new client.
        ChildFailure::Error { error, .. }
            if error.downcast_ref::<WorkError>().is_some_and(WorkError::is_resource) => Action::Escalate,
        other => other.default_action(),               // section 5.4
    })
}

async fn toy_work(ctx: ChildContext, pool: RelayPool, client: StripeClient) -> Result<(), WorkError> {
    let stripe = client.scope(Scope::new(Work::Backfill(Resource::Customer)));
    loop {
        tokio::select! {
            biased;
            _ = ctx.cancelled() => return Ok(()),      // the drop of the round drops the session
            round = one_round(&pool, &stripe) => match round {
                // A round has no point of failure that a later round skips. So a
                // failure that stays fails the first round of each start, and that
                // start calls no `progress` (section 6.2).
                Ok(()) => ctx.progress(),
                // relay-health reports a missing agent (section 7.1).
                Err(WorkError::Pool(PoolError::Connect(ConnectError::NoAgents))) => {}
                Err(e) => return Err(e),
            },
        }
        tokio::select! {
            biased;
            _ = ctx.cancelled() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

async fn one_round(pool: &RelayPool, stripe: &ScopedClient) -> Result<(), WorkError> {
    let session = pool.get().await?;                                     // PoolError
    session.query_one("SELECT 1", &[]).await.map_err(WorkError::Query)?;
    stripe.list(Resource::Customer, &ListParams::new().limit(1)).await?;  // ClientError
    if rand::random_bool(0.1) {
        return Err(WorkError::Toy("the toy work failed"));
    }
    Ok(())                                                               // the session goes back
}
```

**The error type of the work**

```rust
#[derive(Debug, thiserror::Error)]
enum WorkError {
    #[error("{0}")]
    Toy(&'static str),
    #[error("the query failed: {0}")]
    Query(tokio_postgres::Error),
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Stripe(#[from] ClientError),
}

impl WorkError {
    /// True if the error comes from a resource, so that a new pool or client can fix it.
    fn is_resource(&self) -> bool {
        match self {
            WorkError::Pool(PoolError::Connect(ConnectError::NoAgents)) => false,  // section 7.1
            WorkError::Pool(_) => true,
            WorkError::Stripe(e) => is_transport(e),
            _ => false,
        }
    }
}

/// A transport error, or an exhausted budget whose last error is one (decision of Violet).
fn is_transport(error: &ClientError) -> bool {
    match error {
        ClientError::Transport { .. } | ClientError::TimedOut { .. } => true,
        ClientError::RetryBudgetExhausted { last, .. } => is_transport(last),
        _ => false,
    }
}

impl Classify for WorkError {
    fn severity(&self) -> Severity {
        use Severity::*;
        match self {
            WorkError::Toy(_) | WorkError::Query(_) => Recoverable,
            // A refused login (class 28) or no database (3D000): a restart gives the same answer.
            WorkError::Pool(PoolError::Connect(ConnectError::Postgres(e)))
                if e.code().is_some_and(|c| c.code().starts_with("28") || *c == SqlState::INVALID_CATALOG_NAME) => Fatal,
            WorkError::Pool(_) => Recoverable,
            WorkError::Stripe(ClientError::Unauthorized(_)) => Fatal,
            WorkError::Stripe(_) => Recoverable,
        }
    }
}
```

`PoolError` and `ClientError` belong to other crates, so the `match` puts their variants in groups. The rule "no `_` arm" of section 5.1 is for the variants of the error type of the child itself.

An exhausted retry budget is an error of a resource only when its last error is `Transport` or `TimedOut`. Each retry uses the budget: after a 429, a 5xx or an error of the transport (Stripe client design). After 429 answers, a new client starts with full buckets and loses the state of its limiter, so it sends more requests, not fewer. So for a 429, the rule restarts only the worker, and keeps the client. For a problem of the transport, the rule rebuilds the client at once, as for a bare `Transport` error. **[D]**

The rows `Transport` and `TimedOut` restart `stack`, but the new client uses the same adapter. The restart helps when the cause is in the state of the client. A long outage of Stripe stops the engine, because no start of `stack` is stable during the outage. When the requests fail fast, for example with "connection refused", the engine stops after some seconds. When the requests time out, one failure takes as long as the retries of the scope. The toy worker uses the backfill scope: 8 attempts of 60 seconds in `config.example.toml`. So one failure of `stack` takes more than 8 minutes, and the engine stops after six failures, about 48 minutes or more. The workers use `Stability::OnProgress`, so the long runs of `stack` do not make it stable.

**The routine shutdown**

1. The host cancels the token. The root cancels `stack`.
2. `stack` cancels `work`. `work` uses `ShutdownOrder::Parallel`, so it cancels the two workers at the same time. Each worker drops its round, so its `PooledSession` goes back to the pool, and its permit is dropped.
3. `work.run` returns. `stack` closes the pool and the client at the same time. The observer gets each `SessionClosed`.
4. `stack` returns `Ok`. The root then cancels `relay-health` (the reverse of the start order), and returns `Ok`.
5. The engine sends `Stopped` with `send_and_wait`, drops its last handle of the queue, and waits for the drain.
6. `start` returns `Ok(())`. The observer has each event.

A fatal error takes the same path. Only the reason of `Stopped` and the result of `start` are different. `stack` closes its resources in both cases, because the close comes after `work.run`, whatever it returns. A failure of the Stripe client (a change of the configuration that is not valid) takes the same path too: `stack` cancels `work` through a child token, waits for it, closes the resources, and returns `StackError::Config`. The root then restarts `stack`.

## 9. Enforcement

### 9.1 What the compiler checks **[D]**

| Rule | Mechanism |
|---|---|
| Each child error has a severity. | The bound `E: Classify` of `ChildSpec::new` and `ChildTemplate::new`. A `compile_fail` doc test shows it. |
| A child gets its cancel and its path only from a supervisor. | `ChildContext` has no public constructor. A `compile_fail` doc test shows it. |
| A nested supervisor has a parent. | `Supervisor::nested` and `DynamicSupervisor::nested` need a `&ChildContext`. |
| A supervisor is not forgotten. | `#[must_use]` on `Supervisor` and `DynamicSupervisor`. `run` is `async`, so its future is `must_use` too. |
| One supervisor runs one time. | `run` takes `self`. |
| A build cannot use `panic = "abort"`. | `compile_error!` (section 6.7). |

### 9.2 What `clippy` checks **[D]**

A new file `clippy.toml` at the root of the workspace refuses each function that starts a task or a thread. `clippy` reads this file for each crate of the workspace, because it looks for it in the folders above the crate.

```toml
disallowed-methods = [
  { path = "tokio::task::spawn", reason = "start a task as a child of a Supervisor (docs/2026-12-14-supervisor-design.md)" },
  { path = "tokio::task::spawn_blocking", reason = "same" },
  { path = "tokio::task::spawn_local", reason = "same" },
  { path = "tokio::runtime::Handle::spawn", reason = "same" },
  { path = "tokio::runtime::Handle::spawn_blocking", reason = "same" },
  { path = "tokio::runtime::Runtime::spawn", reason = "same" },
  { path = "tokio::runtime::Runtime::spawn_blocking", reason = "same" },
  { path = "tokio::task::JoinSet::spawn", reason = "same" },
  { path = "tokio::task::JoinSet::spawn_on", reason = "same" },
  { path = "tokio::task::JoinSet::spawn_blocking", reason = "same" },
  { path = "tokio::task::JoinSet::spawn_blocking_on", reason = "same" },
  { path = "tokio::task::JoinSet::spawn_local", reason = "same" },
  { path = "tokio::task::JoinSet::spawn_local_on", reason = "same" },
  { path = "tokio::task::LocalSet::spawn_local", reason = "same" },
  { path = "tokio_util::task::TaskTracker::spawn", reason = "same" },
  { path = "tokio_util::task::TaskTracker::spawn_on", reason = "same" },
  { path = "tokio_util::task::TaskTracker::spawn_local", reason = "same" },
  { path = "tokio_util::task::TaskTracker::spawn_blocking", reason = "same" },
  { path = "tokio_util::task::TaskTracker::spawn_blocking_on", reason = "same" },
  { path = "tokio_util::task::LocalPoolHandle::spawn_pinned", reason = "same" },
  { path = "std::thread::spawn", reason = "same" },
  { path = "std::thread::Builder::spawn", reason = "same" },
  { path = "ductkit_supervisor::Supervisor::root", reason = "only the engine makes the root of the tree" },
]
```

- `tokio::spawn` is a re-export of `tokio::task::spawn`, so the first line also refuses it.
- `tokio::task::Builder` exists only with `--cfg tokio_unstable`. The workspace does not use that flag, so the list does not hold it.
- Some paths resolve only in a crate with the right dependencies and features. For example, `tokio_util::task` needs the feature `rt` of `tokio-util`. The implementation checks each path in `ductkit-supervisor`, which has all of them, with a call that `clippy` must refuse. It also checks how `clippy` treats a path that does not resolve in another crate. If `clippy` warns about such a path, the entry gets the option `allow-invalid`. Some versions of `clippy` do not have this option.
- `std::thread::scope` stays allowed, because its threads cannot outlive their scope.
- `join!`, `select!` and `FuturesUnordered` inside a child stay allowed. They run inside the future of the child, so the child owns them, and its abort stops them.

The project already runs `cargo clippy --workspace --all-targets -- -D warnings`. So a new call fails the check.

Each place that can start a task has `#[expect(clippy::disallowed_methods, reason = "...")]`. The attribute goes on the statement that holds the call. If the statement cannot hold it, it goes on the smallest item that holds the call. `expect`, not `allow`: when the call goes away, `clippy` reports the `expect` that has no effect. The places are:

| Place | Reason |
|---|---|
| `ductkit-supervisor`, the spawn of a child | The supervisor. |
| `ductkit-observer`, the queue task | The `Drain` owns it. `Engine::start` awaits `Drain::wait` (section 8.2). |
| `ductkit-ratelimit`, the driver task and the task of `follow` | A resource. `Limiter::close_and_wait`. |
| `ductkit-stripe-client`, the task of `follow` | A resource. `StripeClient::close_and_wait`. |
| `ductkit-relay-pool`, the tasks of the pool | A resource. `RelayPool::close_and_wait`. |
| `ductkit-relay-client`, `RelayClient::new` and `LocalRelay` | Not in the tree yet (section 2). The reason says so. |
| `ductkit-relay-transport`, `ductkit-relay`, `ductkit-agent`, `ductkit-stripe-mock` | Not in the tree yet. Separate processes, or a test fixture. The reason says so. |
| The engine, the call of `Supervisor::root` | The root of the tree. |

The tests start tasks of their own. The root file of each test, example and bench target starts with `#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]`. Examples are `tests/pool.rs` and `tests/acceptance/main.rs`. The modules of a target, such as `tests/common/mod.rs`, get the attribute from the root file. In a `#[cfg(test)]` module of a library, the attribute is the first line inside the body of the module. Here `allow`, not `expect`, because some test files start no task. **[D]**

The rule applies to each crate of the workspace, not only to the crates of the engine process. One file for the workspace is simpler than one file for each crate. Also, each existing call becomes visible with its reason. **[D]**

### 9.3 What nothing checks

- That a node closes each resource after `run` (section 7). The tests of `stack` (`crates/engine/src/stack_tests.rs`) check the order of the events.
- That a node closes its resources when its parent aborts it. After an abort, nothing awaits the `close_and_wait` of the node. The tasks of a resource are not in the tracker of the tree. So a `SessionClosed`, or an event of the client or the limiter, can come after `Stopped`. The time limit of a node that owns resources must cover its children and the close of its resources (section 8.4).
- That a child ends soon after its cancel. The time limit and the abort of section 6.4 limit the damage. The event `ChildAborted` shows it.
- That a child returns `Ok` after its cancel, and not an error. A child that returns an error after the cancel gets `ChildFailed` with `action: None`, and no restart (section 6.1).
- An `#[expect]` on an item also allows a new call in the same item. The rule to put it on the statement makes this rare. A reviewer checks each new `#[expect]`.
- A call that starts a task through a macro or a crate outside the workspace.

### 9.4 Documentation

`CLAUDE.md` gets a rule in its section "Conventions": "Start each task as a child of a `Supervisor` or a `DynamicSupervisor`, or behind the `close_and_wait` of a resource. For each other call that starts a task, put `#[expect(clippy::disallowed_methods, reason = ...)]` on its statement." **[D]**

## 10. Events **[D]**

```rust
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SupervisorEvent {
    ChildStarted { path: ChildPath, attempt: u32 },
    ChildDone { path: ChildPath },
    ChildStopped { path: ChildPath },
    ChildAborted { path: ChildPath, after: Duration },
    /// `action` is the action of the rule, or `None` for a failure after the cancel of
    /// the child. If the restart limit changes a `Restart`, a second `ChildFailed` with
    /// `TooManyRestarts` follows (section 6.2).
    ChildFailed { path: ChildPath, failure: FailureSummary, action: Option<Action> },
    /// `delay` is the time that the supervisor waits: the backoff after the random wait, or the delay of `RestartAfter`, at least `backoff.initial`.
    ChildRestarting { path: ChildPath, attempt: u32, delay: Duration },
    /// The current start of the child became stable, and its restart count became 0
    /// (section 6.2). One time for each start, at most.
    ChildStable { path: ChildPath },
    /// A dynamic supervisor did not start a child for a key (section 5.6).
    KeyRejected { supervisor: ChildPath, name: String },
    /// `supervisor` is the supervisor that escalates. `path` and `failure` are those of
    /// the `Escalation` (section 5.7).
    Escalated { supervisor: ChildPath, path: ChildPath, failure: FailureSummary },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureSummary {
    pub kind: FailureKind,
    /// `Some` for `FailureKind::Error` only.
    pub severity: Option<Severity>,
    /// The `Display` of the failure. For an error with an `Escalation` in its `source()`
    /// chain, the `Display` of the `Escalation` (section 5.7).
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind { Error, Panicked, ExitedEarly, TooManyRestarts }
```

Each start of a child has exactly one end event: `ChildDone`, `ChildStopped`, `ChildAborted` or `ChildFailed`. A restart then has its own `ChildStarted`. There are three exceptions:

- `ChildFailed` for `TooManyRestarts` is a second event for the same end, and comes right after the first `ChildFailed`.
- A child that waits for a restart has ended already. When the supervisor drops the restart (a removed key, or the shutdown), it sends `ChildStopped`. So this end has `ChildFailed` and then `ChildStopped`.
- The children of an aborted nested supervisor get no end event, because nothing watches them after the abort (section 6.5).

`Escalated` is the last event of a supervisor that escalates. Each level of the tree sends its own `Escalated`, with its own `supervisor`.

The events hold a `FailureSummary`, not a `ChildFailure`. `ChildFailure` holds a `dyn Error`, which is not `PartialEq`. The `Event` of the engine is `PartialEq` today, and its tests compare events. With `FailureSummary`, `SupervisorEvent` is `PartialEq`, and `Event` stays `PartialEq`.

The supervisor sends each event with `send`, not with `send_and_wait`. **[D]** The reasons:

- The loop must not wait for the observer. If it waits, a slow observer (for example, a database that is not available at shutdown) delays the cancels, the time limits and the aborts. Then the time limit of section 6.4 is not a real limit.
- If the loop waits for the observer, and the host's `observe` waits for something that waits for the loop, the two never complete.
- These events are for logs. They are not billing events.
- The order stays correct. All events go through one queue. The engine sends `Stopped` with `send_and_wait` after the root returns. So when `start` returns, the observer has each supervisor event.

This is different from the rule of the Stripe client (observer design, section 6.2), which uses `send_and_wait` in async code.

## 11. Tests

All tests use `ductkit_observer::testing::Recorder`, with `flush` before each read of the events. All tests use the paused Tokio time, except the abort tests of section 12.1, which use a multi-thread runtime and real time. **[D]**

**Start and cancel**

1. `run` starts each child in the order of `child`, and sends `ChildStarted` with `attempt` 0 for each.
2. A cancel with `ShutdownOrder::Reverse` stops the children from the last to the first. Each child sees its cancel only after the next child has ended. `run` returns `Ok(())` after the last one. Each child gets `ChildStopped`.
3. In `Reverse` order, a child that restarted counts as started at its restart. It stops before a child that started after its first start but before its restart.
4. A cancel with `ShutdownOrder::Parallel` cancels all children at the same time. With children that take 1, 2 and 3 seconds to stop, `run` returns after 3 seconds, not 6.
5. A cancel with `ShutdownOrder::Stages` stops the children of stage 0 at the same time, then the children of stage 1. A child of stage 1 sees its cancel only after each child of stage 0 has ended.
6. The supervisor aborts a child that does not end in its `shutdown_timeout`, in each of the three orders. It sends `ChildAborted` one time, and the `Drop` of a value in the future of the child runs.
7. After an abort, `run` does not return before the task has ended. The test uses a child whose `Drop` waits on a signal, and checks that `run` waits for it.
8. `run` with no children returns only after the cancel. The test advances the paused time by one hour, and counts the polls of the loop. The count stays small.
9. With `shutdown_order: None`, a `Supervisor` stops in `Reverse` order and a `DynamicSupervisor` in `Parallel` order. The default `shutdown_timeout` is 10 seconds. The backoff stops at 5 seconds with a larger restart limit.
10. An observer that blocks in `observe` does not delay the loop: the cancels, the time limits and the aborts come on time.
11. When a child cancels the token of `ChildContext::token`, only the holders of that token see the cancel. The child itself continues until its own cancel.
12. When the root's `run` returns, no task of the tree runs. The test holds an `Arc` in each child and each grandchild, and checks the strong count.
13. With `exit_when_done`, `run` returns `Ok(())` when each child is done. Without it, `run` still waits for the cancel.

**Failures**

14. A recoverable error restarts the child after the backoff. The second start has `attempt` 1. The events are `ChildFailed` with `Some(Restart)`, `ChildRestarting`, `ChildStarted`.
15. The backoff doubles for each restart of the same child since its last stable start, and stays between half of the value and the value.
16. The limit of the supervisor counts the restarts of two children together. The sixth restart of the two children with no stable start exceeds the limit. Failures that are 10 minutes apart, with no stable start, still exceed the limit at the sixth one.
17. With `Stability::AfterRun`, a child that runs for `stable_after` with no failure sends `ChildStable`, and its count becomes 0. Five more restarts are then allowed. `ChildStable` comes at most one time for each start.
18. With `Stability::OnProgress`, a child that runs for longer than `stable_after` with no call of `progress` is not stable. The first call of `progress` makes it stable. Later calls send no event. With `Stability::AfterRun`, a call of `progress` before `stable_after` also makes the start stable.
19. A nested supervisor is stable only when each child that runs is stable and no restart waits. With one child that always fails and one stable child, the parent never sets the count of the nested supervisor to 0, and escalates at the sixth failure. A done child and a rejected key do not keep it unstable. A nested supervisor with no children is stable at once. The parent gets `ChildStable` at once for an empty `Supervisor`, for an empty `DynamicSupervisor`, and for a `DynamicSupervisor` with only rejected keys.
20. A nested supervisor that escalates sends no `ChildStable`, also when its last child ends during its shutdown. Its parent escalates at the sixth failure.
21. A child in a cool-down does not keep its supervisor unstable. A new key does not keep a dynamic supervisor unstable after the first `progress` of its child.
22. A nested supervisor that was stable, and becomes unstable, does not change the count in its parent.
23. In a shared limit, a stable start of one child sets only the count of that child to 0. The count of the other child stays.
24. `ChildTemplate::stability` applies to each child of a dynamic supervisor. A key that leaves the set and comes back starts with a count of 0.
25. A start does not become stable after its cancel: a child that stops for longer than `stable_after` sends no `ChildStable`.
26. A child that calls `progress` and then fails, again and again, does not exceed its limit, and its backoff grows to `backoff.max`.
27. A child that calls `progress` and then fails at once is stable: the supervisor sends `ChildStable` before `ChildFailed`, in each run of the test, and exactly one `ChildStable`.
28. When the `stable_after` deadline and the end of the same start are both ready, the start is not stable, and the count grows.
29. A child under `OnProgress` that is caught up at once, with no new data, calls `progress`, and its supervisor becomes stable.
30. A child that calls `progress` after its cancel sends no `ChildStable`.
31. A dynamic supervisor with one stable child and one failing child is not stable. When code discards the key of the failing child, the dynamic supervisor becomes stable, and its parent sets its count to 0. The same occurs when the failing child is done, or enters a cool-down.
32. In a shared limit, the restarts of a child in a cool-down do not make another child exceed the limit.
33. A tree of three levels, with a child at the bottom that always fails at once: the root returns `Err` after (5 + 1)^3 failures at the bottom. The `Escalation` is a `TooManyRestarts` with the path of the nested supervisor of the first level (section 5.7). Its text holds the path of the child at the bottom.
34. `progress` on the context of a child that runs a nested supervisor, and the `Stability` of its spec, have no effect.
35. A child with its own limit counts only in its own limit. Its restarts do not use the limit of the supervisor.
36. A restart that exceeds a limit sends a second `ChildFailed` with `TooManyRestarts`. With the default rule, `run` returns `Err` with that failure. With a rule that gives `RestartAfter(d)`, the child starts again after `d`, the limit does not count that restart, and the count of the child becomes 0. A child in a cool-down does not keep its supervisor unstable. With a rule that gives `Restart`, the supervisor escalates and logs a warning. `RestartAfter(Duration::ZERO)` waits at least `backoff.initial`.
37. A fatal error escalates. The other children stop in the shutdown order, then `run` returns `Err` with the path of the child. The recorder has `Escalated` after the end of each other child.
38. A panic in the future escalates by default. `run` returns `Err` with `ChildFailure::Panicked` and the message.
39. A panic in the function of the spec, before it returns its future, is a panic of the child, not of `run`.
40. When a child with `Lifetime::UntilCancelled` returns `Ok` before the cancel, the supervisor restarts it, with `ChildFailure::ExitedEarly`.
41. A child with `Lifetime::UntilDone` that returns `Ok` sends `ChildDone`, is not started again, and the other children continue.
42. A rule of `on_failure` can turn a fatal error into `RestartAfter`, and a recoverable error into `Escalate`. The rule can read the type of the error with `downcast_ref`. No failure gives `RestartAfter` with the default rule.
43. A failure during the shutdown does not change the result, sends `ChildFailed` with `action: None`, and does not restart the child. A child that returns `Err` after its cancel is such a failure.
44. A cancel during the backoff of a restart does not start the child. The supervisor sends `ChildStopped` for it.
45. When a cancel and a failure are both ready in the same poll, the result is `Ok(())`. A cancel during the shutdown of an escalation keeps the `Err`.
46. `ChildSpec::new` and `Supervisor::root` panic on an empty name and on a name with `/`. `child` panics on a name that a child of the supervisor already has.

**Nesting**

47. A fatal error in a child of a nested supervisor climbs to the root. Each level stops its children. The root's `Escalation` has the path and the failure of the child at the bottom. Its text holds the path one time. Each level sends its own `Escalated`, with its own `supervisor` and the same `path`.
48. The severity table of section 6.3, with one test for each row, with the default rule of the parent.
49. `TooManyRestarts` in a nested supervisor restarts the nested supervisor in its parent, with new children (`attempt` 0 inside it).
50. A cancel of the root stops the nested supervisor as one child, in the order of the root. The nested supervisor stops its own children in its own order.
51. The parent aborts a nested supervisor whose children do not stop in time. The root's `run` returns only after each grandchild has ended (section 6.5).
52. A dropped `run` future aborts each child, and logs an error.
53. `Escalation::source` gives the error of the child at the bottom. A `TooManyRestarts` of a nested supervisor gives an `Escalation` with the path of the nested supervisor, and `last` holds the inner `Escalation`.
54. A child that wraps the `Escalation` of its nested supervisor in its own error with `#[source]` escalates with the `Escalation` of the child at the bottom, not with a new one. The test also puts the `Escalation` two `source()` levels down. With `#[error(transparent)]`, the supervisor does not find it, and the `Escalation` has the path of the wrapping child. A wrapper that gives `Fatal` for a recoverable failure at the bottom makes its direct parent escalate. The grandparent then restarts, because it uses the severity at the bottom. The `ChildFailed` of the wrapping child has the `Display` of the `Escalation` as its message, not the message of the wrapper.
55. A rule that gives `Escalate` for one error type and `default_action()` for the other failures gives the actions of the table of section 5.4 for the other failures.
56. A nested supervisor that its parent aborts: its children get no end event. The root still waits for them (test 51), and logs while it waits.

**Dynamic supervisor**

57. The supervisor starts one child for each key of the set, with the `Display` of the key as its name.
58. A new key in the set starts a child. A removed key stops its child, with `ChildStopped`, and does not restart it.
59. A removed key whose child waits for a restart: the supervisor drops the restart, and sends `ChildStopped`.
60. The test removes a key and adds it again while its old child stops. The new child starts only after the old child has ended.
61. A key whose child is done, and that stays in the set, does not start again. When the key leaves the set and comes back, a new child starts.
62. A key with an empty name, a name with `/`, or the same name as another key gives `KeyRejected`, and no child and no panic. A running child keeps its name. A later change of the set sends no second `KeyRejected` for the same key. When the other key leaves the set, the rejected key starts.
63. Each child has its own restart limit by default. Six children that each fail one time, with no stable start, do not exceed a limit.
64. When one child exceeds its own limit, the dynamic supervisor escalates by default. It stops its other children first, and the `Escalation` has the path of that child. The test runs with 1 child and with 10 children, and the behaviour is the same.
65. A removed key whose child does not stop gets `ChildAborted`. A removed key whose child returns `Err` after its cancel gets `ChildFailed` with `action: None`.
66. A change of the set during the shutdown starts no child.
67. `DynamicSupervisor::nested` panics when `exit_when_done` is true.
68. When the dynamic supervisor restarts in its parent, the new one starts a child for each key of the set again.
69. The test drops each clone of the `KeySet`. The children continue until the cancel, and the loop does not spin.
70. `KeySet::insert` returns false for a key that the set has, and `discard` returns false for a key that it does not have. `replace` starts and stops the children of the difference.
71. A key that code inserts while no dynamic supervisor subscribes is in the set when the next dynamic supervisor starts.
72. A `discard` and an `insert` of the same key with no read between them stop the old child and start a new one.
73. A child that calls `discard` on its own key, then waits for its cancel, gets `ChildStopped`, and does not restart.
74. No rule can stop a child while its key stays in the set: with each action, the key has a child that runs or waits for a restart, or the supervisor has escalated.
75. The rule of the template gets the key of the child.

**Enforcement**

76. A `compile_fail` doc test for a child error type with no `Classify`, and one for a `ChildContext` made outside the crate.
77. This is not a test. The reviewer of the implementation adds a call of `tokio::spawn` and of `Supervisor::root` to a crate of the workspace. Then the reviewer runs `cargo clippy --workspace --all-targets -- -D warnings`, sees the errors, and removes the calls. **[D]**

## 12. Decisions

Violet decided each row marked **[D]** on 2026-12-14. On the same day, she approved three details of the stable-run limit. These are the rule for a nested supervisor, the meaning of progress, and the defaults. The effect of the rule is that one account with a failure that stays stops the engine. Later that day, she approved the rules for cursors and for an account child with more than one resource. Some rows are calls made while writing draft 3, to put her decisions into words. She approved them on 2026-12-14 too.

| Decision | Mark |
|---|---|
| A supervision tree, as in Erlang; the parent sees if an error is recoverable; a fatal error fails the parent, and so on up. | [D] |
| The parent chooses and controls the order of the shutdown of its children. | [D] |
| The structure is enforced. | [D] |
| A crate of its own, `ductkit-supervisor`, which depends only on `ductkit-observer` in the workspace, and on `tokio`, `tokio-util`, `rand` and `tracing`. Its tests also use `thiserror`. | [D] |
| A dynamic supervisor for identical copies of a child, which code adds and removes. | [D] |
| A child is a function, called for each start, inside the new task; a clean state at each start. | [D] |
| `Classify` and `Severity { Recoverable, Fatal }`; `Severity` is exhaustive; the bound `E: Classify`; `Classify` for `Infallible`. | [D] |
| A supervisor never stops a child that it needs on its own: no `Discard` action, in `Supervisor` and in `DynamicSupervisor`. | [D] |
| The actions are `Restart`, `RestartAfter(Duration)` (a cool-down) and `Escalate`; the default rule of section 5.4, which never gives `RestartAfter`; a spec or a template can replace it. | [D] |
| `ChildFailure::default_action` is public. | [D] |
| A panic escalates by default, also for a child of the accounts. | [D] |
| `Lifetime::UntilCancelled` and `Lifetime::UntilDone`; an early `Ok` of `UntilCancelled` is a failure. | [D] |
| One strategy (`one_for_one`); nested supervisors for a group; `exit_when_done` for a group of work that ends. | [D] |
| A restart limit counts the restarts since the last stable run, not the restarts in a time window; a start is stable after a run with no failure, or when the child reports progress (`ChildContext::progress`). This replaces the 60-second window of the Erlang-style defaults. | [D] |
| The defaults: 5 restarts with no stable run (the number of decision 6, with a new meaning); `stable_after` 10 minutes; `Stability::AfterRun`. | [D] |
| A backoff with jitter from 100 ms, doubled, at most 5 seconds. | [D] |
| `progress` makes a start stable in both modes; `OnProgress` turns the timer off; `progress` is for progress that lasts (a saved cursor that moves, or a request from the saved cursor with no data after it; only after all the work for that request); the backoff count is set to 0 only by a run of `stable_after` with no failure. | [D] |
| A child in a cool-down does not keep its supervisor unstable, and counts its restarts outside a shared limit; a supervisor checks its own stability after each change of state. | [D] |
| A nested supervisor is stable when each child that runs is stable, no restart waits, and it does not stop or handle a failure; children that are done, rejected keys and children in a cool-down do not count; it takes the stability of its context; a stable start sets the count of the child to 0 and sends `ChildStable`; a start is never stable after its cancel. | [D] |
| In the engine, `event-poll`, `sweep` and the account template use `Stability::OnProgress`, and call `progress` when the saved cursor moves past the start point, or when a request from the saved cursor gives no data after it; in a child of `work` with more than one resource, each resource child does this. | [D] |
| A `Supervisor` has one limit for its children, and an optional limit for each child; each child of a `DynamicSupervisor` has its own limit; a dynamic supervisor has no limit of its own, and its behaviour does not depend on the number of its children. | [D] |
| Over a limit, the rule decides again on `TooManyRestarts`, and can give only `Escalate` (the default) or `RestartAfter`. | [D] |
| A `Restart` over a limit becomes `Escalate`, with a warning. | [D] |
| A child that calls `progress` keeps one cursor and does only its work; other work goes in another child; a child with no cursor can call `progress` after a full round, if a failure that stays fails the first round; an account child with more than one resource runs a nested supervisor with one child for each resource. | [D] |
| The channel of start numbers for `progress`; the progress flag read at the end of a start that the supervisor did not cancel, with `ChildStable` before the failure; each start marked stable, cancelled or ended, and later messages or deadlines for it ignored. | [D] |
| Each limit keeps a count for each child; a shared limit uses the sum. | [D] |
| A `RestartAfter` restart is not counted in the limit; it sets the count of the child to 0; its delay is at least `backoff.initial`. | [D] |
| Escalation stops the other children first, in the shutdown order. | [D] |
| `ShutdownOrder::Reverse` (default for `Supervisor`), `Parallel` (default for `DynamicSupervisor`) and `Stages`; `shutdown_order` is an `Option`; `exit_when_done` only for `Supervisor`. | [D] |
| A time limit for each child (default 10 seconds), then an abort; the supervisor waits for the end of an aborted task with no limit, and logs. | [D] |
| One task tracker for the tree; the root waits for it before it returns. | [D] |
| An independent cancel token for each child; `ChildContext::token` gives a child token of it. | [D] |
| `ChildContext` has no public constructor; a bad name in the code panics; a bad or duplicate key gives `KeyRejected`, with no panic. | [D] |
| The severity of an `Escalation` comes from the failure at the bottom (section 6.3); an escalation does not wrap another escalation; the supervisor finds an `Escalation` in the `source()` chain; a `TooManyRestarts` of a nested supervisor has the path of the nested supervisor. | [D] |
| The supervisor builds the message of the `FailureSummary` from an `Escalation` that it finds in the chain. | [D] |
| The `KeySet` is the only source of truth for the children of a dynamic supervisor; code calls `insert` and `discard`; no call such as `start_child`; the table of section 5.6. | [D] |
| `KeySet` holds a `watch::Sender` of keys and generations, and changes it with `send_if_modified`; all clones share one counter; a key inserted again gets a new generation; a child can discard its own key, then waits for its cancel; `KeySet` implements `Default`. | [D] |
| `run` takes `self`; the children start in `run`; the loop uses `biased;`, and the cancel wins; a failure during the shutdown does not change the result. | [D] |
| A dropped `run` future aborts the children and logs. | [D] |
| `SupervisorEvent` to an `Emitter`, with `send`; one end event for each start, with three exceptions; `KeyRejected`; `Escalated` names the supervisor; `FailureSummary` in the events. | [D] |
| Resources are not children; the node closes them in its own code after `run`. | [D] |
| `stack` owns the pool and the client; a restart of `stack` rebuilds both. | [D] |
| A rule at each level escalates an error of a resource, up to `stack`. | [D] |
| A health child reports the state of a resource in events, and never fails; the engine has one for the relay; the Stripe client has none. | [D] |
| A missing agent is never fatal; the work does not escalate `NoAgents`; the host decides from the events. | [D] |
| `RelayEvent` gets `AgentsLost` and `AgentsBack { agents: usize }`; the health child sends them through `events.map(Event::Relay)`. | [D] |
| The health child sends with `send`; it is a child of the root, next to `stack`; it sends `AgentsLost` at its start with no agent; each `relay.agents()` call watches the cancel. | [D] |
| An exhausted retry budget is an error of a resource only when its last error is `Transport` or `TimedOut`. | [D] |
| One account with a failure that stays stops the engine, unless code discards its key or a template rule sets a cool-down; that rule is a choice of the engine design (section 8.1). | [D] |
| `start` sees the cancel only while the root runs; a dropped `start` future gives no `Stopped` and no drain. | [D] |
| `Engine::new(config, observer, relay, stripe)`; `start(self, cancel) -> Result<(), Escalation>` makes the queue, runs the tree, sends `Started` and `Stopped`, and drains with no time limit. | [D] |
| The engine's API changes now, with a root that has no children; `stack` and the work come later (section 8.3). `relay-health` came first (section 12.1). | [D] |
| The example of section 8.4 stays in the design, updated to the decisions. | [D] |
| One `clippy.toml` for the whole workspace, `Supervisor::root` included; `#[expect]` with a reason on each existing statement; `#[allow]` at the root of each test target. | [D] |
| `compile_error!` for `panic = "abort"`. | [D] |
| A rule in `CLAUDE.md`. | [D] |
| Paused Tokio time in all tests, except the abort tests of section 12.1; a check of the `clippy` ban by hand, as a step of the review. | [D] |
| The documents of the first table of section 13 change in the first step; the documents of the second table change with the first work. | [D] |

### 12.1 Choices made in the implementation

The implementation (2026-12-14) made these choices where the design did not say enough. Violet approved all these rows on 2026-12-14. The first two rows changed a row above, and the rows above now agree with them.

| Choice | Mark |
|---|---|
| Tests 7 and 51, test 56 and the abort part of test 12 use a multi-thread runtime and real time. On the paused runtime, which has one thread, a `Drop` that blocks also blocks `run`, so these tests cannot fail. All other tests use the paused time. The row about the paused time in section 12 says this too. | [D] |
| `Escalation` implements `Display` and `Error` by hand, with the same text as in section 5.7. The derive of `thiserror` cannot give the `source()` of section 5.7. So the crate does not depend on `thiserror`; its tests do. Sections 3 and 5.7 and the row about the dependencies of the crate say this too. | [D] |
| When the `stable_after` deadline and the end of the same start are both ready, the end wins: the deadline branch yields one time, and skips a start whose task has ended (test 28). The backoff count goes back to 0 only after a run longer than `stable_after`. | [D] |
| A `RestartAfter` restart adds 1 to the backoff count `n`, as each restart does. | [D] |
| At `ChildDone`, the count of the child goes back to 0, so a done child leaves a shared limit. | [D] |
| The text of a `ChildFailure::Error` that holds an `Escalation` is the text of that `Escalation`, also inside `TooManyRestarts { last }`. `Escalation::source` goes through `TooManyRestarts` to the error at the bottom. | [D] |
| When a context runs a nested supervisor, the parent takes the stability of that start only from the nested supervisor. The nested supervisor takes the stability at the start of its `run`. A start can become stable before that: by a `progress` call, or by its run time (a slow setup under `AfterRun`). Then the parent sends `ChildStable`. If the nested supervisor does not report, the end of the start puts back the count from before, so the limit is still correct. | [D] |
| A start that ends on its own during the shutdown, before its cancel, still reads its progress flag, and gets `ChildStable` before its end event. | [D] |
| A child that stops does not keep its supervisor unstable. So the `ChildStable` of a dynamic supervisor can come before the `ChildStopped` of the child of a removed key. | [D] |
| A done child keeps its name while its key stays in the set. A new key whose name a stopping child still uses waits for the end of that child, and is not rejected. A dynamic supervisor is not stable while a key waits. | [D] |
| `KeyRejected` comes one time for each key and generation. A rejected key that waits keeps its rejection and its place. | [D] |
| `exit_when_done` with no children returns `Ok(())` at once. | [D] |
| `ChildRestarting` has the `attempt` of the next start. The text of `ExitedEarly` is "exited before its cancel". | [D] |
| A `Duration` that does not fit in an `Instant` (`stable_after`, a restart delay, `shutdown_timeout`) gives a deadline 30 years later, not a panic. | [D] |
| The reasons of the `#[expect]` for the crates that are not in the tree yet: the relay and the agent run in a separate process; the Stripe mock is a test fixture; a connection or a listener of the transport owns its task; the relay client cites section 2. `clippy` 0.1.97 says nothing about a path that does not resolve, so `clippy.toml` has no `allow-invalid`. | [D] |
| Violet asked for `relay-health` before the first work of the engine. So the root has `relay-health` as its only child until `stack` comes. Its tests (`crates/engine/tests/relay_health.rs`) check one `AgentsLost` when the list becomes empty, one `AgentsBack` when an agent comes back, `AgentsLost` at the start with no agent, and a new subscription after the sender is dropped. They also check no event while an agent is connected, a cancel during the wait of 1 second, a relay whose `agents` never returns, and an observer that is slow (the child uses `send`). The tests of `start` in `crates/engine/tests/engine.rs` read only `Started` and `Stopped`. | [D] |
| Violet asked for `stack` before the first work of the engine, and approved three choices on 2026-12-14. (1) `Config` has `stripe: ClientConfig` and `postgres: tokio_postgres::Config`, with `Config::new`; it has no `Default`. (On 2026-12-16, Violet changed `postgres` to a `SessionConfig` of `ductkit-relay-pool`: the database, the application name and the run-time parameters only. See decision 44 of `docs/2026-12-07-relay-design.md`.) (2) `PoolConfig::follow(config, select, events)` takes a channel of a larger value and a selector that gives a reference to the Postgres config, as `StripeClient::follow` does. The pool reads the channel in its own task, so no task copies the values. The field `PoolConfig::postgres` is private (now `PoolConfig::session`). (3) `stack` takes its work children from a crate-private function of the resources of each start; `Engine::start` gives none. | [D] |
| `stack` is as in section 8.4, with `StackError`, the shutdown time limit of 30 seconds, and `ShutdownOrder::Stages` for `work` (section 8.1). The root is `relay-health`, then `stack`. The unit tests of `stack` (`crates/engine/src/stack_tests.rs`) give it fake work children, and use the fake relay of the tests of the pool. They check: the order of the events after a cancel (the end of the work, `SessionClosed`, the end of `stack`, `Stopped`); a restart of `stack` after an error of a resource, with a new pool and a new client and the old ones closed; a fatal error; a Stripe configuration that is not valid at the start (the restarts, then the limit stops the engine); a change of the Stripe configuration that is not valid (the work stops, the resources close, `stack` fails and restarts with the corrected configuration; or, if it stays not valid, the limit stops the engine); the changes of `Config`; the limit of the root; and the return of `start` after the root aborts `stack` (section 9.3). | [D] |
| A pool or a client holds a handle of the queue of the events. So `Engine::start` returns only after each pool and each client is dropped. Code that keeps a clone of a pool or a client after the end of `stack` blocks the drain. | [D] |

## 13. Changes to other documents **[D]**

The implementation of this design updates these documents:

| Document | Section | Change |
|---|---|---|
| `docs/2026-12-13-observer-design.md` | 5.1 | `Event` gets `Supervisor(SupervisorEvent)`. |
| | 5.2 | `RelayEvent` gets `AgentsLost` and `AgentsBack { agents: usize }`. |
| | 6.4, 7.1, 8 | `Engine::new` takes `Arc<dyn Observer<Event>>`, not an `Emitter`. This replaces one of its **[D]** decisions. `start(self, cancel)` makes the queue, sends `Started` and `Stopped`, drains the queue, and returns `Result<(), Escalation>`. The host example of section 8 becomes one call. |
| | 7.1 | Remove step 5 (the host drops the handles and awaits `Drain::wait`) and the host's time limit on `Drain::wait`. `start` drains with no time limit. |
| | 7.2 | `start` returns `Result<(), Escalation>`. A fatal error of a child gets to the engine as an `Escalation`. Remove the text "`start` keeps its return type `()`". The row of a panic in a task of the engine: the supervisor sees the panic (section 6.7 of this design). |
| | 7.3 | The row "the host's time limit expired": the host has no time limit now. A host that drops the future of `start` loses the events in the queue. |
| | 9 | The row for section 4 of the relay design: `Engine::new` takes the observer. |
| | 11 | In the row "`PoolConfig::events` and `Engine::new` take an `Emitter`.", mark only the `Engine::new` part as replaced by this design. In the row "The mechanism of the drain: …; the host awaits `Drain::wait`.", mark only "the host awaits `Drain::wait`" as replaced; the order of the drain stays. Mark the row "`Engine::start` keeps `()` until the engine has a fatal error." as replaced. |
| `docs/2026-12-07-relay-design.md` | 4 | The second argument of `Engine::new` is the host's `Arc<dyn Observer<Event>>`. |
| | 12 | The variants `AgentsLost` and `AgentsBack` of `RelayEvent`. |
| `CLAUDE.md` | Project | Sixteen crates. A paragraph for `crates/supervisor`. The bullet of the engine: `Engine::new` takes the observer; `start(self)` makes the queue, drains it and returns `Result<(), Escalation>`; the dependency on `ductkit-supervisor` and its re-exports; `Event::Supervisor`. The bullet of the relay pool: the new `RelayEvent` variants. |
| | Design docs | Add this design. |
| | Conventions | The rule of section 9.4. |

The change that gives the engine its first work updates these documents:

| Document | Section | Change |
|---|---|---|
| `docs/2026-12-13-observer-design.md` | 7.1 | Step 2.1 is `Supervisor::run`, and step 2.2 is in `stack`, before the root returns. (Done with `stack`.) |
| `CLAUDE.md` | Project | The bullet of the engine: `stack`, the `work` supervisor, and the `KeySet` of the accounts. |
| `crates/relay-pool/src/relay.rs` | The doc of `RelayExt::make_pool` | Remove "Call this function one time, at the start of the engine": `stack` makes a pool at each start. (Done with `stack`, section 12.1.) |
| `crates/engine/src/event.rs` | The doc of `Event::Stopped` | Say that a `SessionClosed` can come after `Stopped` when the root aborts `stack` (section 9.3). (Done with `stack`.) |

The change that added `stack` (section 12.1) also did the row of the observer design above, and updated these documents: `docs/2026-12-07-relay-design.md` (section 9.1, `PoolConfig::follow`, and decision 35) and the bullets of the engine, the relay pool and the Stripe client in `CLAUDE.md`.

Each changed section says that this design changed it.
