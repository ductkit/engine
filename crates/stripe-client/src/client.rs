//! `StripeClient`, `ScopedClient`, the retry loop and the completion of lists (design
//! sections 5, 7 and 8).

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use ductkit_observer::Emitter;
use ductkit_ratelimit::{
    AcquireError, ConfigProblem, Limiter, NodePath, Request, Snapshot, full_jitter,
};
use ductkit_stripe_schema::ApiVersion;
use futures_core::Stream;
use http::Method;
use rand::SeedableRng;
use rand::rngs::StdRng;
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::api::{ApiErrorKind, RateLimitReason, StripeApi, StripeRequest};
use crate::classify::{Attempt, Call, Ctx, End, Failure, classify};
use crate::config::{ClientConfig, ConfigError};
use crate::event::ClientEvent;
use crate::resource::{ListMode, Resource, ResourceSpec, base_name, encode, match_url, route_path};
use crate::scope::{Account, AccountId, Scope, Work};
use crate::types::{ClientError, Cursor, Fetched, ListParams, Object, Page};

/// The Stripe client. It is cheap to clone. The task of [`StripeClient::follow`] stops when
/// the last clone is dropped, when the client fails, or when [`StripeClient::close_and_wait`]
/// closes the client.
#[derive(Clone)]
pub struct StripeClient {
    inner: Arc<Inner>,
}

struct Inner {
    api: Arc<dyn StripeApi>,
    limiter: Limiter,
    /// The configuration that the client applied last. Each request takes it at its start.
    config: RwLock<Arc<ClientConfig>>,
    /// The random numbers of the delays of the retries.
    rng: Mutex<StdRng>,
    events: Emitter<ClientEvent>,
    /// Dropped with the last clone. Then the task of `follow` stops.
    alive: watch::Sender<()>,
    /// The task of `follow`.
    tasks: TaskTracker,
    /// `close_and_wait` cancels it. Then the task of `follow` stops.
    cancel: CancellationToken,
    /// Holds the error when `follow` fails the client (design section 9.3).
    /// [`StripeClient::failed`] waits on it.
    failure: watch::Sender<Option<ConfigError>>,
    /// The task of `follow` holds it while it checks `cancel` and applies a configuration or
    /// fails the client (`Inner::fail`). `close_and_wait` holds it while it cancels `cancel`
    /// and closes the limiter. So the task never applies a configuration to a closed limiter,
    /// and never fails a client that `close_and_wait` closed. Nobody holds it across an
    /// `.await`.
    close_lock: Mutex<()>,
    /// The unknown routes that the client sent an event for, at most `MAX_SEEN`.
    unknown_routes: Mutex<HashSet<String>>,
    /// The values of `Stripe-Rate-Limited-Reason` that the client does not know and has
    /// already sent an event for, at most `MAX_SEEN`.
    unknown_reasons: Mutex<HashSet<String>>,
}

/// A handle of a [`StripeClient`] for one scope. It is cheap.
#[derive(Clone)]
pub struct ScopedClient {
    client: StripeClient,
    scope: Scope,
}

/// The problems of the limiter's validation, with the path in the client's configuration.
fn limiter_problems(e: ductkit_ratelimit::ConfigError) -> ConfigError {
    ConfigError {
        problems: e
            .problems
            .into_iter()
            .map(|p| ConfigProblem {
                path: format!("limiter.{}", p.path),
                message: p.message,
            })
            .collect(),
    }
}

/// The most values that each set of the unknown routes and reasons keeps. The values come
/// from Stripe, so the sets must not grow without a limit. After this number, the client
/// sends no more events of that kind.
const MAX_SEEN: usize = 1000;

/// Adds `value` to `set`. True if it was not in the set and the set had room.
fn first_time(set: &Mutex<HashSet<String>>, value: &str) -> bool {
    let mut set = set.lock().unwrap_or_else(PoisonError::into_inner);
    if set.len() >= MAX_SEEN || set.contains(value) {
        return false;
    }
    set.insert(value.to_owned())
}

