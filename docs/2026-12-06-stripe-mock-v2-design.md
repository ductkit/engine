# Stripe mock v2: design

Date: 2026-12-06. Status: built (approved 2026-12-06; built 2026-12-07).

This replaces `docs/stripe-mock-spec.md` and the crate `crates/stripe-mock` (both preserved at git tag `stripe-mock-v1`). Once this design is approved, the first build step deletes both (section 16). The calibration record (`docs/stripe-mock-calibration.md` and its log) stays; this design cites its row IDs.

Every decision here is marked as one of:

- **[D]** decided by Violet in the design conversation;
- **[C]** a call made while writing, to be reviewed with this document.

Section 17 lists all of them in one place.

## 1. Purpose

The mock is a stateful fake of the Stripe API for testing the ductkit sync engine. It simulates a Stripe account with realistic activity, keeps an exact record of what happened (the truth), and serves a deliberately faulty view of it over HTTP: REST reads, two event feeds and webhooks. A sync test runs the engine against the mock and then compares the engine's target with the truth.

**Why a v2.** v1 works, but it grew in phases. API versions, OpenAPI-generated types, conformance testing and calibration were each added after the core was built, and each was settled by many small rulings. An audit on 2026-12-06 found the results: facts about one object type spread over five modules, changes that were silent by omission, endpoints exempt from faults case by case, and a quiesce that did not leave the mock safe to verify against. v2 has the same purpose and designs those capabilities in from the start.

## 2. Goals, non-goals, anti-goals

**Goals**

1. The truth is always exact, and no fault can touch it.
2. A sync engine that follows Stripe's documented contract converges on the truth; a naive one visibly does not.
3. Every payload is correct for the API version it is served at, with no version treated as primary.
4. Everything known about one object type lives in one place.
5. Every behaviour is tagged as calibrated, documented or assumed, and the list of assumptions is generated, so it can be driven to zero.
6. Adding an object type or an API version is a short written procedure, and the tests name whatever is missing.
7. A run is reproducible from its config, seed and sequence of control operations.

**Non-goals** (for the core; each can be added later)

- Object types beyond the fifteen of section 5.
- Connect money movement, the v2 Accounts API, capabilities, persons, external accounts.
- A standalone binary and an HTTP control API.
- Run export and replay, on-disk snapshots.
- Write endpoints: the Stripe-facing API is read-only.
- A verifier. The mock offers the truth; comparing a target with it belongs to the engine's tests.

**Anti-goals** (the design has failed if any of these is true)

- A test fails because of something the mock invented and Stripe would not do.
- A change to the truth has no event and nobody declared it silent.
- A read is served differently while the mock is settled than at any other time.
- A fact about a type has to be changed in more than one place.

## 3. Approaches considered

| Question | Options | Chosen | Why |
|---|---|---|---|
| Scope of the first build | everything v1 has (33 types, Connect money) / a core with growth designed in | core **[D]** | A clean structure is easier to get right on a small set, and section 15 makes growth cheap. |
| Stored shape of the truth | a version-neutral internal model / the newest version's shape, others derived | internal model **[D]** | The only option with no primary version; version differences sit in one visible place per type. |
| Form of a type's declaration | Rust module per type / data file plus code generation | Rust module **[D]** | One place per type, checked by the compiler, no second generator. |
| When a change may be silent | only with evidence / whenever plausible | evidence **[D]** | The mock is never harsher than Stripe, so a failing test means something. |
| Fault timing | two clocks split by rule / everything on simulated time | two clocks **[D]** | A real HTTP client cannot wait in simulated time. |
| Reaching a settled state | advance time until quiet / freeze time and suspend lags | advance **[D]** | The settled state is one the real world could be in, and nothing is held back. |
| Control surface | Rust handle only / handle plus binary and HTTP | handle only **[D]** | Every current consumer is a Rust test in this workspace. |
| Calibration evidence | carry over v1's record, extend by hand / build a harness | carry over **[D]** | Reuses work done; the Stripe CLI covers new questions. |
| Code layout | three crates / one crate with an import test | three crates **[D]** | The compiler enforces that faults cannot reach the truth. |

## 4. Architecture

```
ductkit-stripe-schema      vendored OpenAPI specs, generated types per version, validator
        ▲
ductkit-stripe-world       internal model, type modules, flows, task queue, truth log, clock
        ▲
ductkit-stripe-mock        views, REST, events, webhooks, faults, fault log, handle
```

Plus `ductkit-stripe-codegen`, the generator tool. Directories: `crates/stripe-schema`, `crates/stripe-world`, `crates/stripe-mock`, `crates/stripe-codegen`. **[D]**

Rules:

- Dependencies run one way: schema, world, mock.
- `world` knows nothing about HTTP, faults or webhooks.
- `mock` can read the world and call flows. It has no other way to change the truth; the world's write interface is not public.
- The truth log records what happened. Everything a consumer sees is computed from it when served.

## 5. Scope

### 5.1 Object types

| Type | ID prefix | Scope of the core | Removal | Child of |
|---|---|---|---|---|
| `customer` | `cus_` | synced | hard delete, leaves a stub | |
| `product` | `prod_` | synced | archive; hard delete when it has no prices, after which a retrieve is 404 (I.7, T.2) | |
| `price` | `price_` | synced | archive only | |
| `subscription` | `sub_` | synced | status `canceled` or `incomplete_expired`; stays retrievable | |
| `subscription_item` | `si_` | synced | hard delete | subscription |
| `invoice` | `in_` | synced | a draft hard-deletes; otherwise `void` or `uncollectible` | |
| `invoice line item` | `il_` | synced | goes with its draft or its invoice item | invoice |
| `invoiceitem` | `ii_` | **[D]** | hard delete while pending or on a draft | |
| `payment_intent` | `pi_` | **[D]** | status `canceled` | |
| `charge` | `ch_` | **[D]** | none | |
| `refund` | `re_` | **[D]** | none | |
| `payment_method` | `pm_` | **[D]** | detach (`customer: null`) | |
| `invoice_payment` | `inpay_` | **[D]** | none; stays `open` when its invoice is voided | invoice |
| `checkout.session` | `cs_test_` | **[D]** | status `expired` | |
| `account` | `acct_` | minimal **[C]** | disconnect | |

The seven synced types, payment objects, Checkout and invoice items are **[D]**. Which objects "payment objects" means is **[C]**: payment intent, charge, refund, payment method, invoice payment.

Left out of the core **[C]**: balance transactions, disputes, payouts, setup intents, coupons, promotion codes, discounts, tax rates, credit notes, subscription schedules. Consequences:

- A charge's `balance_transaction` is filled in about 3 s after it succeeds, as on Stripe (B.6), with a `txn_` ID that no endpoint serves. Expanding it is refused, on the reviewed list of section 13.3.
- `charge.disputed` is always `false`; no object carries a discount or a tax.

### 5.2 Connect **[D]**

Connect is modelled as scopes only.

