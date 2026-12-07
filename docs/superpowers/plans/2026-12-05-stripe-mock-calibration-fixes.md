# Stripe Mock Calibration Fixes Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the Stripe mock behave as the sandbox run of 2026-12-05 found real Stripe to behave, with tests that pin each calibrated behaviour.

**Architecture:** The truth log stays one entry per mutation. Three engine additions carry most findings: a rule for which event types carry `previous_attributes`, events with no mutation of their own (`invoice.upcoming`, `balance.available`, `capability.updated`, thin-only types), and a "Stripe background" queue (`charge.updated` 3 s after a charge, the refund update pair, the draft hour). "Event objects show the state at the end of the request" is modelled by composing a request's changes to one object into one mutation that announces several events.

**Tech Stack:** Rust 2024, the existing crate `crates/stripe-mock`; no new dependencies.

**Spec:** `docs/stripe-mock-calibration.md` (rows) and `docs/stripe-mock-calibration-log.md` (details). `docs/stripe-mock-spec.md` (now preserved at git tag `stripe-mock-v1`) is corrected in Task 10.

## Global Constraints

- Only rows marked **Differs**, and new findings in the log, change the mock. "Match" and "not seen" change nothing; the rare-fault settings stay (decision of 2026-12-05).
- Objects are still built from the generated types. A finding the pinned schema cannot express (legacy `plan`, `quantity`, `source`; a `null` where the schema has no null) is recorded as not applied, not forced.
- Sandbox-specific values stay the mock's own: country fees (K.1), the dispute fee amount, the sandbox retry timings (F.7), `v0` signatures.
- The mock stays US/USD-shaped and read-only; automatic payouts keep their lifecycle (only manual payouts were calibrated).
- `cargo fmt --all` and `cargo clippy --workspace --all-targets -- -D warnings` stay clean; `cargo test --workspace` passes.

## Review Focus

- A consumer that reads `previous_attributes` on `invoice.paid` or `invoice.finalized`: it is now absent; the diff is on `invoice.updated`.
- A test that pays an invoice and reads `charge.balance_transaction` at once: it is `null` until the background update 3 s later, also while generation is off.
- A renewal read less than an hour after the period end: the invoice is still a draft.
- A deleted customer: its payment methods still name it, and its open invoices stay open; a later retry must not touch them.
- A thin event whose `related_object.id` is `null` (discounts) or whose type has no snapshot twin.

---

## Task 1: Event projection

**Files:** `src/engine/events.rs`, `src/engine/mod.rs`, `src/api/events_v1.rs`, `src/api/events_v2.rs`, `src/delivery/*`; tests `tests/calibration_events.rs` (new), `tests/events_v1.rs`, `tests/events_v2.rs`.

- [ ] D.4: `previous_attributes` (and thin `changes`) only on `*.updated`, plus `credit_note.voided`, `subscription_schedule.canceled`, `subscription_schedule.aborted`, `transfer.reversed`, `charge.refunded`, `payment_method.detached`. Every other type: absent.
- [ ] D.7: snapshot-only types (`account.application.authorized`, `account.application.deauthorized`, `payment.created`, `invoice.upcoming`); thin-only types are any type starting `v1.` or `v2.`.
- [ ] D.6 / D.9 / F.1: stored `context` is `{platform}/{account}` for a connected account; a thin event read through the API has the platform's ID as `context` for the platform's own; deliveries carry the bare account ID (thin: none for the platform). Thin full events serialize `changes: null` and `data: null`.
- [ ] D.5 / D.8: `request.id` (`req_` + 14) per action instant for API-caused changes, `null` for time-driven ones; thin `reason {type: request, request {id, idempotency_key}}` likewise.
- [ ] D.10: a discount's thin `related_object` is `{id: null, type: "discount", url: "/v1/customers/{cus}/discount"}`.
- [ ] `Engine::emit_event(EventSpec)`: an event with a given `data.object`, anchored to a stored object, with no mutation.
- [ ] Running balances per scope and currency (available, pending), kept by `record`, and `balance.available` emitted once per scope and instant when the available balance changes (B.7, C.4).
- [ ] E.3 / E.4: unknown event cursor is 404 `resource_missing`; `type` accepts a trailing `.*`; `type` with `types` is a 400.

## Task 2: Payments

**Files:** `src/generate/payments.rs`, `src/model/payments.rs`, `src/generate/mod.rs`; tests `tests/payments_flow.rs`, `tests/payments_actions.rs`, `tests/disputes.rs`, `tests/payment_methods.rs`, `tests/calibration_payments.rs` (new).

