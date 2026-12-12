# Stripe client: design

Date: 2026-12-12. Status: draft 1, not yet approved.

The sync engine reads Stripe in four kinds of work: it polls the events, fetches single objects, backfills and sweeps. It does this for the platform account and for connected accounts. The **Stripe client** is the layer between this work and the host's `StripeApi` adapter. It sends each request through the rate limiter (`docs/2026-12-12-rate-limiter-design.md`), retries it when this is safe, and returns each object with all of its lists complete.

Every decision here is marked as one of:

- **[D]** decided by Violet in the design conversation;
- **[C]** a call made while writing, to be reviewed with this document.

Section 13 lists all of them in one place.

## 1. Purpose

Without this client, each part of the engine must do these things itself:

1. Get a permit from the limiter at the correct node, with the correct limits.
2. Turn each response into an `Outcome` for the limiter.
3. Decide whether to retry, and when.
4. Make each list in an object complete: an invoice has at most 10 lines in its body, and some lists (for example `invoice.payments`) are not in the body unless the request expands them.
5. Know the route, the filters and the lists of each Stripe resource, at each API version.

The client does these things in one place. The engine gives a **scope** (which work, and for which account) and a resource, and gets JSON objects back.

## 2. Requirements

1. The client is a separate crate, `crates/stripe-client` (package `ductkit-stripe-client`). **[D]**
2. The client takes a `StripeApi` adapter, a `watch` channel of its configuration, and makes a rate limiter from that configuration. **[D]**
3. Each request has a scope. The work part of the scope is one of: event poll, entity fetch, backfill of a resource, sweep of a resource. **[D]**
4. The account part of the scope is the platform or a connected account. It combines with each kind of work, so that the configuration can limit how much of the rate the connected accounts take. **[D]**
5. The limiter paths of the scopes are fixed by the client, not configured. **[D]**
6. The client retries a failed request when it is safe and useful. **[D]**
7. Each object that the client returns has each of its lists complete, for example the lines of an invoice and the items of a subscription. **[D]** This is requirement 4 of the sync mapping design.
8. The client returns raw JSON (`serde_json::Value`), not generated types. **[D]**
9. The client sends only `GET` requests. **[D]**
10. A new resource needs one enum variant and one entry in a static table. A test checks each entry against the OpenAPI spec of each supported version. **[C]**
11. The configuration can change at run time. A configuration that is not valid changes nothing. **[C]**

**Not in this design**

- `POST` and `DELETE` requests, and `Idempotency-Key`.
- The search API (`/v1/*/search`).
- The `/v2/core/events` feed. It can come later as a new resource.
- How the engine uses the scopes: the cursors of the backfills, the order of the sweeps, the deadlines, and the processing of events. That belongs to the design of the sync engine.
- Completing the lists inside an event payload (section 7.4).

## 3. The crate and the move of `StripeApi`

`ductkit-engine` will depend on the client. So the client cannot depend on the engine, and the types that both use move into the client crate. **[D]**

| Moves from `crates/engine/src/stripe.rs` to `crates/stripe-client` | Stays in `crates/engine` |
|---|---|
| `StripeApi`, `StripeApiExt`, `StripeRequest`, `StripeResponse`, `StripeTransportError`, `StripeError`, `ApiError`, `ApiErrorKind`, `ErrorType`, `RateLimitReason`, and their tests (`crates/engine/tests/stripe.rs`). | A re-export of each of these types, so that the public API of the engine does not change. |

The client crate depends on `ductkit-ratelimit`, `ductkit-stripe-schema` (for `ApiVersion` and, in its tests, for the specs), `async-trait`, `bytes`, `http`, `serde`, `serde_json`, `thiserror`, `tokio`, `rand` and `tracing`. Its tests use `ductkit-stripe-mock`. **[C]**

In this step, the engine only moves the types and re-exports them. It does not make a client yet. `Engine::new` keeps its signature. **[C]**

