//! The limiter: requests, permits, outcomes and the driver task (design sections 6 and 10).

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use ductkit_observer::Emitter;
use tokio::sync::{Notify, oneshot, watch};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::config::{ConfigError, LimiterConfig};
use crate::event::LimiterEvent;
use crate::limit::LimitKey;
use crate::state::{Grant, Reply, State};
use crate::tree::{NodePath, WaiterId};

/// A request for a permit (design section 6.1).
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub node: NodePath,
    /// Limits for this request, in addition to the limits of its nodes.
    pub limits: Vec<LimitKey>,
    /// Tokens to take from each bucket. Default 1.
    pub cost: u32,
    /// 0 for a first attempt, 1 or more for a retry.
    pub attempt: u32,
    /// The request is not ready before this time. Used for the backoff of one retry.
    pub not_before: Option<Instant>,
}

impl Request {
    /// A first attempt at this node, with the cost 1.
    pub fn new(node: impl Into<NodePath>) -> Self {
        Request {
            node: node.into(),
            limits: Vec::new(),
            cost: 1,
            attempt: 0,
            not_before: None,
        }
    }

    /// Adds a limit for this request.
    pub fn limit(mut self, key: impl Into<LimitKey>) -> Self {
        self.limits.push(key.into());
        self
    }

    pub fn cost(mut self, cost: u32) -> Self {
        self.cost = cost;
        self
    }

    pub fn attempt(mut self, attempt: u32) -> Self {
        self.attempt = attempt;
        self
    }

    pub fn not_before(mut self, at: Instant) -> Self {
        self.not_before = Some(at);
        self
    }
}

/// What happened to a request (design section 6.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub health: Health,
    pub effects: Vec<Effect>,
}

impl Outcome {
    pub fn success() -> Self {
        Outcome {
            health: Health::Success,
            effects: Vec::new(),
        }
    }

    pub fn fault() -> Self {
        Outcome {
            health: Health::Fault,
            effects: Vec::new(),
        }
    }

    pub fn neutral() -> Self {
        Outcome {
            health: Health::Neutral,
            effects: Vec::new(),
        }
    }

    /// Adds an effect.
    pub fn with(mut self, effect: Effect) -> Self {
        self.effects.push(effect);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// The remote service worked. Counts as a success in each breaker on the path of the request.
    Success,
    /// The remote service failed. Counts as a failure in each breaker on the path of the request.
    Fault,
    /// Counts in no breaker. For example, a rate-limit error or a "not found".
    Neutral,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Decrease the current rate of this limit.
    RateExceeded(LimitKey),
    /// Decrease the current concurrency limit of this limit.
    ConcurrencyExceeded(LimitKey),
    /// Start or extend the backoff of this node.
    Backoff(NodePath),
}

/// Why `acquire` (or `set_deadline`, or `remove`) failed.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AcquireError {
    #[error("the node {0} does not exist and no template can make it")]
    UnknownNode(NodePath),
    #[error("the node {0} has children or a template, so a request cannot wait at it")]
    NotALeaf(NodePath),
    #[error("the node {0} is not a dynamic node")]
    NotDynamic(NodePath),
    #[error("the limit {0} does not exist and matches no template")]
    UnknownLimit(LimitKey),
    #[error("the cost {cost} is more than the burst {burst} of the limit {limit}")]
    CostTooHigh {
        limit: LimitKey,
        cost: u32,
        burst: f64,
    },
    #[error("the retry budget of the node {0} is exhausted")]
    RetryBudgetExhausted(NodePath),
    #[error("the node {0} was removed")]
    NodeRemoved(NodePath),
    #[error("the limiter is closed")]
    Closed,
    /// The limiter failed, because `Limiter::follow` got a configuration that is not valid.
    #[error("the limiter failed: {0}")]
    ConfigInvalid(ConfigError),
}

