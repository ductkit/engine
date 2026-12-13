# Calibration fixtures

Raw payloads captured from a Stripe sandbox with the Stripe CLI, as evidence for rows of the calibration record (`docs/stripe-mock-calibration.md`). They are Stripe's bytes, pretty-printed, with identifiers of the sandbox replaced by placeholders of the same length: the account ID and the account fragment inside object and event IDs (`A` characters), request IDs, and idempotency keys. Do the same before committing a new fixture. Also replace any secret part of a URL, such as the part after `#` of a Checkout session's hosted-page `url`, with `A` characters of the same length, and say so in the contents below. Nothing else is edited.

## Naming

- One directory per calibration row, named by its row ID: `T.1/`, `T.3/`.
- In it, one file per payload:
  - an event is named by its type: `customer.updated.json`;
  - any other payload (a retrieved object, an error body) by what it shows: `invoiceitem_after_customer_deleted.json`, `deleted_product_404.json`.
- An event carries its own `api_version`. A payload without one (an object or an error body) was captured at `Stripe-Version: 2026-11-18.endive`, unless its directory has a `VERSION` file naming another version.

## What uses them

`rendering_matches_fixture_shapes` in `crates/stripe-mock/tests/registry.rs` makes the same thing in the mock and compares its rendering, at the fixture's version, with the fixture's top-level keys: an event's envelope, its `data` and its `data.object`; a bare object; an error body's `error`. A difference is either fixed or listed, with its reason, in that test's one list of exceptions. Every file here but this README and the `VERSION` files must be compared: the test fails on one it does not compare, so a new fixture needs its counterpart in the test.

## Contents (captured 2026-12-07, `2026-11-18.endive`)

| Row | File | What |
|---|---|---|
| T.1 | `invoiceitem_after_customer_deleted.json` | `GET /v1/invoiceitems/{id}` of a pending item after its customer was deleted |
| T.2 | `deleted_product_404.json` | the 404 body of `GET /v1/products/{id}` after the product was deleted |
| T.3 | `customer.updated.json`, `invoiceitem.created.json` | the events of a customer's first pending invoice item, in that order |
| T.4 | `customer.created.json` | a platform event, showing `context` (the platform's account ID) and no `account` |

Captured 2026-12-13, `2026-11-18.endive`:

| Row | File | What |
|---|---|---|
| T.28 | `session_expand_line_items.json` | `GET /v1/checkout/sessions/{id}?expand[]=line_items` of an unpaid session with three lines |
| T.28 | `line_items_page.json` | `GET /v1/checkout/sessions/{id}/line_items?limit=1` |
| T.28 | `line_items_expand_discounts_taxes.json` | the same sub-list with `expand[]=data.discounts` and `expand[]=data.taxes` |
| T.28 | `line_items_unknown_cursor_400.json` | the error body for a `starting_after` that names nothing |
| T.28 | `line_items_unknown_session_404.json` | the error body for a session that does not exist |
| T.28 | `line_items_both_unknown_400.json` | the error body for an unknown session with a `starting_after` that names nothing |
| T.28 | `line_items_unknown_expand_400.json` | the error body of the sub-list for `expand[]=data.nonsense` |

In `session_expand_line_items.json`, the part after `#` of the session's `url` is replaced by `A` characters of the same length, because it opens the hosted payment page of the session.

The sandbox is not a Connect platform, so no connected-account payload can be captured from it.