| Module | Contents |
|---|---|
| `api` | The types that move from the engine. |
| `scope` | `Scope`, `Work`, `Account`, and their limiter paths and limit keys (section 4). |
| `resource` | `Resource`, `ResourceSpec` and the static table (section 6). |
| `config` | `ClientConfig`, `RetryConfig` and the validation (section 9). |
| `classify` | The mapping from a response to an `Outcome` and a retry decision (section 8). |
| `client` | `StripeClient`, `ScopedClient`, the retry loop and the completion of lists (sections 5 and 7). |
| `event` | `ClientEvent` and `ClientEventSink` (section 10). |

## 4. Scopes

### 4.1 Types

```rust
pub struct Scope {
    pub account: Account,
    pub work: Work,
}

pub enum Account {
    Platform,
    /// A connected account, `acct_...`. The client sends it in the `Stripe-Account` header.
    Connected(AccountId),
}

pub enum Work {
    EventPoll,
    EntityFetch,
    Backfill(Resource),
    Sweep(Resource),
}
```

`Scope::new(work)` gives a scope for the platform. `scope.on(Account::Connected(id))` gives the same work for a connected account. **[C]** `AccountId` checks that the value starts with `acct_` and contains no `/` and no `:`, because it goes into a limiter path and into limit keys. **[C]**

### 4.2 Limiter paths

Each scope has one leaf in the scheduling tree. The paths are fixed. **[D]**

| Scope | Path |
|---|---|
| Platform, event poll | `platform/events` |
| Platform, entity fetch | `platform/bulk/fetch` |
| Platform, backfill of `R` | `platform/bulk/backfill/<R>` |
| Platform, sweep of `R` | `platform/bulk/sweep/<R>` |
| Connected account `A`, any work | `connect/<A>/` followed by the same path as for the platform, without `platform/`. For example `connect/acct_123/bulk/sweep/invoice`. |

`<R>` is the object type of the resource, for example `invoice` or `checkout.session`. **[C]**

So the configuration controls the share of the connected accounts with the weights and the limits of the nodes `platform` and `connect`. The share of one connected account against another comes from the policy of `connect` (for example `weighted`, so that each account gets an equal share). **[C]**

### 4.3 The shape that the configuration must have

The client checks the limiter configuration when it starts and at each change (section 9.3). It must have these nodes: **[C]**

- The root has two static children, `platform` and `connect`. Other static children are allowed, but the client does not use them.
- `platform` has the **work subtree**: a static leaf `events`, and a static node `bulk`. `bulk` has a static leaf `fetch`, and two static nodes `backfill` and `sweep`. Each of these two has a template that is a leaf.
- `connect` has a template. The template has the same work subtree.

The limiter itself already rejects a path that does not lead to a leaf. The check of the client finds the problem at start, with a clear message, and not at the first request of a scope.

### 4.4 Limit keys

Each request also names two limits of its own. **[C]**

| Key | Meaning |
|---|---|
| `account:<a>` | All requests for one account. `<a>` is `platform` or the `acct_` ID. |
| `endpoint:<a>:<route>` | All requests for one account to one route, for example `endpoint:platform:/v1/invoices/{id}/lines`. |

The route is the path with each ID replaced by a name in braces (section 6.3). So the number of keys stays bounded. The configuration must have a fixed limit or a limit template that matches each key. In practice, this means the two limit templates `account:` and `endpoint:`. The check of section 9.3 rejects a configuration without a match for `account:platform`, `endpoint:platform:/`, `account:acct_` and `endpoint:acct_`. **[C]**

A limit for each account is in the key, not in the nodes, because the nodes of a template all name the same keys. If Stripe counts the requests for connected accounts against the platform, put a fixed limit on the node `connect` in the configuration. If Stripe counts them against each connected account, the template `account:` does this. The client works with both. Which one is true is *assumed* to be "each connected account has its own limits", and is not calibrated yet. **[C]**

## 5. The API