/// A grant. It holds the concurrency slots of the request (design section 6.2).
///
/// If the caller drops a permit without `finish`, the outcome is neutral: the slots come back,
/// and the tokens do not, because the request was perhaps sent.
pub struct Permit {
    shared: Arc<Shared>,
    grant: Option<Grant>,
}

impl Permit {
    /// The time of the grant.
    pub fn granted_at(&self) -> Instant {
        self.grant
            .as_ref()
            .expect("a permit holds its grant")
            .granted_at
    }

    /// Gives the outcome to the limiter and frees the slots.
    pub fn finish(mut self, outcome: Outcome) {
        self.end(Some(outcome));
    }

    fn end(&mut self, outcome: Option<Outcome>) {
        if let Some(grant) = self.grant.take() {
            self.shared
                .with(|st| st.finish(grant, outcome, Instant::now()));
            self.shared.notify.notify_one();
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.end(None);
    }
}

impl fmt::Debug for Permit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Permit")
            .field("grant", &self.grant)
            .finish()
    }
}

/// The current state, for a status page.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub nodes: Vec<NodeSnapshot>,
    pub limits: Vec<LimitSnapshot>,
}

impl Snapshot {
    pub fn node(&self, path: &str) -> Option<&NodeSnapshot> {
        self.nodes.iter().find(|n| n.path.as_str() == path)
    }

    pub fn limit(&self, key: &str) -> Option<&LimitSnapshot> {
        self.limits.iter().find(|l| l.key.as_str() == key)
    }
}

/// The state of one node.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeSnapshot {
    pub path: NodePath,
    /// The waiting requests in the subtree of the node.
    pub waiting: usize,
    /// The permits in flight in the subtree of the node.
    pub in_flight: usize,
    /// The grants through the node.
    pub grants: u64,
    pub deadline: Option<Instant>,
    /// The state of the breaker of the node, if it has one.
    pub breaker: Option<BreakerSnapshot>,
    /// The end of the backoff of the node, if a backoff is active.
    pub backoff_until: Option<Instant>,
    /// The current retry budget of the node, if it has one.
    pub retry_budget: Option<f64>,
}

/// The state of a breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerSnapshot {
    Closed,
    Open { until: Instant },
    HalfOpen { probe_in_flight: bool },
}

/// The state of one limit.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitSnapshot {
    pub key: LimitKey,
    /// The current rate.
    pub rate: Option<f64>,
    pub tokens: Option<f64>,
    /// The current concurrency limit.
    pub concurrency: Option<u32>,
    pub in_flight: u32,
}

/// The state and the signals that the limiter, its driver task and the permits share.
pub(crate) struct Shared {
    state: Mutex<State>,
    notify: Notify,
    events: Emitter<LimiterEvent>,
    /// Holds the error when `follow` fails the limiter. [`Limiter::failed`] waits on it.
    failure: watch::Sender<Option<ConfigError>>,
}

impl Shared {
    /// Runs `f` with the lock, then sends the events of `f` outside the lock.
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let (r, events) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let r = f(&mut st);
            (r, std::mem::take(&mut st.events))
        };
        for e in events {
            self.events.send(e);
        }
        r
    }
}

/// The rate limiter. It is cheap to clone. Its driver task stops when the last clone is dropped,
/// or when [`Limiter::close_and_wait`] closes it.
#[derive(Clone)]
pub struct Limiter {
    shared: Arc<Shared>,
    /// Dropped with the last clone. Then the driver task stops.
    alive: Arc<watch::Sender<()>>,
    /// The driver task and the task of `follow`.
    tasks: TaskTracker,
    /// `close_and_wait` cancels it. Then the tasks stop.
    cancel: CancellationToken,
}

impl fmt::Debug for Limiter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Limiter").finish_non_exhaustive()
    }
}

