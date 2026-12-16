# Stripe client: design

Date: 2026-12-12. Status: approved on 2026-12-12.

The sync engine reads Stripe in four kinds of work: it polls the events, fetches single objects, backfills and sweeps. It does this for the platform account and for connected accounts. The **Stripe client** is the layer between this work and the host's `StripeApi` adapter. It sends each request through the rate limiter (`docs/2026-12-12-rate-limiter-design.md`), retries it when this is safe, and returns each object with all of its lists complete.

Every decision here is marked as one of:

- **[D]** decided by Violet in the design conversation;
- **[C]** a call made while writing. Violet approved all of them with this document on 2026-12-12;
- **[I]** a change or an addition made during the implementation. Violet approved all of them on 2026-12-13.

Section 13 lists all of them in one place. Section 13.1 lists the [I] items.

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
11. The configuration can change at run time. A configuration that is not valid at the start makes no client. A change that is not valid fails the client: it does not keep the old configuration (section 9.3). **[C]**

**Not in this design**

- `POST` and `DELETE` requests, and `Idempotency-Key`.
- The search API (`/v1/*/search`).
- The `/v2/core/events` feed. It can come later as a new resource.
- How the engine uses the scopes: the cursors of the backfills, the order of the sweeps, the deadlines, and the processing of events. That belongs to the design of the sync engine.
- Completing the lists inside an event payload (section 7.4).

## 3. The crate and the move of `StripeApi`

`docs/2026-12-13-observer-design.md` changed this section.

`ductkit-engine` will depend on the client. So the client cannot depend on the engine, and the types that both use move into the client crate. **[D]**

| Moves from `crates/engine/src/stripe.rs` to `crates/stripe-client` | Stays in `crates/engine` |
|---|---|
| `StripeApi`, `StripeApiExt`, `StripeRequest`, `StripeResponse`, `StripeTransportError`, `StripeError`, `ApiError`, `ApiErrorKind`, `ErrorType`, `RateLimitReason`, and their tests (`crates/engine/tests/stripe.rs`). | A re-export of each of these types, so that the public API of the engine does not change. |

The client crate depends on `ductkit-ratelimit`, `ductkit-observer` (for the `Emitter` of its events), `ductkit-stripe-schema` (for `ApiVersion` and, in its tests, for the specs), `async-trait`, `bytes`, `http`, `serde`, `serde_json`, `thiserror`, `tokio`, `tokio-util` (for the `TaskTracker` and the `CancellationToken` of `close_and_wait`) and `rand`. It also depends on `futures-core` and `futures-util`, for the stream of `list_all`. Its tests use `ductkit-observer` with its feature `testing`, `ductkit-stripe-mock`, `reqwest` and `toml`. **[C]**