- One platform and any number of connected accounts. Each is a scope with its own objects, lists and events.
- Accounts connect and disconnect, by config rates or by control operation.
- The `account` type is minimal **[C]**: enough for `GET /v1/account` and for the platform to list and retrieve its connected accounts. All connected accounts are v1 Standard accounts. Account objects live in the platform's scope.
- Events of a connected account carry `account` and `context`.
- Connecting emits `account.application.authorized`, disconnecting `account.application.deauthorized`, in the connected account's scope (A.35). Their `data.object` is the platform's application (`ca_…`, a fixed object rendered from the `application` schema), not the account. They are emitted through the no-write call of section 8.2.
- The account object itself gets no event (A.35). It is a **scope object**: its writes use the announcement `ScopeEvent`, which requires that the same step emits an `account.application.*` event in that account's scope. This is the only use of `ScopeEvent`, and it is unaffected by the silent switch. **[C]**
- After a disconnect: the account's scope answers `account_invalid` (G.2: code and type calibrated, the 403 status *assumed*); `GET /v1/accounts/{id}` answers the same and the list omits it (I.5); its generator and queued tasks are dropped; the truth of its objects stays as it was; and the account's own truth entry is a delete, so `state` shows it with the deleted marker.
- A scope is always named by an account ID, the platform's included. There is no null scope. **[C]**

### 5.3 Endpoints

All `GET`. Every other method answers a Stripe-style `invalid_request_error` saying the mock is read-only.

| Path | Filters beyond `limit`, cursors, `expand[]` |
|---|---|
| `/v1/customers`, `/{id}` | `created`, `email` |
| `/v1/products`, `/{id}` | `created`, `active` |
| `/v1/prices`, `/{id}` | `created`, `active`, `product`, `type`, `currency` |
| `/v1/subscriptions`, `/{id}` | `created`, `customer`, `price`, `status` (section 9.2) |
| `/v1/subscription_items?subscription=` (required), `/{id}` | |
| `/v1/invoices`, `/{id}` | `created`, `customer`, `subscription`, `status` |
| `/v1/invoices/{id}/lines` | |
| `/v1/invoiceitems`, `/{id}` | `created`, `customer`, `invoice`, `pending` |
| `/v1/payment_intents`, `/{id}` | `created`, `customer` |
| `/v1/charges`, `/{id}` | `created`, `customer`, `payment_intent` |
| `/v1/refunds`, `/{id}` | `created`, `charge`, `payment_intent` |
| `/v1/payment_methods`, `/{id}` | `customer`, `type` (H.9: `customer` is not required) |
| `/v1/customers/{id}/payment_methods` | `type` |
| `/v1/invoice_payments`, `/{id}` | `invoice`, `payment` |
| `/v1/checkout/sessions`, `/{id}` | `created`, `customer`, `payment_intent`, `subscription`, `status` |
| `/v1/checkout/sessions/{id}/line_items` | |
| `/v1/account` | the calling scope's account |
| `/v1/accounts`, `/{id}` | platform only; `created` |
| `/v1/events`, `/{id}` | section 9.3 |
| `/v2/core/events`, `/{id}` | section 9.4 |
| `/v1/webhook_endpoints`, `/v2/core/event_destinations` | read-only views of the configured destinations |

The mock has no tax IDs and no payment intent line items, and serves no route for them. `expand[]=tax_ids` on a customer and `expand[]=amount_details.line_items` on a payment intent (dahlia and endive only; acacia accepts the path and expands nothing) render an empty list with `has_more: false`, `total_count: 0` and the url of the sub-list (*assumed*; Stripe client design, section 6.2).

A Checkout session's line items are includable. `expand[]=line_items` on a session (`data.line_items` on the list) embeds the items in the order of the lines when the session opened, with `has_more` and the url `/v1/checkout/sessions/{id}/line_items`, and with no `total_count` (calibration T.28). It embeds at most `nested_list_page_size` items (10) (*assumed*: T.28 had three lines). That sub-list serves every item, oldest first, and pages as the other sub-lists. A cursor that names no item is 400 `resource_missing`, "No such lineitem". A path below `data.` that names no field of an item is 400 with no `code` and no `param`, "This property cannot be expanded (…)." (T.28). An unknown session is 404 `resource_missing` on `session`, but a cursor is judged first (T.28). Each item has the ID `li_` and 24 letters or digits, drawn when the session opens (T.28). Its amounts are the unit amount times the quantity, with no tax and no discount. Its `description` is the product's name, and its `price` is the whole price; `line_items.data.price.product` expands the price's product. The item's `discounts` and `taxes` are includable: each is an empty array when `expand[]` names it (T.28). Any other path below `line_items` is refused (*assumed*).

A filter is served only if the version's OpenAPI spec lists it for that path; the registry test of section 13.3 checks this. A path that a version's spec lacks answers 404 at that version (`/v1/invoice_payments` at acacia).

### 5.4 Event types

Each snapshot type has a thin twin with a `v1.` prefix, except the snapshot-only ones marked †.

- `customer.created`, `.updated`, `.deleted`
- `product.created`, `.updated`, `.deleted`; `price.created`, `.updated`
- `customer.subscription.created`, `.updated`, `.deleted`
- `invoice.created`, `.updated`, `.finalized`, `.paid`, `.payment_succeeded`, `.payment_failed`, `.voided`, `.marked_uncollectible`, `.deleted`, `.upcoming` †
- `invoiceitem.created`, `.deleted`
- `invoice_payment.paid`
- `payment_intent.created`, `.succeeded`, `.payment_failed`, `.canceled`
- `charge.succeeded`, `.failed`, `.updated`, `.refunded`, `.refund.updated`
- `refund.created`, `.updated`
- `payment_method.attached`, `.detached`
- `checkout.session.completed`, `.expired`
- `account.application.authorized` †, `.deauthorized` †

A registry test fails if a declared snapshot event name is not in the version's event enum, or if no flow emits it.

The OpenAPI specs list no `v1.*` thin type names, so the twin rule rests on calibration: every snapshot type has a twin (D.7) except a reviewed list. `account.application.authorized` is on it by D.7; `account.application.deauthorized` and `invoice.upcoming` are on it as *assumed*. Thin payloads are validated against the `v2.core.event` schema.

## 6. The internal model and type modules

### 6.1 The internal model **[D]**

Each type has one Rust struct designed by us. It holds facts: amounts, statuses, timestamps, and links to other objects by ID. It is not any Stripe wire shape.

Three rules **[D]**:

1. **Links are stored, copies are derived.** A subscription does not hold its items; an invoice does not hold its lines. Embedded lists, expanded objects and nested copies are composed when a payload is rendered. Where Stripe freezes a copy, the struct stores the frozen facts explicitly: an invoice line stores the unit amount, currency and price ID it was billed at, and an invoice stores its customer's email and name from finalization on. A draft renders them from its customer, read as of the same moment (T.11 for the name; the email and the same moment are *assumed*).
2. **A child change is a parent change.** A child type names its parent. Every write to a child also records a new version of the parent, in the same flow step. A new version does not promise a visible difference at every API version.
3. **Behaviour lives outside the types.** Type modules hold no logic that changes the world; flows do (section 8).

A fact that only an older API version shows is still stored where it is true. A charge stores the invoice it paid, although only acacia renders `charge.invoice`. **[C]**

### 6.2 A type module **[D]**

`crates/stripe-world/src/types/<name>/` contains exactly:

| Piece | Content |
|---|---|
| `model.rs` | the internal struct and its status enum; where a flow checks a status change, the enum's `can_become` states the legal transitions (payment intent, invoice payment) |
| `descriptor.rs` | one `TypeDescriptor` value (below) |
| `render.rs` | one renderer per distinct version shape: internal struct plus a view, to the generated type of that version |
| `fields.rs` | per renderer, which optional fields are present, `null` or absent (section 13.2) |

`TypeDescriptor` fields:

- name, Stripe `object` value, ID prefix;
- parent type and link field, if it is a child;
- first API version that has the type (`invoice_payment` starts after acacia);
- endpoints: retrieve path, list path, sub-list paths, required list parameters;
- list filters, each with the internal field it reads;
- the default list filter (subscriptions hide `canceled`);
- whether the type has a `created` field;
- embedded lists it carries (child type, order, whether always present or includable);
- expand paths and their target types;
- delete style: stub, 404, or never deleted;
- the snapshot event names it may emit.

All types are registered in one list. Nothing else in the three crates names a type's facts.

## 7. API versions and the schema crate

### 7.1 Versions **[D]**

- Supported at the start: `2026-11-18.endive`, `2026-08-26.dahlia`, `2025-02-24.acacia`. None is primary.
- A request is served at its `Stripe-Version` header, else at the default configured for the scope's account. An unsupported version answers 400 and lists the supported ones.
- Each snapshot webhook destination has its own configured version.
- An event is stored as a reference into the truth (section 8.2) and rendered when it is served or delivered, so one event can be read at any version. `/v1/events` renders at the account's default version, whatever the request names (D.5); the event's `api_version` field says which.
- The config must name a default version; there is no built-in default. **[C]**
- Thin events and `/v2/` paths are not versioned: they are rendered from the newest vendored spec that describes them, because Stripe's acacia spec has no `/v2/` schemas. **[C]**
- Behaviour is the same at every version; only shapes differ. An event type a version lacks is neither listed nor delivered at that version.

### 7.2 The schema crate

- `openapi/<version>.json`: the vendored spec of each version, with its source commit and SHA-256 in a README; a test pins them.
- `src/generated/`: types generated from the specs, committed, never edited by hand. As built: one module per version, `src/generated/<version>.rs` (`acacia.rs`, `dahlia.rs`, `endive.rs`, and `v2.rs` for the `/v2/` event types), naming each type at that version, and `src/generated/shapes/`, one file per distinct shape (`<type>_<first version>.rs`), which the version modules re-export; `src/generated/mod.rs` declares them.
- The generator emits each schema on its allowlist and everything it references without expansion, in full. Type mapping follows v1 (structs in spec order; required-nullable fields as always-serialized `Option`; optional fields omitted when `None`; string enums as Rust enums; expandable references as `Expandable<serde_json::Value>`, an ID or an already rendered object; unknown fields denied on deserialize). An expandable field is not typed by its target, because a shape shared between versions cannot name a target type that differs between them. The expanded object is produced by the target type's own renderer, which is typed, and the validator checks the result.
- **Shape sharing.** When two versions have the same schema for a type, including everything it references, the generator emits one type and both versions use it. A renderer is written per distinct shape, not per version.
- The validator (section 13.1) lives here and reads the spec files, not the generated types.

### 7.3 Rendering

A renderer is a function from (internal object, view) to a generated type. The view (section 9.1) gives it linked objects for embedded lists, expansions and older-shape fields. Because it returns a generated type, a wrong field name, type or nullability is a compile error for that shape.

Rules carried from v1, now applying to every version alike:

- An acacia invoice's `payment_intent` is that of its default invoice payment, and `charge` that intent's latest charge. `paid` is `status == "paid"`.
- An acacia subscription's period is its items' (earliest start, latest end).
- An acacia invoice line is `type: "subscription"` when it bills a subscription item, else `"invoiceitem"`.

An embedded object is rendered as it is now, not as it was when the embedding object last changed: the view reads both at the same point of the log. So a change to an object changes every object that embeds it, without an event for those: an update to a price changes every invoice line and invoice item that embeds it (`line_item.price` and `invoiceitem.price` at acacia), and the next read of those shows the new price. Stripe does the same (an embedded object is a copy of the current one, not a snapshot). A consumer that stores objects embedding another must refetch them, or apply the embedded object's own events, when that object changes.

## 8. The world

### 8.1 The truth log

One entry per write:

| Field | Meaning |
|---|---|
| `seq` | global, gap-free, increasing |
| `at` | simulated time |
| `scope` | account ID |
| `object_type`, `object_id` | |
| `version` | per object, from 1, +1 per write |
| `kind` | created, updated, deleted |
| `state` | the internal struct after the write |
| `announcement` | the events emitted, or the silent declaration |
| `cause` | flow name, flow run ID, step ID, and whether a request or time caused it |

A write that changes nothing is not recorded.

### 8.2 Writes and events **[D]**

There is one write interface. Every call passes an announcement, with no default:

- `Events([...])`: the snapshot event names this write emits. Each gets a thin twin unless the type is snapshot-only.
- `ByParent`: allowed only for a child type, and only when the same step writes the parent with `Events`. Stripe has no events for subscription items or invoice lines; the parent's event announces them.
- `Silent { evidence, when_off }`: no event.

**Evidence for `Silent`** is one of: a calibration row showing Stripe sends nothing; or the mechanical fact that the OpenAPI event enum has no event for that object and kind of change (there is no `invoiceitem.updated` and no `checkout.session.created`). A test checks every `Silent` against one or the other.

**The switch** `silent_changes` (config, whole run, default on) **[D]**. With it off, each silent write does what its `when_off` says:

- `Announce(event)`: the write happens and emits that event. This is the rule.
- `Skip`: the write does not happen. Allowed only when no event type exists and the flow is correct without the write.
- Where neither works, this spec decides the case by hand (section 8.6).

A test asserts the guarantee the switch exists for: with it off, every truth entry is named by an event of the object or of its declared parent. The guarantee is about announcement, not payload: an event about the object or its parent says it changed. The test also checks the payload, at the newest version only, but it does not check every entry. It checks only the entries that a parent's event names; an entry named by its own event needs no check. A class of write is the type, flow, step, step outcome and change kind. For each class, the test checks the first three such entries and the last one. It also checks every child entry whose parent's embedded list of that type holds a full page of children. In two small hand-driven worlds, it checks every such entry; one of them has a page of 2, so that a subscription's items and an invoice's lines run past the page. Two exceptions are known (section 8.6), and the test counts each and asserts that it occurs. The first is an invoice payment created `open`. The second is a child of an embedded list that is cut at the page and always in the parent's body, whose position in that list is at or past the page size at the naming event (only `invoice.lines` is such a list: an invoice line past the page). In both cases the parent's event names the entry, but no payload shows it.

**What an event shows.** A flow is divided into steps; a step is what one Stripe API request or one piece of time-driven work would do. An event's `data.object` is its object at the end of the step that emitted it (D.2), so `invoice.created` can already show `paid`. The event stores the object's ID and that truth `seq`. Linked objects in the payload are read as of the same `seq`. `previous_attributes` is the difference between the object before the emitting step (its state when the step began) and `data.object`, both rendered at the event's version, diffed one level deep (D.3), with removed keys included. **[C]**

Events with no write of their own (`invoice.upcoming`) are emitted through a separate call that names the flow step, and are in the event timeline but in no truth entry.

Creating and named-state events (`invoice.paid`, `invoice.finalized`, `payment_intent.succeeded`) carry no `previous_attributes`; `*.updated` and `charge.refunded` do (D.4).

### 8.3 Flows **[D]**

A flow is one named function for one thing that happens in Stripe. It runs in one scope, under one cause, and writes only through the interface above. Next to each flow sits its declaration:

- its parameters;
- its steps, and for each step the events in the order Stripe lists them;
- the tag and evidence of that order (section 13.4);
- the tasks it queues.

A test runs every flow and compares what it emitted with its declaration. The event tables of this spec's successor documentation are generated from the declarations.

