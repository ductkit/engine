# Observer and relay pool: design

Date: 2026-12-13. Status: approved on 2026-12-13.

The engine, the relay pool, the Stripe client and the rate limiter all send events. Today each of them does this in a different way. The engine and the pool call an async `Observer` that is in `ductkit-engine`. The Stripe client and the limiter call synchronous callbacks (`ClientEventSink` and `EventSink`), and nothing sends their events to the observer yet. This design gives all of them one mechanism, in a new crate that each of them can depend on. It also moves the relay pool from the engine into its own crate, and moves the `Relay` trait and `RelayError` into `ductkit-relay-proto`.

Every decision here is marked as one of:

- **[D]** decided by Violet in the design conversation;
- **[C]** a call made while writing. Violet approved all of them with this document on 2026-12-13;
- **[I]** a change or an addition made during the implementation (section 12). Violet approved all of them on 2026-12-13.

On 2026-12-13, Violet examined each **[C]** row of section 11 and decided it. These rows, and the marks in the text that they cover, are now **[D]**. The **[C]** marks that stay are of two kinds. Some are lists of dependencies and descriptions that follow from the code (sections 3.1, 3.2, 4.5 and 10). Section 11 has no **[C]** row.

Section 11 lists all of them in one place.

## 1. Purpose

The host writes the events to a database, for logs, the audit trail and billing. For this, the host needs:

1. One observer that gets the events of every part of the system, in one order.
2. An async `observe`, so that the host can `await` the write to the database.
3. A choice: write each event at once, or write the events in batches to make the writes faster.
4. No lost events.
5. A known point at shutdown after which every event is written.

The parts of the system that send events have different needs:

- The limiter makes events in synchronous functions (`Permit::finish`, the `Drop` of a permit or of an `acquire` future, `reconfigure`, `set_deadline`, `remove`). It cannot `await` there.
- The pool and the Stripe client make most of their events in async code. There they can wait for the observer. Then a slow observer makes them slower (backpressure), and the observer has the event before the code continues.

## 2. Requirements

`docs/2026-12-14-supervisor-design.md` changed this section. It added `AgentsLost` and `AgentsBack` to `RelayEvent` (requirement 10).

1. The observer is in its own crate, `crates/observer` (package `ductkit-observer`). The Stripe client, the limiter and the pool depend on it. **[D]**
2. The events are divided by their source. The engine's event has variants such as `Started`, `Stopped`, `Relay(RelayEvent)` and `StripeClient(ClientEvent)`. **[D]**
3. The host implements an async trait, `Observer<E>`. **[D]**
4. The observer crate builds a handle, `Emitter<E>`, from the host's observer. The parts of the system get this handle. At each place, a part can send an event with no wait (synchronous), or send it and wait until the observer has finished it (async). **[D]**
5. Both ways go through one queue, in one order. **[D]**
6. No event is ever dropped. The queue has no limit. **[D]**
7. The limiter takes an `Emitter<LimiterEvent>` instead of `EventSink`. **[D]**
8. The Stripe client takes an `Emitter<ClientEvent>` instead of `ClientEventSink`. **[D]**
9. The relay pool is in its own crate, `crates/relay-pool` (package `ductkit-relay-pool`). **[D]**
10. The relay events are `RelayEvent::{SessionOpened, SessionClosed, ConnectFailed}`. **[D]** (`docs/2026-12-14-supervisor-design.md` added `AgentsLost` and `AgentsBack`. The pool sends only the first three.)
11. The engine drains the events at a routine shutdown and at a fatal error. **[D]** Section 7 gives the mechanism. **[D]**
12. The host can receive each event at once, or the events in batches (section 4.8). **[D]**

**Not in this design**

- The work of the sync engine itself. The engine has no work yet. Its child `stack` makes the pool and the Stripe client (`docs/2026-12-14-supervisor-design.md`, section 12.1).
- A store of events on disk inside the engine. If the process is killed, the process loses the events that are still in memory (section 7.3).

## 3. The crates

### 3.1 New crates

| Crate | Package | Contents |
|---|---|---|
| `crates/observer` | `ductkit-observer` | `Observer<E>`, `Emitter<E>`, `Drain`, `Ignore` (section 4), and the module `testing` (section 4.7). |
| `crates/relay-pool` | `ductkit-relay-pool` | What moves from the engine to this crate (section 3.2), `RelayEvent`, and `RelayPool::close_and_wait` (section 6.3). |

`ductkit-observer` depends on `async-trait`, `futures-util` (for `catch_unwind`), `tokio` (`sync`, `rt`, `macros`) and `tracing`. It does not depend on other crates of the workspace. **[C]**

### 3.2 What moves from the engine

| From | To | Contents |
|---|---|---|
| `crates/engine/src/relay.rs` | `ductkit-relay-proto` | `Relay` and `RelayError`. |
| `crates/engine/src/relay.rs` | `ductkit-relay-pool` | `RelayExt`, `RelaySession`, `ConnectError`, the secure channel and the Postgres login of `RelayExt::connect`, and the private wrapper `Shared` that lets the pool keep a `dyn Relay`. |
| `crates/engine/src/pool.rs` | `ductkit-relay-pool` | `RelayPool`, `PoolConfig`, `PoolError`, `PoolStatus`, `PooledSession`. |
| `crates/engine/src/observer.rs` | `ductkit-relay-pool` | The three relay variants of `Event`. They become `RelayEvent` (section 5.2). |
| `crates/engine/tests/relay.rs`, `pool.rs`, `pool_cancel.rs`, `pool_stress.rs` | `ductkit-relay-pool` | The tests of this code, with the helpers of `tests/common` that they use. The engine keeps the helpers that its own tests use. |

`Relay` and `RelayError` go into `ductkit-relay-proto`, because they use only types that this crate already has: `AgentId`, `ChannelKey` and `Duplex`. They also use a `watch` channel and `async-trait`. **[D]** `ductkit-relay-proto` already depends on `async-trait` and `thiserror`. It already gets the feature `sync` of `tokio` through the workspace dependency. The implementation adds `sync` to its own list of features, so that the need is visible. `RelaySession` and `ConnectError` use `tokio-postgres`, so they stay with `RelayExt` in `ductkit-relay-pool`. `RelayExt` is a local trait of `ductkit-relay-pool` with a blanket implementation for each `Relay`, so it can be in a different crate from `Relay`.