impl Inner {
    fn config(&self) -> Arc<ClientConfig> {
        self.config
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Sends an event and does not wait. The synchronous code of the client uses it.
    fn emit(&self, event: ClientEvent) {
        self.events.send(event);
    }

    /// Sends an event and waits until the observer has it. The async code of the client uses
    /// it.
    async fn emit_and_wait(&self, event: ClientEvent) {
        self.events.send_and_wait(event).await;
    }

    /// Sends `UnknownRoute` for the first `url` of each unknown route.
    fn unknown_route(&self, route: &str, url: &str) {
        if first_time(&self.unknown_routes, route) {
            self.emit(ClientEvent::UnknownRoute {
                url: url.to_owned(),
            });
        }
    }

    /// Sends `UnknownRateLimitReason` for the first 429 with each unknown reason.
    fn unknown_reason(&self, reason: &str) {
        if first_time(&self.unknown_reasons, reason) {
            self.emit(ClientEvent::UnknownRateLimitReason {
                reason: reason.to_owned(),
            });
        }
    }

    /// Applies a new configuration if it is different from the last one (design section 9.3).
    /// If it is not valid, fails the client and returns false.
    fn apply(&self, next: ClientConfig) -> bool {
        if *self.config() == next {
            return true;
        }
        let checked = next.validate().and_then(|()| {
            self.limiter
                .reconfigure(next.limiter.clone())
                .map_err(limiter_problems)
        });
        if let Err(error) = checked {
            self.fail(error);
            return false;
        }
        *self.config.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(next);
        self.emit(ClientEvent::ConfigApplied);
        true
    }

    /// Fails the client: sends `ConfigInvalid`, keeps the error for the requests and for
    /// `failed`, then closes the limiter. So each waiting request and each later request
    /// gets `ClientError::ConfigInvalid`. The caller holds `close_lock`.
    fn fail(&self, error: ConfigError) {
        self.emit(ClientEvent::ConfigInvalid {
            error: error.clone(),
        });
        // Set the error before the close, so that a request that the close wakes sees it.
        self.failure.send_replace(Some(error));
        // `close_and_wait` of the client waits for the tasks of the limiter.
        drop(self.limiter.close_and_wait());
    }

    /// The failure, if the client failed and `close_and_wait` did not close it.
    fn failure(&self) -> Option<ConfigError> {
        if self.cancel.is_cancelled() {
            return None;
        }
        self.failure.borrow().clone()
    }

    /// `ClientError::ConfigInvalid` if the limiter refused with `Closed` because the client
    /// failed (not because `close_and_wait` closed it).
    fn failed_error(&self, e: &AcquireError) -> Option<ClientError> {
        match e {
            AcquireError::Closed => self.failure().map(ClientError::ConfigInvalid),
            _ => None,
        }
    }
}

impl StripeClient {
    /// Makes a client with a fixed configuration. It spawns the driver task of the limiter on
    /// the current Tokio runtime.
    pub fn new(
        api: Arc<dyn StripeApi>,
        config: ClientConfig,
        events: Emitter<ClientEvent>,
    ) -> Result<StripeClient, ConfigError> {
        config.validate()?;
        let limiter = Limiter::new(config.limiter.clone(), events.map(ClientEvent::Limiter))
            .map_err(limiter_problems)?;
        let seed = config.seed.unwrap_or_else(rand::random);
        let (alive, _) = watch::channel(());
        Ok(StripeClient {
            inner: Arc::new(Inner {
                api,
                limiter,
                config: RwLock::new(Arc::new(config)),
                rng: Mutex::new(StdRng::seed_from_u64(seed)),
                events,
                alive,
                tasks: TaskTracker::new(),
                cancel: CancellationToken::new(),
                failure: watch::Sender::new(None),
                close_lock: Mutex::new(()),
                unknown_routes: Mutex::new(HashSet::new()),
                unknown_reasons: Mutex::new(HashSet::new()),
            }),
        })
    }