Event order within a step is the declared order, which may differ from write order: a failed renewal lists `payment_intent.created` after `payment_intent.payment_failed` (A.6).

### 8.4 The flow catalogue

Sequences marked with a row ID are calibrated. The rest are carried from v1's code as *assumed* until checked with the Stripe CLI; extracting them from v1 before it is deleted is build step 1.

| Flow | Events, in order |
|---|---|
| `create_customer` | `customer.created` |
| `update_customer` | `customer.updated` |
| `delete_customer` (A.3) | `customer.deleted`; per subscription: its draft invoices become uncollectible (`invoice.updated`, `invoice.marked_uncollectible`), then `customer.subscription.deleted`. Payment methods keep the customer's ID. The customer's pending invoice items are left as they are: still retrievable, still listed under the deleted customer's ID, and no `invoiceitem.deleted` (A.3, T.1). |
| `create_product`, `update_product`, `archive_product` | `product.created`; `product.updated` |
| `delete_product` (T.2) | `product.deleted`; only a product with no prices |
| `create_price`, `update_price`, `archive_price` | `price.created`; `price.updated` |
| `start_subscription` (A.4, L.2) | refused before any write if the customer has an active or past due subscription in another currency (T.10). One step: `payment_method.attached` (first payment of the customer only), `payment_intent.created`, `charge.succeeded`, `payment_intent.succeeded`, `customer.updated`, `invoice.created`, `invoice.finalized`, `invoice_payment.paid`, `invoice.paid`, `invoice.payment_succeeded`, `customer.subscription.created` (already `active`) |
| `start_subscription`, payment fails | the subscription is created `incomplete`; 23 h later `expire_incomplete`, one step: `customer.subscription.updated` (`incomplete_expired`), and its open first invoice is voided in the same step (`invoice.updated`, `invoice.voided`, `payment_intent.canceled`; their order after the subscription's is *assumed*) |
| `renew_subscription` (A.5) | step 1, at the period end: `invoice.upcoming`, `invoice.created` (draft), `customer.subscription.updated`. Step 2, one hour later, is `collect_invoice`. The invoice's `period_start` and `period_end` are the period just ended; a first or one-off invoice's are its `created` (T.15). |
| `collect_invoice`, success (A.5 log) | **one step** that finalizes and pays: `invoice.updated`, `invoice.finalized`, `payment_intent.created`, `payment_method.attached` (only if the customer has no card; position *assumed*), `charge.succeeded`, `payment_intent.succeeded`, `invoice_payment.paid`, `invoice.paid`, `invoice.payment_succeeded` |
| `collect_invoice`, failure (A.6) | **one step**: `charge.failed`, `payment_intent.payment_failed`, `payment_intent.created`, `invoice.updated`, `invoice.finalized`, `customer.updated` (`delinquent`), `customer.subscription.updated` (`past_due`), `invoice.updated`, `invoice.payment_failed`. The subscription events apply only to a subscription's invoice. The second `invoice.updated` sets `next_payment_attempt` (A.6, A.7: the log records that this field is set, not its value); that the value is the queued first retry's time is *assumed*. |
| `finalize_invoice` (A.9) | a one-off invoice finalized on its own: `payment_intent.created`, `invoice.updated`, `invoice.finalized` |
| `pay_invoice`, success | an already finalized invoice: `payment_method.attached` (if the customer has no card), `charge.succeeded`, `payment_intent.succeeded`, `invoice_payment.paid`, `invoice.updated`, `invoice.paid`, `invoice.payment_succeeded` |
| `pay_invoice`, failure | `charge.failed`, `payment_intent.payment_failed`, `invoice.updated`, `invoice.payment_failed` |
| `retry_payment` (A.7) | `pay_invoice` on the same intent with a new charge. A declined retry's `invoice.updated` is followed by a second that sets `next_payment_attempt`, or at the end of dunning clears it and turns `auto_advance` false (A.7; that the value set is the next queued retry's time is *assumed*). On success, in A.7's logged order: `customer.updated` (`delinquent` cleared), `charge.succeeded`, `payment_intent.succeeded`, `invoice_payment.paid`, `invoice.updated`, `invoice.paid`, `invoice.payment_succeeded`, `customer.subscription.updated` (`active`) |
| end of dunning (A.7) | `customer.subscription.deleted` with `cancellation_details.reason: payment_failed`; the invoice stays `open`, `auto_advance: false`, `next_payment_attempt: null` |
| `cancel_subscription` | now: `customer.subscription.deleted`. At period end: `customer.subscription.updated` (`cancel_at` the period end, T.14), then `customer.subscription.deleted` at the end. |
| `update_subscription`, `update_invoice` | `customer.subscription.updated`; `invoice.updated` (metadata) |
| `create_invoice_item` (T.3) | `customer.updated` first for the customer's first item, then `invoiceitem.created` (pending). The `customer.updated` sets the customer's currency (*observed*: its `previous_attributes` is `{"currency": null}`, fixture `T.3/`). |
| `delete_invoice_item` | `invoiceitem.deleted`; on a draft also `invoice.updated` (A.9) |
| `one_off_invoice` (A.9, T.9) | `invoice.created` (draft, `auto_advance: false`); then per line, each its own step: `invoiceitem.created`, `invoice.updated`. Then by drawn outcome: `finalize_invoice` and `pay_invoice`; finalize, fail and void (`invoice.updated`, `invoice.voided`, `payment_intent.canceled`); finalize and mark uncollectible (`invoice.updated`, `invoice.marked_uncollectible`); or delete the draft (`invoiceitem.deleted` per item, `invoice.deleted`) |
| `one_off_payment` | `payment_intent.created`, `charge.succeeded`, `payment_intent.succeeded`; or `charge.failed`, `payment_intent.payment_failed`. The card is not attached (A.13). |
| `refund` (A.14) | `refund.created`, `charge.refunded`; about 1 s later `refund.updated`, `charge.refund.updated` |
| `detach_payment_method` | `payment_method.detached` |
| `checkout` (A.15) | opens a session silently; 1 to 30 minutes later either completes (payment mode: the `one_off_payment` sequence; subscription mode: the `start_subscription` sequence; then `checkout.session.completed`) or, at `expires_at`, `checkout.session.expired` |
| `connect_account`, `disconnect_account` | `account.application.authorized`; `account.application.deauthorized` |

Follow-on work, each a queued task:

- about 3 s after a charge succeeds: `charge.updated` fills in `balance_transaction` (B.6);
- after an invoice's events: `webhooks_delivered_at` is set, silently (S.d; the delay of about 5 s is *assumed*);
- joining: a customer's pending invoice items in the invoice's currency join the customer's next subscription invoice (a renewal's draft), oldest first; the item's `invoice` is set silently, and its line is listed before the invoice's own (K.10). A one-off invoice takes up none of them (T.9), nor does a subscription's first invoice.

Dunning is `retry_schedule`, default one retry after 3 days. **[C]** (A.7 depends on account settings.)

Value rules carried from v1: integer amounts in the minor unit, zero-decimal currencies, no charge above 99,999,999, a zero-amount invoice creates no payment objects.

### 8.5 The task queue and the drivers

- **One queue** holds all follow-on work as timed tasks: renewals, finalisation, retries, checkout completion and expiry, the delayed fill-ins. A task names its flow, parameters, scope and the cause it continues. **[C]**
- A task runs when the clock reaches it. A task of a disconnected scope is dropped.
- Each task has one of two classes, declared by the flow that queues it. **[C]**
  - **Fill-in:** it completes a step that has already been announced, changes only objects of that step, and queues nothing. The `charge.updated` fill-in, the refund update and `webhooks_delivered_at` are fill-ins.
  - **Scheduled:** it starts new activity. Renewals, collection one hour after a draft, payment retries, the expiry of an incomplete subscription, Checkout completion and expiry are scheduled.
