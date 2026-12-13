# CLAUDE.md

Guidance for Claude Code when working in this repository.

## Project

`ductkit/engine` — a Rust (edition 2024) Cargo workspace. All crates live under `crates/` and are picked up automatically by the `crates/*` member glob.

The workspace has thirteen crates: the sync engine, the Stripe client (design: `docs/2026-12-12-stripe-client-design.md`), the sync mapping (design: `docs/2026-12-11-sync-mapping-design.md`), the rate limiter (design: `docs/2026-12-12-rate-limiter-design.md`), the five relay crates (design: `docs/2026-12-07-relay-design.md`), and the four crates of the Stripe mock, which is being rebuilt (design: `docs/2026-12-06-stripe-mock-v2-design.md`, section 4).

- `crates/engine` (package `ductkit-engine`) — the sync engine. It is scaffolding only. It has four traits that the host implements: `ConfigProvider` gives a `watch` channel of the current `Config`, `Observer` receives each `Event` (for logging, the audit trail and billing), `Relay` gives the agents that reach the customer's Postgres, and `StripeApi` sends the engine's Stripe requests. `StripeApi` and its types live in `ductkit-stripe-client`; the engine re-exports them. The engine has no store of secrets: each adapter holds its own (the relay its token or the Postgres credentials, the Stripe adapter the API key). The engine makes each `StripeRequest` (method, path, `ApiVersion`, optional connected account, headers, body); the adapter adds the API key, `Stripe-Version` and the account header, and sends it. `StripeApiExt::request` (automatic for each `StripeApi`) turns a response that is not 2xx into a typed `ApiError` (`ApiErrorKind`, the fields of Stripe's `error` object, `Stripe-Should-Retry`, `Stripe-Rate-Limited-Reason`, `is_retryable`). Neither the adapter nor `request` retries: the retries belong to the Stripe client (`crates/stripe-client`), built on top. `RelayExt` (automatic for each `Relay`) does the secure channel and the Postgres login; `RelayExt::make_pool(config)` makes a `RelayPool` of these sessions (`deadpool`, a reset on return, warm sessions). Its `PoolConfig` holds the Postgres config, the observer and the pool settings, and the pool sends the relay events to that observer. `Engine::new` takes the four implementations, and `Engine::start` runs until its `CancellationToken` is cancelled.

The relay crates:

- `crates/relay-proto` (package `ductkit-relay-proto`) — `AgentId`, the transport traits (`Connection`, `Transport`, `Listener`), the in-memory transport (`memory`), the frames, the token and its keys, and the secure channel (`SecureStream`, Noise `NNpsk0`).
- `crates/relay-transport` (package `ductkit-relay-transport`) — the TCP transport (TLS 1.3, HTTP/2 with `h2`, `PING` keep-alive, HTTP proxy), behind the default feature `tcp`. WebSocket and QUIC are not written yet.
- `crates/relay` (package `ductkit-relay`) — the relay server (`RelayServer`, `TokenStore`, `AgentEvents`, `StaticTokens`) and the thin binary `ductkit-relay <config.toml>`. It does not depend on `ductkit-engine`.
- `crates/relay-client` (package `ductkit-relay-client`) — the `Relay` implementations: `LocalRelay`, its direct access mode `LocalRelay::in_memory` (the customer gives us the database credentials; a private relay server and an agent run in the engine process, with no network between them; behind the feature `direct-access`, off by default, which the crate's own tests turn on through a dev-dependency on the crate), and `RelayClient` (one instance and one token; the host wraps it in its own `Relay` to change the token or to route across instances). Its tests hold the end-to-end test and the benchmark (`tests/benchmark.rs`, ignored by default).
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
- `crates/stripe-client` (package `ductkit-stripe-client`) — the Stripe client of the sync engine: the layer between the engine's work and the host's `StripeApi` adapter (`StripeApi`, `StripeApiExt` and their types are here). `StripeClient` sends each `GET` through the rate limiter at a fixed path for its `Scope` (platform or connected account, and the kind of work: event poll, entity fetch, backfill or sweep of a `Resource`), classifies each response (`Outcome` for the limiter, retry or not), retries with full jitter, and returns each object with all its lists complete (sub-lists are listed again from their `url`; includable lists are expanded). A static table of resources (`Resource::spec`) holds the routes, filters and lists of each API version; `tests/table.rs` checks it against the vendored specs. `ClientConfig` (TOML example: `config.example.toml`) holds the version, the limiter configuration (its shape is checked) and the retry settings; `StripeClient::follow` applies changes from a `watch` channel. Its tests use a scripted adapter and paused Tokio time, and `tests/mock.rs` runs the client against the Stripe mock over HTTP. The engine does not make a client yet.
- `crates/ratelimit` (package `ductkit-ratelimit`) — the rate limiter for the engine's Stripe requests. It is a generic library and knows nothing about Stripe. A scheduling tree decides which waiting request goes next: each node has a policy (`priority`, `weighted` with stride scheduling, or `deadline`), and a node with a template makes dynamic children at run time. Named limits decide when a request can go: token buckets and concurrency limits, fixed or made from key-prefix templates, with AIMD. The caller gets a `Permit` from `Limiter::acquire` and gives an `Outcome` to `Permit::finish`. The limiter has circuit breakers, node backoffs and retry budgets, and it sends `LimiterEvent`s. `Limiter::reconfigure` and `Limiter::follow` (a `watch` channel) change the configuration at run time. The state is behind one mutex, and one driver task grants the requests. The tests use the paused Tokio time. The Stripe client uses it; the engine does not use it directly yet.

The sync engine has no design document yet.

Packages are prefixed `ductkit-` (a bare `core` would clash with Rust's built-in `core` crate); directory names stay short.

## Design docs

Specs live in `docs/`. The Stripe mock's design is `docs/2026-12-06-stripe-mock-v2-design.md`; read it before working on the mock or on sync tests. The relay's design (the engine's `Relay` and `RelayExt` traits, the transport traits, the relay, the token and the secure channel, the agent) is `docs/2026-12-07-relay-design.md`; read it before working on a relay crate. The design of the rate limiter for the engine's Stripe requests (a generic library, `crates/ratelimit`) is `docs/2026-12-12-rate-limiter-design.md`; read it before working on that crate. The design of the Stripe client (`crates/stripe-client`) is `docs/2026-12-12-stripe-client-design.md`; read it before working on that crate.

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