    /// Makes a client that follows a watch channel. `select` takes the client's configuration
    /// out of a larger value, for example the engine's `Config`.
    ///
    /// When the value changes, the client applies the new configuration if it is different
    /// from the configuration that it applied last. A request in progress keeps its settings.
    /// Returns an error only if the first configuration is not valid. The task stops when the
    /// channel closes, when the last clone of the client is dropped, when the client fails, or
    /// when `close_and_wait` closes the client.
    ///
    /// If a later configuration is not valid, the client fails: it does not keep the old
    /// configuration. It sends [`ClientEvent::ConfigInvalid`] and closes its limiter. Each
    /// waiting and each later request, `set_sweep_deadline` and `forget_account` return
    /// [`ClientError::ConfigInvalid`], and [`StripeClient::failed`] completes. The failure
    /// stays. The owner closes the client and makes a new one, for example after a restart by
    /// its supervisor.
    pub fn follow<T: Send + Sync + 'static>(
        api: Arc<dyn StripeApi>,
        config: watch::Receiver<T>,
        select: impl Fn(&T) -> ClientConfig + Send + 'static,
        events: Emitter<ClientEvent>,
    ) -> Result<StripeClient, ConfigError> {
        let mut config = config;
        let first = select(&config.borrow_and_update());
        let client = StripeClient::new(api, first, events)?;
        let weak = Arc::downgrade(&client.inner);
        let mut closed = client.inner.alive.subscribe();
        let cancel = client.inner.cancel.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "a resource: StripeClient::close_and_wait stops this task"
        )]
        client.inner.tasks.spawn(async move {
            loop {
                tokio::select! {
                    // Put this branch first, so that the task sends no event after a close.
                    biased;
                    _ = cancel.cancelled() => break,
                    r = config.changed() => {
                        if r.is_err() {
                            break;
                        }
                    }
                    // The sender never sends, so this ends only when the last client is dropped.
                    _ = closed.changed() => break,
                }
                let next = select(&config.borrow_and_update());
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                // Check the close and apply under one lock, so that the task never applies
                // a configuration after `close_and_wait` closed the limiter.
                let _closing = inner
                    .close_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if inner.cancel.is_cancelled() || !inner.apply(next) {
                    break;
                }
            }
        });
        Ok(client)
    }

    /// A handle for one scope. It is cheap.
    pub fn scope(&self, scope: Scope) -> ScopedClient {
        ScopedClient {
            client: self.clone(),
            scope,
        }
    }

    /// Sets or clears the deadline of a sweep (rate limiter design, section 4.4). After a
    /// failure of the client, returns `ClientError::ConfigInvalid` and changes nothing.
    pub fn set_sweep_deadline(
        &self,
        account: &Account,
        resource: Resource,
        deadline: Option<Instant>,
    ) -> Result<(), ClientError> {
        if let Some(error) = self.inner.failure() {
            return Err(ClientError::ConfigInvalid(error));
        }
        let path = Scope::new(Work::Sweep(resource)).on(account.clone()).path();
        self.inner
            .limiter
            .set_deadline(&path, deadline)
            .map_err(ClientError::Limiter)
    }

    /// Removes the nodes of a connected account (design section 11), for example after the
    /// account disconnects. Its waiting requests fail with
    /// `ClientError::Limiter(AcquireError::NodeRemoved)`. The next request of the account makes
    /// the nodes again. An account with no nodes has nothing to remove: this returns `Ok`.
    /// After a failure of the client, returns `ClientError::ConfigInvalid` and changes
    /// nothing.
    pub fn forget_account(&self, account: &AccountId) -> Result<(), ClientError> {
        if let Some(error) = self.inner.failure() {
            return Err(ClientError::ConfigInvalid(error));
        }
        let node = Account::Connected(account.clone()).node();
        match self.inner.limiter.remove(&node) {
            Ok(()) | Err(AcquireError::UnknownNode(_)) => Ok(()),
            Err(e) => Err(ClientError::Limiter(e)),
        }
    }

    /// Completes with the error when the client fails, because [`StripeClient::follow`] got a
    /// configuration that is not valid. While the client works, it waits. It never completes
    /// for a client that does not fail, also after a close.
    pub fn failed(&self) -> impl Future<Output = ConfigError> + Send + use<> {
        let mut failure = self.inner.failure.subscribe();
        async move {
            // Clone the value first: the guard of the channel must not live across a wait.
            let error = failure
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|error| error.clone());
            match error {
                Some(error) => error,
                None => std::future::pending().await,
            }
        }
    }

    /// The limiter's snapshot, for a status page.
    pub fn snapshot(&self) -> Snapshot {
        self.inner.limiter.snapshot()
    }

    /// Stops the task of `follow` and closes the limiter with `Limiter::close_and_wait`. The
    /// future waits until the task of `follow` and the tasks of the limiter have stopped.
    ///
    /// It stops the task of `follow` and closes the limiter when you call it, not when you first
    /// poll the future. This is the same for a client from `new` and a client from `follow`.
    /// Each call waits: also a second call, or a call from another clone.
    ///
    /// After it, the tasks of the client send no event. A request that starts after the close
    /// returns `ClientError::Limiter(AcquireError::Closed)` and sends no event. So obey these
    /// rules:
    ///
    /// - Finish each request before you close the client. If a request is in progress, it
    ///   returns `ClientError::Limiter(AcquireError::Closed)` at its next permit. If it sent
    ///   [`ClientEvent::Retry`] before, it then sends [`ClientEvent::GaveUp`], after the close.
    /// - Do not call `set_sweep_deadline` or `forget_account` after the close.
    pub fn close_and_wait(&self) -> impl Future<Output = ()> + Send + use<> {
        let close = {
            let _closing = self
                .inner
                .close_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.inner.cancel.cancel();
            self.inner.limiter.close_and_wait()
        };
        self.inner.tasks.close();
        let tasks = self.inner.tasks.clone();
        async move {
            tasks.wait().await;
            close.await;
        }
    }
}

