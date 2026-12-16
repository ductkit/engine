# Rate limiter: design

Date: 2026-12-12. Status: draft 1, not yet approved.

The sync engine sends many kinds of requests to Stripe: it polls the events, fetches objects, backfills and sweeps. All of them share one rate limit, and the customer's own application uses the same limit. The **rate limiter** decides which request goes next and how fast the requests go. It also changes its rates and pauses parts of the work when it gets signals of errors.

The rate limiter is a generic library. It knows nothing about Stripe. The kinds of work, the scopes of the limits and their values come from a configuration, and the configuration can change while the engine runs.

Every decision here is marked as one of:

- **[D]** decided by Violet in the design conversation;
- **[C]** a call made while writing, to be reviewed with this document.

Section 13 lists all of them in one place.

## 1. Purpose

The engine has work with different priorities. For example, the events poll is the most important, and the sweeps are the least important. Two simple solutions fail:

1. **Strict priority** lets a burst of events stop the backfills and the sweeps for a long time.
2. **A fixed cap for each kind of work** stops the starvation, but a sweep then runs slowly even when no other work waits.

The rate limiter uses shares, not caps. When two kinds of work wait, each gets its share. When only one kind of work waits, it gets the full rate. A scheduler with this property is **work-conserving**.

The rate limiter also does the error recovery that has an effect on more than one request: it lowers a rate after a rate-limit error, it pauses work when the remote service has problems, and it puts a limit on retries.

## 2. Requirements

1. The library is generic. It does not hardcode the kinds of work, the scopes or the limits. They come from the configuration. **[D]**
2. The configuration can change at run time. The host can give each new configuration to the limiter, or the limiter can follow a `watch` channel and change automatically. **[D]**
3. The scheduler is work-conserving: if a request waits and the limits let it go, it goes. **[C]**
4. A kind of work with a lower priority does not starve, except when the configuration asks for strict priority. **[C]**
5. Inside each kind of work, the limiter shares the rate among items that the engine makes at run time, for example one item for each swept resource. **[C]**
6. The limiter adapts a rate and a concurrency limit to signals from the caller (AIMD). **[C]**
7. The limiter has circuit breakers that pause a part of the work, with exponential backoff and jitter. **[C]**
8. The limiter puts a limit on retries (a retry budget). **[C]**
9. The library does not classify errors. The caller turns each response into an outcome (section 8). **[C]**
10. The library sends its own events, for example "a breaker opened", so the host can log them. **[C]**
11. The time and the random numbers can be controlled in tests. **[C]**

**Not in this design**

- How the engine classifies Stripe's errors. That belongs to the engine's Stripe query client. Section 11 gives a first mapping as an example.
- One shared limit across several processes. Each limiter is in one process. If several engine processes use one Stripe account, give each one a part of the limit in its configuration.
- Priorities inside one request (for example, a page that is more important than another page of the same list).
- Cancelling a request that is in flight. A permit only controls when a request starts.

## 3. Concepts

The limiter has two structures, and they are independent of each other:

- **The scheduling tree** decides *which* waiting request goes next. It is a tree of **nodes**. Each request waits at one **leaf**. Each node has a **policy** that chooses among its children.
- **The limits** decide *when* a request can go. A **limit** is a named token bucket, a named concurrency limit, or both. A request uses each limit that its nodes name, plus the limits that the request names itself.

A request goes when the scheduling tree chooses it **and** each of its limits has capacity. The two structures are separate because some limits cross the tree. For example, a limit for one Stripe endpoint applies to the fetches, the backfills and the sweeps.

```
 scheduling tree (which request next)            limits (when)
 ┌────────────────────────────────────┐          ┌──────────────────────────┐
 │ root  policy=weighted              │          │ account   rate, inflight │
 │  ├─ events    weight 90            │─ uses ──►│ endpoint:/v1/search …    │
 │  └─ bulk      weight 10, weighted  │          │  (made from a template)  │
 │      ├─ fetch     weight 6         │          └──────────────────────────┘
 │      ├─ backfill  weight 3         │
 │      │    └─ <dynamic leaves>      │
 │      └─ sweep     weight 1, policy=deadline
 │           └─ <dynamic leaves: customers, subscriptions, …>
 └────────────────────────────────────┘
```

The names in this figure are an example of the engine's configuration. The library knows none of them.

**Static and dynamic nodes.** The configuration declares the static nodes. A node can also have a **template**. The caller can then make children of that node at run time, by name, for example `bulk/sweep/subscriptions`. A dynamic child takes its settings from the template. **[C]**

**Paths.** A node has a path of names from the root, joined with `/`, for example `bulk/sweep/subscriptions`. The root has the empty path. A name cannot contain `/` and cannot be empty. **[C]**

**Limit keys.** A limit has a key, for example `account` or `endpoint:/v1/search`. The configuration declares fixed limits by key, and **limit templates** by key prefix. A key that no fixed limit has gets a limit from the template with the longest matching prefix. **[C]** For example, the template `endpoint:` makes a separate bucket for each endpoint when the first request uses it. The caller must use a bounded set of keys: for an endpoint, the route (`/v1/customers/{customer}`), not the path with an ID in it. The limiter removes a limit made from a template after the time `idle_ttl_ms` of its template, when no request waits for it and no permit in flight uses it. **[C]**

## 4. The scheduling tree

### 4.1 Policies

Each node that has children has one policy. **[C]**

| Policy | How it chooses among the ready children | Typical use |
|---|---|---|
| `priority` | The first ready child in the order of the configuration. | Strict priority, when starvation of the lower children is acceptable. A rate ceiling on a higher child does not protect the lower children when a shared limit above it adapts: if the shared rate falls below the ceiling, the higher child takes each grant. So `priority` is the exception to requirement 4. To give one kind of work a high priority without starvation, use `weighted` with a large weight (section 4.3). |
| `weighted` | Stride scheduling with the weights of the children (section 4.3). | Fetch, backfill and sweep with the weights 6, 3 and 1. |
| `deadline` | The ready child with the earliest deadline. The caller sets the deadlines (section 4.4). A child with no deadline gets the deadline "the time when it started to wait, plus `default_deadline_ms`", so it cannot starve. | Sweeps, where each resource has a target period. |

