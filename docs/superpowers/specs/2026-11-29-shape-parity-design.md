# Shape parity checks: design

Status: approved · Crate: `crates/stripe-mock` · Follows the 2026-11-28 audit

## Intent

A sync that maps Stripe fields to SQL columns relies on two things the schema check can't see:
- `previous_attributes` (and thin `changes`) really describe what changed;
- every field the schema calls expandable can be expanded.

Today the first is unchecked and the second is a hand-written list that has drifted (`product.default_price` is set but its expand is a 400). This adds both checks to the busy conformance run, fixes what they find, and turns on two event faults that the busy run leaves off.

- **Goals:**
  - every `*.updated` event's `previous_attributes`, applied to `data.object`, gives the object's previous truth version;
  - thin `changes` agrees with it;
  - every type accepts each schema-expandable field one level down, except a reviewed list;
  - the busy run runs with `same_second_shuffle` and a late tail.
- **Non-goals:**
  - chained expansion (`data.latest_invoice.customer`), which is deferred as approach (B);
  - checking `previous_attributes` against real Stripe's exact nested shape. That needs a test-mode calibration, so this checks the mock's own contract.
- **Anti-goal:** an exclusion list that quietly grows to make the test pass. Each entry needs a reason that holds for real Stripe or for what the mock models.

## Approaches

- **(A) Parity one level down (picked).** `expand::allowed(t)` must cover `stripe::expandable_fields(schema of t)`, minus a reviewed list. Each item on the list is either a target the mock doesn't model (`application`, `on_behalf_of`, `default_source`, `latest_revision`, …) or a field the mock never sets. The gaps get fixed in `src/api/expand.rs`.
- **(B) Also compose chains like Stripe.** Any expandable field of an expanded object, up to 4 levels. This is a larger change to expand validation and coverage. Deferred.

## Design

1. **Reconstruction check.** A new test `previous_attributes_reconstruct_the_previous_version` in `tests/openapi_conformance.rs`, run over the busy run. For each snapshot `*.updated` event:
   - **Apply:** overlay `previous_attributes` onto `data.object`. An object merges key by key, one level deep, the way the mock diffs; anything else replaces. A `null` for a key that the previous version lacks means "absent", so it is removed.
   - **Assert:** the result equals the truth state of that object at `object_version − 1`, from the same scope's truth log.
   - **Assert:** every key of `previous_attributes` names a field that changed, so no key is reported spuriously.
   - **Thin:** for the paired thin event (`GET /v2/core/events/{id}`):
     - `changes.before` and `changes.after` have the same keys as `previous_attributes`;
     - each `after[k]` equals `data.object[k]`;
     - each `before[k]`, applied the same way, equals the previous version's `k`.
2. **Expand parity.** A test `expand_allowlist_covers_schema_expandable_fields` (no busy run needed). For each `ObjectType` with a schema, each name in `expandable_fields(schema)` must be accepted by `expand::validate` as a retrieve path, unless it is on a reviewed list with a reason. Each reason is one of:
   - an unmodelled target;
   - a platform-scope `account`, already handled;
   - a field the mock never sets, already listed in the busy run's `never_set`.

   The test is a GET with `expand[]=<field>` against a fixture object: 200, not a 400. It fails today for `product.default_price` and `line_item.discounts` / `subscription`. Those get added to `allowed()`, and the busy run's existing coverage check then requires them to actually expand.
3. **Faults in the busy run.** Add `[events] same_second_shuffle = true` and `late_tail = { probability = 0.01, min = "30s", max = "10m" }` to `busy_config`. Nothing else changes, because quiesce makes every event visible before the checks.

**Left to the builder:**
- the exact exclusion list and its reasons;
- how `line_item.discounts` / `subscription` expand, which follows the existing `invoice.discounts` and `parent.subscription_details.subscription` code;
- if a check finds a mock bug other than the expand gaps (for example a removed field missing from `previous_attributes`), fix it in `src/` with a regression test and note it in this doc. Do not exclude it.