The `Relay` trait, `RelayExt` and the pool keep their behaviour. Only the type of the observer in `PoolConfig` changes, and the pool gets `close_and_wait` (section 6.3).

`ductkit-relay-pool` depends on `ductkit-observer` and `ductkit-relay-proto`. It also depends on the external crates that the moved code uses now. These are `async-trait`, `deadpool`, `futures-util`, `rand`, `thiserror`, `tokio`, `tokio-postgres`, `tokio-util` and `tracing`. **[C]**

### 3.3 Dependencies after the change

```
ductkit-observer      (no workspace dependencies)
ductkit-relay-proto   (no workspace dependencies; now also has Relay and RelayError)
ductkit-ratelimit     -> ductkit-observer
ductkit-stripe-client -> ductkit-ratelimit, ductkit-observer, ductkit-stripe-schema
ductkit-relay-pool    -> ductkit-observer, ductkit-relay-proto
ductkit-relay-client  -> ductkit-relay-proto, ductkit-relay, (ductkit-agent)
ductkit-engine        -> ductkit-observer, ductkit-relay-pool, ductkit-stripe-client, ...
```

`ductkit-relay-client` no longer depends on `ductkit-engine`. It gets `Relay`, `RelayError`, `AgentId`, `ChannelKey` and `Duplex` from `ductkit-relay-proto`. So its normal dependencies hold no `tokio-postgres` and no `deadpool` (no pool code). **[D]** With the feature `direct-access`, it still gets `ductkit-agent`, which uses `postgres-protocol`. Some of its tests use `RelayExt` and the pool (for example `tests/pool_tcp.rs`, `tests/in_memory.rs` and `tests/postgres.rs`). So the crate gets `ductkit-relay-pool` as a dev-dependency. Its end-to-end test (`tests/end_to_end.rs`) uses `Engine`, so it keeps `ductkit-engine` as a dev-dependency too. **[D]**

The engine re-exports the public items of `ductkit-observer` and `ductkit-relay-pool`, `Relay` and `RelayError`, and `ClientEvent` and `LimiterEvent`. So a host can still use only `ductkit-engine`. **[D]** `ductkit-relay-pool` also re-exports `Relay` and `RelayError`, so that a user of the pool alone needs no other import. **[D]** The engine re-exports `Relay` and `RelayError` one time only, through one of the two paths, because two `pub use` lines for the same name do not compile.

## 4. The observer crate

### 4.1 `Observer<E>` **[D]**

```rust
/// Receives the events. The host implements it, for example to write each event to a
/// database.
#[async_trait]
pub trait Observer<E: Send + 'static>: Send + Sync + 'static {
    /// Receives one event.
    async fn observe(&self, event: E);

    /// Receives the events that waited in the queue, in their order. By default, it calls
    /// `observe` for each event, in order. A host that writes batches overrides it.
    ///
    /// If you override this method, also override [`Observer::max_batch`]. Its default is 1,
    /// so without that override each batch has one event.
    async fn observe_batch(&self, events: Vec<E>) {
        for event in events {
            self.observe(event).await;
        }
    }

    /// The largest number of items that the queue task takes for one call of
    /// `observe_batch`. The default is 1, so a host that writes each event at once gets
    /// batches of one event. A value of 0 counts as 1.
    ///
    /// If you override [`Observer::observe_batch`], raise this value, for example to 500.
    /// The queue task reads it one time, when `Emitter::new` starts the task.
    fn max_batch(&self) -> usize {
        1
    }
}
```

The trait is generic, so that each crate can name its own event type. **[D]** The event types cannot all be in the observer crate. The reason is the direction of the dependency: the Stripe client depends on the observer crate, so the observer crate cannot use the client's `Scope` or `ConfigError`.

`observe` and `observe_batch` return nothing. If the write fails, the host's method retries, or keeps the events in its own store. The emitter does not retry. **[D]** If only some events of a batch fail, the host retries them inside `observe_batch`. The emitter sees a batch as one unit. **[D]**

**Rules for the host's `observe` and `observe_batch`** **[D]**

1. `observe` and `observe_batch` must not call `send_and_wait` or `flush` on their own queue, and must not await their own `Drain::wait`. The queue task waits for them, so these calls never complete. The emitter finds a direct call of this type (section 4.4, item 7).
2. They must not wait for a part that can wait in `send_and_wait` on the same queue. Examples are a Stripe client request, or `RelayPool::get`. The emitter cannot find this case. It also cannot find two queues that wait for each other, through the observer of each queue.
3. The observer must not hold an `Emitter` of its own queue. The queue task owns the observer, so `Drain::wait` then never completes.

### 4.2 `Emitter<E>` and `Drain`

```rust
/// A handle that sends events to one observer, through one queue.
pub struct Emitter<E> { /* ... */ }

// A manual impl, so that Emitter<E> is Clone for each E, also when E is not Clone.
impl<E> Clone for Emitter<E> { /* ... */ }

/// Waits until the queue task has given each event to the observer and stopped.
pub struct Drain { /* ... */ }

impl<E: Clone + fmt::Debug + Send + 'static> Emitter<E> {
    /// Starts the queue task on the current Tokio runtime. Panics outside a runtime.
    pub fn new(observer: Arc<dyn Observer<E>>) -> (Emitter<E>, Drain);
}

impl<E: Send + 'static> Emitter<E> {
    /// Puts the event in the queue and returns at once. It never blocks.
    pub fn send(&self, event: E);

    /// Puts the event in the queue now. The future completes when `observe_batch` has returned
    /// for the batch that holds this event.
    pub fn send_and_wait(&self, event: E) -> impl Future<Output = ()> + Send + use<E>;

    /// Puts a flush marker in the queue now. The future completes when `observe_batch` has
    /// returned for each event that was in the queue before the marker.
    pub fn flush(&self) -> impl Future<Output = ()> + Send + use<E>;

    /// A handle for a child event type. It uses the same queue and the same observer.
    pub fn map<F: Send + 'static>(
        &self,
        f: impl Fn(F) -> E + Send + Sync + 'static,
    ) -> Emitter<F>;
}

impl Drain {
    /// Completes when each `Emitter` of this queue (the clones and the mapped handles) is
    /// dropped, and the observer has received each event of the queue.
    pub async fn wait(self);
}
```