A leaf has a `policy` in its configuration, because each field is required (section 9.1), but it does not use it. A leaf gives its waiting requests in the order in which they arrived, but it skips a request that is not ready (section 4.2). So a request that waits for its own endpoint limit does not block the other requests of the leaf.

The policies are an enum, not a trait, so that the configuration can be serialized. **[C]** A trait for custom policies can come later.

### 4.2 Readiness

The limiter grants a request only when that request is **ready**. Readiness goes up the tree:

- A **request** is ready when its `not_before` time has passed and each of its own limits has capacity for its cost.
- A **node** is ready when:
  1. it is eligible: its backoff time has passed, and its breaker is not open (section 7);
  2. each limit that the node names has capacity for the cost of the request;
  3. it is a leaf with a ready request, or it has a ready child.

To grant, the limiter starts at the root. At each node, the policy chooses one ready child. At the leaf, the limiter takes the first ready request. It then takes the tokens and the concurrency slots from each limit on the way, and updates the state of each policy on the way.

If no request is ready, the limiter calculates the earliest time when one can become ready: a token refill, a `not_before`, a backoff, or a breaker timer. It sleeps until that time, or until something changes (a new request, a finished permit, a new configuration).

**Cost.** Each request has a cost in tokens. The default is 1. A list page with 100 objects still costs 1, because Stripe counts requests. The cost exists so that the library stays generic. **[C]**

### 4.3 Weighted: stride scheduling

Each child of a `weighted` node has a `pass` value. **[C]**

1. When the node grants through a child, it adds `cost × STRIDE / weight` to the `pass` of that child. `STRIDE` is a large constant, so the integer division stays exact enough.
2. To choose, the node takes the ready child with the lowest `pass`. If two children have the same `pass`, it takes the child that comes first in the configuration.
3. The node has a **virtual time**: the `pass` of the child that it granted last, **before** the increase of rule 1 (as in start-time fair queuing).
4. **When a child becomes backlogged** after it was not backlogged, the node sets `pass = max(pass, virtual time)`.

A child is **backlogged** when it is eligible (no backoff, breaker not open) and it has, in its subtree, a waiting request whose `not_before` has passed. A child that is backlogged but not ready (for example, it waits for an empty endpoint limit, or its only waiting requests are under a descendant with a backoff) keeps its `pass` for a short time only. Rule 5 bounds its credit.

5. **When the node grants through a child, it bounds the credit of each skipped child.** For each other child that is backlogged but not ready, it sets `pass = max(pass, virtual time − cost × STRIDE / weight of that child)`. So a child that a limit, a backoff or a breaker held for a long time gets at most about one extra grant when it comes back, and its siblings do not starve.

The limiter updates the backlog state when the state changes, not when it evaluates the tree: at `acquire`, at the grant of the last waiting request, when a `not_before` passes, when a backoff ends, and when a breaker opens or goes to half-open. It already calculates these times to know when to wake (section 4.2).

Rule 4 is important. Without it, a child that was idle keeps a low `pass`. When it comes back, it takes all the grants until its `pass` catches up, and the other children starve for that time. With the value before the increase in rule 3, a child that comes back is not pushed behind by the stride of another child. This is important for a caller that has one request at a time (for example a list with a cursor): that child stops being backlogged between its grant and its next `acquire`.

When all children are ready, each child gets a share of the grants in proportion to its weight. When only one child is ready, it gets all the grants. So the share is a minimum, not a cap.

### 4.4 Deadline

The caller sets or clears a deadline on a child of a `deadline` node with `Limiter::set_deadline(path, Option<Instant>)`. **[C]** The library does not know what the deadline means. For a sweep, the engine can use this rule: if the sweep of a resource must finish in the period `T`, and it is a fraction `p` done after it started at `t0`, the deadline of its next page is `t0 + p × T`. A resource that is behind its schedule has an earlier deadline, so it goes first.

The engine can also compare the rate that the sweeps need with the share that they get. If a target period is not possible, it can tell the host. The library does not do this check.

### 4.5 Dynamic nodes

The caller makes a dynamic node when it first uses its path, in `acquire` or in `set_deadline`. The parent must have a template. A template can have its own template, so dynamic nodes can be more than one level deep. For example, a sweep of a large resource can split into `created` ranges: `bulk/sweep/subscriptions/range-3`.

The limiter removes a dynamic node when all of these are true **[C]**:

- it has no waiting requests and no permits in flight;
- no node of its subtree has an active backoff, an open breaker, or a half-open breaker with a probe in flight;
- it was not used for the time `idle_ttl_ms` of its template;
- each dynamic node of its subtree was not used for its own time `idle_ttl_ms`. **[D]** So a parent with a short idle time does not remove a child with a longer one.

A removed node loses its deadline. The caller sets the deadline again before its next `acquire` on that path. The caller can also remove a dynamic node with `Limiter::remove`. The waiting requests of a removed node get the error `AcquireError::NodeRemoved`.

## 5. Limits

A limit has a token bucket, a concurrency limit, or both. **[C]**

- **Token bucket:** a rate (tokens each second) and a burst (the maximum number of tokens). The bucket starts full. A grant takes `cost` tokens. The tokens are an `f64`, so a rate of 0.5 a second is possible.
- **Concurrency limit:** the maximum number of permits in flight. A grant takes one slot. The slot comes back when the caller drops or finishes the permit.

### 5.1 Adaptive rate (AIMD)