- **Two drivers, one entry point.** The random generator draws flows at configured hourly rates, one generator per scope with its own random streams (IDs excepted: section 12.2). A test calls the same flows by name through the handle. **[C]**
- **History.** At start the generator runs over `history.duration` before the clock's start. History events are listed while inside retention and never delivered.

### 8.6 Silent changes of the core

| Change | Evidence | With the switch off |
|---|---|---|
| invoice `webhooks_delivered_at` set | S.d | `Announce(invoice.updated)` |
| invoice item `invoice` set on joining the customer's next subscription invoice | no `invoiceitem.updated` exists | by hand: pending items do not join invoices |
| Checkout session opened | no `checkout.session.created` exists | by hand: the session is first written when it completes or expires |
| unattached card created for a one-off payment | no `payment_method.created` exists | by hand: the payment always has a customer and uses its attached card, attaching one first |

With the switch off, a Checkout session is therefore listed by when it is first written (its completion or expiry), while its `created` keeps the opening time: list order and `created[...]` filters use the write time, so it lists among objects created after it, and a poller that pages by `created[gt]` from the newest `created` it has seen can miss it.

A draft invoice's `customer_name` follows its customer (T.11), and so does its `customer_email` (the API reference's `customer_email` field; T.11 read the name only). The mock sends no `invoice.updated` when they change (*assumed*: T.11 did not read whether Stripe sends one). They are rendered from the customer, not written, so no truth entry is silent and the switch does not apply.

A paid invoice has `auto_advance: false` (T.15), set in the write that pays it.

Any silent change not in this table is a spec change.

Writes that are not silent although they emit no event of their own:

- subscription items, invoice lines and invoice payments created `open`: `ByParent`;
- account objects: `ScopeEvent` (section 5.2).

**Hazard: an open invoice payment is in no payload.** An invoice payment created `open` is announced by its invoice's event, but that event's payload does not show it: `invoice.payments` appears only when `expand[]` names it and never in events (H.12), and the payment has no event of its own until `invoice_payment.paid` (B.11; A.9 is consistent). This is Stripe's behaviour, and the mock keeps it. A consumer that wants open invoice payments must list `/v1/invoice_payments` or retrieve the invoice with `expand[]=payments`; one that reads only event payloads first sees a payment when it is paid, and never sees one that stays open (a voided or uncollectible invoice's, A.11).

**Hazard: an invoice line past the page is in no payload.** Invoice lines have no events; the invoice's event announces them (`ByParent`). But `invoice.lines` is cut at the page in event payloads as in a retrieve: with 11 lines, `invoice.created` showed 10, with `has_more: true` and `total_count: 11` (T.17). So a line past the page is in no retrieve body and no event payload; it is reachable only through the lines list. This is Stripe's behaviour, and the mock keeps it, cut at `nested_list_page_size`. Which lines are left out follows the mock's list order, newest first (H.11), so the oldest lines are left out; T.17 did not read which line Stripe leaves out (*assumed*). A consumer must page `lines.url` when `lines.has_more` is true. `subscription.items` is not cut (T.16), so this hazard does not apply to items. The includable lists (`charge.refunds`, `invoice.payments`, `checkout.session.line_items`) are cut at the page too (*assumed*: not observed past a page).

## 9. The projection

### 9.1 Views **[C]**

Every read goes through one view: (scope, API version, as-of point). The as-of point is a truth `seq`. A retrieve, a list, its embedded lists and its expansions all read the same view, so one response is internally consistent. Event payloads use a view fixed at the event's `seq`.

### 9.2 REST

**Requests**

- `Authorization: Bearer <key>`; an unknown key is 401.
- Scope: on `/v1/`, `Stripe-Account` or `Stripe-Context`; on `/v2/`, only `Stripe-Context` (G.1). With both present and different on `/v1/`, `Stripe-Account` wins (*assumed*). No header means the platform.
- An unknown or disconnected account: type `api_error`, code `account_invalid` (G.2), status 403 (*assumed*: G.2 did not read the status, and the engine keys on it, so it is first on the list to check).
- `/v1/accounts` and `/v1/accounts/{id}` under a scope header: 400 (G.3 for the list; the retrieve is *assumed*).
- Errors use Stripe's envelope; every response has a `Request-Id`; 429, 500 and 503 carry `Stripe-Should-Retry: true`.
- An unknown query parameter is 400 `parameter_unknown`.

**Lists**

- Newest first by creation; ties in creation order. `limit` defaults to 10 and is clamped to 1 to 100 (H.1; the clamp is *assumed*).
- `starting_after` and `ending_before`; a cursor naming no object is 400 `resource_missing` (T.25; 404 on `/v1/invoice_payments`, T.24). On most lists a cursor naming a deleted object still works, and any object of the type is a position, also one outside a list confined to a parent (H.4, T.19). Subscription items, an invoice's lines and a charge's refunds sub-list refuse a cursor that is not their member (T.19). **[C]**
- A filter naming an object that does not exist is `resource_missing` on it, usually 400 (T.21, T.25). A sub-list path naming no parent is 404 (T.8, T.20). When the parent and the cursor both name nothing, the endpoint decides which one the error names (T.23).
- `created[gt|gte|lt|lte]` only on types whose schema has `created`.
- Deleted objects leave lists; archived ones stay (H.2).
- Subscriptions: the default hides `canceled` only (H.3). `status=all` shows everything; `status=ended` shows `canceled` and `incomplete_expired`. Whether the default hides `incomplete_expired` is *assumed* (shown) until checked. **[C]**

**Objects**

- A deleted customer retrieves as `{id, object, deleted: true}`; any other deleted object is 404 `resource_missing`, a product included (T.2).
- Embedded lists (`subscription.items`, `invoice.lines`) carry `has_more`, `total_count` and the sub-list `url`. `invoice.lines` is cut to `nested_list_page_size` (T.17). `subscription.items` is not cut: it embeds every item, with `has_more: false` (T.16 saw 11 and 12 items at endive; more items and the other versions are *assumed*). Invoice lines list newest first; subscription items in creation order.
- Includable lists (`charge.refunds`, `invoice.payments`) are absent unless `expand[]` names them.
- `expand[]` takes the paths the type declares, and after `data.` on lists. A deleted target expands to its stub where the schema allows one, else stays an ID. Depth is limited to four levels, as on Stripe.

### 9.3 Snapshot events

- Fields: `id` (`evt_`), `type`, `created`, `data.object`, `data.previous_attributes`, `api_version`, `livemode: false`, `pending_webhooks`, `request {id, idempotency_key}` (filled for request-caused steps, D.5), and for a connected account `account` and `context` (the path `{platform}/{account}`, D.6). The platform's own events carry `context` too, holding the platform's account ID, and no `account` (D.6, T.4).
- `GET /v1/events`: newest first by `created` in whole seconds. Filters `type`, `types[]` (wildcards allowed; both together is 400, E.4), `created`, `delivery_success`.
- An event is listed once it is visible and while it is inside retention. A cursor must name a listed event, else 400 (E.3, T.25).
- Events are scoped; reading another scope's event is 404 (E.5).

### 9.4 Thin events

