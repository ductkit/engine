# CLAUDE.md

Guidance for Claude Code when working in this repository.

## Project

`ductkit/engine` — a Rust (edition 2024) Cargo workspace. All crates live under `crates/` and are picked up automatically by the `crates/*` member glob.

- `crates/stripe-mock` (package `ductkit-stripe-mock`) — the Stripe mock test fixture; see `docs/stripe-mock-spec.md`.

The sync engine is not built yet: an earlier implementation was removed, and it is being re-specified and rebuilt from `docs/2026-12-02-sync-engine-architecture-design.md`.

Packages are prefixed `ductkit-` (a bare `core` would clash with Rust's built-in `core` crate); directory names stay short.

## Design docs

Specs live in `docs/`. The Stripe mock test fixture (crate `crates/stripe-mock`) is specified in `docs/stripe-mock-spec.md`; read it before working on the mock or on sync tests. The sync engine's design is `docs/2026-12-02-sync-engine-architecture-design.md`.

## Commands

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

Regenerate the Stripe types in `crates/stripe-mock/src/stripe/generated/` from the vendored OpenAPI spec (`crates/stripe-mock/openapi/spec3.json`), and the older API versions' schema tables in `crates/stripe-mock/src/versions/shapes/` from their specs (`crates/stripe-mock/openapi/README.md`):

```sh
DUCTKIT_REGEN=1 cargo test -p ductkit-stripe-mock --test openapi_codegen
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