The root type of a queue is the `E` of `Emitter::new`. It must implement `Clone` and `Debug`. The emitter uses them to log an event that it cannot deliver (section 4.4, items 5 and 6). Each event type of the workspace implements both. A child type of `map` needs neither, because the emitter logs the root event. **[D]** `Emitter<E>` also implements `Debug`, with no fields. **[D]** The futures do not capture the lifetime of `&self` (`use<E>`), so a caller can keep them after the handle is dropped. **[D]**

The names `Emitter`, `send`, `send_and_wait`, `flush`, `map` and `Drain` are calls made while writing. **[D]**

**`Ignore`.** The crate also has `Ignore` at its root (`ductkit_observer::Ignore`). It is an `Observer<E>` for each `E`, which does nothing with the event. It is not in the module `testing`, because a production user can need it too. For example, a user of the limiter that does not want its events can use it. **[D]**

### 4.3 The queue

Each `Emitter::new` makes one queue: a Tokio unbounded `mpsc` channel, and one task that reads it. **[D]** The channel carries items of the root type `R` (the `E` of `Emitter::new`):

```rust
enum Item<T> {
    /// An event, with the sender of the signal for `send_and_wait`.
    Event(T, Option<oneshot::Sender<()>>),
    /// A flush marker.
    Flush(oneshot::Sender<()>),
}
```

A handle cannot hold the sender of the channel directly, because the type of the sender names `R`, and `Emitter<F>` cannot name `R`. So each handle holds a function that puts an item in the queue: **[D]**

```rust
pub struct Emitter<E> {
    push: Arc<dyn Fn(Item<E>) -> Result<(), Closed> + Send + Sync>,
    queue: QueueId,
}
```

- The root handle's `push` sends the item on the channel. If the channel is closed, it logs the item with `tracing::error!` (the `Debug` form of the root event, or "a flush marker"), and returns `Err(Closed)`. `Closed` is a private unit struct. The log therefore shows the whole root event, for example `Event::StripeClient(ClientEvent::Limiter(..))`, also for an event from a mapped handle.
- `map(f)` makes a new `push`. It converts an `Item::Event(e, s)` into `Item::Event(f(e), s)` and an `Item::Flush(s)` into the same `Item::Flush(s)`, then calls the `push` of its parent. A map of a map therefore calls the functions in order, up to the root.
- Each handle of one queue holds the same `QueueId` (section 4.4, item 7).

The methods and the task work like this:

1. `send` pushes `Item::Event(event, None)`.
2. `send_and_wait` makes a `oneshot` channel, and pushes `Item::Event(event, Some(sender))` before it returns the future. The future waits for the `oneshot` receiver.
3. `flush` pushes `Item::Flush(sender)` before it returns the future. The future waits for the receiver.
4. The task waits for one item or more. Then it takes each waiting item, in order, with one call of `recv_many(&mut buffer, max_batch)`. The limit counts all items, so a flush marker counts too. **[D]**
5. If the items include one event or more, the task awaits `observe_batch` with these events, in order. If the items are only flush markers, the task does not call the observer. **[D]**
6. Then the task signals each `oneshot` sender of the items: the senders of the events and of the flush markers. **[D]** A flush marker in the middle of a batch is therefore signalled after the whole batch, a little later than necessary. This is correct, because each event before the marker is finished.
7. The task stops when each sender of the channel is dropped and the queue is empty. Then `Drain::wait` completes.

### 4.4 Guarantees

1. **One order.** The observer gets the events in the order of the calls that put them in the queue. This is true for every handle of the queue and for all three methods. **[D]** `send_and_wait` does not call `observe` directly, because a direct call could overtake events that wait in the queue. **[D]**
2. **One at a time.** One task calls `observe_batch`, so two calls never run at the same time. Each batch holds the events in queue order, and the batches follow the queue order too. **[D]**
3. **No limit.** The queue has no limit, so `send` never drops an event. **[D]** Section 7.3 lists the cases in which the process loses events.
4. **The item goes in at the call.** `send_and_wait` and `flush` put their item in the queue when they are called, not when their future is first polled. If the caller drops the future, the item stays in the queue, and the observer still gets the event. **[D]**
5. **A panic in `observe_batch`.** Before each call of `observe_batch`, the task makes a clone of the batch. It catches a panic (`FutureExt::catch_unwind` with `AssertUnwindSafe`). Then it logs the panic and the clone with one `tracing::error!`. The log holds the `Debug` form of each event of the batch, so that the host can find the events in the logs. The emitter cannot know which events of the batch the host wrote before the panic. Then the task signals each `oneshot` sender of the batch, and continues with the next items. A panic in `observe` inside the default `observe_batch` is a panic of `observe_batch`. **[D]**
6. **A closed queue.** The queue is closed if the task stopped while a handle still exists. This occurs only when the runtime stops, or after a panic of the task (item 8). In this case, the root `push` logs the item (section 4.3). The futures of `send_and_wait` and `flush` complete at once. **[D]**
7. **A call from inside `observe` or `observe_batch`.** The task polls `observe_batch`, and so also the default call of `observe`, inside a Tokio task-local value that holds the `QueueId`. A call of `send_and_wait` or `flush` inside them puts the item in the queue. If the handle has the same `QueueId`, the method then logs `tracing::error!`, and its future completes at once. `Drain::wait` does the same for its queue. So a mistake of rule 1 of section 4.1 gives an error in the log, not a hang. The emitter does not find a call from another task that `observe` or `observe_batch` starts. **[D]**
8. **`Drain::wait` and a panic of the task.** If the queue task stops with a panic outside `catch_unwind`, `Drain::wait` logs the panic with `tracing::error!` and completes. A test cannot cause this panic easily, so no test covers it. **[D]**

### 4.5 Costs **[C]**

- An event from `send` uses memory while it waits in the queue. If the observer stays slower than the events for a long time, the memory use grows. This is the cost of requirement 6.
- `send_and_wait` puts the observer on the path of the caller. If the observer is slow, the caller is slow too.
- `map` costs one allocation for each call of `map`, and one function call for each event and each level of mapping.
- The task makes one clone of each batch before it calls `observe_batch` (section 4.4, item 5).
- In a batch, each `send_and_wait` completes after the whole batch. With `max_batch` more than 1, a caller can wait longer than for its own event. The total throughput of the observer is higher.

### 4.6 Delivery

`send_and_wait` completes after `observe_batch` has returned for the batch that holds its event. What "written" means is the decision of the host's `observe_batch`, or of its `observe` through the default `observe_batch`. There are three exceptions: **[D]**

