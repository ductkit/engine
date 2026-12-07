# CLAUDE.md

Guidance for Claude Code when working in this repository.

## Project

`ductkit/engine` — a Rust (edition 2024) Cargo workspace. All crates live under `crates/` and are picked up automatically by the `crates/*` member glob.

The workspace has five crates. The first is the sync engine. The other four are the Stripe mock, which is being rebuilt (design: `docs/2026-12-06-stripe-mock-v2-design.md`, section 4).

- `crates/engine` (package `ductkit-engine`) — the sync engine. It is scaffolding only. It has three traits that the host implements: `ConfigProvider` and `SecretStore` give `watch` channels of the current `Config` and `Secrets`, and `Observer` receives each `Event` (for logging, the audit trail and billing). `Engine::new` takes the three implementations, and `Engine::start` runs until its `CancellationToken` is cancelled.
- `crates/stripe-schema` (package `ductkit-stripe-schema`) — the Stripe API versions, their vendored OpenAPI specs (`openapi/`), and the Rust types generated from them (`src/generated/`, shapes shared between versions).
- `crates/stripe-codegen` (package `ductkit-stripe-codegen`) — generates `stripe-schema`'s `src/generated/` from the specs.
- `crates/stripe-world` (package `ductkit-stripe-world`) — the simulated Stripe world: the truth log of every object's states, the internal types with their per-version renderers, the type registry, the flows (each a declared sequence of steps and events), scheduled tasks, the random generator and its history, world time, named random streams and IDs, and the behaviour claims behind the assumption report.
- `crates/stripe-mock` (package `ductkit-stripe-mock`) — the mock server and test fixture: config, the `MockStripe` handle, a read-only HTTP API whose routes come from the world's type registry, and signed webhook delivery to destinations, sent and retried on simulated time by `step`/`advance_to`. Its feature `validate-payloads` (on in its own tests) checks every 2xx body and every delivered body against the served version's spec. Its acceptance suite (`tests/acceptance/`) runs a naive and a careful sync consumer through one faulty run, plus one test per hazard.

The mock's behaviour tags generate `docs/stripe-mock-v2-assumptions.md` (what is assumed, calibrated, or a known deviation); `tests/assumptions.rs` fails when it is stale. Raw Stripe payloads backing calibration rows live in `crates/stripe-schema/fixtures/calibration/` (see its README); `tests/registry.rs` compares the mock's rendering with them.

The first Stripe mock (v1) was removed; it is preserved at git tag `stripe-mock-v1`.

The sync engine has no design document yet.

Packages are prefixed `ductkit-` (a bare `core` would clash with Rust's built-in `core` crate); directory names stay short.

## Design docs

Specs live in `docs/`. The Stripe mock's design is `docs/2026-12-06-stripe-mock-v2-design.md`; read it before working on the mock or on sync tests. The relay's design (the engine's `Relay` and `RelayExt` traits, the transport traits, the relay, the token and the secure channel, the agent) is `docs/2026-12-07-relay-design.md`; it is a draft.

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

Run `cargo fmt --all` and `cargo clippy` before committing; keep clippy warning-free.

## Conventions

- Shared metadata (version, edition, license, repository) lives in the root `[workspace.package]`; crates inherit it with `*.workspace = true`.
- Declare dependency versions once in the root `[workspace.dependencies]` and reference them from crates with `dep.workspace = true`.
- New crates: `cargo new --lib --vcs none --name ductkit-<name> crates/<name>`, then switch its metadata to workspace inheritance.
- Keep logic in libraries; binaries should stay thin.