impl Limiter {
    /// Makes a limiter. It spawns its driver task on the current Tokio runtime. It sends its
    /// events to `events` with `Emitter::send`, outside its lock.
    pub fn new(
        config: LimiterConfig,
        events: Emitter<LimiterEvent>,
    ) -> Result<Limiter, ConfigError> {
        config.validate()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State::new(config, Instant::now())),
            notify: Notify::new(),
            events,
            failure: watch::Sender::new(None),
        });
        let (alive, closed) = watch::channel(());
        let tasks = TaskTracker::new();
        let cancel = CancellationToken::new();
        #[expect(
            clippy::disallowed_methods,
            reason = "a resource: Limiter::close_and_wait stops this task"
        )]
        tasks.spawn(drive(shared.clone(), closed, cancel.clone()));
        Ok(Limiter {
            shared,
            alive: Arc::new(alive),
            tasks,
            cancel,
        })
    }

    /// Applies a new configuration (design section 10.2). If it is not valid, returns the
    /// problems and changes nothing. After a failure of the limiter (see [`Limiter::follow`]),
    /// it changes nothing and returns the error of the failure, also for a configuration that
    /// is not valid.
    pub fn reconfigure(&self, config: LimiterConfig) -> Result<(), ConfigError> {
        if let Some(error) = self.shared.with(|st| st.failed.clone()) {
            return Err(error);
        }
        config.validate()?;
        self.shared.with(|st| match &st.failed {
            // `follow` failed the limiter during the validation.
            Some(error) => Err(error.clone()),
            None => {
                st.reconfigure(config, Instant::now());
                Ok(())
            }
        })?;
        self.shared.notify.notify_one();
        Ok(())
    }

    /// Makes a limiter that follows a watch channel. The `select` function takes the limiter's
    /// configuration out of a larger value. When the value changes, the limiter applies the new
    /// configuration if it is different from the configuration that it applied last, by
    /// `follow` or by `reconfigure`. Returns an error only if the first configuration is not
    /// valid.
    ///
    /// If a later configuration is not valid, the limiter fails: it does not keep the old
    /// configuration. It sends `LimiterEvent::ConfigInvalid`, each waiting and each later
    /// `acquire` returns `AcquireError::ConfigInvalid`, and [`Limiter::failed`] completes.
    /// The failure stays, and the task stops. The owner makes a new limiter, for example
    /// after a restart by its supervisor. The task stops when the channel closes, when the last
    /// clone of the `Limiter` is dropped, or when `close_and_wait` closes the limiter.
    pub fn follow<T: Send + Sync + 'static>(
        config: watch::Receiver<T>,
        select: impl Fn(&T) -> LimiterConfig + Send + 'static,
        events: Emitter<LimiterEvent>,
    ) -> Result<Limiter, ConfigError> {
        let mut config = config;
        let first = select(&config.borrow_and_update());
        let limiter = Limiter::new(first, events)?;
        let shared = limiter.shared.clone();
        let mut closed = limiter.alive.subscribe();
        let cancel = limiter.cancel.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "a resource: Limiter::close_and_wait stops this task"
        )]
        limiter.tasks.spawn(async move {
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
                    // The sender never sends, so this ends only when the last `Limiter` is
                    // dropped.
                    _ = closed.changed() => break,
                }
                let next = select(&config.borrow_and_update());
                // Compare with the configuration that the limiter applied last, by `follow` or
                // by `reconfigure`.
                if shared.with(|st| st.config == next) {
                    continue;
                }
                match next.validate() {
                    Ok(()) => {
                        shared.with(|st| st.reconfigure(next, Instant::now()));
                        shared.notify.notify_one();
                    }
                    Err(error) => {
                        shared.with(|st| st.fail_config(error.clone(), Instant::now()));
                        shared.failure.send_replace(Some(error));
                        break;
                    }
                }
            }
        });
        Ok(limiter)
    }

    /// Waits for a grant. It is cancel-safe: if the caller drops the future before it gets the
    /// permit, the limiter gives back what it took.
    pub async fn acquire(&self, request: Request) -> Result<Permit, AcquireError> {
        let path = request.node.clone();
        let (id, rx) = self.shared.with(|st| st.enqueue(request, Instant::now()))?;
        self.shared.notify.notify_one();
        let mut wait = Wait {
            shared: &self.shared,
            id,
            rx: Some(rx),
        };
        let reply = wait.rx.as_mut().expect("set above").await;
        // The reply is here, so the guard has nothing to give back.
        wait.rx = None;
        match reply {
            Ok(Ok(grant)) => Ok(Permit {
                shared: self.shared.clone(),
                grant: Some(grant),
            }),
            Ok(Err(e)) => Err(e),
            // The state drops a sender only with a reply, so this does not occur.
            Err(_) => Err(AcquireError::NodeRemoved(path)),
        }
    }

    /// Sets or clears the deadline of a child of a `deadline` node.
    /// Makes the node if it is dynamic and does not exist.
    pub fn set_deadline(
        &self,
        node: &NodePath,
        deadline: Option<Instant>,
    ) -> Result<(), AcquireError> {
        self.shared
            .with(|st| st.set_deadline(node, deadline, Instant::now()))?;
        self.shared.notify.notify_one();
        Ok(())
    }

    /// Removes a dynamic node. Its waiting requests get `AcquireError::NodeRemoved`.
    pub fn remove(&self, node: &NodePath) -> Result<(), AcquireError> {
        self.shared.with(|st| st.remove(node))?;
        self.shared.notify.notify_one();
        Ok(())
    }

    /// Stops the driver task and the task of `follow`, and waits until both have stopped.
    /// Each waiting `acquire` and each later `acquire` returns `AcquireError::Closed`.
    ///
    /// It closes the limiter when you call it, not when you first poll the future. Each call
    /// waits until the tasks have stopped: also a second call, or a call from another clone.
    ///
    /// After it, the tasks of the limiter send no event. But a `Permit` sends events in
    /// `finish` and when you drop it, and `reconfigure`, `set_deadline` and `remove` can send
    /// events too. So obey these rules:
    ///
    /// - Finish or drop each permit before you close the limiter.
    /// - Do not call `reconfigure`, `set_deadline` or `remove` after the close.
    pub fn close_and_wait(&self) -> impl Future<Output = ()> + Send + use<> {
        self.shared.with(|st| st.close(Instant::now()));
        self.cancel.cancel();
        self.tasks.close();
        let tasks = self.tasks.clone();
        async move { tasks.wait().await }
    }

    /// Completes with the error when the limiter fails, because [`Limiter::follow`] got a
    /// configuration that is not valid. While the limiter works, it waits. It never completes
    /// for a limiter that does not fail, also after a close.
    pub fn failed(&self) -> impl Future<Output = ConfigError> + Send + use<> {
        let mut failure = self.shared.failure.subscribe();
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

    /// The current state, for a status page.
    pub fn snapshot(&self) -> Snapshot {
        self.shared.with(|st| st.snapshot(Instant::now()))
    }
}

/// Undoes a request whose `acquire` future the caller dropped.
struct Wait<'a> {
    shared: &'a Arc<Shared>,
    id: WaiterId,
    rx: Option<oneshot::Receiver<Reply>>,
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        let Some(mut rx) = self.rx.take() else {
            return;
        };
        let id = self.id;
        // The driver sends a grant with the lock, so this check under the lock sees either the
        // waiting request or its grant.
        self.shared.with(|st| match rx.try_recv() {
            Ok(Ok(grant)) => st.rollback(grant, Instant::now()),
            Ok(Err(_)) => {}
            Err(_) => st.cancel(id, Instant::now()),
        });
        self.shared.notify.notify_one();
    }
}

/// The driver task: grants the ready requests, then sleeps until the next time when something
/// can change, or until a caller wakes it.
async fn drive(shared: Arc<Shared>, mut closed: watch::Receiver<()>, cancel: CancellationToken) {
    loop {
        let next = shared.with(|st| st.run(Instant::now()));
        let sleep = async {
            match next {
                Some(t) => sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = shared.notify.notified() => {}
            _ = sleep => {}
            r = closed.changed() => {
                if r.is_err() {
                    break;
                }
            }
        }
    }
}