```rust
impl StripeClient {
    /// Makes a client with a fixed configuration.
    pub fn new(api: Arc<dyn StripeApi>, config: ClientConfig, events: ClientEventSink)
        -> Result<StripeClient, ConfigError>;

    /// Makes a client that follows a watch channel. `select` takes the client's
    /// configuration out of a larger value, for example the engine's `Config`.
    pub fn follow<T: Send + Sync + 'static>(
        api: Arc<dyn StripeApi>,
        config: watch::Receiver<T>,
        select: impl Fn(&T) -> ClientConfig + Send + 'static,
        events: ClientEventSink,
    ) -> Result<StripeClient, ConfigError>;

    /// A handle for one scope. It is cheap.
    pub fn scope(&self, scope: Scope) -> ScopedClient;

    /// Sets or clears the deadline of a sweep (rate limiter design, section 4.4).
    pub fn set_sweep_deadline(&self, account: &Account, resource: Resource, deadline: Option<Instant>)
        -> Result<(), ClientError>;

    /// The limiter's snapshot, for a status page.
    pub fn snapshot(&self) -> Snapshot;
}

impl ScopedClient {
    /// Retrieves one object. Each list in it is complete.
    pub async fn retrieve(&self, resource: Resource, id: &str) -> Result<Fetched, ClientError>;

    /// Lists one page. Each list in each object is complete.
    pub async fn list(&self, resource: Resource, params: &ListParams) -> Result<Page, ClientError>;

    /// Lists each page, from `params`, as a stream.
    pub fn list_all(&self, resource: Resource, params: ListParams)
        -> impl Stream<Item = Result<Object, ClientError>>;
}
```

A `StripeClient` is cheap to clone. **[C]**

```rust
pub struct Object {
    pub id: String,
    /// The `object` field, for example `invoice`.
    pub object: String,
    /// The full JSON, with each list complete.
    pub json: serde_json::Value,
    /// The time when the response of the request for this object arrived. For an object
    /// whose lists needed more requests, the time of the first response.
    pub fetched_at: SystemTime,
}

pub enum Fetched {
    Found(Object),
    /// Stripe answered with a deleted stub: `{ id, object, deleted: true }`.
    Deleted(Object),
    /// Stripe answered 404 with the code `resource_missing`.
    NotFound,
}

pub struct Page {
    pub objects: Vec<Object>,
    pub has_more: bool,
    /// The ID to give to `starting_after` for the next page. None if the page is empty.
    pub next_cursor: Option<String>,
}
```

`ListParams` holds `limit`, `starting_after`, `ending_before`, the `created` range (`gt`, `gte`, `lt`, `lte`) and other filters by name. The client rejects a filter that the resource's table entry does not list at the version of the request, and a missing required filter, before it sends the request (`ClientError::UnsupportedFilter`). For example, `subscription_items` needs the filter `subscription`. **[C]**

The engine controls the pagination of a list with `list` and its cursor, so that it can save the cursor of a backfill. `list_all` is a convenience. **[C]**

## 6. Resources

### 6.1 The table

```rust
pub enum Resource { Customer, Product, Price, Subscription, SubscriptionItem, Invoice,
    InvoiceItem, InvoicePayment, PaymentIntent, Charge, Refund, PaymentMethod,
    CheckoutSession, Event, Account }

pub struct ResourceSpec {
    /// The `object` value, for example `checkout.session`.
    pub object: &'static str,
    /// The list route, for example `/v1/invoices`. None if the resource has no list.
    pub list: Option<&'static str>,
    /// The retrieve route, for example `/v1/invoices/{id}`. None if it has none.
    pub retrieve: Option<&'static str>,
    /// The filters of the list, beyond the pagination and `created`.
    pub filters: &'static [Filter],
    /// True if the list takes `created`.
    pub created_filter: bool,
    /// Each list object in the object, at each version (section 7).
    pub lists: &'static [ListField],
    /// The versions that have this resource.
    pub versions: &'static [ApiVersion],
    /// The platform account only (for example `/v1/accounts`).
    pub platform_only: bool,
}

pub struct Filter {
    pub name: &'static str,
    /// True if the list requires it.
    pub required: bool,
    /// The versions that have it.
    pub versions: &'static [ApiVersion],
}

pub struct ListField {
    /// The path of the list in the object, with dots for a nested object, for example
    /// `lines` or `amount_details.line_items`.
    pub path: &'static str,
    pub mode: ListMode,
    /// The versions that have it.
    pub versions: &'static [ApiVersion],
}

pub enum ListMode {
    /// Stripe sends the list. The client completes it.
    Sent,
    /// Stripe sends the list only when the request expands it. The client expands it and
    /// completes it.
    Expand,
    /// Stripe sends the list only when the request expands it. The client does not expand
    /// it, for the reason given.
    Skip(&'static str),
}
```