A token bucket can have an `adapt` setting. Then the configured rate is a **ceiling**, and the bucket has a **current rate** that changes:

- **Decrease:** when an outcome has `Effect::RateExceeded(key)`, the limiter multiplies the current rate by `decrease` (for example 0.5), but not below `min`.
- **Only once for each burst of errors:** the limiter decreases only if the permit was granted **after** the last decrease. Many requests are in flight at the same time, so one overload gives many errors. Without this rule, the rate falls almost to zero.
- **Increase:** after each interval `increase_interval_ms` with at least one success and no decrease, the limiter adds `increase` to the current rate, up to the ceiling.

The driver wakes at the end of an interval that can increase the value: the interval had a success, and the value is below its ceiling. So a waiting request gets the new capacity at once, also when no permit finishes and no request arrives. **[D]**

### 5.2 Adaptive concurrency

A concurrency limit can have its own `adapt` setting with the same rules. `Effect::ConcurrencyExceeded(key)` decreases it. The current limit is an integer, at least `min`. Permits that are already in flight stay valid when the limit decreases.

## 6. Requests, permits and outcomes

The caller asks for a permit, sends its request, and then tells the limiter what happened.

```rust
let permit = limiter
    .acquire(Request::new("bulk/sweep/subscriptions").limit("endpoint:/v1/subscriptions"))
    .await?;
let result = stripe.request(req).await;
permit.finish(classify(&result)); // the caller's own classification
```

### 6.1 Request

```rust
pub struct Request {
    pub node: NodePath,
    /// Limits for this request, in addition to the limits of its nodes.
    pub limits: Vec<LimitKey>,
    /// Tokens to take from each bucket. Default 1.
    pub cost: u32,
    /// 0 for a first attempt, 1 or more for a retry (section 7.3).
    pub attempt: u32,
    /// The request is not ready before this time. Used for the backoff of one retry.
    pub not_before: Option<Instant>,
}
```

### 6.2 Permit

A `Permit` holds the concurrency slots of the request. The caller holds it while the request is in flight. It has:

- `granted_at()`: the time of the grant;
- `finish(self, outcome: Outcome)`: gives the outcome to the limiter and frees the slots.

`acquire` is cancel-safe. The limiter takes the tokens and the slots at the grant. A request can stop at three points **[D]**:

| When the caller stops | Tokens | Slots |
|---|---|---|
| Before the grant: the caller drops the `acquire` future while the request waits. | None were taken. | None were taken. |
| During the grant: the limiter granted the request, but the caller dropped the `acquire` future before it got the permit. The request was certainly not sent. | Returned to each bucket, up to its burst. | Returned. Also rolled back: the reservation of the retry budget (section 7.3), the `ratio` that a first attempt added to each retry budget (but the budget does not go below 0), the count of grants in the snapshot, and the probe of a half-open breaker (section 7.1). The `pass` values are not rolled back, because the error is at most one stride. |
| After the grant: the caller drops the `Permit` without `finish`. The request was perhaps sent. | Not returned. | Returned. |

After the grant, the limiter cannot know if the request reached the remote service. If it returned the tokens, the real rate could go above the limit. So it keeps them. A dropped permit has a neutral outcome (no effects). This is the case when the caller cancels its work.

The permit has no method to return the tokens of a request that the caller knows it did not send. `Permit::cancel_unsent()` can come later, if the engine needs it.

### 6.3 Outcome

```rust
pub struct Outcome {
    pub health: Health,
    pub effects: Vec<Effect>,
}

pub enum Health {
    /// The remote service worked. Counts as a success in each breaker on the path of the request.
    Success,
    /// The remote service failed. Counts as a failure in each breaker on the path of the request.
    Fault,
    /// Counts in no breaker. For example, a rate-limit error or a "not found".
    Neutral,
}

pub enum Effect {
    /// Decrease the current rate of this limit (section 5.1).
    RateExceeded(LimitKey),
    /// Decrease the current concurrency limit of this limit (section 5.2).
    ConcurrencyExceeded(LimitKey),
    /// Start or extend the backoff of this node (section 7.2).
    Backoff(NodePath),
}
```

The scope of a breaker comes from where the configuration puts it: a fault counts in each breaker on the path from the root to the leaf of the request. The scope of the other effects comes from the key or the path in the effect. So the library hardcodes no scope. **[C]**

A `Success` also does these things:

- it resets the backoff counter of each node on the path of the request;
- it counts toward the increase of each adaptive limit that the request used.

## 7. Error recovery

### 7.1 Circuit breaker

Any node can have a breaker. **[C]** A breaker has three states:

1. **Closed:** the node works normally. The breaker counts the outcomes of the last `window` requests on its path. If at least `min_failures` of them are faults, and the fraction of faults is at least `failure_ratio`, the breaker opens.
2. **Open:** the node is not eligible. The breaker stays open for a delay with full jitter: `random(0, min(cap, base × 2^n))`, where `n` is the number of times that the breaker opened in a row.
3. **Half-open:** the node lets one request through: the **probe**. The policies choose the probe like any other request, so the probe is usually the child with the most weight, for example the events poll. Only the outcome of the probe ends the half-open state. If the probe has `Success`, the breaker closes and `n` goes back to 0. If it has `Fault`, the breaker opens again with `n + 1`. If it is `Neutral`, or the caller drops the probe's permit, or the caller never receives the probe's grant (section 6.2), the next grant is a new probe.

**Slow start.** A breaker can name adaptive limits in `restart_limits`. When the breaker closes, the limiter sets the current rate of each of these limits to `restart_fraction × ceiling`. AIMD then increases the rate. **[C]** So the backlog does not go out at the full rate the moment the service comes back.

Because all requests go through one limiter, the backlog of all the work comes back in the order of the policies. With the example weights, the events poll takes most of the grants until it catches up.