- Fields: `id` (`evt_test_`, 55 characters, E.8), `object: "v2.core.event"`, `type`, `created` (ISO 8601 with milliseconds, D.8), `livemode`, `context`, `related_object {id, type, url}`, `reason` (D.8).
- The API body follows what Stripe serves (T.7), and its shape depends on the API version: `data: null` and `reason` (null unless a request caused the step) at every version; `changes: null` from `2026-08-26.dahlia`; `snapshot_event` from `2026-11-18.endive`. List items and the retrieve body have the same shape. `idempotency_key` is `""` when the request sent none. No `changes` content is generated. The schema allows none of `changes`, `data`, `reason` as `null`, so the validator carries a reviewed allowance for them (13.1). This replaces the first draft's call to leave the null keys out, which D.9 and then T.7 showed does not match Stripe. **[C]**
- Both `/v2/core/events` endpoints answer at every supported API version (T.7). Error bodies have the v2 shape: `{error: {code, message, invalid_fields?}}` (T.7).
- A webhook notification keeps the D.8 shape.
- Thin-only event types, such as `v1.product.deactivated` (T.7, C.12), are not modelled.
- `context` is the platform's account ID for platform events and `{platform}/{account}` for a connected account's (D.6, D.9); in a delivery it is the bare account ID of a connected account's event (F.1), and a platform event's delivery has no `context` (D.8, F.2), though the API lists and retrieves the same event with the platform's ID (D.9, T.7).
- `GET /v2/core/events`: `types`, `object_id`, `created`, `limit`, paging by `next_page_url` (E.6). Ordered by `created` in milliseconds. **[C]**
- A registry test fetches `related_object.url` of every thin event type with the event's context and requires 200, a stub, or 404 for a deleted object, never another error.

### 9.5 Webhooks

- Destinations come from config or the handle. Each is snapshot or thin, with `enabled_events`, a signing secret and, for snapshot, an API version.
- A snapshot destination receives platform events, and connected accounts' with `connect = true`; its `enabled_events` takes `*`. A thin destination takes `events_from` (`@self`, `@accounts`) and exact type names only, as Stripe does (F.3); a helper returns the full list of thin types for tests that want everything. **[C]**
- A destination receives events created after it was added.
- Signature: `Stripe-Signature: t=<real unix time>,v1=<hmac-sha256>`, several `v1` values during secret rotation. User-Agent `Stripe/1.0` for snapshot, `Stripe/2.0` for thin (F.10).
- A failure is a non-2xx, a connection error, or a response slower than `response_timeout` (30 s real time, F.6).
- A retry sends the body of the first attempt, so it can be older than a later event already delivered.
- The delivery log records every attempt with its outcome and the truth `seq` of its body.

## 10. Faults

Rule: a fault changes what a consumer sees, never the truth. The one exception is pagination writes, which run an ordinary flow.

Each fault is one module with one config block and its own random stream, so enabling one does not change another's draws. **[C]** Every firing is recorded in the **fault log** (request ID or event ID, fault, effect), readable from the handle. **[C]**

| Fault | Clock | Behaviour |
|---|---|---|
| visibility lag | simulated | an event is listed `lag` after `created` |
| late tail | simulated | a small share of events is listed minutes late |
| same-second shuffle | | events sharing a `created` second list in a random, stable order |
| retention | simulated | events older than the window are not listed |
| delivery delay, reorder window | simulated | webhook attempts are spread and may swap |
| duplicates | simulated | an event is delivered more than once |
| retries | simulated | a failed delivery is retried on the schedule |
| endpoint disabling, outage | simulated | a destination that keeps failing is disabled; an outage fails every attempt for a period |
| signature skew, invalid signature | | `t` outside tolerance; a wrong `v1` |
| stale read | simulated | the view's as-of point is up to `max_lag` in the past |
| pagination write | | on a list request with a cursor, one flow of the listed type runs first |
| rate limit | real | token bucket; 429 with `Stripe-Should-Retry: true` and no `Retry-After` (Stripe documents none) |
| errors | | 500, 503 |
| timeout, reset | real | the response hangs for a configured time, then drops; or drops at once |
| latency | real | added to every response |

**Timing [D].** Anything about the world's content runs on simulated time. Anything inside one HTTP exchange runs on real time, with short configured durations. Which request gets an error is drawn from the seed and the request's ordinal within its scope, so the same request sequence gets the same faults.

**Stale reads** apply to every object read, `GET /v1/account` included, and never to event lists. **[C]**

**Order per request:** authentication and request checks, rate limit, drawn error, latency, handler.

## 11. Time and settling

### 11.1 Clocks

- **Virtual:** simulated time moves only when the handle steps it.
- **Wall:** simulated time is real time times `speed`.
- `handle.now()` returns the simulated time in both modes. **[D]**

### 11.2 `settle` **[D]**

`settle` returns when all of these hold:

1. No truth change is pending: the generator is off and no task is due.
2. Every read returns the latest truth.
3. Every event is listed.
4. Every webhook delivery has finished, delivered or abandoned.
5. Nothing changes until `resume` or a clock step, either of which ends the settled state.

How it gets there:

1. Turn the generator off and freeze scheduled tasks (section 8.5). Both are the world's new activity; stopping one without the other would let the world keep changing.
2. Advance simulated time in a loop. Due fill-in tasks run, events become visible, deliveries are attempted.
3. Stop when the time since the last truth change exceeds the largest configured lag: stale-read `max_lag`, visibility lag at its cap, late-tail `max`.
4. Attempt every still-pending retry now. A destination that still fails is recorded as abandoned at settle.

The loop always ends: fill-in tasks queue nothing, so after the last one the truth stops changing, and the lag distributions are capped at a configured maximum. **[C]** Simulated time ends a few minutes later than it began.

`resume` turns the generator on and unfreezes scheduled tasks; those that fell due meanwhile run at once, in due order.

While settled:

- reads are served by the same code and the same fault settings as at any other time; they return the latest truth only because enough simulated time has passed;
- transport faults (rate limit, errors, latency) stay on;
- a pagination write does nothing: the fault asks the world to run a flow, and the world refuses new activity while settled.

As built, the handle is in one of four states: running (activity on), settling, settled, or paused (activity off after a settle, by a `step` or `advance_to` since, or by a settle interrupted). While settling or settled, `run`, `connect_account` and `disconnect_account` are refused with `MockError::Settled` (`connect_account` returns a `Result` for that reason); reads, fault updates, rate and destination changes are allowed. One exception: while settled, a fault update under which a stale read could reach back before the last truth change (one that widens the stale window past the time since it) is refused with `MockError::Settled` and changes nothing. While settling it is accepted, and the settle waits it out: the wider window raises the quiet time the loop runs to. A second `settle` while settled does nothing. `resume` turns activity on from settled or paused, and is `MockError::NotSettled` while running. In the final pass, a delivery to a destination in an outage, disabled, or found dead during the settle (an attempt got no answer) is given up without a request and logged `AbandonedAtSettle`; a dead destination costs a settle at most one slow failure.

## 12. The handle and config

### 12.1 Control operations **[D]**

The Rust handle is the only control surface. Its operations are defined as one enum-like set, so that a binary and an HTTP API can be added later without redesign.