`Resource::spec(self) -> &'static ResourceSpec`. A request for a resource at a version that does not have it, or for a platform-only resource in a connected scope, fails at once with `ClientError::NotAvailable`. The client uses only the filters and the lists of the version of the request. So it never sends `expand[]=payments` for an invoice at acacia. **[C]**

### 6.2 The first set

The first set is the set of resources that the mock serves (mock design, section 5.3). **[C]** It has common resources and resources with special lists. The lists come from a walk of the object schemas of the three specs, nested objects included:

| Resource | Special lists and filters |
|---|---|
| `customer` | the retrieve of a deleted customer gives a stub; `sources`, `subscriptions` and `tax_ids` are `Skip` (section 7.1) |
| `product`, `price` | none; the retrieve of a deleted product gives 404 `resource_missing`, so `Fetched::NotFound` (mock design, section 9.2, T.2) |
| `subscription` | `items` is `Sent` (Stripe does not cut it, but the client completes it if `has_more` is true) |
| `subscription_item` | the list requires `subscription` |
| `invoice` | `lines` is `Sent` and cut at 10; `payments` is `Expand`, at dahlia and endive only |
| `invoiceitem` | none |
| `invoice_payment` | not at acacia |
| `payment_intent` | `amount_details.line_items` is `Expand`, at dahlia and endive only (up to 200 items; its route is `/v1/payment_intents/{id}/amount_details_line_items`) |
| `charge` | `refunds` is `Expand` |
| `refund` | none |
| `payment_method` | filters on `customer` and `type`; `allow_redisplay` and `customer_account` at dahlia and endive only |
| `checkout.session` | `line_items` is `Expand` |
| `event` | section 7.4 |
| `account` | platform only; `external_accounts` is `Sent` |

The spec does not tell a list that Stripe sends from a list that needs `expand[]`: `x-expandableFields` also names `invoice.lines` and `subscription.items`. So the mode of each list comes from the mock's calibration and the API reference. The mode of `amount_details.line_items` is *assumed* (`Expand`) and is not calibrated yet. **[C]**

The mock does not have `amount_details.line_items` now: it answers 400 to an expand path that a type does not declare (`crates/stripe-mock/src/claims.rs`), and it has no route for this sub-list. So this work makes one small change to the mock. The mock's `payment_intent` declares the expand path `amount_details.line_items` at dahlia and endive, and renders it as an empty list object (`has_more: false`), because the mock has no line items. The change goes in the mock's assumption report as a known deviation, and the mock design gets a line in section 5.3. **[C]** The completion of this list is tested with the scripted adapter only (section 12).

### 6.3 Routes

A route has names in braces for the IDs, for example `/v1/invoices/{id}/lines`. The client fills them in. The limit key uses the route, not the path.

The `url` of a sub-list can have a query, for example `/v1/subscription_items?subscription=sub_123` for `subscription.items` and `/v1/invoice_payments?invoice=in_123` for `invoice.payments`. So a route has a path and the names of its query keys, for example `/v1/subscription_items?subscription={id}`. **[C]** For the URL of a sub-list (section 7.1), the client parses the path and the query, and finds the route in a table of the known sub-list routes by the path and the names of the query keys. If the URL matches no known route, the client replaces each path segment and each query value that looks like a Stripe ID (letters, `_`, then letters and digits) with `{id}`, and sends a `ClientEvent::UnknownRoute`. **[C]**

When the client lists a sub-list, it keeps the query of the `url` and adds `limit` and `starting_after` to it. **[C]**

### 6.4 The test of the table

For each resource and each version in `versions`, a test checks against the vendored spec: **[C]**