A permit that was granted before the breaker opened can still finish. The breaker ignores its outcome while the breaker is open or half-open. So a late `Success` cannot close the breaker without a probe, and a late `Fault` cannot open it again.

### 7.2 Node backoff

`Effect::Backoff(path)` makes a node not eligible for a delay with full jitter: `random(0, min(cap, base × 2^k))`, where `k` is the number of backoffs of that node since its last success. The settings come from the node's `backoff` configuration. **[C]** If the node has no `backoff` configuration, or if no node has the path, the effect does nothing, and the limiter sends `LimiterEvent::BackoffIgnored { node, reason }`. **[D]**

As for AIMD (section 5.1), one burst of errors counts once: `k` increases only if the permit was granted after the start of the last backoff of that node. A `Success` resets `k` only if its permit was granted after that start. A backoff that is active continues to its end, also after a `Success`. Use it to park one resource that fails again and again, for example after a 400 for an unknown parameter. Its sibling nodes continue, because the policies skip nodes that are not eligible.

### 7.3 Retries and the retry budget

The library does not retry. The caller does, with a new `acquire`. **[D]** A retry goes through the scheduler like any other request, so it uses a token and gets its share. While the retry waits for its backoff (`not_before`), it holds no token and no slot.

The library gives a helper for the delay of one retry:

```rust
pub fn full_jitter(base: Duration, cap: Duration, attempt: u32, rng: &mut impl Rng) -> Duration;
```

A node can have a **retry budget**. **[C]** A budget starts full, at `max`. Each first attempt (`attempt == 0`) that is granted through the node adds `ratio` to the budget, up to `max`. The budget also gets `min_per_second` each second, up to `max`. Each retry (`attempt > 0`) reserves 1 from the budget of each node on its path that has a budget, at `acquire`, before it waits. If one of these budgets has less than 1, `acquire` reserves nothing and returns `AcquireError::RetryBudgetExhausted` at once. If the caller drops the `acquire` future before the grant, or never receives the grant, the reservation goes back to each budget. If the caller never receives the grant of a first attempt, the limiter removes the `ratio` that the grant added, but a budget does not go below 0. The caller then gives up on the request. For example, a sweep can leave the page for its next pass.

The caller counts the attempts only when a request fails. A request that waits for an open breaker does not fail, so the wait does not use up its attempts.

## 8. The division of work between the library and the caller

| The library | The caller (the engine) |
|---|---|
| Chooses the next request. | Chooses the node and the limits of each request. |
| Keeps the rates, the slots, the backoffs and the breakers. | Turns each response into an `Outcome`. |
| Adapts the rates to the effects. | Decides whether to retry, and calculates `not_before`. |
| Sends its events. | Sets the deadlines. |
| Applies a new configuration. | Gives the configuration, or a `watch` channel of it. |

## 9. Configuration

### 9.1 Types **[C]**

```rust
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LimiterConfig {
    pub root: NodeConfig,
    /// Limits by key.
    pub limits: BTreeMap<String, LimitConfig>,
    /// Limits made at run time, by key prefix. The longest matching prefix wins.
    pub limit_templates: BTreeMap<String, LimitConfig>,
    /// Seed of the random numbers for jitter. None: a random seed.
    pub seed: Option<u64>,
}

pub struct NodeConfig {
    /// Empty for the root and for a template.
    pub name: String,
    /// How the node chooses among its children. A leaf has a policy too, which it does not use.
    pub policy: Policy,
    /// Used when the parent's policy is weighted. At least 1.
    pub weight: u32,
    /// Limits that each request under this node uses.
    pub limits: Vec<String>,
    pub breaker: Option<BreakerConfig>,
    /// Without it, an `Effect::Backoff` on this node does nothing (section 7.2).
    pub backoff: Option<BackoffConfig>,
    pub retry_budget: Option<RetryBudgetConfig>,
    pub children: Vec<NodeConfig>,
    /// The template for the children that the caller makes at run time.
    pub dynamic: Option<Box<NodeConfig>>,
    /// For a dynamic node: the idle time before the limiter removes it.
    pub idle_ttl_ms: u64,
    /// For a `deadline` node: the deadline of a waiting child with no deadline, from the
    /// time when it started to wait.
    pub default_deadline_ms: u64,
}

pub enum Policy { Priority, Weighted, Deadline }

pub struct LimitConfig {
    pub rate: Option<RateConfig>,
    pub concurrency: Option<ConcurrencyConfig>,
    /// For a limit made from a template: the idle time before the limiter removes it.
    pub idle_ttl_ms: u64,
}

pub struct RateConfig {
    /// Tokens each second. With adapt, this is the ceiling.
    pub rate: f64,
    pub burst: f64,
    pub adapt: Option<AdaptConfig>,
}

pub struct ConcurrencyConfig {
    pub max: u32,
    pub adapt: Option<AdaptConfig>,
}

pub struct AdaptConfig {
    /// Factor for a decrease, in (0, 1).
    pub decrease: f64,
    /// Step for an increase.
    pub increase: f64,
    pub increase_interval_ms: u64,
    /// The lowest current value.
    pub min: f64,
}

pub struct BreakerConfig {
    pub window: u32,
    pub min_failures: u32,
    pub failure_ratio: f64,
    pub base_ms: u64,
    pub cap_ms: u64,
    pub restart_limits: Vec<String>,
    pub restart_fraction: f64,
}

pub struct BackoffConfig { pub base_ms: u64, pub cap_ms: u64 }

pub struct RetryBudgetConfig { pub ratio: f64, pub min_per_second: f64, pub max: f64 }
```

Durations are integers in milliseconds, so the crate needs no parser of durations. **[D]**

No field has a default. Each field is required in the serialized form, except the fields of type `Option`: there, "not there" is the meaning, not a default. So the host configures each value. **[D]**

### 9.2 Example

This is a possible configuration for the engine, in TOML. It is an example only. The values are not tuned. Each field that is not an `Option` is there, because no field has a default.