/// A 2xx body and the time when it arrived, or a 404 `resource_missing` of a retrieve.
enum Reply {
    Body { body: bytes::Bytes, at: SystemTime },
    NotFound,
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn invalid(route: &'static str, reason: impl Into<String>) -> ClientError {
    ClientError::InvalidResponse {
        route,
        reason: reason.into(),
    }
}

/// Refuses an empty ID and the IDs `.` and `..` (design section 5).
fn check_id(id: &str) -> Result<(), ClientError> {
    if id.is_empty() || id == "." || id == ".." {
        return Err(ClientError::InvalidId { id: id.to_owned() });
    }
    Ok(())
}

fn parse(body: &[u8], route: &'static str) -> Result<Value, ClientError> {
    serde_json::from_slice(body).map_err(|e| invalid(route, format!("the body is not JSON: {e}")))
}

/// The `id` and the `object` of an object.
fn ident(json: &Value, route: &'static str) -> Result<(String, String), ClientError> {
    let id = json.get("id").and_then(Value::as_str);
    let object = json.get("object").and_then(Value::as_str);
    match (id, object) {
        (Some(id), Some(object)) => Ok((id.to_owned(), object.to_owned())),
        _ => Err(invalid(route, "an object has no string id or object")),
    }
}

fn is_list(map: &serde_json::Map<String, Value>) -> bool {
    map.get("object").and_then(Value::as_str) == Some("list")
}

/// True if a value has a list object with `has_more: true` anywhere in it.
fn has_incomplete(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            (is_list(map) && map.get("has_more") == Some(&Value::Bool(true)))
                || map.values().any(has_incomplete)
        }
        Value::Array(items) => items.iter().any(has_incomplete),
        _ => false,
    }
}