- the list route and the retrieve route exist as `GET` paths;
- each filter and `created` is a query parameter of the list route at each version of the filter, and only at those versions; each required filter is required in the spec;
- the response schema of the route has `object` with the value of the entry;
- each `ListField` is a list object at its path at each of its versions, and only at those versions; each `Expand` and `Skip` list is in the `x-expandableFields` of the schema that holds it; the items of each `Sent` and `Expand` list have no list;
- each sub-list route in the table of section 6.3 is a `GET` path of the spec, with its query keys;
- for each version that is not in `versions`, the routes do not exist.

The test also walks each object schema of the table, nested objects included, and lists each field that is a list object. Each such field must have a `ListField` for that version. So a new version that adds a list fails the test until someone gives it a mode.

## 7. Complete lists

### 7.1 The rule

After each response, the client walks the JSON of each object. For each value that is a list object (`"object": "list"`) with `has_more: true`, it lists the list's `url` again from the start, with `limit=100`, until `has_more` is false (section 6.3 for a `url` with a query). It then replaces `data` with all the items, and sets `has_more` to false. **[C]** It keeps `total_count` and `url` as Stripe sent them.

The client lists the whole sub-list again, and does not continue after the last embedded item. This costs one request more, but it does not depend on the order of the embedded items being the same as the order of the list. **[C]**

The walk finds each list in the object's own fields, also in a nested object that is not a list. It does not go into the items of a list. **[C]** So each completion is one level deep, and the number of requests for one object is at most the number of its lists times their pages.

In the specs of the three versions, no list item of the first set has a list of its own. The only case is `customer.subscriptions`: each subscription has `items`. Stripe sends `customer.subscriptions` only when the request expands it, and the client does not expand it, because subscriptions are their own resource. The test of section 6.4 keeps this true: an includable list in the table must have items with no lists. If a response still has a list with `has_more: true` in a list item, the client returns `ClientError::InvalidResponse`, so it never returns an incomplete list.

A `Skip` list (for example `customer.sources`) is not in the response, so it is not incomplete. The client expands only the lists that belong to the object and have no resource of their own. **[C]**

### 7.2 Includable lists

For each `Expand` list of the resource at the version of the request, the client adds `expand[]=<path>` to a retrieve, and `expand[]=data.<path>` to a list. The path can have dots, for example `expand[]=data.amount_details.line_items`. The rule of section 7.1 then completes the list. **[C]**

### 7.3 Requests and errors

The requests for a sub-list use the same scope, so the same leaf, and their own endpoint limit. Each has its own retries. If one request for a sub-list fails after its retries, the whole `retrieve` or `list` fails. The client never returns an object with a list that is not complete. **[C]**

A list page of 100 invoices, each with more than 10 lines, makes 101 requests or more. This is the cost of requirement 7. The engine can use a smaller `limit` on such lists.

### 7.4 Events

An event's `data.object` is the state of the object at the time of the event. A sub-list that the client lists now has the current items, not the items at that time. So the client does not complete the lists in an event payload. It returns the event as Stripe sent it. **[C]** The engine decides whether to fetch the object.

## 8. Retries

### 8.1 Classification

The client gives each attempt one `Outcome` and a decision. `<a>` is the account of the scope, and `<route>` is the route of the request. **[C]** The rows extend section 11 of the rate limiter design.

| Response | `Health` | Effects | Retry |
|---|---|---|---|
| 2xx | `Success` | none | no |
| 429, `global-rate` or no reason | `Neutral` | `RateExceeded("account:<a>")` | yes |
| 429, `global-concurrency` | `Neutral` | `ConcurrencyExceeded("account:<a>")` | yes |
| 429, `endpoint-rate` | `Neutral` | `RateExceeded("endpoint:<a>:<route>")` | yes |
| 429, `endpoint-concurrency` | `Neutral` | `ConcurrencyExceeded("endpoint:<a>:<route>")` | yes |
| 429, `resource-specific`, or `lock_timeout` | `Neutral` | none | yes |
| 409, 424 | `Neutral` | none | yes |
| 5xx, a transport error that can be retried, a time-out of the attempt | `Fault` | none | yes |
| a transport error that cannot be retried | `Neutral` | none | no |
| 404 with `resource_missing` on a retrieve | `Success` | none | no; `Fetched::NotFound` |
| other 404, 400 | `Neutral` | `Backoff(<leaf>)` for a backfill or a sweep; none for the other work | no |
| 401 | `Neutral` | none | no; `ClientError::Unauthorized` and `ClientEvent::Unauthorized` |
| 403 on a connected scope (for example `account_invalid`) | `Neutral` | `Backoff("connect/<a>")` | no |
| other 403 | `Neutral` | none | no |