```toml
seed = 7

[limits.account]
rate = { rate = 50.0, burst = 10.0, adapt = { decrease = 0.5, increase = 1.0, increase_interval_ms = 1000, min = 1.0 } }
concurrency = { max = 20, adapt = { decrease = 0.5, increase = 1.0, increase_interval_ms = 1000, min = 2.0 } }
idle_ttl_ms = 600000

[limit_templates."endpoint:"]
rate = { rate = 20.0, burst = 5.0, adapt = { decrease = 0.5, increase = 0.5, increase_interval_ms = 1000, min = 0.5 } }
idle_ttl_ms = 600000

[root]
name = ""
policy = "weighted"
weight = 1
limits = ["account"]
breaker = { window = 20, min_failures = 5, failure_ratio = 0.5, base_ms = 1000, cap_ms = 300000, restart_limits = ["account"], restart_fraction = 0.1 }
retry_budget = { ratio = 0.1, min_per_second = 1.0, max = 50.0 }
idle_ttl_ms = 600000
default_deadline_ms = 3600000

[[root.children]]
name = "events"
policy = "weighted"
weight = 90
limits = []
children = []
idle_ttl_ms = 600000
default_deadline_ms = 3600000

[[root.children]]
name = "bulk"
policy = "weighted"
weight = 10
limits = []
idle_ttl_ms = 600000
default_deadline_ms = 3600000

  [[root.children.children]]
  name = "fetch"
  policy = "weighted"
  weight = 6
  limits = []
  children = []
  idle_ttl_ms = 600000
  default_deadline_ms = 3600000

  [[root.children.children]]
  name = "backfill"
  policy = "weighted"
  weight = 3
  limits = []
  children = []
  idle_ttl_ms = 600000
  default_deadline_ms = 3600000

    [root.children.children.dynamic]
    name = ""
    policy = "weighted"
    weight = 1
    limits = []
    children = []
    backoff = { base_ms = 60000, cap_ms = 3600000 }
    idle_ttl_ms = 600000
    default_deadline_ms = 3600000

  [[root.children.children]]
  name = "sweep"
  policy = "deadline"
  weight = 1
  limits = []
  children = []
  idle_ttl_ms = 600000
  default_deadline_ms = 3600000

    [root.children.children.dynamic]
    name = ""
    policy = "weighted"
    weight = 1
    limits = []
    children = []
    backoff = { base_ms = 60000, cap_ms = 3600000 }
    idle_ttl_ms = 600000
    default_deadline_ms = 3600000
```

### 9.3 Validation

`Limiter::new` and `Limiter::reconfigure` check the configuration first. If it is not valid, they return a `ConfigError` with each problem and its path, and they change nothing. **[C]** The checks:

- The names of siblings are unique, not empty, and contain no `/`. The name of the root and of a template is empty. **[D]**
- Each weight is at least 1.
- Each limit and each limit template has a rate, a concurrency limit, or both. **[D]**
- Each rate is more than 0. Each burst is at least 1. Each `max` is at least 1.
- In each `adapt`: `min` is more than 0 and at most the ceiling (`rate` or `max`); `increase` is more than 0; `increase_interval_ms` is more than 0. For a concurrency limit, `min` is at least 1. Without these rules, a decrease can make a limit 0, and the limit then never increases, because an increase needs a success.
- Each `decrease` is in (0, 1). Each `failure_ratio` and `restart_fraction` is in (0, 1]. `min_failures` is at most `window`.
- Each `base_ms` is at most its `cap_ms`.
- Each limit key that a node or a breaker names exists, or matches a template.
- Each limit in `restart_limits` has an adaptive rate.

`acquire` checks the request: the path must lead to a static node or to a node that a template can make, each limit key must exist or match a template, and the cost must not be more than the burst of any of its buckets. The path must also lead to a leaf. Otherwise it returns `AcquireError::UnknownNode`, `NotALeaf`, `UnknownLimit` or `CostTooHigh` at once. **[C]** `Limiter::remove` on a static node returns `AcquireError::NotDynamic`. **[C]**

## 10. Runtime reconfiguration

### 10.1 The API **[D]** for the two ways, **[C]** for the signatures

`docs/2026-12-13-observer-design.md` changed this section. `new` and `follow` take an `Emitter<LimiterEvent>`, and the limiter has `close_and_wait` and `AcquireError::Closed`. The change of 2026-12-16 added `failed`, `AcquireError::ConfigInvalid` and the failure of `follow` for a change that is not valid.

```rust
impl Limiter {
    /// Makes a limiter. It spawns its driver task on the current Tokio runtime. It sends
    /// its events to `events` with `Emitter::send`, outside its lock.
    pub fn new(config: LimiterConfig, events: Emitter<LimiterEvent>) -> Result<Limiter, ConfigError>;

    /// Applies a new configuration (section 10.2). If it is not valid, it returns the
    /// problems and changes nothing. After a failure of the limiter, it changes nothing and
    /// returns the error of the failure, also for a configuration that is not valid.
    pub fn reconfigure(&self, config: LimiterConfig) -> Result<(), ConfigError>;

    /// Makes a limiter that follows a watch channel. The `select` function takes the
    /// limiter's configuration out of a larger value, for example the engine's `Config`.
    /// When the value changes, the limiter applies the new configuration if it is
    /// different from the configuration that the limiter applied last, by `follow` or by
    /// `reconfigure`. If the new configuration is not valid, the limiter fails (below).
    pub fn follow<T: Send + Sync + 'static>(
        config: watch::Receiver<T>,
        select: impl Fn(&T) -> LimiterConfig + Send + 'static,
        events: Emitter<LimiterEvent>,
    ) -> Result<Limiter, ConfigError>;

    /// Waits for a grant (sections 4 and 6).
    pub async fn acquire(&self, request: Request) -> Result<Permit, AcquireError>;

    /// Sets or clears the deadline of a child of a `deadline` node (section 4.4).
    /// Makes the node if it is dynamic and does not exist.
    pub fn set_deadline(&self, node: &NodePath, deadline: Option<Instant>) -> Result<(), AcquireError>;

    /// Removes a dynamic node (section 4.5).
    pub fn remove(&self, node: &NodePath) -> Result<(), AcquireError>;

    /// Completes with the error when the limiter fails. It never completes for a limiter
    /// that does not fail.
    pub fn failed(&self) -> impl Future<Output = ConfigError> + Send + use<>;

    /// The current state, for a status page (section 12.1).
    pub fn snapshot(&self) -> Snapshot;

    /// Stops the driver task and the task of `follow`, and waits until both have stopped.
    /// Each waiting `acquire` and each later `acquire` returns `AcquireError::Closed`.
    pub fn close_and_wait(&self) -> impl Future<Output = ()> + Send + use<>;
}
```

