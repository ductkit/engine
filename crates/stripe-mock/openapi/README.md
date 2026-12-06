# Vendored Stripe OpenAPI specs

One spec per API version the mock serves (`SUPPORTED_API_VERSIONS`, spec section 7.5).

| File | `info.version` | `stripe/openapi` path | Commit | Size (bytes) | SHA-256 |
|---|---|---|---|---|---|
| `spec3.json` | `2026-11-18.endive` (pinned) | `latest/openapi.spec3.json` | `0f6d4dfafe157c10df393ce8a27d00b186ab3955` | 5,190,895 | `e1fd0c9ed163b6ec53594ac30d60b251d7cef5a0ee911760bc89cdceafbe227b` |
| `spec3.2026-08-26.dahlia.json` | `2026-08-26.dahlia` | `latest/openapi.spec3.json` | `9ac29c7795ab21c7711b4bc25bb2dd739552a5fa` | 4,518,735 | `2c31317cdff103e4495b5b3501004d9ddc0af61f43b0ab819e2db392eef008f6` |
| `spec3.2025-02-24.acacia.json` | `2025-02-24.acacia` | `openapi/spec3.json` | `5a411d0d1e527229cdb4d6633197ab8009899ce6` | 6,823,874 | `1199cc3c55746cb73b7be5c67b6e41f9b30b6ac428ca6c6d5ac904fa0f7b6acd` |

Each older file is the last commit of its path before Stripe's next release: the last
schema published for that version. (`latest/` did not exist yet in the acacia era; the
repository's only spec then was `openapi/spec3.json`, which has no `/v2/` schemas.)

- `spec3.json` is the schema the mock generates its Rust types from
  (`src/stripe/generated/`), and the shape of the truth log.
- Each older spec yields a compact table of its schemas (`src/versions/shapes/`), which
  the mock uses to drop what that version does not have, and is what the conformance
  tests (`tests/api_versions.rs`) check that version's payloads against.

Do not take `spec3.json` from tag `v2602`. It is a different (older) schema and does not
match `PINNED_API_VERSION`.

## Updating the pinned spec

1. Replace `spec3.json` with the new file from `stripe/openapi`.
2. Update the size and SHA-256 in `tests/openapi_vendored.rs` and in this file.
3. Regenerate: `DUCTKIT_REGEN=1 cargo test -p ductkit-stripe-mock --test openapi_codegen`.
4. Fix whatever breaks.
5. Bump `PINNED_API_VERSION` and `docs/stripe-mock-spec.md` section 7.1. The version that
   was pinned becomes an older one: keep its spec under its versioned name and follow the
   steps below for it, with a change for every breaking difference the new version made.

## Adding an older version

1. Find the last commit of the spec before the release after the wanted version (check
   `info.version`), and save the file as `spec3.<version>.json`.
2. Add its row above and its size and SHA-256 to `tests/openapi_vendored.rs`.
3. Add the version to `SUPPORTED_API_VERSIONS` (`src/versions/mod.rs`, newest first) and
   to `TEXTS` in `src/versions/shape.rs`, and create `src/versions/shapes/<version>.json`
   holding `{}` so the crate compiles.
4. Regenerate (the command above); it fills the table in.
5. Run `cargo test -p ductkit-stripe-mock --test api_versions`. Every failure is a breaking
   difference: write a `Change` for it in `src/versions/changes.rs`, labelled with the
   release that introduced it (compare the specs of the releases in between).
6. Describe the version in `docs/stripe-mock-spec.md` section 7.5.