`Stripe-Should-Retry` wins over the Retry column when the response has it. All requests are `GET`, so a retry is always safe.

A 404 with `resource_missing` is a `Success`, because Stripe answered correctly. The rate limiter design says `Neutral`. The difference is that a run of 404s then closes a half-open breaker. **[C]**

A `Backoff` needs a `backoff` setting on the node. The example configuration has it on the templates of backfill and sweep. The client does not require it: without it, the limiter sends `BackoffIgnored`.

### 8.2 The retry loop

For each request: **[C]**

1. Acquire a permit with `attempt = 0`.
2. Send the request through `StripeApi::send`, with the time limit `attempt_timeout_ms` of the work.
3. Classify the response, and finish the permit with its outcome.
4. If the decision is "no retry", return the result.
5. If the attempts reached `max_attempts` of the work, return the last error.
6. Calculate the delay with `full_jitter(base, cap, attempt)`. For a `lock_timeout` or `resource-specific` 429, use `lock_base_ms` as the base, because these clear fast. Send `ClientEvent::Retry`.
7. Acquire a new permit with `attempt + 1` and `not_before = now + delay`. If the limiter returns `RetryBudgetExhausted`, return the last error, with the budget named in it. Go to step 2.

A wait for an open breaker or for a backoff is not an attempt (rate limiter design, section 7.3).

After a 401, the client does not stop the other scopes. The engine gets the error and the event, and decides. **[C]**

### 8.3 Errors

```rust
pub enum ClientError {
    /// Stripe answered with an error, after the retries or with no retry.
    Api { error: Box<ApiError>, attempts: u32 },
    /// The request got no response, after the retries or with no retry.
    Transport { error: StripeTransportError, attempts: u32 },
    /// The attempt did not finish in `attempt_timeout_ms`, after the retries.
    TimedOut { attempts: u32 },
    /// 401.
    Unauthorized(Box<ApiError>),
    /// A retry budget had no room. Holds the last error.
    RetryBudgetExhausted { last: Box<ClientError> },
    /// The limiter refused the request, for example because its node was removed.
    Limiter(AcquireError),
    /// The resource is not at this version, or it is platform only.
    NotAvailable { resource: Resource, reason: &'static str },
    /// A filter that the resource does not have, or a required filter that is missing.
    UnsupportedFilter { resource: Resource, filter: String },
    /// A 2xx body that is not the JSON that the client expects.
    InvalidResponse { route: &'static str, reason: String },
}
```

## 9. Configuration

### 9.1 Types

```rust
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ClientConfig {
    /// The version of each request.
    pub api_version: ApiVersion,
    /// The rate limiter. It must have the shape of section 4.3.
    pub limiter: LimiterConfig,
    /// The retries of each kind of work.
    pub retry: RetryConfigs,
}

pub struct RetryConfigs {
    pub event_poll: RetryConfig,
    pub entity_fetch: RetryConfig,
    pub backfill: RetryConfig,
    pub sweep: RetryConfig,
}

pub struct RetryConfig {
    /// The maximum number of attempts, the first included. At least 1.
    pub max_attempts: u32,
    pub base_ms: u64,
    pub cap_ms: u64,
    /// The base of the delay after a lock time-out or a resource-specific 429.
    pub lock_base_ms: u64,
    /// The time limit of one attempt.
    pub attempt_timeout_ms: u64,
}
```

As in the rate limiter, no field has a default, and durations are integers in milliseconds. **[C]** `ApiVersion` gets `Serialize` and `Deserialize` as its version string, in `ductkit-stripe-schema`. **[C]**

The retry settings are by kind of work, not by account. A connected account uses the settings of its work. **[C]**

### 9.2 Example

