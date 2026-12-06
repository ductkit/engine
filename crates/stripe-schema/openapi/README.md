# Vendored Stripe OpenAPI specs

One spec per supported Stripe API version.

| File | `info.version` | `stripe/openapi` path | Commit | Size (bytes) | SHA-256 |
|---|---|---|---|---|---|
| `2026-11-18.endive.json` | `2026-11-18.endive` | `latest/openapi.spec3.json` | `0f6d4dfafe157c10df393ce8a27d00b186ab3955` | 5,190,895 | `e1fd0c9ed163b6ec53594ac30d60b251d7cef5a0ee911760bc89cdceafbe227b` |
| `2026-08-26.dahlia.json` | `2026-08-26.dahlia` | `latest/openapi.spec3.json` | `9ac29c7795ab21c7711b4bc25bb2dd739552a5fa` | 4,518,735 | `2c31317cdff103e4495b5b3501004d9ddc0af61f43b0ab819e2db392eef008f6` |
| `2025-02-24.acacia.json` | `2025-02-24.acacia` | `openapi/spec3.json` | `5a411d0d1e527229cdb4d6633197ab8009899ce6` | 6,823,874 | `1199cc3c55746cb73b7be5c67b6e41f9b30b6ac428ca6c6d5ac904fa0f7b6acd` |

Each older file is the last commit of its path before Stripe's next release: the last
schema published for that version. (`latest/` did not exist yet in the acacia era; the
repository's only spec then was `openapi/spec3.json`, which has no `/v2/` schemas.)

Do not take a spec from tag `v2602`: it is a different (older) schema.
