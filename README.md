# engine

The ductkit engine, organised as a multi-crate Rust workspace.

## Layout

| Crate | Kind | Purpose |
|-------|------|---------|
| [`ductkit-stripe-mock`](crates/stripe-mock) | library and binary | Stateful Stripe API mock for testing sync |

The sync engine itself is not built yet; its design is in `docs/`.

## Docs

- [Stripe mock specification](docs/stripe-mock-spec.md): the stateful Stripe API and webhook mock used to test sync.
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