- [ ] L.1: a payment intent is created `requires_payment_method` with `payment_method: null`.
- [ ] A.13: a one-off payment never attaches a card: the customer's attached card if it has one, else a new unattached one (no event).
- [ ] B.6 / C.1: a succeeded charge is created with `balance_transaction: null` (and `application_fee`, `transfer` unset); 3 s later a background step sets them and sends `charge.updated`. The step runs while generation is off, like settlement.
- [ ] A.14 / C.2: a refund's balance transaction is `pending` until its charge's has settled; 1 s after `refund.created`, `charge.refunded`: `refund.updated` and `charge.refund.updated` (`destination_details.card.reference_status` `pending → available`, `reference` set).
- [ ] A.18 / K.2: a won dispute announces `charge.dispute.funds_reinstated` before `charge.dispute.closed`; its reinstatement has fee 0 and is `pending`; evidence also sends thin-only `v1.charge.dispute.under_review`.
- [ ] M.1: `card.checks.cvc_check: "pass"`.

## Task 3: Invoices and amounts

**Files:** `src/generate/billing.rs`, `src/model/invoice.rs`, `src/model/amounts.rs`, `src/model/discounts.rs`, `src/model/customer.rs`; tests `tests/invoices.rs`, `tests/invoice_items.rs`, `tests/tax_rates.rs`, `tests/calibration_billing.rs` (new).