`follow` returns an error only if the first configuration is not valid. Its task stops when the channel closes, when the last clone of the `Limiter` is dropped, or when `close_and_wait` closes the limiter. A `Limiter` is cheap to clone.

If a later configuration from the channel is not valid, the limiter fails. It does not keep the old configuration, because a configuration that the host sends must be in effect or fail loudly. **[D]** The limiter sends `LimiterEvent::ConfigInvalid { error }`. Each waiting `acquire` and each later `acquire` returns `AcquireError::ConfigInvalid(error)`, and `failed` completes with the error. The failure stays, also after a valid value, and the task of `follow` stops. A permit in flight stays valid. After a close, `acquire` returns `Closed`, also after a failure. The owner of the limiter closes it and makes a new one: in the engine, a supervisor restarts the child that owns it. `reconfigure` does not fail the limiter, because its caller gets the error. **[D]**

The limiter spawns its tasks on a `tokio_util::task::TaskTracker`, and stops them with a `CancellationToken`. `close_and_wait` closes the limiter when the caller calls it, not when the caller first polls the future. Each call waits until the tasks have stopped, also a second call or a call from another clone. After `close_and_wait`, the limiter's own tasks send no event. But a `Permit` sends events in `finish` and in its `Drop`, and `reconfigure`, `set_deadline` and `remove` can send events too. So the caller obeys these rules:

- Finish or drop each permit before the close.
- Do not call `reconfigure`, `set_deadline` or `remove` after the close.

### 10.2 What a new configuration changes **[C]**

The limiter matches the old and the new configuration by node path and by limit key. It keeps the state of each node and each limit that is in both.

| Change | Effect |
|---|---|
| A new static node | It starts with no state. Its `pass` is the virtual time of its parent. |
| A static node is removed | Its waiting requests, and those of its dynamic children, get `AcquireError::NodeRemoved`. Permits in flight stay valid. **[D]** |
| A weight changes | The next choice uses the new weight. The `pass` values stay. |
| A policy changes | The scheduling state of the children starts again. The deadlines stay. |
| A template changes | Existing dynamic children get the new settings. Their state stays. |
| A rate ceiling decreases | The current rate becomes `min(current, new ceiling)`. The tokens become `min(tokens, new burst)`. |
| A rate ceiling increases | If the current rate was at the old ceiling, it goes to the new ceiling. If AIMD had decreased it, AIMD increases it as usual. |
| A concurrency limit decreases | Permits in flight stay valid. New grants wait until the number in flight is below the limit. |
| A limit is removed | A request that names it directly gets `AcquireError::UnknownLimit` at its next `acquire`. A waiting request with that limit is woken with this error. The limiter keeps the state of the limit, with its count of permits in flight, until these permits finish. No new request uses it. If the key comes back before that, the limit keeps this state. **[D]** |
| A retry budget changes | The budget first gets its refill for the time before the change, at the old rate. Then it is at most the new `max`. **[D]** |
| A leaf gets children or a template | Its waiting requests get `AcquireError::NotALeaf`. **[C]** |
| A breaker is added or removed | A new breaker starts closed. A removed breaker stops to block its node. |
| The seed changes | No effect after the start. |

A reconfiguration is atomic: the driver applies it between two grants.

## 11. The engine's use (an example)

`docs/2026-12-13-observer-design.md` changed this section. Before that design, this section said that the engine forwards the limiter's events to its `Observer`.

The engine's Stripe query client builds the requests and classifies the responses. This is not part of the library. It is a first mapping, to show that the outcomes are sufficient.

| Stripe signal | `Health` | Effects | Retry |
|---|---|---|---|
| 2xx | `Success` | none | no |
| 429, `global-rate` | `Neutral` | `RateExceeded("account")` | yes |
| 429, `global-concurrency` | `Neutral` | `ConcurrencyExceeded("account")` | yes |
| 429, `endpoint-rate` | `Neutral` | `RateExceeded("endpoint:<path>")` | yes |
| 429, `resource-specific`, or `lock_timeout` | `Neutral` | none | yes, with `not_before` |
| 500, 502, 503, 504, timeout, connection error | `Fault` | none | yes |
| `Stripe-Should-Retry: false` | as above | as above | no (this header wins) |
| 400 | `Neutral` | `Backoff(<the resource's node>)` | no |
| 404 on a fetch | `Neutral` | none | no |
| 401 | `Neutral` | none | no; the engine stops all Stripe work and tells the host |

The engine's configuration gets a field for the limiter. The engine does not make the limiter itself. The Stripe client makes it with `Limiter::new`. The client applies each change of the `watch` of the engine's `Config` with `Limiter::reconfigure`. The engine gives the client `events.map(Event::StripeClient)`. The client gives the limiter `events.map(ClientEvent::Limiter)`. So a limiter event gets to the host's `Observer` as `Event::StripeClient(ClientEvent::Limiter(..))`. It has one order with the other events of the engine.

