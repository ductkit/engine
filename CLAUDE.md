# CLAUDE.md

Guidance for Claude Code when working in this repository.

## Project

`ductkit/engine` — a Rust (edition 2024) Cargo workspace. All crates live under `crates/` and are picked up automatically by the `crates/*` member glob.

The workspace has sixteen crates: the sync engine, the supervisor (design: `docs/2026-12-14-supervisor-design.md`), the observer (design: `docs/2026-12-13-observer-design.md`), the Stripe client (design: `docs/2026-12-12-stripe-client-design.md`), the sync mapping (design: `docs/2026-12-11-sync-mapping-design.md`), the rate limiter (design: `docs/2026-12-12-rate-limiter-design.md`), the six relay crates (design: `docs/2026-12-07-relay-design.md`; the relay pool also `docs/2026-12-13-observer-design.md`), and the four crates of the Stripe mock, which is being rebuilt (design: `docs/2026-12-06-stripe-mock-v2-design.md`, section 4).

- `crates/engine` (package `ductkit-engine`) — the sync engine. It is scaffolding only. It has three traits that the host implements: `ConfigProvider` gives a `watch` channel of the current `Config`, `Relay` gives the agents that reach the customer's Postgres, and `StripeApi` sends the engine's Stripe requests. The engine sends each `Event` (`Started`, `Stopped { reason }`, `Relay(RelayEvent)`, `StripeClient(ClientEvent)`, `Supervisor(SupervisorEvent)`) to the host's `Observer<Event>` (for logging, the audit trail and billing), through a queue of `ductkit-observer` that `Engine::start` makes. `StripeApi` and its types live in `ductkit-stripe-client`; the engine re-exports them. The engine has no store of secrets: each adapter holds its own (the relay its token or the Postgres credentials, the Stripe adapter the API key). The engine makes each `StripeRequest` (method, path, `ApiVersion`, optional connected account, headers, body); the adapter adds the API key, `Stripe-Version` and the account header, and sends it. `StripeApiExt::request` (automatic for each `StripeApi`) turns a response that is not 2xx into a typed `ApiError` (`ApiErrorKind`, the fields of Stripe's `error` object, `Stripe-Should-Retry`, `Stripe-Rate-Limited-Reason`, `is_retryable`). Neither the adapter nor `request` retries: the retries belong to the Stripe client (`crates/stripe-client`), built on top. `Relay` and `RelayError` live in `ductkit-relay-proto`. `RelayExt` and the pool live in `ductkit-relay-pool`. The engine re-exports them, and also the public items of `ductkit-observer` and `ductkit-supervisor`, `ClientEvent` and `LimiterEvent`. `RelayExt` (automatic for each `Relay`) does the secure channel and the Postgres login; `RelayExt::make_pool(config)` makes a `RelayPool` of these sessions (`deadpool`, a reset on return, warm sessions). Its `PoolConfig` holds the Postgres config, the emitter of the relay events (`PoolConfig::events`, an `Emitter<RelayEvent>`) and the pool settings. `Engine::new(config, observer, relay, stripe)` takes the three implementations and the host's `Arc<dyn Observer<Event>>` (`docs/2026-12-14-supervisor-design.md`, section 8.2). `Engine::start(self, cancel)` consumes the engine. It makes the queue (`Emitter::new`), sends `Started`, runs the root of its supervision tree (`Supervisor::root`, `"engine"`, with one child: `relay-health`, which sends one `RelayEvent::AgentsLost` when the list of the agents becomes empty, or is empty at the start, and one `AgentsBack` when an agent comes back) until its `CancellationToken` is cancelled or a failure escalates, sends `Stopped` (`Cancelled`, or `Failed` with the text of the `Escalation`), and drains the queue (`Drain::wait`, no time limit). It returns `Result<(), Escalation>`. So the observer has each event when `start` returns, and the host does no step for the drain.
- `crates/supervisor` (package `ductkit-supervisor`) — the supervision tree of the engine's tasks, as in Erlang/OTP. A `Supervisor` runs its children (`ChildSpec`, `Lifetime`, a `ChildContext` for each start), and restarts them or escalates by the rule of each child (`Action`, `ChildFailure`, `Classify` with `Severity`), with a `RestartLimit`, a `Backoff` and a `Stability`. It stops its children in its `ShutdownOrder`. `Supervisor::nested` runs a supervisor as a child. A `DynamicSupervisor` runs one child for each key of a `KeySet`, from a `ChildTemplate`. A failure that no level handles gets to the root as an `Escalation`. Each supervisor sends each `SupervisorEvent` with `send`. Only the engine calls `Supervisor::root` (`clippy.toml`). It depends on `ductkit-observer`, and on no other crate of the workspace. It needs `panic = "unwind"`. Its tests use `testing::Recorder` and the paused Tokio time, except the abort tests (design section 12.1), which need a multi-thread runtime and real time.
- `crates/observer` (package `ductkit-observer`) — the one mechanism for the events of every part of the system. It depends on no other crate of the workspace. The host implements the async trait `Observer<E>` (`observe`, and optionally `observe_batch` with `max_batch` for batches). `Emitter::new(observer)` starts one queue (an unbounded Tokio channel and one task) and gives an `Emitter<E>` and a `Drain`. `send` never blocks. `send_and_wait` and `flush` put their item in the queue at the call and complete when the observer has finished it. `map` gives a handle for a child event type on the same queue. No event is dropped, and all handles of a queue keep one order. `Drain::wait` completes when each handle is dropped and each event is delivered. `Ignore` is an observer that does nothing. The feature `testing` (off by default) has `testing::Recorder` (`events`, `wait_for`, `wait_for_matches`).