fn pointer_token(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

/// A list with more items: its JSON pointer, its `url`, and the IDs of the objects above it.
type FoundList = (String, String, Vec<String>);

/// Finds each list with more items in the object's own fields, also in a nested object
/// that is not a list. It does not go into the items of a list (design section 7.1).
/// `ids` holds the IDs of the objects above `value`.
fn find_lists(
    value: &Value,
    pointer: String,
    ids: &mut Vec<String>,
    out: &mut Vec<FoundList>,
) -> Result<(), String> {
    match value {
        Value::Object(map) if is_list(map) => {
            if let Some(Value::Array(items)) = map.get("data")
                && items.iter().any(has_incomplete)
            {
                return Err(format!(
                    "an item of the list at {pointer} has a list with more items"
                ));
            }
            if map.get("has_more") == Some(&Value::Bool(true)) {
                let url = map
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("the list at {pointer} has more items and no url"))?;
                out.push((pointer, url.to_owned(), ids.clone()));
            }
            Ok(())
        }
        Value::Object(map) => {
            let id = map
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            if let Some(id) = id {
                ids.push(id.to_owned());
            }
            let result = map.iter().try_for_each(|(k, v)| {
                find_lists(v, format!("{pointer}/{}", pointer_token(k)), ids, out)
            });
            if id.is_some() {
                ids.pop();
            }
            result
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                find_lists(v, format!("{pointer}/{i}"), ids, out)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The `data` and `has_more` of a page.
fn page_of(json: Value, route: &'static str) -> Result<(Vec<Value>, bool), ClientError> {
    let Value::Object(mut map) = json else {
        return Err(invalid(route, "the page is not an object"));
    };
    if !is_list(&map) {
        return Err(invalid(route, "the page is not a list object"));
    }
    let has_more = map
        .get("has_more")
        .and_then(Value::as_bool)
        .ok_or_else(|| invalid(route, "the page has no has_more"))?;
    let data = match map.remove("data") {
        Some(Value::Array(items)) => items,
        _ => return Err(invalid(route, "the page has no data array")),
    };
    Ok((data, has_more))
}

impl ScopedClient {
    /// The scope of this handle.
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    fn inner(&self) -> &Inner {
        &self.client.inner
    }

    fn check_available(
        &self,
        resource: Resource,
        version: ApiVersion,
    ) -> Result<&'static ResourceSpec, ClientError> {
        let spec = resource.spec();
        if !spec.has_version(version) {
            return Err(ClientError::NotAvailable {
                resource,
                reason: "the API version of the client does not have it",
            });
        }
        if spec.platform_only && matches!(self.scope.account, Account::Connected(_)) {
            return Err(ClientError::NotAvailable {
                resource,
                reason: "it is for the platform account only",
            });
        }
        Ok(spec)
    }

    /// Retrieves one object. Each list in it is complete.
    pub async fn retrieve(&self, resource: Resource, id: &str) -> Result<Fetched, ClientError> {
        let config = self.inner().config();
        let version = config.api_version;
        let spec = self.check_available(resource, version)?;
        let route = spec.retrieve.ok_or(ClientError::NotAvailable {
            resource,
            reason: "it has no retrieve",
        })?;
        check_id(id)?;
        let mut path = route.replace("{id}", &encode(id));
        let expands: Vec<String> = expands(spec, version)
            .map(|p| format!("expand%5B%5D={}", encode(p)))
            .collect();
        if !expands.is_empty() {
            path.push('?');
            path.push_str(&expands.join("&"));
        }
        let (body, at) = match self.send(&config, Call::Retrieve, route, path).await? {
            Reply::NotFound => return Ok(Fetched::NotFound),
            Reply::Body { body, at } => (body, at),
        };
        let mut json = parse(&body, route)?;
        let (id, object) = ident(&json, route)?;
        if object != spec.object {
            return Err(invalid(
                route,
                format!("the object is {object}, not {}", spec.object),
            ));
        }
        if json.get("deleted") == Some(&Value::Bool(true)) {
            return Ok(Fetched::Deleted(Object {
                id,
                object,
                json,
                fetched_at: at,
            }));
        }
        if spec.complete_lists {
            self.complete(&config, &mut json, route).await?;
        }
        Ok(Fetched::Found(Object {
            id,
            object,
            json,
            fetched_at: at,
        }))
    }

    /// Lists one page. Each list in each object is complete.
    pub async fn list(&self, resource: Resource, params: &ListParams) -> Result<Page, ClientError> {
        let config = self.inner().config();
        let version = config.api_version;
        let spec = self.check_available(resource, version)?;
        let route = spec.list.ok_or(ClientError::NotAvailable {
            resource,
            reason: "it has no list",
        })?;
        let path = list_path(resource, spec, version, route, params)?;
        let call = Call::List {
            resource,
            params,
            version,
        };
        let Reply::Body { body, at } = self.send(&config, call, route, path).await? else {
            return Err(invalid(route, "a list answered not found"));
        };
        let (data, has_more) = page_of(parse(&body, route)?, route)?;
        let mut objects = Vec::with_capacity(data.len());
        for mut json in data {
            let (id, object) = ident(&json, route)?;
            if object != spec.object {
                return Err(invalid(
                    route,
                    format!("an item is {object}, not {}", spec.object),
                ));
            }
            if spec.complete_lists {
                self.complete(&config, &mut json, route).await?;
            }
            objects.push(Object {
                id,
                object,
                json,
                fetched_at: at,
            });
        }
        if has_more && objects.is_empty() {
            return Err(invalid(route, "a page with more objects has none"));
        }
        let next_cursor = match params.cursor {
            Some(Cursor::Before(_)) => objects.first().map(|o| Cursor::Before(o.id.clone())),
            _ => objects.last().map(|o| Cursor::After(o.id.clone())),
        };
        if has_more && next_cursor == params.cursor {
            return Err(invalid(
                route,
                "a page with more objects does not move forward: its cursor is the cursor of the request",
            ));
        }
        Ok(Page {
            objects,
            has_more,
            next_cursor,
        })
    }

    /// Retrieves the account of the scope: the platform's own account, or the connected account
    /// (`/v1/account`). Each list in it is complete.
    pub async fn own_account(&self) -> Result<Object, ClientError> {
        const ROUTE: &str = "/v1/account";
        let config = self.inner().config();
        let mut path = ROUTE.to_owned();
        // No list of an account is `Expand` today, so this adds nothing yet. It keeps
        // `own_account` correct if the table gets one.
        let expands: Vec<String> = expands(Resource::Account.spec(), config.api_version)
            .map(|p| format!("expand%5B%5D={}", encode(p)))
            .collect();
        if !expands.is_empty() {
            path.push('?');
            path.push_str(&expands.join("&"));
        }
        let Reply::Body { body, at } = self.send(&config, Call::OwnAccount, ROUTE, path).await?
        else {
            return Err(invalid(ROUTE, "the account answered not found"));
        };
        let mut json = parse(&body, ROUTE)?;
        let (id, object) = ident(&json, ROUTE)?;
        if object != "account" {
            return Err(invalid(
                ROUTE,
                format!("the object is {object}, not account"),
            ));
        }
        self.complete(&config, &mut json, ROUTE).await?;
        Ok(Object {
            id,
            object,
            json,
            fetched_at: at,
        })
    }

    /// Lists each page, from `params`, as a stream. An error ends the stream with that
    /// error. The stream requests a page only when it is polled and the objects of the last
    /// page are used up: it does not fetch ahead, and it runs no task of its own (design
    /// section 5).
    pub fn list_all(
        &self,
        resource: Resource,
        params: ListParams,
    ) -> impl Stream<Item = Result<Object, ClientError>> + Send + 'static {
        struct State {
            client: ScopedClient,
            params: ListParams,
            buffer: VecDeque<Object>,
            more: bool,
            /// Each cursor that the listing used: a cursor that comes back means a loop.
            used: HashSet<Cursor>,
            /// The error that ends the stream after the buffer.
            pending: Option<ClientError>,
        }
        let state = State {
            client: self.clone(),
            params,
            buffer: VecDeque::new(),
            more: true,
            used: HashSet::new(),
            pending: None,
        };
        futures_util::stream::unfold(Some(state), move |state| async move {
            let mut s = state?;
            loop {
                if let Some(o) = s.buffer.pop_front() {
                    return Some((Ok(o), Some(s)));
                }
                if let Some(e) = s.pending.take() {
                    return Some((Err(e), None));
                }
                if !s.more {
                    return None;
                }
                match s.client.list(resource, &s.params).await {
                    Err(e) => return Some((Err(e), None)),
                    Ok(page) => {
                        s.more = page.has_more && page.next_cursor.is_some();
                        if s.more
                            && let Some(cursor) = &page.next_cursor
                            && !s.used.insert(cursor.clone())
                        {
                            // The page repeats an earlier page: end with an error.
                            s.more = false;
                            s.pending = Some(invalid(
                                resource.spec().list.unwrap_or(""),
                                "a page with more objects gives a cursor that the listing used before",
                            ));
                            continue;
                        }
                        s.params.cursor = page.next_cursor;
                        s.buffer.extend(page.objects);
                    }
                }
            }
        })
    }

    /// Completes each list of an object (design section 7.1).
    async fn complete(
        &self,
        config: &ClientConfig,
        json: &mut Value,
        route: &'static str,
    ) -> Result<(), ClientError> {
        let mut found = Vec::new();
        find_lists(json, String::new(), &mut Vec::new(), &mut found)
            .map_err(|reason| invalid(route, reason))?;
        for (pointer, url, ids) in found {
            let items = self.sub_list(config, &url, &ids, route).await?;
            let list = json
                .pointer_mut(&pointer)
                .and_then(Value::as_object_mut)
                .expect("the walk found a list object here");
            list.insert("data".into(), Value::Array(items));
            list.insert("has_more".into(), Value::Bool(false));
        }
        Ok(())
    }

    /// Lists a sub-list again from the start, with `limit=100`, until `has_more` is false.
    async fn sub_list(
        &self,
        config: &ClientConfig,
        url: &str,
        ids: &[String],
        parent: &'static str,
    ) -> Result<Vec<Value>, ClientError> {
        if !url.starts_with("/v1/") {
            return Err(invalid(
                parent,
                format!("the url {url:?} of a sub-list is not a /v1/ path"),
            ));
        }
        let matched = match_url(url, ids);
        let route = match matched.known() {
            Some(r) => r,
            None => {
                self.inner().unknown_route(&matched.route, url);
                parent
            }
        };
        let fail = |reason: &str| invalid(route, format!("the sub-list {url}: {reason}"));
        let key_route = route_path(&matched.route).to_owned();
        let sep = if url.contains('?') { '&' } else { '?' };
        let mut items = Vec::new();
        let mut after: Option<String> = None;
        // Each cursor that the listing used: a cursor that comes back means a loop.
        let mut used: HashSet<String> = HashSet::new();
        loop {
            let mut path = format!("{url}{sep}limit=100");
            if let Some(id) = &after {
                path.push_str(&format!("&starting_after={}", encode(id)));
            }
            let Reply::Body { body, .. } =
                self.send(config, Call::SubList, &key_route, path).await?
            else {
                return Err(fail("it answered not found"));
            };
            let json = serde_json::from_slice(&body)
                .map_err(|e| fail(&format!("the body is not JSON: {e}")))?;
            let (data, has_more) = page_of(json, route).map_err(|e| match e {
                ClientError::InvalidResponse { reason, .. } => fail(&reason),
                other => other,
            })?;
            if data.iter().any(has_incomplete) {
                return Err(fail("an item has a list with more items"));
            }
            let last = data
                .last()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            items.extend(data);
            if !has_more {
                return Ok(items);
            }
            match last {
                Some(id) if used.insert(id.clone()) => after = Some(id),
                Some(_) => return Err(fail("a page with more items does not move forward")),
                None => return Err(fail("a page with more items has no last id")),
            }
        }
    }

    /// Sends one request, with its retries (design section 8.2).
    async fn send(
        &self,
        config: &ClientConfig,
        call: Call<'_>,
        route: &str,
        path: String,
    ) -> Result<Reply, ClientError> {
        let inner = self.inner();
        let scope = &self.scope;
        let retry = config.retry.for_work(&scope.work);
        let leaf: NodePath = scope.path();
        let key_route = route_path(route);
        let keys = [
            scope.account.limit_key(),
            scope.account.endpoint_key(key_route),
        ];
        let mut request = StripeRequest::new(Method::GET, path, config.api_version);
        if let Account::Connected(id) = &scope.account {
            request.account = Some(id.to_string());
        }
        let ctx = Ctx {
            scope,
            leaf: &leaf,
            route: key_route,
            call,
        };
        let mut attempt = 0u32;
        let mut not_before: Option<Instant> = None;
        let mut last: Option<ClientError> = None;
        loop {
            let mut req = Request::new(leaf.clone()).attempt(attempt);
            for k in &keys {
                req = req.limit(k.clone());
            }
            if let Some(t) = not_before {
                req = req.not_before(t);
            }
            let permit = match inner.limiter.acquire(req).await {
                Ok(p) => p,
                Err(e) => {
                    // Find the error now: a close during the event below must not change it.
                    let failed = inner.failed_error(&e);
                    // A failure after a `Retry` event: the client did not send the retry.
                    let Some(last) = last.take() else {
                        return Err(failed.unwrap_or(ClientError::Limiter(e)));
                    };
                    inner
                        .emit_and_wait(ClientEvent::GaveUp {
                            scope: scope.clone(),
                            route: route.to_owned(),
                            attempts: attempt,
                            error: last.to_string(),
                        })
                        .await;
                    if let Some(failed) = failed {
                        return Err(failed);
                    }
                    return Err(match e {
                        AcquireError::RetryBudgetExhausted(node) => {
                            ClientError::RetryBudgetExhausted {
                                node,
                                last: Box::new(last),
                            }
                        }
                        e => ClientError::Limiter(e),
                    });
                }
            };
            let result = match tokio::time::timeout(
                ms(retry.attempt_timeout_ms),
                inner.api.send(request.clone()),
            )
            .await
            {
                Ok(Ok(r)) => Attempt::Response(r),
                Ok(Err(e)) => Attempt::Transport(e),
                Err(_) => Attempt::TimedOut,
            };
            let at = SystemTime::now();
            let verdict = classify(&ctx, result);
            permit.finish(verdict.outcome);
            let failure = match verdict.end {
                End::Body(r) => return Ok(Reply::Body { body: r.body, at }),
                End::NotFound => return Ok(Reply::NotFound),
                End::Fail(f) => f,
            };
            if let Failure::Api(e) = &failure
                && let ApiErrorKind::RateLimited(Some(RateLimitReason::Other(reason))) = &e.kind
            {
                inner.unknown_reason(reason);
            }
            let attempts = attempt + 1;
            let error = failure.into_error(attempts);
            if !verdict.retry || attempts >= retry.max_attempts {
                match &error {
                    ClientError::Unauthorized(_) => {
                        inner
                            .emit_and_wait(ClientEvent::Unauthorized {
                                scope: scope.clone(),
                            })
                            .await
                    }
                    ClientError::AccountInvalid { account, .. } => {
                        inner
                            .emit_and_wait(ClientEvent::AccountInvalid {
                                account: account.clone(),
                            })
                            .await
                    }
                    _ => {}
                }
                if attempts > 1 {
                    inner
                        .emit_and_wait(ClientEvent::GaveUp {
                            scope: scope.clone(),
                            route: route.to_owned(),
                            attempts,
                            error: error.to_string(),
                        })
                        .await;
                }
                return Err(error);
            }
            let base = if verdict.lock {
                retry.lock_base_ms
            } else {
                retry.base_ms
            };
            let delay = {
                let mut rng = inner.rng.lock().unwrap_or_else(PoisonError::into_inner);
                full_jitter(ms(base), ms(retry.cap_ms), attempt, &mut *rng)
            };
            inner
                .emit_and_wait(ClientEvent::Retry {
                    scope: scope.clone(),
                    route: route.to_owned(),
                    attempt: attempts,
                    delay,
                    error: error.to_string(),
                })
                .await;
            last = Some(error);
            attempt = attempts;
            not_before = Some(Instant::now() + delay);
        }
    }
}

/// The `Expand` lists of a resource at a version.
fn expands(spec: &'static ResourceSpec, version: ApiVersion) -> impl Iterator<Item = &'static str> {
    spec.lists_at(version)
        .filter(move |l| spec.complete_lists && l.mode == ListMode::Expand)
        .map(|l| l.path)
}

/// The path and the query of a list, after the checks of design section 5.
fn list_path(
    resource: Resource,
    spec: &'static ResourceSpec,
    version: ApiVersion,
    route: &'static str,
    params: &ListParams,
) -> Result<String, ClientError> {
    let unsupported = |filter: &str| ClientError::UnsupportedFilter {
        resource,
        filter: filter.to_owned(),
    };
    if let Some(limit) = params.limit
        && !(1..=100).contains(&limit)
    {
        return Err(unsupported("limit"));
    }
    let mut path = match (spec.list_parent, &params.parent) {
        (Some(_), Some(id)) => {
            check_id(id)?;
            route.replace("{id}", &encode(id))
        }
        (Some(parent), None) => return Err(unsupported(parent)),
        (None, Some(_)) => return Err(unsupported("parent")),
        (None, None) => route.to_owned(),
    };
    if !params.created.is_empty() && !spec.created_filter {
        return Err(unsupported("created"));
    }
    for (name, _) in &params.filters {
        match base_name(name) {
            Some(base) if spec.filter(base, version).is_some() => {}
            _ => return Err(unsupported(name)),
        }
    }
    for f in spec
        .filters
        .iter()
        .filter(|f| f.required && f.versions.contains(&version))
    {
        if !params.filters.iter().any(|(n, _)| n == f.name) {
            return Err(unsupported(f.name));
        }
    }
    let mut query: Vec<String> = Vec::new();
    if let Some(limit) = params.limit {
        query.push(format!("limit={limit}"));
    }
    match &params.cursor {
        Some(Cursor::After(id)) => {
            check_id(id)?;
            query.push(format!("starting_after={}", encode(id)));
        }
        Some(Cursor::Before(id)) => {
            check_id(id)?;
            query.push(format!("ending_before={}", encode(id)));
        }
        None => {}
    }
    let c = &params.created;
    for (op, value) in [("gt", c.gt), ("gte", c.gte), ("lt", c.lt), ("lte", c.lte)] {
        if let Some(v) = value {
            query.push(format!("created%5B{op}%5D={v}"));
        }
    }
    for (name, value) in &params.filters {
        query.push(format!("{}={}", encode(name), encode(value)));
    }
    for p in expands(spec, version) {
        query.push(format!("expand%5B%5D={}", encode(&format!("data.{p}"))));
    }
    if !query.is_empty() {
        path.push('?');
        path.push_str(&query.join("&"));
    }
    Ok(path)
}