1. A panic in `observe_batch` (section 4.4, item 5). The events of the batch are in the log.
2. A closed queue (section 4.4, item 6). The event is in the log.
3. A call from inside `observe` or `observe_batch` on its own queue (section 4.4, item 7). The event stays in the queue, and the observer gets it later.

### 4.7 The module `testing` **[D]**

The tests of many crates need an observer that keeps the events. The module `testing` is behind the feature `testing`, which is off by default. It has:

- `Recorder<E: Clone>`: an `Observer<E>` that keeps each event. It has these methods:
  - `events()` returns a copy of the events.
  - `wait_for(count)` waits until the recorder has `count` events or more.
  - `wait_for_matches(count, predicate)` waits until `count` events or more match the predicate.

  The two `wait_for` methods use a `watch` channel. They panic after 30 seconds of Tokio time, as the recorder of `crates/engine/tests/common` does now.

`Ignore` is at the root of the crate (section 4.2).

The crates enable the feature in their dev-dependencies. A test of events from `send` awaits `emitter.flush()` before it reads `events()`. A test of events from tasks that the test does not control, for example the session tasks of the pool, uses `wait_for` or `wait_for_matches`.

### 4.8 Batches

The queue task always calls `observe_batch`, never `observe` directly. **[D]** Each call gets each event that waits in the queue at that time, up to the limit of `max_batch` items (section 4.3). The task does not wait to fill a batch. **[D]** So when the system is quiet, a batch has one event, and the batch adds no delay. Under load, more events wait, and the batches get bigger.

A host chooses one of two forms:

- **Each event at once.** The host implements only `observe`. With the defaults, each batch has one event, and the queue works as if it had no batches.
- **Batches.** The host overrides `observe_batch` (for example with one multi-row `INSERT` or a `COPY`) and `max_batch`. Its `observe` can call `self.observe_batch(vec![event])`.

`max_batch` is a method of the trait, so a host gives both overrides in one place. **[D]** The default is 1, not a larger number. A larger default makes the default `observe_batch` call `observe` for many events before the task signals their callers. Then each `send_and_wait` waits for the whole batch. A host that writes each event at once then gets slower callers. **[D]**

**Caution:** if a host overrides `observe_batch` but not `max_batch`, each batch has one event. The emitter gives no warning. So the documentation of both methods tells the implementer to raise `max_batch` when they override `observe_batch` (section 4.1). **[D]** The task reads `max_batch` one time, when `Emitter::new` starts it. **[D]**

The default `observe_batch` does not call itself, and `observe` has no default. So a host that implements only `observe` gets correct behaviour, and a host cannot make a loop of the two defaults. **[D]**

## 5. The event types

Each crate keeps its own event type. The engine's event holds them. **[D]**

### 5.1 The engine: `Event`

`docs/2026-12-14-supervisor-design.md` changed this section. It added `Supervisor(SupervisorEvent)`.

```rust
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// The engine started.
    Started,
    /// The engine stopped. Neither the engine nor its parts send an event after this one
    /// (section 7.1).
    Stopped { reason: StopReason },
    /// An event of the relay pool.
    Relay(RelayEvent),
    /// An event of the Stripe client, with the events of its rate limiter.
    StripeClient(ClientEvent),
    /// An event of the supervision tree of the engine.
    Supervisor(SupervisorEvent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StopReason {
    /// The cancellation token was cancelled.
    Cancelled,
    /// A failure escalated to the root of the supervision tree, and stopped the engine.
    Failed { error: String },
}
```

`Event` stays in `ductkit-engine`. It loses `Eq`, because `LimiterEvent` holds an `f64`. **[D]** `Stopped` gets a reason. **[D]** The engine sends `StopReason::Failed` when a failure escalates to the root of its supervision tree (section 7.2). Its `error` is the text of the `Escalation`.

### 5.2 The relay pool: `RelayEvent` **[D]**

`docs/2026-12-14-supervisor-design.md` changed this section. It added `AgentsLost` and `AgentsBack { agents }`.

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RelayEvent {
    SessionOpened { agent: AgentId },
    SessionClosed { agent: AgentId, bytes_sent: u64, bytes_received: u64, duration: Duration },
    ConnectFailed { error: String },
    AgentsLost,
    AgentsBack { agents: usize },
}
```

The fields and their meaning do not change. Only the names change: `RelaySessionOpened` becomes `SessionOpened`, `RelaySessionClosed` becomes `SessionClosed`, and `RelayConnectFailed` becomes `ConnectFailed`.

The pool does not send `AgentsLost` and `AgentsBack`. The health child of the relay in the engine sends them with `send` (supervisor design, section 7.1). `AgentsLost` tells that the list of the connected agents became empty, and `AgentsBack` tells that an agent connected again.

### 5.3 The Stripe client and the limiter

`ClientEvent` (in `ductkit-stripe-client`) and `LimiterEvent` (in `ductkit-ratelimit`) do not change. `ClientEvent::Limiter(LimiterEvent)` stays. So a limiter event gets to the host as `Event::StripeClient(ClientEvent::Limiter(..))`.

## 6. Each part of the system

### 6.1 The rate limiter

`EventSink` is removed. `Limiter::new` and `Limiter::follow` take an `Emitter<LimiterEvent>` instead. **[D]** The limiter sends each event with `send`, because it makes its events in synchronous code. It still sends them outside its lock. **[D]**

```rust
pub fn new(config: LimiterConfig, events: Emitter<LimiterEvent>) -> Result<Limiter, ConfigError>;
pub fn follow<T: Send + Sync + 'static>(
    config: watch::Receiver<T>,
    select: impl Fn(&T) -> LimiterConfig + Send + 'static,
    events: Emitter<LimiterEvent>,
) -> Result<Limiter, ConfigError>;