The relay crates:

- `crates/relay-proto` (package `ductkit-relay-proto`) — `AgentId`, the transport traits (`Connection`, `Transport`, `Listener`), the in-memory transport (`memory`), the frames, the token and its keys, the secure channel (`SecureStream`, Noise `NNpsk0`), and the host trait `Relay` with `RelayError`.
- `crates/relay-transport` (package `ductkit-relay-transport`) — the TCP transport (TLS 1.3, HTTP/2 with `h2`, `PING` keep-alive, HTTP proxy), behind the default feature `tcp`. WebSocket and QUIC are not written yet.
- `crates/relay` (package `ductkit-relay`) — the relay server (`RelayServer`, `TokenStore`, `AgentEvents`, `StaticTokens`) and the thin binary `ductkit-relay <config.toml>`. It does not depend on `ductkit-engine`.
- `crates/relay-pool` (package `ductkit-relay-pool`) — `RelayExt` (the secure channel and the Postgres login of `connect`, and `cancel`), `RelaySession`, `ConnectError`, and the session pool (`RelayPool`, `PoolConfig`, `PoolError`, `PoolStatus`, `PooledSession`). It depends on `ductkit-relay-proto` and `ductkit-observer`, and re-exports `Relay` and `RelayError`. The pool sends each of its `RelayEvent`s (`SessionOpened`, `SessionClosed`, `ConnectFailed`) to `PoolConfig::events` with `send_and_wait`. `RelayEvent` also has `AgentsLost` and `AgentsBack { agents }` (`docs/2026-12-14-supervisor-design.md`, section 7.1): the health child of the relay in the engine (`relay-health`) sends them. `RelayPool::close_and_wait` closes the pool and waits until each task of the pool has stopped, so each `SessionClosed` is sent. Its tests use a fake relay and fake agents.
- `crates/relay-client` (package `ductkit-relay-client`) — the `Relay` implementations: `LocalRelay`, its direct access mode `LocalRelay::in_memory` (the customer gives us the database credentials; a private relay server and an agent run in the engine process, with no network between them; behind the feature `direct-access`, off by default, which the crate's own tests turn on through a dev-dependency on the crate), and `RelayClient` (one instance and one token; the host wraps it in its own `Relay` to change the token or to route across instances). It depends on `ductkit-relay` and `ductkit-relay-proto`, not on `ductkit-engine`, so its normal dependencies have no `tokio-postgres` and no `deadpool`. Its tests hold the end-to-end test and the benchmark (`tests/benchmark.rs`, ignored by default). They use `ductkit-relay-pool`, and the end-to-end test uses `ductkit-engine` (both are dev-dependencies).
- `crates/agent` (package `ductkit-agent`) — the agent (`Agent::new(config, transport)`, `start`), its config, the Postgres login, the rules and cancel, and the thin binary `ductkit-agent <config.toml>`.

The Postgres tests of the agent and the relay client need Docker (`testcontainers`, images `postgres:14` and `postgres:18`).

The Stripe mock crates:

- `crates/stripe-schema` (package `ductkit-stripe-schema`) — the Stripe API versions, their vendored OpenAPI specs (`openapi/`), and the Rust types generated from them (`src/generated/`, shapes shared between versions).
- `crates/stripe-codegen` (package `ductkit-stripe-codegen`) — generates `stripe-schema`'s `src/generated/` from the specs.
- `crates/stripe-world` (package `ductkit-stripe-world`) — the simulated Stripe world: the truth log of every object's states, the internal types with their per-version renderers, the type registry, the flows (each a declared sequence of steps and events), scheduled tasks, the random generator and its history, world time, named random streams and IDs, and the behaviour claims behind the assumption report.
- `crates/stripe-mock` (package `ductkit-stripe-mock`) — the mock server and test fixture: config, the `MockStripe` handle, a read-only HTTP API whose routes come from the world's type registry, and signed webhook delivery to destinations, sent and retried on simulated time by `step`/`advance_to`. Its feature `validate-payloads` (on in its own tests) checks every 2xx body and every delivered body against the served version's spec. Its acceptance suite (`tests/acceptance/`) runs a naive and a careful sync consumer through one faulty run, plus one test per hazard.

The mock's behaviour tags generate `docs/stripe-mock-v2-assumptions.md` (what is assumed, calibrated, or a known deviation); `tests/assumptions.rs` fails when it is stale. Raw Stripe payloads backing calibration rows live in `crates/stripe-schema/fixtures/calibration/` (see its README); `tests/registry.rs` compares the mock's rendering with them.

The first Stripe mock (v1) was removed; it is preserved at git tag `stripe-mock-v1`.

- `crates/sync-mapping` (package `ductkit-sync-mapping`) — the mapping of the sync engine: which table holds each Stripe object type, and which column holds each field or system column. It does no I/O. `check_mapping` (stage 1) checks the mapping against the Stripe spec of its API version and gives a `Report` and a `ResolvedMapping` (the tables with no error). `ResolvedMapping::check_database` (stage 2) checks a `Catalog` against it; the engine runs `CATALOG_QUERY` (one jsonb value) and parses it with `Catalog::from_json`. `ResolvedMapping::ddl` generates DDL, which the engine never runs. Each `Finding` has a stable code (M… for stage 1, D… for stage 2), a text form (`Display`) and a structured form (`Serialize`). It reads the specs through `ductkit_stripe_schema::walk`. Its test `tests/catalog_postgres.rs` needs Docker.
- `crates/stripe-client` (package `ductkit-stripe-client`) — the Stripe client of the sync engine: the layer between the engine's work and the host's `StripeApi` adapter (`StripeApi`, `StripeApiExt` and their types are here). `StripeClient` sends each `GET` through the rate limiter at a fixed path for its `Scope` (platform or connected account, and the kind of work: event poll, entity fetch, backfill or sweep of a `Resource`), classifies each response (`Outcome` for the limiter, retry or not), retries with full jitter, and returns each object with all its lists complete (sub-lists are listed again from their `url`; includable lists are expanded). A static table of resources (`Resource::spec`) holds the routes, filters and lists of each API version; `tests/table.rs` checks it against the vendored specs. `ClientConfig` (TOML example: `config.example.toml`) holds the version, the limiter configuration (its shape is checked) and the retry settings; `StripeClient::follow` applies changes from a `watch` channel. It depends on `ductkit-observer`. `new` and `follow` take an `Emitter<ClientEvent>`. The client gives `events.map(ClientEvent::Limiter)` to its limiter. In async code it sends with `send_and_wait` (`Retry`, `GaveUp`, `Unauthorized`, `AccountInvalid`). In synchronous code it sends with `send`. `StripeClient::close_and_wait` stops the task of `follow` and closes the limiter. Its tests use a scripted adapter and paused Tokio time, and `tests/mock.rs` runs the client against the Stripe mock over HTTP. The engine does not make a client yet.
- `crates/ratelimit` (package `ductkit-ratelimit`) — the rate limiter for the engine's Stripe requests. It is a generic library and knows nothing about Stripe. A scheduling tree decides which waiting request goes next: each node has a policy (`priority`, `weighted` with stride scheduling, or `deadline`), and a node with a template makes dynamic children at run time. Named limits decide when a request can go: token buckets and concurrency limits, fixed or made from key-prefix templates, with AIMD. The caller gets a `Permit` from `Limiter::acquire` and gives an `Outcome` to `Permit::finish`. The limiter has circuit breakers, node backoffs and retry budgets. It depends on `ductkit-observer`. It sends each `LimiterEvent` with `send` to the `Emitter<LimiterEvent>` of `Limiter::new` or `Limiter::follow`. A user that does not want the events uses `ductkit_observer::Ignore`. `Limiter::close_and_wait` stops its driver task and the task of `follow`. Then each `acquire` returns `AcquireError::Closed`. `Limiter::reconfigure` and `Limiter::follow` (a `watch` channel) change the configuration at run time. The state is behind one mutex, and one driver task grants the requests. The tests use the paused Tokio time. The Stripe client uses it; the engine does not use it directly yet.

The sync engine has no design document yet.

Packages are prefixed `ductkit-` (a bare `core` would clash with Rust's built-in `core` crate); directory names stay short.

## Design docs

Specs live in `docs/`. The Stripe mock's design is `docs/2026-12-06-stripe-mock-v2-design.md`; read it before working on the mock or on sync tests. The relay's design (the host trait `Relay`, `RelayExt` and the session pool, the transport traits, the relay, the token and the secure channel, the agent) is `docs/2026-12-07-relay-design.md`; read it before working on a relay crate. The design of the rate limiter for the engine's Stripe requests (a generic library, `crates/ratelimit`) is `docs/2026-12-12-rate-limiter-design.md`; read it before working on that crate. The design of the Stripe client (`crates/stripe-client`) is `docs/2026-12-12-stripe-client-design.md`; read it before working on that crate. The design of the observer and the relay pool (`crates/observer`, `crates/relay-pool`, the events of the engine, the Stripe client and the limiter, `close_and_wait` and the shutdown and drain of the events) is `docs/2026-12-13-observer-design.md`; read it before working on the events of any crate or on the relay pool. The design of the supervision tree (`crates/supervisor`, `Engine::new` and `Engine::start`, the tree of the engine, the health of a resource, the `clippy.toml` rule for tasks) is `docs/2026-12-14-supervisor-design.md`; read it before working on the supervisor, on the engine, or on code that starts a task.

## Commands

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

Regenerate the generated Stripe code from the vendored OpenAPI specs (`crates/stripe-schema/openapi/README.md`):

```sh
DUCTKIT_REGEN=1 cargo test -p ductkit-stripe-schema --test generated_fresh
```

Regenerate the assumption report after changing a behaviour tag or claim:

```sh
DUCTKIT_REGEN=1 cargo test -p ductkit-stripe-mock --test assumptions
```

The start-up timing test (30 days of busy history in under 10 s) is ignored by default and must be run in release (in a debug build it fails, saying so):

```sh
cargo test -p ductkit-stripe-mock --release --test perf -- --ignored
```

The relay benchmark (design section 11: one large `COPY` through the in-memory and TCP transports, compared with a direct connection) is ignored by default, needs Docker, and prints a table:

```sh
cargo test -p ductkit-relay-client --release --test benchmark -- --ignored --nocapture
```

Run `cargo fmt --all` and `cargo clippy` before committing; keep clippy warning-free.

## Conventions

- Shared metadata (version, edition, license, repository) lives in the root `[workspace.package]`; crates inherit it with `*.workspace = true`.
- Declare dependency versions once in the root `[workspace.dependencies]` and reference them from crates with `dep.workspace = true`.
- New crates: `cargo new --lib --vcs none --name ductkit-<name> crates/<name>`, then switch its metadata to workspace inheritance.
- Keep logic in libraries; binaries should stay thin.
- Start each task as a child of a `Supervisor` or a `DynamicSupervisor`, or behind the `close_and_wait` of a resource. For each other call that starts a task, put `#[expect(clippy::disallowed_methods, reason = ...)]` on its statement.