In this step, the engine only moves the types and re-exports them. It does not make a client yet. `Engine::new` keeps its signature. **[C]** (Later, `docs/2026-12-13-observer-design.md` changed the second argument of `Engine::new` to an `Emitter<Event>`. The engine re-exports `ClientEvent` and `LimiterEvent`. Later still, `docs/2026-12-14-supervisor-design.md` changed it to the host's `Arc<dyn Observer<Event>>`.)

| Module | Contents |
|---|---|
| `api` | The types that move from the engine. |
| `scope` | `Scope`, `Work`, `Account`, and their limiter paths and limit keys (section 4). |
| `resource` | `Resource`, `ResourceSpec` and the static table (section 6). |
| `config` | `ClientConfig`, `RetryConfig` and the validation (section 9). |
| `classify` | The mapping from a response to an `Outcome` and a retry decision (section 8). |
| `client` | `StripeClient`, `ScopedClient`, the retry loop and the completion of lists (sections 5 and 7). |
| `event` | `ClientEvent` (section 10). |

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

`Scope::new(work)` gives a scope for the platform. `scope.on(Account::Connected(id))` gives the same work for a connected account. **[C]** `AccountId` checks that the value starts with `acct_` and contains no `/` and no `:`, because it goes into a limiter path and into limit keys. **[C]** After `acct_`, it also requires one or more ASCII letters, digits or `_`, because the value goes into the `Stripe-Account` header. **[I]**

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
- `platform` has the **work subtree**: a static leaf `events`, and a static node `bulk`. `bulk` has a static leaf `fetch`, and two static nodes `backfill` and `sweep`. Each of these two has a template that is a leaf. `sweep` has the policy `deadline`, so that `set_sweep_deadline` has an effect.
- `connect` has a template. The template has the same work subtree, and a `backoff` setting, so that the backoff of an account that is not valid (section 8.1) has an effect.

The limiter itself already rejects a path that does not lead to a leaf. The check of the client finds the problem at start, with a clear message, and not at the first request of a scope.

### 4.4 Limit keys

Each request also names two limits of its own. **[C]**

| Key | Meaning |
|---|---|
| `account:<a>` | All requests for one account. `<a>` is `platform` or the `acct_` ID. |
| `endpoint:<a>:<route>` | All requests for one account to one route, for example `endpoint:platform:/v1/invoices/{id}/lines`. |

`<route>` in the key is the path of the route only, with each ID replaced by a name in braces, and with no query (section 6.3). So a direct list of `/v1/subscription_items` and the completion of `subscription.items` use the same key, and the number of keys stays bounded. **[I]** This is true for the known routes and for an unknown route whose IDs are the IDs of the objects above the list. If an unknown `url` has another ID, that ID stays in the route, so each object gets its own key. The limiter removes each key after its idle time, and `UnknownRoute` shows the route. The configuration must have a fixed limit or a limit template that matches each key. The check of section 9.3 requires a limit template with the prefix `account:` and a limit template with the prefix `endpoint:`. A longer template, for example `endpoint:platform:`, is allowed beside them. A fixed limit can replace a template for one key, for example `account:platform`. **[C]**

A limit for each account is in the key, not in the nodes, because the nodes of a template all name the same keys. If Stripe counts the requests for connected accounts against the platform, put a fixed limit on the node `connect` in the configuration. If Stripe counts them against each connected account, the template `account:` does this. The client works with both. Which one is true is *assumed* to be "each connected account has its own limits", and is not calibrated yet. **[C]**

## 5. The API

`docs/2026-12-13-observer-design.md` changed this section. `new` and `follow` take an `Emitter<ClientEvent>`, and the client has `close_and_wait`. The change of 2026-12-16 added `failed` and `ClientError::ConfigInvalid` (section 9.3).

```rust
impl StripeClient {
    /// Makes a client with a fixed configuration.
    pub fn new(api: Arc<dyn StripeApi>, config: ClientConfig, events: Emitter<ClientEvent>)
        -> Result<StripeClient, ConfigError>;

    /// Makes a client that follows a watch channel. `select` takes the client's
    /// configuration out of a larger value, for example the engine's `Config`.
    pub fn follow<T: Send + Sync + 'static>(
        api: Arc<dyn StripeApi>,
        config: watch::Receiver<T>,
        select: impl Fn(&T) -> ClientConfig + Send + 'static,
        events: Emitter<ClientEvent>,
    ) -> Result<StripeClient, ConfigError>;

    /// A handle for one scope. It is cheap.
    pub fn scope(&self, scope: Scope) -> ScopedClient;

    /// Sets or clears the deadline of a sweep (rate limiter design, section 4.4).
    pub fn set_sweep_deadline(&self, account: &Account, resource: Resource, deadline: Option<Instant>)
        -> Result<(), ClientError>;

    /// Removes the nodes of a connected account (section 11). An account with no nodes
    /// has nothing to remove: this returns `Ok`. [I]
    pub fn forget_account(&self, account: &AccountId) -> Result<(), ClientError>;

    /// Completes with the error when the client fails (section 9.3). It never completes for
    /// a client that does not fail.
    pub fn failed(&self) -> impl Future<Output = ConfigError> + Send + use<>;

    /// The limiter's snapshot, for a status page.
    pub fn snapshot(&self) -> Snapshot;

    /// Stops the task of `follow` and closes the limiter at the call. The future waits until
    /// the task of `follow` and the limiter have stopped.
    pub fn close_and_wait(&self) -> impl Future<Output = ()> + Send + use<>;
}

impl ScopedClient {
    /// Retrieves one object. Each list in it is complete.
    pub async fn retrieve(&self, resource: Resource, id: &str) -> Result<Fetched, ClientError>;

    /// Lists one page. Each list in each object is complete.
    pub async fn list(&self, resource: Resource, params: &ListParams) -> Result<Page, ClientError>;

    /// Retrieves the account of the scope: the platform's own account, or the connected
    /// account (`/v1/account`).
    pub async fn own_account(&self) -> Result<Object, ClientError>;

    /// Lists each page, from `params`, as a stream. An error ends the stream with that error.
    pub fn list_all(&self, resource: Resource, params: ListParams)
        -> impl Stream<Item = Result<Object, ClientError>> + Send + 'static;

    /// The scope of this handle. [I]
    pub fn scope(&self) -> &Scope;
}
```

A `StripeClient` is cheap to clone. **[C]** The `Instant` of `set_sweep_deadline` is `tokio::time::Instant`, as in the limiter. **[I]**

The client gives `events.map(ClientEvent::Limiter)` to its limiter. So the events of the limiter go to the same queue as the events of the client, in one order.

The client spawns its task of `follow` on a `tokio_util::task::TaskTracker`, and stops it with a `CancellationToken`. The task also stops when the last clone of the client is dropped, when the channel closes, or when the client fails (section 9.3). `close_and_wait` stops the task of `follow` and closes the limiter when the caller calls it, not when the caller first polls the future. This is the same for a client from `new` and a client from `follow`. The future waits until the task of `follow` and the limiter have stopped. Each call waits, also a second call. After `close_and_wait`, the client's own tasks send no event. The caller obeys these rules:

- Finish each request before the close. A request that starts after the close returns `ClientError::Limiter(AcquireError::Closed)` and sends no event. A request in progress returns this error at its next permit. If it sent `Retry` before, it then sends `GaveUp`, after the close.
- Do not call `set_sweep_deadline` or `forget_account` after the close.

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
    /// The cursor of the next page, in the direction of the request: `After` the last
    /// object for a forward page, `Before` the first object for a backward page. None if
    /// the page is empty.
    pub next_cursor: Option<Cursor>,
}
```

`ListParams` holds `limit`, one optional `cursor` (`Cursor::After(id)` for `starting_after`, `Cursor::Before(id)` for `ending_before`, so a request cannot have both), the `parent` ID for a list route with a parent, the `created` range (`gt`, `gte`, `lt`, `lte`) and other filters by name. The client rejects a filter that the resource's table entry does not list at the version of the request, and a missing required filter, before it sends the request (`ClientError::UnsupportedFilter`). For example, `subscription_items` needs the filter `subscription`. **[C]**

A filter name can have parts in brackets, for example `payment[payment_intent]` or `lookup_keys[]`. The client checks the name before the first `[` against the table, and sends the whole name, percent-encoded. Only the exact name satisfies a required filter. A name with other characters than lower-case letters, digits, `_` and well-formed brackets gives `UnsupportedFilter`. **[I]** A `limit` outside 1 to 100 also gives `UnsupportedFilter`, with the filter `limit`, and no request. **[I]**

The client percent-encodes each ID that it puts in a path segment or a cursor, and each filter value in the query. Only letters, digits, `-`, `.`, `_` and `~` stay as they are. So an ID from an unverified source, for example a webhook, cannot change the route of a request, and a custom ID, for example the product ID `gold-plan`, still works. The client rejects only an empty ID and the IDs `.` and `..`, with `ClientError::InvalidId`, and sends no request. A URL parser removes the segments `.` and `..` from a path, also in the encoded forms such as `%2e%2e`, so encoding does not protect them. **[C]**

The engine controls the pagination of a list with `list` and its cursor, so that it can save the cursor of a backfill. `list_all` is a convenience. **[C]** `list_all` requests a page only when the caller polls the stream and the objects of the last page are used up. It does not fetch ahead, and it runs no task of its own. So between pages it holds no permit of the limiter, and a stream that the caller drops sends no more requests. **[I]**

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
    /// The parent of the list route, if the route has one, for example `customer` for
    /// `/v1/customers/{id}/payment_methods`. `ListParams::parent` gives its ID.
    pub list_parent: Option<&'static str>,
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
    /// False if the client returns the objects as Stripe sent them, with no completion
    /// of lists and no check of section 7.1. Only `event` has false (section 7.4).
    pub complete_lists: bool,
}

pub struct Filter {
    pub name: &'static str,
    /// True if the list requires it.
    pub required: bool,
    /// The versions that have it.
    pub versions: &'static [ApiVersion],
    /// The `param` that Stripe names when the object of the filter does not exist, if it is
    /// not `name`. For example, the filter `subscription` of `/v1/invoices` has `id`
    /// (mock calibration T.21).
    pub error_param: Option<&'static str>,
}

pub struct ListField {
    /// The path of the list in the object, with dots for a nested object, for example
    /// `lines` or `amount_details.line_items`.
    pub path: &'static str,
    pub mode: ListMode,
    /// The versions that have it.
    pub versions: &'static [ApiVersion],
    /// The route of the list's `url`, for example `/v1/invoices/{id}/lines`. The table of
    /// the known sub-list routes (section 6.3) is made from these. [I]
    pub route: Option<&'static str>,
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

The first set is the resources of the mock's endpoints (mock design, section 5.3), with these differences: payment methods are listed only through their customer, and `/v1/account` is a retrieve of the scope's own account (section 5), not a resource. The mock's `/v1/webhook_endpoints` and `/v2/core/*` are not in the first set. **[C]** It has common resources and resources with special lists. The lists come from a walk of the object schemas of the three specs, nested objects included:

| Resource | Special lists and filters |
|---|---|
| `customer` | the retrieve of a deleted customer gives a stub; `tax_ids` is `Expand` (its route is `/v1/customers/{id}/tax_ids`); `sources` (deprecated) and `subscriptions` (its own resource) are `Skip` (section 7.1) |
| `product`, `price` | none; the retrieve of a deleted product gives 404 `resource_missing`, so `Fetched::NotFound` (mock design, section 9.2, T.2) |
| `subscription` | `items` is `Sent` (Stripe does not cut it, but the client completes it if `has_more` is true) |
| `subscription_item` | the list requires `subscription` |
| `invoice` | `lines` is `Sent` and cut at 10; `payments` is `Expand`, at dahlia and endive only; the filter `subscription` has the `error_param` `id` |
| `invoiceitem` | none |
| `invoice_payment` | not at acacia |
| `payment_intent` | `amount_details.line_items` is `Expand`, at dahlia and endive only (up to 200 items; its route is `/v1/payment_intents/{id}/amount_details_line_items`) |
| `charge` | `refunds` is `Expand` |
| `refund` | none |
| `payment_method` | the list is `/v1/customers/{id}/payment_methods`, with the parent `customer` and the filter `type` (see below) |
| `checkout.session` | `line_items` is `Expand` |
| `event` | section 7.4 |
| `account` | platform only; `external_accounts` is `Sent` |

On Stripe, `/v1/payment_methods` without `customer` does not list the payment methods that are attached to customers; the API reference sends the caller to `/v1/customers/{customer}/payment_methods` for those. So a backfill or a sweep of payment methods goes through each customer. **[C]** The mock serves both routes (its calibration H.9 says only that `customer` is not required).

The spec does not tell a list that Stripe sends from a list that needs `expand[]`: `x-expandableFields` also names `invoice.lines` and `subscription.items`. So the mode of each list comes from the mock's calibration and the API reference. The mode of `amount_details.line_items` is *assumed* (`Expand`) and is not calibrated yet. **[C]**

The mock does not have `amount_details.line_items` or `customer.tax_ids` now: it answers 400 to an expand path that a type does not declare (`crates/stripe-mock/src/claims.rs`), and it has no route for these sub-lists. So this work makes one small change to the mock: **[C]**

- The mock's `payment_intent` declares the expand path `amount_details.line_items`. The mock declares expand paths for each type, not for each version, so it accepts the path at each version. It renders an empty list object only at dahlia and endive, where the field exists, with `has_more: false` and the `url` `/v1/payment_intents/<id>/amount_details_line_items`.
- The mock's `customer` declares the expand path `tax_ids`, and renders an empty list object with `has_more: false` and the `url` `/v1/customers/<id>/tax_ids`.
- The mock has no line items and no tax IDs, so the lists are empty. Each change goes in the mock's assumption report as *assumed* (not observed), and the mock design gets a line in section 5.3.

The completion of these two lists is tested with the scripted adapter only (section 12).

### 6.3 Routes

A route has names in braces for the IDs, for example `/v1/invoices/{id}/lines`. The client fills them in. The table always writes `{id}`, also where the spec has another name (`{invoice}`, `{intent}`). The limit key uses the route, not the path.

The `url` of a sub-list can have a query, for example `/v1/subscription_items?subscription=sub_123` for `subscription.items` and `/v1/invoice_payments?invoice=in_123` for `invoice.payments`. So a route has a path and the names of its query keys, for example `/v1/subscription_items?subscription={id}`. **[C]** For the URL of a sub-list (section 7.1), the client parses the path and the query, and finds the route in a table of the known sub-list routes by the path and the names of the query keys. If the URL matches no known route, the client replaces each path segment that is a Stripe ID with `{id}`, replaces each query value with `{value}`, and sends a `ClientEvent::UnknownRoute`. **[C]** The client does not guess which segments are IDs. A segment is an ID only if it is equal to the `id` of an object above the list: the object that the client completes, or a nested object that holds the list. The client keeps each other segment as it is. So for the customer `cus_abc`, `/v1/customers/cus_abc/widgets` gives `/v1/customers/{id}/widgets`, and `/v1/widgets/wd_1A/parts` stays as it is. **[I]** The client sends `UnknownRoute` once for each unknown route, not once for each object. **[I]** A `url` that does not start with `/v1/` gives `InvalidResponse`, with no request. **[I]** The query keys of a route are only for this match. The limit key uses the path only (section 4.4).

When the client lists a sub-list, it keeps the query of the `url` and adds `limit` and `starting_after` to it. **[C]**

### 6.4 The test of the table

For each resource and each version in `versions`, a test checks against the vendored spec: **[C]**

- the list route and the retrieve route exist as `GET` paths;
- each filter and `created` is a query parameter of the list route at each version of the filter, and only at those versions; each required filter is required in the spec;
- the response schema of the route has `object` with the value of the entry;
- each `ListField` is a list object at its path at each of its versions, and only at those versions; each `Expand` and `Skip` list is in the `x-expandableFields` of the schema that holds it; the items of each `Sent` and `Expand` list have no list;
- each sub-list route in the table of section 6.3 is a `GET` path of the spec, with its query keys;
- in these checks, each name in braces matches each name in braces of the spec path, so `{id}` matches `{invoice}`;
- for each version that is not in `versions`, the routes do not exist.

The test also walks each object schema of the table, nested objects included, and lists each field that is a list object. Each such field must have a `ListField` for that version. So a new version that adds a list fails the test until someone gives it a mode. The walk does not go into an embedded object of another resource (a schema with its own `x-resourceId`), because the entry of that resource covers its lists. **[I]** For a route with a parent, the name in braces of the spec path must be the `list_parent` of the entry; a route with no `list_parent` must have no name in braces. **[I]**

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

These responses give `InvalidResponse`, because the client cannot complete the list from them: **[I]**

- a page (of a list or a sub-list) with `has_more: true` and no objects;
- a page of a list with `has_more: true` whose next cursor is the cursor of the request, and a page of a sub-list or of `list_all` with `has_more: true` whose cursor the listing used before, so the listing does not move forward (`list_all` ends its stream with this error);
- a retrieve body whose `object` is not the `object` of the resource, and a list item with no string `id` or `object`.

For an error of a sub-list, the `route` of `InvalidResponse` is the known sub-list route, or the route of the parent if the sub-list route is unknown. The `reason` holds the `url` of the sub-list. **[I]**

A list page of 100 invoices, each with more than 10 lines, makes 101 requests or more. This is the cost of requirement 7. The engine can use a smaller `limit` on such lists.

### 7.4 Events

An event's `data.object` is the state of the object at the time of the event. A sub-list that the client lists now has the current items, not the items at that time. So the client does not complete the lists in an event payload. It returns the event as Stripe sent it. **[C]** The engine decides whether to fetch the object.

## 8. Retries

### 8.1 Classification

The client gives each attempt one `Outcome` and a decision. `<a>` is the account of the scope, and `<route>` is the route of the request. **[C]** The rows extend section 11 of the rate limiter design.

| Response | `Health` | Effects | Retry |
|---|---|---|---|
| 2xx | `Success` | none | no |
| 429, `global-rate`, no reason, or a reason that the client does not know **[I]** | `Neutral` | `RateExceeded("account:<a>")`; for a reason that the client does not know, also `ClientEvent::UnknownRateLimitReason` **[I]** | yes |
| 429, `global-concurrency` | `Neutral` | `ConcurrencyExceeded("account:<a>")` | yes |
| 429, `endpoint-rate` | `Neutral` | `RateExceeded("endpoint:<a>:<route>")` | yes |
| 429, `endpoint-concurrency` | `Neutral` | `ConcurrencyExceeded("endpoint:<a>:<route>")` | yes |
| 429, `resource-specific`, or `lock_timeout` | `Neutral` | none | yes |
| 409, 424 | `Neutral` | none | yes |
| 5xx, a transport error that can be retried, a time-out of the attempt | `Fault` | none | yes |
| a transport error that cannot be retried | `Neutral` | none | no |
| 404 with `resource_missing` on a retrieve | `Success` | none | no; `Fetched::NotFound` |
| 400 or 404 on a request for a sub-list (for example, the parent was deleted between the requests) | `Neutral` | none | no; the call fails with `ClientError::Api` |
| 400 or 404 `resource_missing` on `list` or `list_all` whose `param` is the `list_parent` of the resource, `id`, a filter of the request, or the `error_param` of a filter (for example the payment methods of a deleted customer, or `/v1/subscription_items?subscription=` for a subscription that does not exist) | `Neutral` | none | no; `ClientError::ParentNotFound` |
| 400 or 404 on `list` or `list_all` with a cursor, whose `param` is `starting_after`, `ending_before` or `invoice_payment` (the cursor names an object that does not exist, or an object that the list does not accept as its cursor) | `Neutral` | none | no; `ClientError::CursorNotFound` |
| other 404, 400 | `Neutral` | `Backoff(<leaf>)` for a backfill or a sweep; none for the other work | no |
| 401 or 403 with the code `account_invalid`, on a connected scope | `Neutral` | `Backoff("connect/<a>")` | no; `ClientError::AccountInvalid` and `ClientEvent::AccountInvalid` |
| other 401 | `Neutral` | none | no; `ClientError::Unauthorized` and `ClientEvent::Unauthorized` |
| other 403 | `Neutral` | none | no |
| other 4xx (for example 402, 405) | `Neutral` | none | no |

The row for `account_invalid` uses the code, not the status, because it is not known whether Stripe answers 401 or 403 for a connected account that the platform cannot use. The mock answers 403 (its calibration G.2: the code and the type are calibrated, the status is *assumed*). This needs calibration on a Connect platform. **[C]**

The client uses the first row that matches, from the top of the table. So an error on a request for a sub-list is always `ClientError::Api`, also when its `param` is a cursor. **[C]**

On a list, the `param` of the error tells the parent from the cursor. The status does not. Stripe answers most of these errors with 400 (mock calibration T.25). These errors are 404:

- a cursor of `/v1/invoice_payments`, with the `param` `invoice_payment` (T.24);
- the filter `subscription` of `/v1/invoices`, with the `param` `id` (T.21);
- the filter `payment_intent` of `/v1/refunds` (T.21);
- a parent in the path of a list route (T.20).

A retrieve of an ID that does not exist always gives 404. **[C]**

Sometimes the parent and the cursor both name objects that do not exist. Then the error names only one of them, and the endpoint decides which (T.23). These lists name the parent: `/v1/subscriptions`, `/v1/subscription_items`, `/v1/invoices/{id}/lines` and `/v1/charges/{id}/refunds`. The other lists name the cursor. So the caller can get `CursorNotFound` first. When it starts the list again without the cursor, it gets `ParentNotFound`. **[C]**

A filter that names a deleted object is not always an error. Five lists accept a deleted customer as a filter: `/v1/invoices`, `/v1/charges`, `/v1/subscriptions`, `/v1/invoiceitems` and `/v1/payment_intents` (T.22). The charges and payment intents of a deleted customer stay in their lists (T.26). `/v1/payment_methods?customer=` and `/v1/checkout/sessions?customer=` refuse a deleted customer with 400 (T.22). `/v1/prices?product=` refuses a deleted product with 400, so it gives `ParentNotFound` (T.27). Stripe never deletes a subscription. So a subscription filter gives `ParentNotFound` only for an ID that does not exist. **[C]**

On most lists, a cursor is a position in the list. It is not a check that its object is in the list. In these cases, the list continues from the position of the cursor (mock calibration H.4, T.19):

- the cursor names a deleted object;
- the object left the list, for example a payment method detached between two pages;
- the object never was in the list, for example a payment method of another customer, or a refund of another charge in `/v1/refunds?charge=`.

T.19 tried two lists. The other lists are *assumed* to do the same. Three lists accept only their own members as the cursor: `/v1/subscription_items?subscription=`, `/v1/invoices/{id}/lines` and `/v1/charges/{id}/refunds` (T.19). So `CursorNotFound` comes from these cursors:

- a cursor that names an object that does not exist;
- an object that is not a member of one of these three lists, for example a subscription item removed between two pages;
- an event after its retention.

**[C]**

`Stripe-Should-Retry` wins over the Retry column when the response has it. All requests are `GET`, so a retry is always safe.

A 404 with `resource_missing` on a retrieve is a `Success`, because Stripe answered correctly. The rate limiter design says `Neutral`. The difference is that a run of 404s then closes a half-open breaker. **[C]**

A `Backoff` needs a `backoff` setting on the node. The example configuration has it on the templates of backfill and sweep, and on the template of `connect`. The client requires it only on the template of `connect` (section 4.3): without it on the other nodes, the limiter sends `BackoffIgnored`.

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
    /// A retry budget had no room. `node` is the node of the budget. Holds the last error.
    RetryBudgetExhausted { node: NodePath, last: Box<ClientError> },
    /// The limiter refused the request, for example because its node was removed.
    Limiter(AcquireError),
    /// The resource is not at this version, or it is platform only.
    NotAvailable { resource: Resource, reason: &'static str },
    /// A filter that the resource does not have, or a required filter that is missing.
    UnsupportedFilter { resource: Resource, filter: String },
    /// An empty ID, or the ID `.` or `..`.
    InvalidId { id: String },
    /// A list whose cursor names an object that does not exist, or an object that the list
    /// does not accept as its cursor. Stripe answered 400 or 404. Its `param` is the name of
    /// the cursor, or `invoice_payment` on invoice payments.
    /// A deleted object as the cursor does not give this error (section 8.1). The caller
    /// starts the list again, or continues from another cursor.
    CursorNotFound { resource: Resource, cursor: Cursor },
    /// A list whose parent or filter object does not exist, for example the payment
    /// methods of a deleted customer. Stripe answered 400 or 404 `resource_missing`.
    /// `param` is the name of the parent or the filter, and `id` is its value. When Stripe
    /// names `id`, the client uses the `list_parent` for a parent in the path, or the
    /// filter whose `error_param` is `id` (section 8.1).
    ParentNotFound { resource: Resource, param: String, id: String },
    /// A connected account that the platform cannot use, for example after a disconnect
    /// (the code `account_invalid`).
    AccountInvalid { account: AccountId, error: Box<ApiError> },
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
    /// The seed of the random numbers for the delays of the retries. None: a random seed.
    /// The limiter has its own seed in `limiter.seed`. A change of the seed after the start
    /// has no effect, as for the seed of the limiter. [I]
    pub seed: Option<u64>,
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

The documentation of the crate has a full TOML example: the limiter of the rate limiter design, section 9.2, changed to the shape of section 4.3. The root has the policy `weighted`, `platform` has the weight 80 and `connect` the weight 20, and `connect` has the policy `weighted` with a template of weight 1 for each account. The template of `connect` has a `backoff`, and each `sweep` has the policy `deadline`. A test parses this example. **[C]**

### 9.3 Validation and changes

`StripeClient::new` and each change through `follow` check: **[C]**

- the limiter configuration, with the limiter's own validation;
- the shape of section 4.3;
- the limit keys of section 4.4;
- each `RetryConfig`: `max_attempts` at least 1, `base_ms` and `lock_base_ms` at most `cap_ms`, `attempt_timeout_ms` more than 0.

If a change is not valid, the client fails. It does not keep the old configuration, because a configuration that the host sends must be in effect or fail loudly. **[D]** The client sends `ClientEvent::ConfigInvalid` with each problem and its path, and closes its limiter. Each waiting request and each later request returns `ClientError::ConfigInvalid` with the problems, and sends no request to Stripe. A request that waits for a retry sends `GaveUp` first. `set_sweep_deadline` and `forget_account` return the same error and change nothing. `StripeClient::failed` completes with the problems. The failure stays, also after a valid value, and the task of `follow` stops. The owner closes the client with `close_and_wait` and makes a new one: in the engine, the supervisor restarts the child `stack` (supervisor design, section 8.4). After `close_and_wait`, a request returns `ClientError::Limiter(AcquireError::Closed)`, also after a failure. **[D]** If it is valid, the client gives the limiter configuration to `Limiter::reconfigure`, and uses the new version and retry settings for each request that starts after the change. A request in progress keeps its settings. **[C]**

The client follows the channel itself and calls `reconfigure`. It does not use `Limiter::follow`, because it must check the shape and the retry settings first. **[C]** As `Limiter::follow` does, it applies a value only if it is different from the configuration that the client applied last, so a change to another part of the engine's `Config` does nothing. Its task stops when the channel closes, when the last clone of the `StripeClient` is dropped, or when the client fails. **[C]**

## 10. Events

`docs/2026-12-13-observer-design.md` changed this section.

The client sends its events to the `Emitter<ClientEvent>` of `new` or `follow` (`ductkit-observer`). In async code, it uses `send_and_wait`, so the client continues only after the observer has the event. In synchronous code, it uses `send`. The observer design (section 6.2) decided this rule.

| Event | Method | Reason |
|---|---|---|
| `Limiter(..)` | `send` | The limiter sends it, through the mapped emitter (section 5). |
| `Retry` | `send_and_wait` | Async code. The retry starts after the observer has the event. |
| `GaveUp`, `Unauthorized`, `AccountInvalid` | `send_and_wait` | Async code. The caller gets the error after the observer has the event. |
| `UnknownRoute`, `UnknownRateLimitReason` | `send` | They come from synchronous helpers. They are for logs. |
| `ConfigApplied`, `ConfigInvalid` | `send` | They come from `apply`, a synchronous function. |

The events:

- `Limiter(LimiterEvent)`: each event of the limiter;
- `Retry { scope, route, attempt, delay, error }`: before each retry. `attempt` counts the retries, so the first retry has `attempt` 1. `error` is the text of the `ClientError`; **[I]**
- `GaveUp { scope, route, attempts, error }`: a request that failed after a retry, or after a `Retry` event whose retry the limiter then refused (for example, the retry budget had no room, or `forget_account` removed the node); **[I]**
- `Unauthorized { scope }`: a 401 that is not `account_invalid`;
- `AccountInvalid { account }`: section 8.1;
- `UnknownRoute { url }`: section 6.3, once for each unknown route; **[I]**
- `UnknownRateLimitReason { reason }`: a 429 with a `Stripe-Rate-Limited-Reason` that the client does not know (section 8.1), once for each value. An empty value is no reason; **[I]**
- `ConfigApplied`, and `ConfigInvalid { error }` when a change is not valid and the client fails (section 9.3).

The client keeps the routes and the reasons that it sent an event for, at most 1,000 of each, because Stripe controls the values. After that number, it sends no more events of that kind. **[I]**

When the engine makes a client, it will give it `events.map(Event::StripeClient)`. Then the events of the client and of its limiter go to the host's `Observer` with the other events of the engine.

## 11. Connected accounts

- The client sends `Account::Connected(id)` as `StripeRequest::account`. The adapter puts it in the `Stripe-Account` header.
- The event poll of a connected account is `/v1/events` with that header.
- The first request for an account makes its nodes in the tree (`connect/<A>/...`) and its limits from the templates. The limiter removes them after their idle times.
- `StripeClient::forget_account(id)` removes the node `connect/<A>`, for example after the account disconnects. Its waiting requests fail with `ClientError::Limiter(NodeRemoved)`. **[C]**
- `Resource::Account` is platform only: `/v1/accounts` lists the connected accounts.

## 12. Tests

The tests check the behaviour that a caller of the client sees. They use the Stripe mock (with its rate limit and error faults) for the HTTP behaviour, and a scripted `StripeApi` with the paused Tokio time for the exact retry times. **[C]** The scripted adapter is not a mock of the client's own code: it stands for Stripe, and it has no side effects. The tests reach the mock through a small HTTP adapter (`reqwest`) in `tests/common`. It is not a part of the public API, because the host gives the real adapter.

**Scopes and configuration**

- Each scope gets its grant at its path of section 4.2, for the platform and for a connected account. A connected scope sends the `Stripe-Account` header.
- With the example configuration and the connected accounts always waiting, the platform gets its share of the grants.
- Each rule of section 9.3 rejects a configuration, with the path of the problem. A valid change applies to the next request. A change that is not valid fails the client: it sends `ConfigInvalid`, a waiting and a later request return `ClientError::ConfigInvalid` and send nothing to Stripe, `failed` completes, and a later valid change does not bring the client back. After `close_and_wait`, a request returns `Closed`. `failed` waits while the client works.
- The TOML example parses and passes the validation.
- `AccountId` rejects a value without `acct_`, or with `/` or `:`.
- The configuration watcher does not apply a value that is the same as the last applied configuration (no `ConfigApplied`), and its task stops when the channel closes, when the last client is dropped, and when the client fails.
- A configuration without `deadline` on a `sweep`, without a `backoff` on the template of `connect`, or without a limit template `account:` or `endpoint:` is rejected. A configuration with only a fixed limit `account:acct_` is rejected.
- `forget_account` removes the nodes of the account; a request that waits there fails with `ClientError::Limiter(NodeRemoved)`, and the next request of the account makes the nodes again.
- `set_sweep_deadline` changes the order of the grants among the sweeps: the sweep with the earlier deadline goes first.
- `list_all` gives each object of a list with more than one page, in order, and stops after the last page. An error in a page ends the stream with that error. It requests the next page only when the caller polls it after the last object of a page. **[I]**

**Resources**

- The test of the table (section 6.4).
- Each resource of the first set lists and retrieves against the mock, at each version that has it. `invoice_payment` at acacia gives `NotAvailable`. `account` in a connected scope gives `NotAvailable`.
- A filter that the resource does not have, and a missing required filter, give `UnsupportedFilter` with no request.
- An ID with `/`, `?`, `#` or `%` is percent-encoded, so the request goes to the route of the call. A custom product ID with `-` (for example `gold-plan`) retrieves, and works as a list cursor. An empty ID, `.` and `..` give `InvalidId` with no request. A filter value with `&`, `=` or a space is percent-encoded.
- In a sweep of payment methods, the list for a deleted customer gives `ParentNotFound`, and the leaf gets no backoff.
- A list with a cursor that names an object that does not exist (400), a list of `/v1/invoice_payments` with such a cursor (404, `param` `invoice_payment`), and a list of `/v1/subscription_items?subscription=` with a cursor that is an item of another subscription (400 with no code), give `CursorNotFound`, and the leaf gets no backoff.
- A list with a cursor that is a deleted object (for example a deleted invoice in `/v1/invoices`), a payment method detached between two pages, or a payment method of another customer in `/v1/customers/{id}/payment_methods`, continues from the position of the cursor, with no error.
- A list of `/v1/subscription_items?subscription=` for a subscription that does not exist, of `/v1/refunds?charge=` for a charge that does not exist (each 400), and of `/v1/invoices?subscription=` for a subscription that does not exist (404, `param` `id`), give `ParentNotFound` with the `param` and the `id`, and the leaf gets no backoff. For `/v1/invoices?subscription=`, the `param` of the error is `subscription`, not `id`, and the `id` is the subscription ID, also when the request has the filter `customer` too.
- A list of `/v1/invoices?customer=` for a deleted customer gives a list, not an error.
- A list of `/v1/subscription_items?subscription=` for a subscription that does not exist, with a cursor that names an object that does not exist, gives `ParentNotFound`, because this list names the parent first (T.23).
- A list of payment methods for a deleted customer, with a cursor that names a payment method, gives `ParentNotFound`. With a cursor that names an object that does not exist, it gives `CursorNotFound`, and the same list without the cursor then gives `ParentNotFound`.
- A list of payment methods with a customer as the parent uses `/v1/customers/{id}/payment_methods`; without a parent it gives `UnsupportedFilter`.
- `own_account` in the platform scope gives the platform's account, and in a connected scope gives the connected account.
- A `Cursor::Before` page gives a `Before` cursor of its first object.
- The retrieve of a deleted customer gives `Deleted`. The retrieve of a deleted product, and of an ID that does not exist, gives `NotFound`.
- At acacia, a request for an invoice sends no `expand[]=payments`, and a filter that exists only at dahlia gives `UnsupportedFilter`.

**Complete lists**

- An invoice with 11 lines and more than 100 lines, by retrieve and in a list page, has all its lines, and `has_more` is false.
- A subscription whose `items` has `has_more: true` (scripted adapter) gets all its items through the `url` with the query `subscription=`. The request has one `?`. The client finds its route `/v1/subscription_items?subscription={id}`, and its endpoint limit key is `endpoint:<a>:/v1/subscription_items`.
- `invoice.payments`, `charge.refunds` and the `line_items` of a checkout session are there and complete against the mock, by retrieve and in a list page (`expand[]=data.<path>`). `invoice.payments` uses the `url` with the query `invoice=`.
- `payment_intent.amount_details.line_items` with `has_more: true` (scripted adapter) is complete, by retrieve and in a list page, through `/v1/payment_intents/{id}/amount_details_line_items`. Against the mock, a payment intent at dahlia and endive retrieves and lists with the expand path, and has an empty list.
- A list item that has a list with `has_more: true` (scripted adapter) gives `ClientError::InvalidResponse`, and the client returns no object.
- In a connected scope, each request for a sub-list sends the `Stripe-Account` header.
- `fetched_at` of an object whose lists needed more requests is the time of the first response.
- A failed request for a sub-list, after its retries, fails the whole request.
- An event whose `data.object` is an invoice with `lines.has_more: true` is returned as Stripe sent it, with no request for the lines and no `InvalidResponse`.
- An unknown sub-list URL gets a route with `{id}` and `{value}` and sends `UnknownRoute`. A segment that is equal to the ID of an object above the list, raw or percent-encoded, becomes `{id}`; the other segments stay as they are. **[I]** The client sends `UnknownRoute` for at most 1,000 routes. **[I]**
- A direct list of `/v1/subscription_items` and the completion of `subscription.items` use the same endpoint limit key.
- A customer's `tax_ids` with `has_more: true` (scripted adapter) is complete through `/v1/customers/{id}/tax_ids`. Against the mock, a customer retrieves and lists with `expand[]=tax_ids`, and has an empty list.
- A 404 on a request for a sub-list fails the call with no backoff. So does a 400 for a missing parent in the query (`invoice.payments` of an invoice deleted between the requests), and a 400 whose `param` is the cursor (a line removed from a draft invoice between two pages). Each uses the scripted adapter.

**Retries**

- Each row of the table in section 8.1 gives its outcome, effects and decision. A 401 and a 403 with `account_invalid` on a connected scope both give `AccountInvalid`, and on the platform a 401 gives `Unauthorized`.
- `Stripe-Should-Retry: false` stops a retry of a 5xx; `true` allows a retry.
- The delays follow `full_jitter` with the seed; a lock time-out uses `lock_base_ms`.
- A request stops after `max_attempts`, with the last error and the count.
- A retry with no budget gives `RetryBudgetExhausted`, also for the first retry of a request when another request used the budget. **[I]**
- A 429 with a reason that the client does not know sends `UnknownRateLimitReason` once for each value. A known reason, no reason, or an empty value sends no such event. **[I]**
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
| The first set is the resources of the mock's endpoints, with the differences of section 6.2. | [C] |
| A sub-list is completed by a full new listing of its `url`. Only the lists of the object itself, not the lists in list items. | [C] |
| The table names the includable lists to expand; the others (for example `customer.subscriptions`) are not expanded. | [C] |
| The client never returns an object with a list that is not complete. | [C] |
| Event payloads are not completed. | [C] |
| The classification of section 8.1, with a `resource_missing` 404 on a retrieve as a `Success`. | [C] |
| Retry settings by kind of work; a separate base for lock time-outs; a time limit for each attempt. | [C] |
| A 401 does not stop the other scopes; the engine decides. | [C] |
| No defaults in the configuration; durations in milliseconds. | [C] |
| The client follows the channel itself and calls `Limiter::reconfigure`. | [C] |
| Events through an `Emitter<ClientEvent>`: `send_and_wait` in async code, `send` in synchronous code (it was a non-blocking callback. `docs/2026-12-13-observer-design.md` changed this row, and there this is **[D]**.) | [C] |
| `forget_account` removes the nodes of a connected account. | [C] |
| The engine only re-exports in this step; it does not make a client yet. | [C] |
| The mock declares `amount_details.line_items` of a payment intent and `tax_ids` of a customer and renders them empty, as *assumed*. | [C] |
| `customer.tax_ids` is expanded and completed. | [D] |
| Payment methods are listed through their customer; `own_account` reads `/v1/account`. | [D] |
| The shape check requires `deadline` on `sweep` and a `backoff` on the template of `connect`. | [D] |
| `account_invalid` is classified by its code, not its status. | [D] |
| IDs and filter values are percent-encoded; only an empty ID, `.` and `..` are rejected. | [D] |
| On a list, an error for the parent or for a filter gives `ParentNotFound`, and an error for the cursor gives `CursorNotFound`, each with no backoff. The first row of section 8.1 that matches wins. (Stripe answers most of these errors with 400, not 404: calibration T.25.) | [D] |
| The limit key uses the path of the route only; the fallback route replaces each query value. | [D] |
| A seed for the jitter of the retries; one cursor direction for each request; events skip the completion. | [D] |

### 13.1 Changes made during the implementation

These items are not in the approved design. They came up during the implementation or its reviews. Each one is marked **[I]** in its section.

| Change | Section |
|---|---|
| `AccountId` requires one or more ASCII letters, digits or `_` after `acct_`, because the value goes into a header. | 4.1 |
| `forget_account` for an account with no nodes returns `Ok`. | 5 |
| `ScopedClient::scope()` gives the scope of the handle. `list_all` gives a stream that is `Send + 'static`. | 5 |
| `set_sweep_deadline` takes a `tokio::time::Instant`. | 5 |
| `list_all` requests a page only when the caller needs it. It does not fetch ahead (Violet decided this on 2026-12-13). | 5 |
| A filter name can have parts in brackets; the client checks the name before the first `[`. | 5 |
| A `limit` outside 1 to 100 gives `UnsupportedFilter` (filter `limit`), with no request. | 5 |
| `ListField` has a `route`. The table of the known sub-list routes is made from these routes. | 6.1, 6.3 |
| In the route of an unknown sub-list `url`, a path segment is `{id}` only if it is equal to the `id` of an object above the list, raw or percent-encoded. The client does not guess IDs from their letters. Other IDs stay in the route, so the number of keys is bounded only for these routes. | 4.4, 6.3 |
| `UnknownRoute` and `UnknownRateLimitReason` go out for at most 1,000 values each. | 10 |
| An empty `Stripe-Rate-Limited-Reason` is no reason: `ApiErrorKind::RateLimited(None)`, with no `UnknownRateLimitReason`. | 8.1, 10 |
| `UnknownRoute` goes out once for each unknown route. | 6.3, 10 |
| A page of a list with `has_more: true` whose next cursor is the cursor of the request gives `InvalidResponse`. A sub-list listing, or a `list_all` stream, that gets a cursor that it used before ends with `InvalidResponse`. Each keeps a set of its cursors, one short string for each page. | 7.3 |
| `GaveUp` also goes out when the limiter refuses a retry after a `Retry` event. A limiter error during a retry returns `ClientError::Limiter`. | 10 |
| Only the exact name satisfies a required filter: `subscription[x]` does not satisfy `subscription`. | 5 |
| A sub-list `url` that does not start with `/v1/` gives `InvalidResponse`. | 6.3 |
| The test of the table does not walk into an embedded object of another resource, and checks the `list_parent` against the name in braces of the spec path. | 6.4 |
| A page with `has_more: true` and no objects, a sub-list page that does not move forward, a body with the wrong `object`, and a list item with no `id` or `object` give `InvalidResponse`. The `reason` of a sub-list error holds its `url`. | 7.3 |
| A 429 with a `Stripe-Rate-Limited-Reason` that the client does not know is a 429 with no reason. The client also sends `ClientEvent::UnknownRateLimitReason`, once for each value. | 8.1, 10 |
| A change of the client's `seed` after the start has no effect. | 9.1 |
| `Retry.attempt` counts the retries (1 for the first retry). The `error` of `Retry` and `GaveUp` is the text of the `ClientError`. | 10 |
| The mock serves `line_items` of a checkout session: `expand[]=line_items`, `expand[]=data.line_items`, and the route `/v1/checkout/sessions/{id}/line_items`. The tests of section 12 need them. The shapes, the order and the errors are calibrated against a Stripe sandbox (mock calibration T.28); the cut at 10 items stays *assumed*. | 12 |
| The tests of the client against the mock turn on the mock's feature `validate-payloads`. | 12 |

Violet approved these changes on 2026-12-13. This includes the three that later reviews added: the limit of 1,000 values, the match of a percent-encoded ID, and an empty reason as no reason.

**A known gap in the tests.** No HTTP test makes the client page through more than one checkout line item from the mock, because the mock's `Flow::Checkout` always makes one line. The world tests and the mock's unit tests page through more lines on the route `/v1/checkout/sessions/{id}/line_items`. An HTTP test with `nested_list_page_size` 1 pages through the other sub-lists, with the same client code. Violet accepted this gap on 2026-12-13.