/// Stops the driver task and the task of `follow`, and waits until both have stopped.
/// Each waiting `acquire` and each later `acquire` returns `AcquireError::Closed`.
pub fn close_and_wait(&self) -> impl Future<Output = ()> + Send + use<>;
```

The limiter spawns its tasks on a `tokio_util::task::TaskTracker`, and stops them with a `CancellationToken`. The tasks also stop, as today, when the last clone of the `Limiter` is dropped, and the task of `follow` also stops when its channel closes. `close_and_wait` adds a way to stop them and wait. It cancels the token, closes the tracker, and waits for it. So each call waits until the tasks have stopped, also a second call or a call from another clone. **[D]** `AcquireError` gets the variant `Closed`. **[D]**

After `close_and_wait`, the limiter's own tasks send no event. Events can still come from the caller. A `Permit` that the caller still holds sends events in `finish` and in its `Drop`. A call of `reconfigure`, `set_deadline` or `remove` can also send events. So the caller must finish or drop each permit before it closes the limiter, and must not call these methods after it. **[D]** The limiter has no `follow` for an existing limiter, because `follow` makes a new limiter. So no task of `follow` can start after a close.

The limiter stays a generic library. `ductkit-observer` knows nothing about Stripe. A user of the limiter that does not want its events gives it an emitter of `Ignore`.

### 6.2 The Stripe client

`ClientEventSink` is removed. `StripeClient::new` and `StripeClient::follow` take an `Emitter<ClientEvent>` instead. **[D]** The client gives `events.map(ClientEvent::Limiter)` to its limiter. **[D]**

| Event | Method | Reason |
|---|---|---|
| `Limiter(..)` | `send` | The limiter sends it (section 6.1). |
| `Retry` | `send_and_wait` | Async code. The retry starts after the observer has the event. |
| `GaveUp`, `Unauthorized`, `AccountInvalid` | `send_and_wait` | Async code. The caller gets the error after the observer has the event. |
| `UnknownRoute`, `UnknownRateLimitReason` | `send` | They come from synchronous helpers. They are for logs. |
| `ConfigApplied`, `ConfigInvalid` | `send` | They come from `apply`, a synchronous function. |

The rule is: in async code, the client uses `send_and_wait`. In synchronous code, it uses `send`. **[D]**

The client gets `close_and_wait`: **[D]**

```rust
/// Stops the task of `follow` and waits until it has stopped. Then calls
/// `Limiter::close_and_wait`.
pub fn close_and_wait(&self) -> impl Future<Output = ()> + Send + use<>;
```

The client uses a `TaskTracker` and a `CancellationToken` for its task of `follow`, as the limiter does. The task also stops, as today, when the last clone of the client is dropped or the channel closes. Each call of `close_and_wait` waits, also a second call. `follow` makes a new client, so no task of `follow` can start on a closed client. **[D]**

After `close_and_wait`, the client's own tasks send no event. The caller must finish each request before it closes the client. It also must not call `set_sweep_deadline` or `forget_account` after it. **[D]** A request that starts after the close gets `ClientError::Limiter(AcquireError::Closed)`, and sends no event. If the caller does not obey this rule, a request in progress gets `ClientError::Limiter(AcquireError::Closed)` at its next permit. If that request already sent `Retry`, it then sends `GaveUp`, after the close.

### 6.3 The relay pool

`PoolConfig::observer: Arc<dyn Observer>` becomes `PoolConfig::events: Emitter<RelayEvent>`, and `PoolConfig::new(postgres, events)` takes it. **[D]** The pool sends each of its events with `send_and_wait`, so it waits for the observer as it does now. **[D]** The rules of relay design section 12 stay:

- `SessionOpened` comes before `get` returns the session.
- One task for each session sends `SessionOpened` and `SessionClosed`. So a `SessionClosed` follows each `SessionOpened`, also when the caller stops `get` during the first event.
- The pool sends `ConnectFailed` after the last attempt of `connect`.

The pool gets `close_and_wait`: **[D]**

```rust
/// Does what `close` does. Then waits until each task of the pool has stopped: the task
/// that keeps the warm sessions, each task that gives a session back, and each session task.
/// When it returns, the pool has sent `SessionClosed` for each session that it opened.
pub fn close_and_wait(&self) -> impl Future<Output = ()> + Send + use<>;
```

The pool spawns each of its tasks on a `tokio_util::task::TaskTracker`, so that `close_and_wait` can wait for them. **[D]** A session in use works until its consumer drops it, as with `close`. So `close_and_wait` waits also for the consumers. Then each session closes in `CLOSE_TIME_LIMIT` (1 second) or less. A `get` in a task of the caller is not a task of the pool. So the caller stops each `get` before it calls `close_and_wait`, as step 2.1 of section 7.1 says. **[D]**

### 6.4 The engine

`docs/2026-12-14-supervisor-design.md` changed this section. This design had decided that `Engine::new` takes an `Emitter<Event>`, and that the host keeps the `Drain`. The supervisor design replaced that decision.

`Engine::new` takes the host's `Arc<dyn Observer<Event>>`. **[D]** `Engine::start(self, cancel)` makes the queue with `Emitter::new`, sends `Started` and `Stopped`, drains the queue with no time limit, and returns `Result<(), Escalation>` (section 7). The host does not hold a handle of the queue. The engine sends `Started` and `Stopped` with `send_and_wait`. **[D]**

The child `stack` of the engine makes a pool and a Stripe client at each start. It gives them `events.map(Event::Relay)` and `events.map(Event::StripeClient)`. **[D]**

## 7. Shutdown and draining **[D]**

`send_and_wait` waits until the batch that holds its event is finished, and the batches keep the queue order. So when `send_and_wait` returns, the observer has also finished each event that was in the queue before it. The engine's last event, `Stopped`, is therefore a barrier for each event that was sent before it. The engine makes sure that its parts send no event after it (step 2 below).

### 7.1 A routine shutdown

`docs/2026-12-14-supervisor-design.md` changed this section. It removed the step where the host drops the handles and awaits `Drain::wait`, and the host's time limit on `Drain::wait`. Step 2.1 is the `run` of the supervisor `work`, and step 2.2 is in the child `stack`, before the root returns.

1. The host cancels the `CancellationToken` of `Engine::start`, for example after a `SIGTERM`.
2. The engine stops its parts in this order, and waits for each step:
   1. The work. Each task of the work stops. So each request to Stripe and each `get` of the pool stops. The work finishes or drops each permit, and each session returns to the pool.
   2. The pool and the Stripe client, at the same time (`tokio::join!` of `RelayPool::close_and_wait` and `StripeClient::close_and_wait`). The client's `close_and_wait` also closes the limiter. After this step, the pool sends no event. The engine calls no other method of the client after this step, so the client and the limiter send no event either. **[D]**

   The pool and the client do not depend on each other, so the order between them is not important. The shutdown takes the longer of their two times, not the sum. In the queue, the last events of the pool and of the client can come in either order. The events of each part keep their own order.
3. The engine calls `send_and_wait(Event::Stopped { reason: StopReason::Cancelled })`.
4. `Engine::start` drops its `Emitter`, and awaits `Drain::wait` with no time limit. Then it returns. The observer has each event that the engine and its parts sent.

The child `stack` of the engine owns the pool and the client, and does step 2 (supervisor design, sections 7 and 8.1). The engine has no work yet, so step 2.1 stops an empty `work` supervisor.

`Drain::wait` completes only after each handle is dropped. A task that holds a handle holds the queue open until it stops. Step 2 stops these tasks. `start` makes the queue, so the host holds no handle of it. The drain has no time limit: the host's observer decides how long it retries a write, and what to do with an event that it cannot write (section 7.2).

### 7.2 A fatal error

`docs/2026-12-14-supervisor-design.md` changed this section.

| Case | What happens |
|---|---|
| A fatal error in the engine | A fatal error of a child gets to the root of the supervision tree as an `Escalation`. The engine does steps 2 to 4 of section 7.1. In step 3 the reason is `StopReason::Failed { error }`. Then `start` returns `Err(Escalation)`. |
| A panic in a task of the engine | The supervisor of the task sees the panic (supervisor design, section 6.7), and applies the rule of the child. If the panic escalates to the root, the engine continues as for a fatal error. |
| A panic in the host's `observe_batch` (or `observe`) | The queue task catches it, logs it with the events of the batch, and continues (section 4.4, item 5). |
| The database is not available at shutdown | The host's observer retries, so steps 3 and 4 wait. The host's observer decides how long it retries. It also decides what to do with the events after that time, for example to write them to a local file. The emitter does not drop events. |

`Engine::start` returns `Result<(), Escalation>`. A fatal error of a child gets to the engine as an `Escalation`, and the engine sends `StopReason::Failed`. **[D]**

### 7.3 What the process can lose

`docs/2026-12-14-supervisor-design.md` changed this section.

The observer does not get an event in these cases:

| Case | Which events | Where the event is |
|---|---|---|
| Something kills the process (`SIGKILL`, out of memory, power loss). | Each event in the queue. | Nowhere. No design inside the process can prevent this. |
| The host drops the future of `Engine::start`, so `start` does not drain the queue. The host has no time limit on the drain now. | Each event in the queue, and `Stopped`. | Nowhere. |
| `observe_batch` panics. | The events of that batch. | In the log (section 4.4, item 5). |
| A part sends an event after the queue is closed. | That event. | In the log (section 4.4, item 6). |

Usually, the caller of `send_and_wait` waits until the observer has the event. The caller does not wait if it dropped the future (section 4.4, item 4). The caller of `send` never waits. These are the events of the limiter, `UnknownRoute`, `UnknownRateLimitReason`, `ConfigApplied` and `ConfigInvalid`. They are events for logs. (`ConfigInvalid` also tells of a failure, but the owner of the client or the limiter learns of the failure from `failed`, not from the event.) The relay billing events come from `send_and_wait`. So when the pool continues, the observer has finished them, except in the cases of section 4.6.

## 8. The host (an example)

`docs/2026-12-14-supervisor-design.md` changed this section. The host now gives its observer to `Engine::new`. `start` makes the queue and drains it, so the host does one call.

```rust
struct DbObserver { pool: PgPool }

