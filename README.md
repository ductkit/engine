# engine

The ductkit engine, organised as a multi-crate Rust workspace.

## Layout

| Crate | Kind | Purpose |
|-------|------|---------|
| [`ductkit-stripe-mock`](crates/stripe-mock) | library and binary | Stateful Stripe API mock for testing sync |

The sync engine itself is not built yet; its design is in `docs/`.

## Docs

- [Stripe mock v2 design](docs/2026-12-06-stripe-mock-v2-design.md): the stateful Stripe API and webhook mock used to test sync. The first mock and its spec are preserved at git tag `stripe-mock-v1`.
- [Stripe mock assumption report](docs/stripe-mock-v2-assumptions.md): generated; what the mock assumes, where it knowingly differs from Stripe, and what is calibrated.
- [Sync engine architecture](docs/2026-12-02-sync-engine-architecture-design.md): the engine's design.

## Getting started

Requires a recent stable Rust toolchain (edition 2024).

```sh
cargo build          # build every crate
cargo test           # run all tests
cargo run -p ductkit-stripe-mock -- serve --config mock.toml
```

## License

Dual-licensed under MIT or Apache-2.0, at your option.