The documentation of the crate has a full TOML example: the limiter of the rate limiter design, section 9.2, changed to the shape of section 4.3. The root has the policy `weighted`, `platform` has the weight 80 and `connect` the weight 20, and `connect` has the policy `weighted` with a template of weight 1 for each account. A test parses this example. **[C]**

### 9.3 Validation and changes

`StripeClient::new` and each change through `follow` check: **[C]**

- the limiter configuration, with the limiter's own validation;
- the shape of section 4.3;
- the limit keys of section 4.4;
- each `RetryConfig`: `max_attempts` at least 1, `base_ms` and `lock_base_ms` at most `cap_ms`, `attempt_timeout_ms` more than 0.

If a change is not valid, the client keeps the old configuration, and sends `ClientEvent::ConfigRejected` with each problem and its path. If it is valid, the client gives the limiter configuration to `Limiter::reconfigure`, and uses the new version and retry settings for each request that starts after the change. A request in progress keeps its settings. **[C]**

The client follows the channel itself and calls `reconfigure`. It does not use `Limiter::follow`, because it must check the shape and the retry settings first. **[C]**

## 10. Events

`ClientEventSink` is `Arc<dyn Fn(ClientEvent) + Send + Sync>`, as in the limiter. It must not block. **[C]**

- `Limiter(LimiterEvent)`: each event of the limiter;
- `Retry { scope, route, attempt, delay, error }`: before each retry;
- `GaveUp { scope, route, attempts, error }`: a request that failed after a retry;
- `Unauthorized { scope }`: a 401;
- `UnknownRoute { url }`: section 6.3;
- `ConfigApplied` and `ConfigRejected { error }`.

The engine later forwards these events to its `Observer`.

## 11. Connected accounts

- The client sends `Account::Connected(id)` as `StripeRequest::account`. The adapter puts it in the `Stripe-Account` header.
- The event poll of a connected account is `/v1/events` with that header.
- The first request for an account makes its nodes in the tree (`connect/<A>/...`) and its limits from the templates. The limiter removes them after their idle times.
- `StripeClient::forget_account(id)` removes the node `connect/<A>`, for example after the account disconnects. Its waiting requests fail with `ClientError::Limiter(NodeRemoved)`. **[C]**
- `Resource::Account` is platform only: `/v1/accounts` lists the connected accounts.

## 12. Tests

The tests check the behaviour that a caller of the client sees. They use the Stripe mock (with its rate limit and error faults) for the HTTP behaviour, and a scripted `StripeApi` with the paused Tokio time for the exact retry times. **[C]** The scripted adapter is not a mock of the client's own code: it stands for Stripe, and it has no side effects.

**Scopes and configuration**

- Each scope gets its grant at its path of section 4.2, for the platform and for a connected account. A connected scope sends the `Stripe-Account` header.
- With the example configuration and the connected accounts always waiting, the platform gets its share of the grants.
- Each rule of section 9.3 rejects a configuration, with the path of the problem. A change that is not valid keeps the old configuration and sends `ConfigRejected`. A valid change applies to the next request.
- The TOML example parses and passes the validation.
- `AccountId` rejects a value without `acct_`, or with `/` or `:`.
- `forget_account` removes the nodes of the account; a request that waits there fails with `ClientError::Limiter(NodeRemoved)`, and the next request of the account makes the nodes again.
- `set_sweep_deadline` changes the order of the grants among the sweeps: the sweep with the earlier deadline goes first.
- `list_all` gives each object of a list with more than one page, in order, and stops after the last page. An error in a page ends the stream with that error.

**Resources**

- The test of the table (section 6.4).
- Each resource of the first set lists and retrieves against the mock, at each version that has it. `invoice_payment` at acacia gives `NotAvailable`. `account` in a connected scope gives `NotAvailable`.
- A filter that the resource does not have, and a missing required filter, give `UnsupportedFilter` with no request.
- The retrieve of a deleted customer gives `Deleted`. The retrieve of a deleted product, and of an ID that does not exist, gives `NotFound`.
- At acacia, a request for an invoice sends no `expand[]=payments`, and a filter that exists only at dahlia gives `UnsupportedFilter`.

**Complete lists**

