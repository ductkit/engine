# CLAUDE.md

Guidance for Claude Code when working in this repository.

## Project

`ductkit/engine` — a Rust (edition 2024) Cargo workspace. All crates live under `crates/` and are picked up automatically by the `crates/*` member glob.

The Stripe mock is being rebuilt as four crates (design: `docs/2026-12-06-stripe-mock-v2-design.md`, section 4). All four exist:

- `crates/stripe-schema` (package `ductkit-stripe-schema`) — the Stripe API versions, their vendored OpenAPI specs (`openapi/`), and the Rust types generated from them (`src/generated/`, shapes shared between versions).
- `crates/stripe-codegen` (package `ductkit-stripe-codegen`) — generates `stripe-schema`'s `src/generated/` from the specs.
- `crates/stripe-world` (package `ductkit-stripe-world`) — the simulated Stripe state: world time, named random streams, delay distributions and IDs so far.
- `crates/stripe-mock` (package `ductkit-stripe-mock`) — the mock server and test fixture: config, the `MockStripe` handle, a read-only HTTP API whose routes come from the world's type registry, and signed webhook delivery to destinations, sent and retried on simulated time by `step`/`advance_to`. Its feature `validate-payloads` (on in its own tests) checks every 2xx body and every delivered body against the served version's spec.

The first Stripe mock (v1) was removed; it is preserved at git tag `stripe-mock-v1`.

The sync engine is not built yet: an earlier implementation was removed, and it is being re-specified and rebuilt from `docs/2026-12-02-sync-engine-architecture-design.md`.

Packages are prefixed `ductkit-` (a bare `core` would clash with Rust's built-in `core` crate); directory names stay short.

## Design docs

Specs live in `docs/`. The Stripe mock's design is `docs/2026-12-06-stripe-mock-v2-design.md`; read it before working on the mock or on sync tests. The sync engine's design is `docs/2026-12-02-sync-engine-architecture-design.md`.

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

Run `cargo fmt --all` and `cargo clippy` before committing; keep clippy warning-free.

## Conventions

- Shared metadata (version, edition, license, repository) lives in the root `[workspace.package]`; crates inherit it with `*.workspace = true`.
- Declare dependency versions once in the root `[workspace.dependencies]` and reference them from crates with `dep.workspace = true`.
- New crates: `cargo new --lib --vcs none --name ductkit-<name> crates/<name>`, then switch its metadata to workspace inheritance.
- Keep logic in libraries; binaries should stay thin.