## 12. Crate and tests

### 12.1 The crate

`crates/ratelimit` (package `ductkit-ratelimit`) is new. **[D]** It depends on `ductkit-observer` (for the `Emitter` of its events), `tokio` (`sync`, `time`, `rt`), `tokio-util` (for the `TaskTracker` and the `CancellationToken` of `close_and_wait`), `rand`, `serde` and `thiserror`. Its tests use `ductkit-observer` with its feature `testing`. `ductkit-observer` knows nothing about Stripe, so the limiter stays a generic library. It does not depend on `ductkit-engine` or on any Stripe crate. `ductkit-engine` does not depend on it yet. It will depend on it when the engine uses the limiter (section 11). **[D]** (This is the original decision. `docs/2026-12-13-observer-design.md` changed this section: the crate depends on `ductkit-observer`, and the engine depends on the limiter only through the Stripe client. The engine gets `LimiterEvent` through `ductkit-stripe-client`.)

| Module | Contents |
|---|---|
| `config` | The configuration types, their serde forms and the validation (section 9). |
| `tree` | The nodes, the paths, the dynamic nodes and the readiness (sections 3 and 4). |
| `policy` | `priority`, `weighted` (stride) and `deadline`. |
| `limit` | The token bucket, the concurrency limit and AIMD (section 5). |
| `recovery` | The breaker, the node backoff, the retry budget and `full_jitter` (section 7). |
| `limiter` | `Limiter`, `Request`, `Permit`, `Outcome`, the driver task and the reconfiguration (sections 6 and 10). |
| `event` | `LimiterEvent`. |

**State and driver.** The state is behind one `std::sync::Mutex`. `acquire` adds a waiter with a `oneshot` sender and wakes the driver. The driver task takes the lock, grants each ready request, calculates the next wake time, and sleeps with `tokio::time::sleep_until` or until a `Notify`. The lock is never held across an `.await`. **[C]**

**Events.** The limiter sends each event to its `Emitter<LimiterEvent>` with `send`, because it makes its events in synchronous code (for example `Permit::finish` and the `Drop` of a permit). `send` never blocks and never drops an event. The limiter calls it outside the lock. The event goes directly into the queue of the emitter, with no channel or forward task of its own. **[C]** A user that does not want the events gives the limiter an emitter of `ductkit_observer::Ignore`. The events:

- `RateChanged { limit, rate }` and `ConcurrencyChanged { limit, max }`, after each AIMD decrease, and after an increase reaches the ceiling;
- `BreakerOpened { node, until }`, `BreakerHalfOpen { node }`, `BreakerClosed { node }`;
- `NodeBackedOff { node, until }`;
- `BackoffIgnored { node, reason }`, when an `Effect::Backoff` does nothing (section 7.2): the reason is `NotConfigured` (the node has no `backoff` setting) or `NoSuchNode` (no node has this path);
- `ConfigApplied`, and `ConfigInvalid { error }` when `follow` gets a configuration that is not valid and the limiter fails (section 10.1).

`Limiter::snapshot()` gives the current state for a status page: for each node, the waiting requests, the grants, the state of its breaker and backoff; for each limit, the current rate, the tokens and the permits in flight.

**Time and random numbers.** The limiter uses `tokio::time`, so the tests can stop the time with `tokio::time::pause` and move it with `advance`. The jitter uses a `rand` generator with the seed of the configuration.

### 12.2 Tests

Each test runs with the paused Tokio time. The tests check behaviour that a caller can see: the grants, their order, their times, and the events.

**Scheduling**

- Work-conserving: one leaf alone gets the full rate of the root limit.
- Weights: with three leaves that always wait, the grants over 1000 tokens are in the ratio of the weights, within a small tolerance.
- No saved credit: a leaf that was idle for a long time does not get more than its share when it comes back.
- Rule 3: a leaf that comes back while its sibling has several requests waiting gets the next grant. It is not behind by the stride of its sibling.
- No saved credit after a hold: a leaf held for a long time by its own endpoint limit, and a leaf whose only waiting requests are under a descendant with a backoff, each get at most about one extra grant when the hold ends. Their siblings continue to get their shares.
- Priority: the first child gets each grant while it waits. With a rate limit on the first child, the second child gets the rest of the root rate.
- Deadline: the earliest deadline goes first. A child with no deadline gets grants when its default deadline is the earliest. `set_deadline(path, None)` clears a deadline. `set_deadline` on a new dynamic path makes the node.
- Weights with callers that have one request at a time: each caller sends its next request at once after its grant, and the grants are still in the ratio of the weights.
- No starvation when a shared limit adapts: with the example configuration, the account rate falls to its `min`, and `bulk` still gets its share.
- No blocking at the head: a request that waits for an empty endpoint limit does not block a later request in the same leaf, or in another leaf.
- Dynamic nodes: a new path under a template is made at `acquire`. It is removed after its idle time, also if it has a deadline. A dynamic parent stays until each dynamic child has been idle for its own idle time. An open breaker keeps an idle dynamic node, also as part of the subtree of a dynamic parent. A path with no template gives `UnknownNode`. `Limiter::remove` fails the waiting requests with `NodeRemoved`.
- Limits from templates: the longest matching prefix wins. An idle limit from a template is removed after its idle time, but not while a request waits for it. A key that matches no limit and no template gives `UnknownLimit`. A cost above a burst gives `CostTooHigh`.
- Cancel safety: a dropped `acquire` future frees its place. A grant that the caller did not receive returns its tokens and its slots, does not count as a grant, and removes the `ratio` that it added to a retry budget. A dropped permit returns its slots, but not its tokens.

**Limits and recovery**