- An invoice with 11 lines and more than 100 lines, by retrieve and in a list page, has all its lines, and `has_more` is false.
- A subscription whose `items` has `has_more: true` (scripted adapter) gets all its items through the `url` with the query `subscription=`. The request has one `?`, and its endpoint limit uses the route `/v1/subscription_items?subscription={id}`.
- `invoice.payments`, `charge.refunds` and the `line_items` of a checkout session are there and complete against the mock, by retrieve and in a list page (`expand[]=data.<path>`). `invoice.payments` uses the `url` with the query `invoice=`.
- `payment_intent.amount_details.line_items` with `has_more: true` (scripted adapter) is complete, by retrieve and in a list page, through `/v1/payment_intents/{id}/amount_details_line_items`. Against the mock, a payment intent at dahlia and endive retrieves and lists with the expand path, and has an empty list.
- A list item that has a list with `has_more: true` (scripted adapter) gives `ClientError::InvalidResponse`, and the client returns no object.
- In a connected scope, each request for a sub-list sends the `Stripe-Account` header.
- `fetched_at` of an object whose lists needed more requests is the time of the first response.
- A failed request for a sub-list, after its retries, fails the whole request.
- An event payload is returned as Stripe sent it.
- An unknown sub-list URL gets a route with `{id}` and sends `UnknownRoute`.

**Retries**

- Each row of the table in section 8.1 gives its outcome, effects and decision.
- `Stripe-Should-Retry: false` stops a retry of a 5xx; `true` allows a retry.
- The delays follow `full_jitter` with the seed; a lock time-out uses `lock_base_ms`.
- A request stops after `max_attempts`, with the last error and the count.
- A retry with no budget gives `RetryBudgetExhausted`.
- An attempt that does not finish in `attempt_timeout_ms` is a fault and is retried.
- Against the mock with its rate-limit fault on, a backfill of each resource finishes with all objects, and the limiter's rate decreases.

**The move**

- The tests of `crates/engine/tests/stripe.rs` move to the client crate and pass. The engine still exports each type.

## 13. Decisions

| Decision | Mark |
|---|---|
| A separate crate, `ductkit-stripe-client`. | [D] |
| `StripeApi` and its types move into the client crate; the engine re-exports them. | [D] |
| Raw JSON, not generated types. | [D] |
| `GET` only. | [D] |
| Connected accounts are a part of the scope that combines with each kind of work. | [D] |
| Fixed limiter paths. | [D] |
| The paths `platform/...` and `connect/<A>/...`, with the same work subtree. | [C] |
| The client checks the shape of the limiter configuration. | [C] |
| Two limits of each request: `account:<a>` and `endpoint:<a>:<route>`. | [C] |
| Each connected account is assumed to have its own Stripe limits; the configuration can do both. | [C] |
| A static table of resources, checked against the specs by a test. Each filter and each list has its own versions. | [C] |
| A route has a path and the names of its query keys, so a sub-list `url` with a query has a route. | [C] |
| Each list has a mode (`Sent`, `Expand`, `Skip`) from calibration, because the spec does not tell them apart. | [C] |
| The first set is the set of the mock. | [C] |
| A sub-list is completed by a full new listing of its `url`. Only the lists of the object itself, not the lists in list items. | [C] |
| The table names the includable lists to expand; the others (for example `customer.subscriptions`) are not expanded. | [C] |
| The client never returns an object with a list that is not complete. | [C] |
| Event payloads are not completed. | [C] |
| The classification of section 8.1, with a `resource_missing` 404 as a `Success`. | [C] |
| Retry settings by kind of work; a separate base for lock time-outs; a time limit for each attempt. | [C] |
| A 401 does not stop the other scopes; the engine decides. | [C] |
| No defaults in the configuration; durations in milliseconds. | [C] |
| The client follows the channel itself and calls `Limiter::reconfigure`. | [C] |
| Events through a non-blocking callback. | [C] |
| `forget_account` removes the nodes of a connected account. | [C] |
| The engine only re-exports in this step; it does not make a client yet. | [C] |
| The mock declares `amount_details.line_items` of a payment intent and renders it empty, as a known deviation. | [C] |