| Group | Operations |
|---|---|
| lifecycle | `start(config)`, `api_url()`, shutdown on drop |
| clock | `now()`, `step(duration)`, `advance_to(time)` |
| state | `settle()`, `resume()`, `is_settled()`, `last_settle()` |
| flows | `run(scope, flow, params)` returning the cause; one typed constructor per flow |
| accounts | `platform()`, `connect_account()`, `disconnect_account(id)`, `accounts()` |
| webhooks | `add_destination`, `update_destination`, `remove_destination`, `rotate_secret`, `start_outage`, `end_outage`, `enable_destination`, `destination_status` |
| config | `update_faults(...)`, `update_rates(...)` (validated as `start` validates `rates`; refused, the old rates stay), `force_rate_limit(duration)` |
| truth | `truth_log(version, range)`, `state(version)`, `object(version, key)`, `subscribe(version, filter)` |
| logs | `event_timeline()`, `steps_taken()`, `delivery_log()`, `fault_log()` |
| health | `validation_failures()` (empty without the `validate-payloads` feature), `driver_failure()` (wall mode) |

**Truth reads.** Every truth read takes an API version and returns rendered objects. The internal structs never leave the world crate. **[C]**

- An object is rendered exactly as an unexpanded read would serve it at that version, embedded lists as section 9.2 gives them (`invoice.lines` cut to `nested_list_page_size`) included. A type with no retrieve endpoint (invoice lines) is rendered as its sub-list serves it.
- `truth_log(version, range)` returns the entries of section 8.1 with `state` rendered.
- `state(version)` returns, per (scope, type, id), the latest object or a deleted marker. This is what a verifier compares against.
- `subscribe(version, filter)` streams the current state of every object, a `synced` marker, then every change; a slow subscriber is told it lagged and must resubscribe. Messages carry the rendered state and the per-object version; a consumer may skip versions and must never regress. This is the surface the engine design's verifier uses. A message is its own object's rendering at that entry: an object that embeds another (a subscription or subscription item embedding its price; at acacia also `plan` and invoice lines) gets no entry when only the embedded object changes; nor does a draft invoice when its customer's email or name changes, since a draft renders them from its customer (the name: T.11; the email: the API reference; section 8.6). So a verifier that accumulates `subscribe` messages holds stale bodies and must compare against `state(version)`.

### 12.2 Reproducibility **[C]**

The same config, seed and sequence of handle operations produce the same truth log. A test asserts it. Random streams are named (section 8.5), so a change to one flow's rate leaves other flows' draws alone, with one exception: IDs. An object's ID comes from its scope's stream for its type (`{scope}/ids/{object}`), and every event's ID from one stream per scope (`{scope}/ids/event`, and `{scope}/ids/thin_event` for thin twins). So changing one flow's rate changes the IDs of the events other flows emit after it, and of objects of the types it creates; their content and timing stay the same. Two things are outside it. Real-time faults depend on real timing, though the request-ordinal rule of section 10 fixes which requests fail. Pagination writes are caused by the consumer's requests, so with that fault on the truth log also depends on the consumer's request sequence; the test of this guarantee runs with it off.

### 12.3 Config

A Rust struct, validated as a whole at `start`; TOML loading is kept through serde. Unknown keys are errors.

| Block | Keys (defaults) |
|---|---|
| top | `seed` (0), `api_version` (required), `silent_changes` (true) |
| `clock` | `mode` (`virtual`; or `wall`), `start` (2026-01-01T00:00:00Z), `speed` (1.0) |
| `accounts` | `platform_account` (`acct_1PlatformMock000`), `initial` (0), `connect_rate` (0), `disconnect_rate` (0) |
| `history` | `duration` (0), `scale` (1.0) |
| `rates` | one hourly rate per flow the generator can draw (all 0); `payment_failure_probability` (0.1); `retry_schedule` (`["3d"]`) |
| `payloads` | `nested_list_page_size` (10; it cuts `invoice.lines` and the includable lists, not `subscription.items`) |
| `api` | `keys` (`["sk_test_mock"]`); faults: `latency` (none), `rate_limit { requests_per_second, burst }` (none), `errors { p500, p503, timeout, reset }` (all 0), `timeout_hold` (2 s real), `stale_read { probability, max_lag }` (0), `pagination_writes { probability }` (0) |
| `events` | `visibility_lag` (none), `late_tail { probability, min, max }` (none), `same_second_shuffle` (false), `retention` (30 d) |
| `webhooks` | `delivery_delay` (`Fixed`, 0 ms), `response_timeout` (30 s), `connect_timeout` (10 s), `retry_schedule` (1, 5, 30, 120, 300, 600 min), `max_retry_duration` (3 d), `signature_tolerance` (300 s); faults: `duplicate_probability` (0), `reorder_window` (0), `disable_after { failures, within }` (none), `clock_skew { probability, max }` (probability 0, max 0; `max` at most 1 d, and above `signature_tolerance` when `probability` is above 0), `invalid_signature_probability` (0) |
| `destinations` | list: `name`, `url`, `payload` (`snapshot` or `thin`), `enabled_events`, `secret`, `api_version` (snapshot only; the config's), `connect` (false) or `events_from` (empty) |

A distribution (`latency`, `visibility_lag`, `delivery_delay`) is `{ Fixed = { ms } }` or `{ Lognormal = { median_ms, p99_ms, max_ms } }`; durations are strings such as `"250ms"`, `"90s"` or `"3d"`. In TOML the fault keys sit in their block (`[api]`, `[webhooks]`); in the Rust struct they are gathered in a `faults` field (`config.api.faults`, `config.webhooks.faults`, and `config.events`, which is all faults), the part `update_faults` changes at run time.

Every fault defaults to off. **[C]** Distribution defaults follow v1's values.

Bounds. Every value with no natural limit has one, a named constant in `config.rs` checked by `validate` (and, for `rates`, by `update_rates`), generous enough never to restrict a test: a generator rate (each `rates.*` flow rate, `accounts.connect_rate`, `disconnect_rate`) at most `MAX_RATE`, 360,000 an hour (100 a simulated second); a `rates.retry_schedule` entry at most a year; `webhooks.delivery_delay`'s cap at most an hour of simulated time, like the event delays, so that `settle` can wait it out; a `webhooks.retry_schedule` entry and `max_retry_duration` at most 30 days; `response_timeout` and `connect_timeout` at most 10 minutes of real time; `history.duration` at most 1,096 days and `history.scale` at most 1,000; `clock.start` no later than 9000-08-30T23:59:59.999Z (so that the clock's furthest reach, 1,000 years of 365 days later, keeps a four-digit year), and the world's beginning (`clock.start` minus `history.duration`) no earlier than the Unix epoch; `clock.speed` at most 1,000,000; `accounts.initial` at most 100. `api.keys` holds at least one key and no empty one.

## 13. Fidelity

### 13.1 Shape **[D]**

- Renderers return generated types, so shape errors are compile errors per version.
- An independent validator reads the vendored spec files and checks every body the mock serves during any test, at the version it was served in: responses, event payloads, webhook bodies. It is installed in the test build of the HTTP layer and the delivery sender, so no test has to remember to call it. **[C]**
- Reviewed allowances, kept as one list: `invoice.upcoming` has no `id`; `total_count` on embedded lists; null `changes`, `data` and `reason` on `v2.core.event` (T.7).

### 13.2 Field presence

OpenAPI does not say which optional fields Stripe always returns. Each renderer's `fields.rs` states, per field, present, `null` or absent. A test compares it with the version's schema; a field in neither list fails.

### 13.3 Registry tests

Run over the list of type descriptors, at every version:

- every endpoint has a renderer and is in the version's spec, or is declared absent there;
- every list filter is in the spec for that path;
- every field the schema marks expandable is an expand path, or is on a reviewed list with a reason;
- every declared event name is in the event enum and is emitted by a flow;
- every thin `related_object.url` resolves (section 9.4);
- every child's embedded list equals its children.

### 13.4 Behaviour tags **[D]**

Every behavioural claim in code carries one tag:

- `Calibrated(row)`: observed on a real sandbox; cites a row of `docs/stripe-mock-calibration.md`.
- `Documented(url)`: stated in Stripe's documentation.
- `Assumed(note)`: our guess.

Tagged items: each flow step's event order, each silent write, each list default and filter rule, each error shape, each header rule. A generated report lists them by tag. The goal is no `Assumed` entries; each one is a to-do. **[D]**

New observations are made with the Stripe CLI against the sandbox, added as rows to the calibration record, and their raw payloads saved under `crates/stripe-schema/fixtures/calibration/<row>/`. Tests compare the mock's rendering with saved payloads where one exists. **[D]**

Known deviations stay listed with their reason, as v1's "Not applied" table did; the US-account fee and settlement values, stable URLs and exact `pending_webhooks` counts carry over.

## 14. Tests

- **Unit and registry tests** per crate (sections 8.3, 13).
- **Reproducibility** (section 12.2).
- **Silent switch** guarantee (section 8.2).
- **Settle** guarantees, each asserted, with every fault on.
- **Acceptance suite**, carried from v1 as the mock's own proof that its faults bite:
  - a naive consumer (blind upsert of event bodies, `ending_before` polling) must end with stale and resurrected entries;
  - a careful consumer (events as hints, refetch, deleted stubs, final re-list after `settle`) must equal `state(version)` key for key, at each supported version. As built the comparison covers the customer, product, price, subscription and invoice types; the other types are not compared;
  - every configured fault fires in the run. These assertions hold for the suite's fixed seed: the scenario is deterministic, so they cannot fail by luck, but a different seed is not promised to fire each one;
  - with `silent_changes` off and stale reads off, the careful consumer must equal the truth without the final re-list;
  - one small scripted test per hazard: stale retry body, delete before create under reorder, late event missed by `ending_before`, same-second order, refetch after delete returns a stub, stale read after a webhook.
- No assertion may depend on luck in the seed or on real-HTTP timing.

## 15. Growing the mock **[D]**

**Adding a type**

1. Add its schemas to the generator's allowlist; regenerate.
2. Create `types/<name>/` with model, descriptor, renderers and field lists; register it.
3. Add or extend flows, with declared event orders and tags; add rates to config.
4. Run the tests. Registry tests name what is missing.
5. Calibrate what is tagged `Assumed`.

**Adding an API version**

1. Vendor its spec; register the version; regenerate.
2. The compiler lists each type whose shape differs and needs a renderer. Identical shapes are shared.
3. Run the tests; the validator checks every payload at the new version.

## 16. Build order

1. Carry over from v1, then delete `crates/stripe-mock` and `docs/stripe-mock-spec.md` and update `CLAUDE.md`. **[D]** Carried over: the vendored OpenAPI specs (moved to `crates/stripe-schema/openapi/`); flow event sequences with their calibration rows; field-presence lists; value rules; distribution defaults and busy-run rates; the "Not applied" table. v1 code may be reused where it fits this structure without bending it, notably the generator's type mapping, the spec validator and the acceptance suite's two consumers; everything else is written new, and git history keeps the rest. **[C]**
2. `stripe-codegen` and `stripe-schema` for the three versions, with the validator.
3. `stripe-world`: clock, truth log, write interface, task queue, registry; then customer, product and price with their flows.
4. `stripe-mock`: views, REST, the handle, `state(version)`.
5. Events of both formats, then webhooks.
6. Subscriptions, invoices, lines, invoice items, with billing flows.
7. Payment objects and Checkout.
8. Connect scopes.
9. Faults and the fault log; `settle`.
10. Acceptance suite; assumption report; first calibration pass with the Stripe CLI.

Each step ends with `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all` clean.

## 17. Decision record

**Decided by Violet [D]**

1. Core first, growth designed in.
2. Types: the seven synced types, payment objects, Checkout, invoice items. Connect as scopes only. Every fault.
3. No primary API version; a version-neutral internal model.
4. Version per request, else the account default; per-destination webhook versions; events rendered when served; three starting versions with vendored specs.
5. One Rust module per type; links stored and copies derived; a child change is a parent change; behaviour outside types.
6. Flows with one write interface; silent only with evidence.
7. One run-wide switch for silent changes; each silent write declares what happens when it is off.
8. World content on simulated time, single HTTP exchanges on real time; simulated time readable from the handle.
9. `settle` advances time until the world is quiet.
10. The handle only; no binary or HTTP control for now.
11. Carry over v1's calibration; use the Stripe CLI for anything uncertain; three tags, narrowing to none assumed.
12. Three crates plus a generator tool; delete v1 once this spec is approved.

**Calls made while writing [C]**

1. "Payment objects" are payment intent, charge, refund, payment method, invoice payment. Balance transactions, disputes, payouts and setup intents are out.
2. A minimal `account` type, v1 Standard accounts only, with authorize and deauthorize events.
3. Scopes are always account IDs; no null platform scope.
4. A product with no prices can be deleted, so a second synced type has real deletes (answered with 404, not a stub).
5. Facts only an older version shows are stored in the internal model.
6. Config must name a default API version; thin events and `/v2/` are rendered from the newest spec.
7. Flows are divided into steps; an event shows its object at the end of its step, with linked objects at the same point; `previous_attributes` includes removed keys.
8. One task queue; the generator and tests share one entry point.
9. Dunning defaults to one retry after 3 days.
10. The hand-decided off-switch cases of section 8.6.
11. One view per request; stale reads on every object read; the fault log; per-fault random streams.
12. A cursor naming a deleted object still works; `status=ended` is supported; `incomplete_expired` is shown by default until checked.
13. Thin events order by millisecond `created`.
14. Lag distributions are capped so `settle` is finite.
15. Export, replay and on-disk snapshots are dropped for the reproducibility guarantee.
16. Every fault defaults to off.
17. The validator is installed in the test build of the serving path.
18. Tasks are fill-in or scheduled; `settle` freezes scheduled tasks along with the generator, which is what guarantees it ends.
19. Every truth read takes an API version and returns rendered objects.
20. Account objects are scope objects, announced by `account.application.*`.
21. Thin destinations take exact type names only (F.3); no thin `changes` content is generated.
22. Renewal collection is one step that finalizes and pays; a one-off invoice finalizes and pays in separate steps.
23. v1 code may be reused where it fits; the vendored specs move to the schema crate.

**To check against a sandbox with the Stripe CLI** (each is tagged *assumed* until then; the three Connect ones need a sandbox that is a Connect platform, which the one checked on 2026-12-06 is not)

- the HTTP status of `account_invalid`;
- whether the default subscriptions list hides `incomplete_expired`;
- thin twins of `account.application.deauthorized` and `invoice.upcoming`;
- `/v1/accounts/{id}` under a scope header;
- which of `Stripe-Account` and `Stripe-Context` wins when they differ.

## 18. Left to the builder

- Internal struct fields per type, beyond what the rules of section 6 fix.
- The exact Rust signatures of the write interface, flows, views and the handle.
- How a view reads an as-of point efficiently.
- Module layout inside each crate, beyond `types/<name>/`.
- Random stream naming.
- Performance work, beyond this target: 30 days of history at v1's busy-run rates starts in under 10 s in a release build.