#[async_trait]
impl Observer<Event> for DbObserver {
    async fn observe(&self, event: Event) {
        // The host retries until the write works, or keeps the event in a local file.
        write_with_retry(&self.pool, &event).await;
    }
}

let engine = Engine::new(config, Arc::new(DbObserver { pool }), relay, stripe);
let result = engine.start(cancel).await;   // on SIGTERM: cancel.cancel()
```

A host that writes batches overrides two more methods:

```rust
#[async_trait]
impl Observer<Event> for DbObserver {
    async fn observe(&self, event: Event) {
        self.observe_batch(vec![event]).await;
    }

    async fn observe_batch(&self, events: Vec<Event>) {
        // One multi-row INSERT, or a COPY. The host retries the rows that failed.
        write_batch_with_retry(&self.pool, &events).await;
    }

    fn max_batch(&self) -> usize {
        500
    }
}
```

The rest is the same:

```rust
let engine = Engine::new(config, Arc::new(DbObserver { pool }), relay, stripe);
let result = engine.start(cancel).await;   // on SIGTERM: cancel.cancel()
```

## 9. Changes to other documents

`docs/2026-12-14-supervisor-design.md` changed this section. It changed the row for section 4 of the relay design.

The implementation updates these documents, so that they agree with this design: **[D]**

| Document | Sections | Change |
|---|---|---|
| `docs/2026-12-07-relay-design.md` | 4 | The second argument of `Engine::new` is an `Emitter<Event>` (replaced by `docs/2026-12-14-supervisor-design.md`: `Engine::new` takes the observer). The `Relay` trait and `RelayError` are in `ductkit-relay-proto`. `RelayExt`, `RelaySession`, `ConnectError`, the pool and the blanket implementation of `RelayExt` are in `ductkit-relay-pool`. |
| | 7.3 | A change of `Relay::agents` is a change of the public API of `ductkit-relay-proto`, and of the re-export in `ductkit-engine`. |
| | 9 | The code of `RelayExt` is in `ductkit-relay-pool`, not in `ductkit-engine`. The pool sends events to the `Emitter` of its config. |
| | 9.1 | `PoolConfig::events`; `RelayPool::close_and_wait`. |
| | 12 | The names of `RelayEvent`; `send_and_wait`. |
| | 13 | The crate `ductkit-relay-pool`; `Relay` and `RelayError` in `ductkit-relay-proto`; the moved tests; the relay client's dependencies. |
| `docs/2026-12-12-stripe-client-design.md` | 3 | The dependency on `ductkit-observer`; the module `event` holds only `ClientEvent`. |
| | 5 | `Emitter<ClientEvent>` in `new` and `follow`; `close_and_wait`. |
| | 10 | `Emitter<ClientEvent>` instead of `ClientEventSink`; the table of section 6.2. |
| `docs/2026-12-12-rate-limiter-design.md` | 10.1 | `Emitter<LimiterEvent>` in `new` and `follow`; `close_and_wait`; `AcquireError::Closed`. |
| | 11 | The engine gives the limiter a mapped emitter, through the Stripe client. |
| | 12.1 | The dependency on `ductkit-observer`; the module `event` holds only `LimiterEvent`; the events go to the `Emitter` with `send`, not through a channel and a forward task; `Ignore` for a user that does not want the events. |
| `CLAUDE.md` | Project | Fifteen crates. A paragraph for each new crate. The bullet of the engine: `Engine::new` takes an `Emitter<Event>` (replaced by `docs/2026-12-14-supervisor-design.md`: `Engine::new` takes the observer), the pool and `RelayExt` are in `ductkit-relay-pool`, and `PoolConfig` holds the emitter. The bullet of `ductkit-relay-proto`: it has `Relay` and `RelayError`. The bullets of the relay client, the Stripe client and the limiter: their new dependencies and `close_and_wait`. |
| | Design docs | Add this design. |

Each changed section says that this design changed it.

## 10. Tests

All the tests of the moved code keep their checks. They change only where the types or the event names change. **[C]**

**`ductkit-observer`**

1. `send` delivers the events in order.
2. `observe_batch` never runs two times at the same time, also with many senders on many tasks.
3. With an observer that implements only `observe` (default `max_batch`), `send_and_wait` completes only after `observe` has returned for its event and for each earlier event.
4. A `send_and_wait` future that the caller drops before its first poll still delivers its event.
5. A `flush` future that the caller drops before its first poll still puts its marker in the queue. A later `send_and_wait` completes normally.
6. The events of the root handle and of mapped handles go to the observer in the order of the calls. The test also uses a map of a map.
7. With an observer that implements only `observe`, `flush` completes only after `observe` has returned for each earlier event. This is true also for `flush` on a mapped handle.
8. With an observer that implements only `observe`, a panic in `observe` does not stop the queue. The later events arrive, and the `send_and_wait` of the event that caused the panic completes. The log has the panic and the event.
9. A `send_and_wait`, a `flush` and a `Drain::wait` called directly inside `observe` on its own queue log an error and complete at once. The observer still gets the event. The test does this for `observe` with the default `observe_batch`, and for an overridden `observe_batch`.
10. On a closed queue, `send` and `send_and_wait` log the event, `flush` logs an error, and the futures complete at once. For an event from a mapped handle, the log holds the whole root event. The test closes the queue: it stops a runtime of its own.
11. `Drain::wait` does not complete while one handle (a clone or a mapped handle) exists. It completes after the last handle is dropped, and after each event is delivered.
12. With a slow observer, 100,000 events from `send` all arrive. `send` does not wait.
13. The test uses the paused Tokio time, and an observer that implements only `observe` and sleeps 1 second for each event. Three `send_and_wait` calls complete at 1, 2 and 3 seconds of Tokio time.
14. `Recorder::wait_for` and `Recorder::wait_for_matches` complete when the events arrive, and panic after 30 seconds of Tokio time.

**`ductkit-observer`, batches**

15. An observer that implements only `observe` gets each event, in order, through the default `observe_batch`.
16. The test uses a batch observer with `max_batch` 10. It sends 1 event, and the observer blocks on this batch. During the block, the test sends 25 events. After the block, the observer gets batches of 10, 10 and 5 events, in order.
17. With the paused Tokio time and a batch observer, one `send_and_wait` on an empty queue completes with no advance of the time. The task does not wait to fill a batch.
18. In a batch, each `send_and_wait` completes only after `observe_batch` has returned for the whole batch.
19. A `flush` between events of one batch completes after that batch. A queue with only flush markers does not call the observer.
20. A panic in `observe_batch` logs the panic and each event of the batch. Each `send_and_wait` of the batch completes, and the next batch arrives.
21. A `max_batch` of 0 gives batches of one event.
22. `observe_batch` never gets an empty `Vec`.
23. The task calls `max_batch` one time. The test uses an observer that counts its calls of `max_batch`.
24. With `max_batch` 2, the items E1, a flush marker and E2 wait in the queue. The observer gets the batch [E1], and the flush completes after it. Then the observer gets [E2].

**`ductkit-ratelimit`**

- The tests that check events use a `Recorder` and `flush`. No other change.
- `close_and_wait` stops the driver task and the task of `follow`. A waiting `acquire` and a later `acquire` return `AcquireError::Closed`. After `close_and_wait`, a change of the `watch` channel sends no event.
- Two calls of `close_and_wait` at the same time, from two clones, both complete only after the tasks have stopped.

**`ductkit-stripe-client`**

- The tests that check events use a `Recorder` and `flush`.
- With an observer that waits on a `Retry` event, the adapter gets no retry request until the observer returns.
- With an observer that waits on a `GaveUp`, an `Unauthorized` or an `AccountInvalid` event, the request returns its error only after the observer returns. There is one test for each event.
- A limiter event gets to the observer as `ClientEvent::Limiter(..)`, in order with the client's own events. The test uses a request that opens a breaker and then stops its retries.
- `close_and_wait` stops the task of `follow` and closes the limiter. A later request gets `ClientError::Limiter(AcquireError::Closed)`.
- A request that waits in its retry delay during `close_and_wait` gets `ClientError::Limiter(AcquireError::Closed)`, and sends `GaveUp`.

**`ductkit-relay-pool`**

- The moved tests, with the new event names.
- With an observer that waits on `SessionOpened`, `get` does not return until the observer returns.
- With an observer that waits on `ConnectFailed`, `get` does not return its error until the observer returns.
- With an observer that waits on `SessionClosed`, `close_and_wait` does not complete until the observer returns.
- `close_and_wait` with idle sessions, with warm sessions, and with a session in use. With a session in use, it completes only after the consumer drops the session. After it, the recorder has a `SessionClosed` for each `SessionOpened`.

**`ductkit-engine`**

- `start` sends `Started`, then `Stopped { reason: Cancelled }`. When `start` returns, the observer already has both events, with no `flush`.

**`ductkit-relay-client`**

- Its tests use `ductkit-relay-proto` and `ductkit-relay-pool` instead of `ductkit-engine`, except the end-to-end test.
- `cargo tree -p ductkit-relay-client -e normal` shows no `tokio-postgres` and no `deadpool`, with and without `--features direct-access`. This is not a test. The reviewer of the implementation runs the command and reads the output. **[D]**

## 11. Decisions

`docs/2026-12-14-supervisor-design.md` changed this section. It replaced the decisions that are marked "replaced".

| Decision | Mark |
|---|---|
| The observer is in its own crate, `ductkit-observer`. | [D] |
| The events are divided by source, with `Relay(..)` and `StripeClient(..)` variants in the engine's `Event`. | [D] |
| The host implements an async `Observer<E>`. | [D] |
| The observer crate builds an `Emitter<E>` with a synchronous and an async send, and `map` for child event types. | [D] |
| Both sends go through one queue in one order; `send_and_wait` does not call `observe` directly. | [D] |
| No event is dropped; the queue has no limit. | [D] |
| The host can receive each event or batches: `observe_batch` with a default that calls `observe`; the task always calls `observe_batch`; it does not wait to fill a batch; a batch is one unit for the emitter. | [D] |
| The limiter uses `Emitter<LimiterEvent>` instead of `EventSink`. | [D] |
| The Stripe client uses `Emitter<ClientEvent>` instead of `ClientEventSink`. | [D] |
| The relay pool is in `ductkit-relay-pool`. | [D] |
| `RelayEvent::{SessionOpened, SessionClosed, ConnectFailed}`. (`docs/2026-12-14-supervisor-design.md` added `AgentsLost` and `AgentsBack`. The pool sends only the first three.) | [D] |
| The engine drains the events at a routine shutdown and at a fatal error. | [D] |
| The trait is generic over the event type, because of the dependency direction. | [D] |
| `max_batch` is a method of the trait, with a default of 1, read one time at the start. The documentation of `observe_batch` and `max_batch` tells the implementer to raise it when they override `observe_batch`. | [D] |
| The task takes items with one `recv_many` up to `max_batch` items, flush markers included; it signals each waiter of a batch after the batch; no call for only flush markers. | [D] |
| A panic in `observe_batch` logs each event of the batch. | [D] |
| Rules for the host's `observe` and `observe_batch`; a direct call inside them logs an error and does not hang. | [D] |
| `Relay` and `RelayError` go into `ductkit-relay-proto`; `RelayExt`, `RelaySession`, `ConnectError` and the pool go into `ductkit-relay-pool`. | [D] |
| The relay client has no `tokio-postgres` and no `deadpool` in its normal dependencies; it has `ductkit-relay-pool` and `ductkit-engine` only as dev-dependencies. | [D] |
| The engine re-exports the new crates and the event types. | [D] |
| The names `Emitter`, `send`, `send_and_wait`, `flush`, `map`, `Drain`. | [D] |
| One Tokio unbounded channel and one task for each queue; each handle holds a `push` function. | [D] |
| The root type is `Clone + Debug`, so that the emitter can log an event that it cannot deliver; `push` returns `Result<(), Closed>` and the root `push` logs. | [D] |
| `send_and_wait` and `flush` put their item in the queue at the call; their futures do not hold `&self`. | [D] |
| The queue task catches a panic in `observe_batch`, logs it with the events of the batch, and continues. | [D] |
| On a closed queue, the methods log and complete at once. | [D] |
| The module `testing` (`Recorder` with `wait_for`) behind a feature; `Ignore` at the root of the crate. | [D] |
| `Event` loses `Eq`; `Stopped` gets a `StopReason`. | [D] |
| The client uses `send_and_wait` in async code and `send` in synchronous code (table of section 6.2). | [D] |
| The pool uses `send_and_wait` for each event. | [D] |
| `close_and_wait` on the pool, the client and the limiter, each with a `TaskTracker`; `AcquireError::Closed`; rules for the caller after a close. | [D] |
| `PoolConfig::events` and `Engine::new` take an `Emitter`. (The `Engine::new` part is replaced by `docs/2026-12-14-supervisor-design.md`: `Engine::new` takes the observer.) | [D] |
| The engine sends `Started` and `Stopped` with `send_and_wait`. | [D] |
| The mechanism of the drain: the work first, then the pool and the client at the same time, then `Stopped` as a barrier; the host awaits `Drain::wait`. (The part "the host awaits `Drain::wait`" is replaced by `docs/2026-12-14-supervisor-design.md`: `Engine::start` awaits it. The order of the drain stays.) | [D] |
| `Engine::start` keeps `()` until the engine has a fatal error. (Replaced by `docs/2026-12-14-supervisor-design.md`: `start` returns `Result<(), Escalation>`.) | [D] |
| The implementation updates the relay, Stripe client and rate limiter designs and `CLAUDE.md`. | [D] |
| `ductkit-relay-pool` also re-exports `Relay` and `RelayError`. | [D] |
| A check with `cargo tree` that the relay client has no `tokio-postgres` and no `deadpool`, as a step of the review of the implementation, not as a test. | [D] |

## 12. Changes made during the implementation

These items are not in the approved design. They came up during the implementation or its reviews. Violet approved all of them on 2026-12-13. Each one is marked **[I]**.

| Change | Section |
|---|---|
| `StripeClient::close_and_wait` closes the limiter at the call, for a client from `new` and for a client from `follow`. It cancels the task of `follow` at the call too. The future waits until the task of `follow` and the limiter have stopped. The design said that the client closes the limiter after the task of `follow` has stopped. With that order, a dropped future left the limiter open. The task of `follow` and `close_and_wait` share a lock, so the task never applies a change after the close starts. | 6.2 |
| `PooledSession` holds a token of the pool's `TaskTracker` until its `Drop` has started the return of the session. So `close_and_wait` also waits for a consumer whose session already ended and already sent `SessionClosed`. | 6.3 |
| `RelayPool::close_and_wait`, `Limiter::close_and_wait` and `StripeClient::close_and_wait` close at the call. If the caller drops the future, the part is still closed. Only the wait is lost. `RelayPool::close` does not close the tracker. | 6.1 to 6.3 |
| After a close, `Limiter::acquire` returns `AcquireError::Closed` before it checks the request. So a request for an unknown node also gets `Closed`. | 6.1 |
| The retry delay of the client starts when the observer returns from `Retry`. So the time of the observer adds to the delay. | 6.2 |
| `ductkit-observer` re-exports `async_trait`, so that a user of the limiter alone can implement `Observer`. | 4.1 |
| The feature `testing` enables the feature `time` of `tokio`, because `Recorder::wait_for` uses it. The normal features of `tokio` stay `sync`, `rt` and `macros`. | 3.1, 4.7 |
| `Recorder` is `Clone`, and its clones share the events. It also has `new` and `Default`. | 4.7 |
| If the token is already cancelled when `Engine::start` starts, the engine still sends `Started` and then `Stopped`. | 6.4 |
| The engine module that holds `Event` and `StopReason` is `event.rs` (it was `observer.rs`). | 5.1 |