- A burst of `RateExceeded` from permits that were granted before the first decrease causes one decrease only.
- The current rate increases by `increase` each interval, up to the ceiling, and no further. A higher concurrency limit at the end of an interval wakes a waiting request.
- `ConcurrencyExceeded` lowers the number of permits in flight, once for each burst. The limit then increases to its `max`, and no further.
- A breaker opens after the configured faults, sends one probe after the delay, and closes after the probe succeeds. A failed probe opens it again with a longer delay. When it closes, the restart limits are at `restart_fraction`.
- Neutral outcomes do not open a breaker. A `Neutral` probe, a dropped probe permit and a probe grant that the caller never receives each give a new probe.
- The outcome of a permit granted before the breaker opened does not change the breaker: a late `Fault` does not open it again, and a late `Success` does not close it.
- `Backoff` parks one node. Its siblings continue. A `Backoff` on a node with no `backoff` setting, or on a path with no node, sends `BackoffIgnored` and parks nothing. Many `Backoff` effects from permits granted before the backoff started increase the delay once. A success from a permit granted after the start resets the counter.
- A retry with no budget gets `RetryBudgetExhausted` at once. A budget starts full, fills from first attempts and from `min_per_second`, and stops at `max`. A cancelled retry returns its reservation.
- The events: each AIMD change, each breaker state and each backoff sends its event.
- With the same seed, the breaker and backoff delays are the same.
- `snapshot` shows the waiting requests, the breaker and backoff states, and the current rates.
- `full_jitter` stays in `[0, min(cap, base × 2^attempt)]`, and the same seed gives the same delays.

**Configuration**

- Each validation rule rejects a configuration with the expected path in the error.
- Each field that is not an `Option` is required; the `Option` fields can be absent.
- `reconfigure` keeps the `pass` values, the breaker state and the current rates of the nodes and limits that stay. A new policy sets the `pass` values and the virtual time to 0. After a higher ceiling, AIMD increases a decreased rate above the old ceiling.
- Each row of the table in section 10.2.
- `follow` applies a change from the channel when it is different from the configuration that the limiter applied last (by `follow` or by `reconfigure`), and stops when the channel closes or when the last `Limiter` is dropped. A change that is not valid fails the limiter: it sends `ConfigInvalid`, a waiting and a later `acquire` return `ConfigInvalid`, `failed` completes, and a later valid change and `reconfigure` do not bring it back. `failed` waits while the limiter works.

The engine's tests later check the mapping in section 11 against the Stripe mock, which can send 429 and 5xx responses on simulated time.

## 13. Decisions

| Decision | Mark |
|---|---|
| A generic library: no hardcoded kinds of work, scopes or limits. | [D] |
| The configuration can change at run time, by a call or by a `watch` channel. | [D] |
| Two independent structures: a scheduling tree and named limits. | [C] |
| Three policies (`priority`, `weighted`, `deadline`) as an enum, not a trait. | [C] |
| Stride scheduling, with the virtual time before the increase, `pass = max(pass, virtual time)` when a child becomes backlogged again, and a bound on the credit of a backlogged child that is not ready. | [C] |
| The example configuration uses `weighted` with a large weight for the events, not `priority`, because `priority` starves when a shared limit adapts. | [C] |
| A child of a `deadline` node with no deadline gets a default deadline. | [C] |
| Limits from templates are removed when idle. | [C] |
| A backoff counts once for each burst; only the probe's own outcome ends the half-open state. | [C] |
| A retry reserves its budget at `acquire`; a budget starts full. | [C] |
| The caller sets the deadlines; the library does not know about sweeps. | [C] |
| Dynamic nodes from templates, removed when idle. | [C] |
| Limits made from key-prefix templates. | [C] |
| AIMD for rates and for concurrency, with one decrease for each burst. | [C] |
| A breaker can be on any node; its scope is the subtree. | [C] |
| Slow start through `restart_limits`. | [C] |
| The library does not retry; it gives `full_jitter` and a retry budget. | [D] |
| The library does not classify errors; the caller gives an `Outcome`. | [C] |
| A dropped permit has a neutral outcome. The tokens of a grant come back only if the caller did not receive the permit; a dropped permit keeps them. No `cancel_unsent` for now. | [D] |
| Durations in milliseconds. | [D] |
| No defaults: each field is required, except the fields of type `Option`. | [D] |
| An `Effect::Backoff` that cannot apply sends `BackoffIgnored`. | [D] |
| A dynamic parent stays until each dynamic node of its subtree has been idle for its own idle time. | [D] |
| A removed limit keeps its state until its permits in flight finish. | [D] |
| `follow` compares with the configuration that the limiter applied last, from either source. | [D] |
| The driver wakes at the end of an AIMD interval that can increase a value. | [D] |
| A grant that the caller did not receive does not count as a grant, and removes the `ratio` that it added to a retry budget, but not below 0. | [D] |
| At a reconfiguration, a retry budget first gets its refill at the old rate. | [D] |
| `AcquireError::NotALeaf` (a request or a reconfiguration for a node that is not a leaf), `NotDynamic` (`remove` on a static node) and `CostTooHigh`. | [C] |
| The root and the templates have an empty name. Each limit has a rate, a concurrency limit, or both. | [D] |
| A configuration that is not valid changes nothing. (Changed on 2026-12-16 for `follow`: a change that is not valid fails the limiter, next row.) | [C] |
| A change from `follow` that is not valid fails the limiter, with `ConfigInvalid` and `failed`. The limiter does not keep the old configuration, and the failure stays. | [D] |
| A removed static node fails its waiting requests with `NodeRemoved`. | [D] |
| One mutex and one driver task. | [C] |
| Events through an `Emitter<LimiterEvent>` with `send` (it was a non-blocking callback. `docs/2026-12-13-observer-design.md` changed this row.) | [C] |
| Tokio time for tests, and a seed for the jitter. | [C] |
| New crate `ductkit-ratelimit` in `crates/ratelimit`, with no Stripe dependency. | [D] |
