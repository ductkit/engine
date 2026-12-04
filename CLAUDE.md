# CLAUDE.md

Guidance for Claude Code when working in this repository.

## Project

`ductkit/engine` — a Rust (edition 2024) Cargo workspace. All crates live under `crates/` and are picked up automatically by the `crates/*` member glob.

- `crates/core` (package `ductkit-core`, imported as `ductkit_core`) — library with the core logic. Other crates depend on it.
- `crates/sync` (package `ductkit-sync`) — the `sync` CLI binary, built on `ductkit-core`.
- `crates/stripe-mock` (package `ductkit-stripe-mock`) — the Stripe mock test fixture; see `docs/stripe-mock-spec.md`.
- `crates/stripe-client` (package `ductkit-stripe-client`) — the HTTP implementation of core's `StripeApi` port (reqwest, rustls); tested against the Stripe mock.
- `crates/stripe-schema` (package `ductkit-stripe-schema`) — committed field index of the pinned Stripe spec (`lookup` checks that a field path exists and what type it has); generated from the vendored OpenAPI spec, no dependency on the mock crate.
- `crates/store-sqlite` (package `ductkit-store-sqlite`) — SQLite implementations of the engine's datastore, lock and notification-store ports.

`ductkit-core` is laid out as `rules` (pure correctness rules), `ports` (the traits the engine calls: Stripe, secrets, configuration, observer, control, target, datastore, lock, notifications), `fakes` (in-memory implementations of every port), `contract` (suites a real implementation of a port must pass), `state` (key layout, tombstones, pipeline state, generations and pass state), `mapping` (mapping validation and row projection), `settings` and `engine` (the lease keeper, throttle, pollers, worker, backfiller, supervisor, status and control), plus `caching` wrappers for secrets and configuration. `fakes` and `contract` are compiled only for tests or with the `test-util` feature, so other crates enable `ductkit-core`'s `test-util` feature (as a dev-dependency) to use them.

Packages are prefixed `ductkit-` because bare `core` clashes with Rust's built-in `core` crate; directory names stay short.

## Design docs

Specs live in `docs/`. The Stripe mock test fixture (crate `crates/stripe-mock`) is specified in `docs/stripe-mock-spec.md`; read it before working on the mock or on sync tests.

## Commands

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

Regenerate the Stripe types in `crates/stripe-mock/src/stripe/generated/` from the vendored OpenAPI spec (`crates/stripe-mock/openapi/spec3.json`):

```sh
DUCTKIT_REGEN=1 cargo test -p ductkit-stripe-mock --test openapi_codegen
```

Regenerate the Stripe schema index in `crates/stripe-schema/index/` from the same spec:

```sh
DUCTKIT_REGEN=1 cargo test -p ductkit-stripe-schema --test index_codegen -j 4
```

Run the standalone Stripe mock (flags and control API: `docs/stripe-mock-spec.md` sections 3 and 11):

```sh
cargo run -p ductkit-stripe-mock -- serve --config mock.toml
cargo run -p ductkit-stripe-mock -- check --config mock.toml   # validate a config only
```

Run `cargo fmt --all` and `cargo clippy` before committing; keep clippy warning-free.

## Conventions

- Shared metadata (version, edition, license, repository) lives in the root `[workspace.package]`; crates inherit it with `*.workspace = true`.
- Declare dependency versions once in the root `[workspace.dependencies]` and reference them from crates with `dep.workspace = true`.
- New crates: `cargo new --lib --vcs none --name ductkit-<name> crates/<name>`, then switch its metadata to workspace inheritance.
- Keep logic in libraries; binaries should stay thin.