- [ ] A.9 / C.12: every invoice change sends `invoice.updated` (with the diff) before its named event. A one-off invoice: `invoice.created` (empty draft) first, then per line `invoiceitem.created` and `invoice.updated` (and thin-only `v1.invoice.line_item_added`).
- [ ] A.9: finalizing creates the payment intent (`payment_intent.created`) and the open invoice payment; paying confirms it.
- [ ] A.11 / B.11: voiding sends `invoice.updated`, `invoice.voided`, then `payment_intent.canceled`; the invoice payment stays `open`.
- [ ] H.11 / K.10: invoice lines list newest first, embedded and in the sub-list.
- [ ] K.4: the discount's rounding remainder goes one unit at a time to the lines from the last backwards. K.6: tax uses the exact percentage. K.7: `taxability_reason: not_available`. Decision 40: a subscription invoice carries its rate in `default_tax_rates`. K.8: archiving a tax rate rewrites its copies in subscriptions and draft invoices, silently.
- [ ] B.1: `customer.next_invoice_sequence` is gone (invoice numbers count the customer's finalized invoices). New: `customer.currency` set at the first invoice and `customer.delinquent` on a failed renewal, each with `customer.updated`.
- [ ] S.d: `invoice.webhooks_delivered_at` is set by a background step 5 s after the invoice's last change, with no event.

## Task 4: Subscriptions

**Files:** `src/generate/subscriptions.rs`, `src/model/subscription.rs`; tests `tests/subscription.rs`, `tests/subscriptions.rs`, `tests/billing_cycle.rs`, `tests/calibration_billing.rs`.

- [ ] A.4 / D.2: a start is one instant. Paid: the payment events, `customer.updated` (currency, first invoice only), the invoice created already `paid` (`invoice.created`, `invoice.finalized`, `invoice.paid`, `invoice.payment_succeeded`), `invoice_payment.paid`, then `customer.subscription.created` already `active`, last. Failed: the invoice created `open` (`invoice.created`, `invoice.finalized`, `invoice.payment_failed`) and the subscription `incomplete`.
- [ ] A.5 / C.5: a renewal sends `invoice.upcoming` (the draft without `id`, snapshot only), `invoice.created` (draft), `customer.subscription.updated` (items and `latest_invoice`, one mutation); one hour later the invoice is finalized and paid in one instant (`invoice.updated`, `invoice.finalized`, `invoice.paid`, `invoice.payment_succeeded` from one mutation showing `paid`).
- [ ] A.6 / A.7: a failed renewal adds `customer.updated` (`delinquent`), `customer.subscription.updated` (`past_due`), `invoice.updated` (`next_payment_attempt`); recovery clears `delinquent`. End of dunning: `customer.subscription.deleted` with `cancellation_details.reason: payment_failed`; the invoice stays `open` with `auto_advance: false`, the customer `delinquent`.
- [ ] A.23 / decision 39: after a cancellation the subscription's `discounts` empties and the discount is deleted, both with no event.
- [ ] A.3: deleting a customer sends `customer.deleted` first; each live subscription's draft invoices become `uncollectible` (`invoice.updated`, `invoice.marked_uncollectible`), then `customer.subscription.deleted`; its schedule is canceled silently. Payment methods, pending items, open invoices and hand-made drafts are left alone.

## Task 5: Checkout

**Files:** `src/generate/checkout.rs`, `src/model/checkout.rs`; test `tests/checkout.rs`.

- [ ] Payment mode pays with a new unattached card. Subscription mode: `payment_intent.created`, `charge.succeeded`, `payment_method.attached`, `payment_intent.succeeded`, the four invoice events, `customer.subscription.created`, `checkout.session.completed`, `invoice_payment.paid`; the card is the subscription's `default_payment_method`. A zero total reads `payment_status: paid`.

## Task 6: Discounts, coupons, credit notes, schedules

**Files:** `src/generate/discounts.rs`, `billing_catalog.rs`, `credit_notes.rs`, `schedules.rs`; tests `tests/discounts.rs`, `tests/billing_catalog.rs`, `tests/credit_notes.rs`, `tests/subscription_schedules.rs`.

- [ ] B.3 / A.21: a redemption sends `coupon.updated`, then `promotion_code.updated`, before `customer.discount.created`. K.5: an `amount_off` coupon is never put on a subscription of another currency.
- [ ] A.20: deleting a coupon sends only `coupon.deleted`; its codes turn inactive and its live discounts are removed, silently. A.23: a `repeating` end sends `customer.discount.deleted`; the subscription's `discounts` empties silently.
- [ ] A.25 / K.9 / B.16: order `invoice.updated` then `credit_note.created` / `credit_note.voided`; post-payment `refund.created`, `charge.refunded`, `invoice.updated`, `credit_note.created`. A note is made by amount (no line items) or by lines (as before), 50/50, `lines` on the control action. A pre-payment note or its void updates the open payment intent's `amount` and the invoice payment's `amount_requested` at once, silently.
- [ ] A.26–A.28: a scheduled subscription starts `active` with a draft first invoice paid an hour later; a phase change is silent on the schedule; `subscription_schedule.expiring` 7 days before the last phase ends; release sends `subscription_schedule.updated` and `.released`; a canceled schedule is announced after its subscription.

## Task 7: Connect

**Files:** `src/model/account.rs`, `src/model/connect.rs`, `src/generate/connect.rs`, `src/engine/mod.rs`, `src/api/accounts.rs`; tests `tests/connect_*.rs`, `tests/external_accounts.rs`, `tests/payouts.rs`, `tests/charge_patterns.rs`, `tests/application_fees.rs`, `tests/calibration_connect.rs` (new).

- [ ] J.8: `acct_` + 16. J.4: `controller` per kind; `external_accounts` on every kind.
- [ ] A.35 / A.36 / D.11: `capability.updated` ×2 for Express, Custom and v2 at connect; a v2 account's thin events are `v2.core.account.created`, `v2.core.account[identity].updated`, `[defaults].updated`, `[configuration.{c}].updated`, `[configuration.{c}].capability_status_updated`, and `v2.core.account[identity].updated` on update, with `?include=` URLs.
- [ ] A.37 / B.15: the new default bank account is created before the old one is updated; the embedded list change sends `account.updated`. A.29: a failed payout sets its bank account `errored` (`account.external_account.updated`).
- [ ] A.32 / B.13: `payment.created` for a `py_` payment. K.2: the account side of a fee refund is `adjustment` / `fee`. H.14: a `py_` payment's `source_transfer` stays an ID.
- [ ] J.1 / I.5 / G.*: v1-created accounts are not in `/v2/core/accounts` (retrieve: `account_not_yet_compatible_with_v2`); a disconnected or unknown account is `account_invalid` (`api_error`) on `/v1/accounts/{id}` too; `Stripe-Account` is ignored on v2; differing headers use `Stripe-Context`; `/v2/core/accounts` in a connected scope is empty; `/v1/webhook_endpoints` there is an error; persons take `relationship[...]` filters.

## Task 8: Lists and reads

**Files:** `src/api/list.rs`, `src/api/resources.rs`, `src/api/mod.rs`; tests `tests/api_*.rs`, `tests/calibration_api.rs` (new).

- [ ] H.1: `limit` 0 is the default and above 100 is 100. H.9: `/v1/payment_methods` needs no `customer`. H.8: a filter naming an unknown parent (`refunds?charge=`) is 404; `customers?email`, `prices?product`, `subscriptions?price` exist. I.2: a deleted external account's retrieve is a 400 saying it was deleted.
- [ ] `GET /v1/balance`; `GET /v1/accounts/{id}/capabilities[/{cap}]` and `/v1/account/capabilities/{cap}`.

## Task 9: Delivery and config

**Files:** `src/config.rs`, `src/delivery/*`, `src/api/destinations.rs`; tests `tests/delivery*.rs`, `tests/destinations.rs`.

- [ ] F.6: `response_timeout` default `30s`. F.10: `User-Agent: Stripe/1.0 (+https://stripe.com/docs/webhooks)` and `Stripe/2.0`. F.2 / F.3: the event-destination view names `self` / `other_accounts` and lists a pattern's types one by one.

## Task 10: Docs and the whole suite

- [ ] Correct `docs/stripe-mock-spec.md` (at git tag `stripe-mock-v1`; sections 4–9, 14, 17) and add an "Applied to the mock" section to `docs/stripe-mock-calibration.md` listing what was applied, what was not and why.
- [ ] `cargo fmt --all`, clippy, `cargo test --workspace`.

## Not applied (recorded in the calibration doc)

Legacy fields the schema lacks (M.1); `v0` signatures and sandbox retry timings (F.7, F.10); country fees (K.1); manual payouts (A.29, K.3); direct refunds of `py_` payments (J.6); product deletion (I.7); trials, setup intents on default-card changes (C.8, C.9); non-causal `created` (S.b); customer-level discounts are kept although the API cannot make them (B.2); thin-only types whose resource the mock does not serve (`v2.core.account_person.*`, `v2.money_management.*`, `v2.signals.*`, `v1.person.relationship_changed`).
