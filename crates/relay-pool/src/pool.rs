//! The pool of Postgres sessions through the relay (section 9.1 of
//! `docs/2026-12-07-relay-design.md`).

use std::future::{Future, poll_fn};
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use deadpool::managed::{self, Metrics, Object, RecycleError, RecycleResult};
use ductkit_observer::Emitter;
use ductkit_relay_proto::{AgentId, Relay};
use tokio::runtime::Handle;
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::unconstrained;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::relay::AGENT_TIME_LIMIT;
use crate::{ConnectError, RelayEvent, RelayExt, RelaySession};

/// The reset of a session that a consumer returns.
///
/// The first statement fails if the consumer left a transaction open: only then, the
/// transaction started before this message. The other statements are the statements of
/// `DISCARD ALL`, with two differences. `DISCARD PLANS` is not there. And in the place of
/// `DEALLOCATE ALL`, the `DO` block removes only the statements that the consumer made
/// with the SQL command `PREPARE`. `tokio-postgres` keeps prepared statements for its
/// type cache for the life of the client, and `DEALLOCATE ALL` removes them. It closes
/// each statement that the consumer made with `Client::prepare` itself.
const RESET: &str = "SELECT 1 / (pg_catalog.transaction_timestamp() = pg_catalog.statement_timestamp())::int; \
     CLOSE ALL; \
     SET SESSION AUTHORIZATION DEFAULT; \
     RESET ALL; \
     DO $$ DECLARE s record; BEGIN \
       FOR s IN SELECT name FROM pg_catalog.pg_prepared_statements WHERE from_sql LOOP \
         EXECUTE 'DEALLOCATE ' || pg_catalog.quote_ident(s.name); \
       END LOOP; \
     END $$; \
     UNLISTEN *; \
     SELECT pg_catalog.pg_advisory_unlock_all(); \
     DISCARD TEMP; \
     DISCARD SEQUENCES";

/// The time limit for the reset of a session that a consumer returns.
const RESET_TIME_LIMIT: Duration = Duration::from_secs(5);

/// The time that a session gets to end its connection after the pool drops it. Then the
/// pool drops the connection. Without this limit, a query that still runs keeps the
/// connection open.
const CLOSE_TIME_LIMIT: Duration = Duration::from_secs(1);

/// The first wait before the pool tries again to open its warm sessions. Each failure
/// makes the wait two times longer, up to [`RETRY_MAX`].
const RETRY_MIN: Duration = Duration::from_millis(250);

/// The wait after a session closes, before the pool opens its warm sessions again. So an
/// agent that closes each new session does not make the pool connect in a fast loop.
const SETTLE: Duration = Duration::from_millis(250);

/// The longest wait before the pool tries again to open its warm sessions.
const RETRY_MAX: Duration = Duration::from_secs(30);

/// The wait before the pool asks the relay again for its list of agents, after the relay
/// dropped the sender of the list.
const AGENTS_RETRY: Duration = Duration::from_millis(100);

/// The wait before `get` tries again to open a session, after a connect that a fault broke.
const CONNECT_RETRY: Duration = Duration::from_millis(100);

/// The config of a [`RelayPool`]: the Postgres config, the emitter of the events, and the
/// settings of the pool. [`PoolConfig::new`] gives the default settings.
#[derive(Clone)]
pub struct PoolConfig {
    /// The Postgres config of the sessions, and each change to it. The pool uses each new
    /// value for its new sessions, and closes the sessions with an old value.
    /// [`PoolConfig::new`] and [`PoolConfig::follow`] set it.
    postgres: PostgresWatch,
    /// The emitter of [`RelayEvent::SessionOpened`], [`RelayEvent::SessionClosed`] and
    /// [`RelayEvent::ConnectFailed`]. The pool sends each event with
    /// `Emitter::send_and_wait`, so it waits until the observer has the event.
    pub events: Emitter<RelayEvent>,
    /// The largest number of sessions that the pool has at one time. The minimum is 1.
    pub max_size: usize,
    /// The number of sessions that the pool keeps open. With 0, the pool opens a session
    /// only when a consumer asks for one. The pool uses `max_size` if `warm` is larger.
    pub warm: usize,
    /// How long [`RelayPool::get`] waits for an agent when no agent is connected. The time
    /// runs only during the wait, not during an attempt to connect. If one call waits more
    /// than one time, the waits have this time together. With a time that is too long to
    /// add to the clock, for example `Duration::MAX`, the wait has no limit.
    pub agent_wait: Duration,
    /// How many times [`RelayPool::get`] tries to open one session, before it returns the
    /// error. The minimum is 1. The pool tries again only after an error that a fault can
    /// cause: an agent or the relay stopped, or the connection broke. It does not try again
    /// after an answer of Postgres or of the agent, for example a wrong password, or after
    /// an attempt in which an agent did not answer in its 10 seconds.
    pub connect_attempts: usize,
}

impl PoolConfig {
    /// Makes a config with the default settings: `max_size` 8, `warm` 0, an
    /// `agent_wait` of 10 seconds, and 3 for `connect_attempts`.
    pub fn new(
        postgres: watch::Receiver<tokio_postgres::Config>,
        events: Emitter<RelayEvent>,
    ) -> Self {
        Self::follow(postgres, |config| config, events)
    }

    /// Makes a config that follows a watch channel, with the default settings of
    /// [`PoolConfig::new`]. `select` takes the Postgres config out of a larger value, for
    /// example the engine's `Config`.
    ///
    /// The pool reads the channel in its own task, so this needs no task to copy the values.
    /// When the value changes, the pool closes the idle sessions whose Postgres config is
    /// different from the new one. A change of another part of the value has no effect.
    ///
    /// `select` gives a reference into the value, so the pool makes no copy to compare a
    /// session with the config. The pool calls `select` while it holds the read lock of the
    /// channel, so `select` must not use the same channel.
    pub fn follow<T: Send + Sync + 'static>(
        config: watch::Receiver<T>,
        select: impl Fn(&T) -> &tokio_postgres::Config + Send + Sync + 'static,
        events: Emitter<RelayEvent>,
    ) -> Self {
        PoolConfig {
            postgres: PostgresWatch(Box::new(Selected {
                config,
                select: Arc::new(select),
            })),
            events,
            max_size: 8,
            warm: 0,
            agent_wait: Duration::from_secs(10),
            connect_attempts: 3,
        }
    }
}

/// The Postgres config of the sessions, read from a watch channel through a selector.
struct PostgresWatch(Box<dyn Source>);

impl Clone for PostgresWatch {
    fn clone(&self) -> Self {
        PostgresWatch(self.0.clone_box())
    }
}

impl PostgresWatch {
    /// The Postgres config now.
    fn current(&self) -> tokio_postgres::Config {
        self.0.current()
    }

    /// Returns true if `config` is the Postgres config now. It makes no copy.
    fn matches(&self, config: &tokio_postgres::Config) -> bool {
        self.0.matches(config)
    }

    /// Marks the value now as seen, for `changed`.
    fn mark_seen(&mut self) {
        self.0.mark_seen();
    }

    /// Waits for a value that is not seen. Fails when the sender is dropped.
    async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        self.0.changed().await
    }
}

/// A watch channel of any type, with its selector.
trait Source: Send + Sync {
    fn current(&self) -> tokio_postgres::Config;
    fn matches(&self, config: &tokio_postgres::Config) -> bool;
    fn mark_seen(&mut self);
    fn changed(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), watch::error::RecvError>> + Send + '_>>;
    fn clone_box(&self) -> Box<dyn Source>;
}

struct Selected<T, F> {
    config: watch::Receiver<T>,
    select: Arc<F>,
}

impl<T, F> Source for Selected<T, F>
where
    T: Send + Sync + 'static,
    F: Fn(&T) -> &tokio_postgres::Config + Send + Sync + 'static,
{
    fn current(&self) -> tokio_postgres::Config {
        (self.select)(&self.config.borrow()).clone()
    }

    fn matches(&self, config: &tokio_postgres::Config) -> bool {
        (self.select)(&self.config.borrow()) == config
    }

    fn mark_seen(&mut self) {
        self.config.borrow_and_update();
    }

    fn changed(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), watch::error::RecvError>> + Send + '_>> {
        Box::pin(self.config.changed())
    }

    fn clone_box(&self) -> Box<dyn Source> {
        Box::new(Selected {
            config: self.config.clone(),
            select: self.select.clone(),
        })
    }
}

/// An error from [`RelayPool::get`].
#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    /// The pool could not open a session.
    #[error(transparent)]
    Connect(#[from] ConnectError),
    /// The pool is closed.
    #[error("the pool is closed")]
    Closed,
}

/// The numbers of a [`RelayPool`] at one moment. They can be a little old.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolStatus {
    /// The largest number of sessions.
    pub max_size: usize,
    /// The number of open sessions: the idle sessions and the sessions in use.
    pub size: usize,
    /// The number of idle sessions. While a call to `get` opens a session, this number is
    /// one lower for that call.
    pub idle: usize,
    /// The number of calls to `get` that have no session yet, more than the idle sessions
    /// can serve. A call that opens a session counts, also the call of the pool for a warm
    /// session.
    pub waiting: usize,
}

/// A pool of Postgres sessions through the relay. `RelayExt::make_pool` makes it.
///
/// [`RelayPool::get`] gives a session. The session goes back to the pool when the consumer
/// drops it. The pool does not give an idle session that is closed or that has an old
/// Postgres config, so the consumer gets a session that works, or a clear error.
///
/// A clone is a second handle to the same pool. The pool closes when the last handle
/// drops, or when a handle calls [`RelayPool::close`] or [`RelayPool::close_and_wait`].
#[derive(Clone)]
pub struct RelayPool {
    pool: managed::Pool<Manager>,
    shared: Arc<Shared>,
}

/// The state that the handles of one pool share.
struct Shared {
    runtime: Handle,
    /// Stops the task of the pool.
    stop: CancellationToken,
    /// Each task of the pool: the task that keeps the warm sessions, each task that gives a
    /// session back, and each session task. `close_and_wait` waits for them.
    tasks: TaskTracker,
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl RelayPool {
    pub(crate) fn new(relay: Arc<dyn Relay>, config: PoolConfig) -> Self {
        let PoolConfig {
            postgres: config,
            events,
            max_size,
            warm,
            agent_wait,
            connect_attempts,
        } = config;
        let max_size = max_size.max(1);
        let warm = warm.min(max_size);
        let closed = Arc::new(Notify::new());
        let runtime = Handle::current();
        let tasks = TaskTracker::new();
        let manager = Manager {
            relay,
            events,
            tasks: tasks.clone(),
            config: config.clone(),
            agent_wait,
            connect_attempts: connect_attempts.max(1),
            closed: closed.clone(),
        };
        let inner = managed::Pool::builder(manager)
            .max_size(max_size)
            .build()
            .expect("a pool with no time limits needs no runtime");
        let stop = CancellationToken::new();
        #[expect(
            clippy::disallowed_methods,
            reason = "a resource: RelayPool::close_and_wait stops the tasks of the pool"
        )]
        tasks.spawn_on(
            maintain(inner.clone(), config, warm, closed, stop.clone()),
            &runtime,
        );
        RelayPool {
            pool: inner,
            shared: Arc::new(Shared {
                runtime,
                stop,
                tasks,
            }),
        }
    }

    /// Gives a session.
    ///
    /// The pool gives an idle session, if it has one. If not, it opens a session with
    /// `RelayExt::connect`. If the pool has `max_size` sessions, the call waits until a
    /// consumer returns a session. If no agent is connected, the call waits for an agent
    /// for the time of [`PoolConfig::agent_wait`]. If a fault breaks the connect, the call
    /// tries again, up to [`PoolConfig::connect_attempts`] times.
    pub async fn get(&self) -> Result<PooledSession, PoolError> {
        let get = async {
            tokio::select! {
                // A `close` also stops a call that waits for an agent or that connects.
                biased;
                _ = self.shared.stop.cancelled() => Err(managed::PoolError::Closed),
                result = self.pool.get() => result,
            }
        };
        match get.await {
            Ok(object) => Ok(PooledSession {
                object: Some(object),
                runtime: self.shared.runtime.clone(),
                tasks: self.shared.tasks.clone(),
                _consumer: self.shared.tasks.token(),
            }),
            Err(managed::PoolError::Backend(error)) => Err(PoolError::Connect(error)),
            // The pool has no time limits and no hooks, so the only other error is a
            // closed pool.
            Err(_) => Err(PoolError::Closed),
        }
    }

    /// Returns the numbers of the pool.
    pub fn status(&self) -> PoolStatus {
        let status = self.pool.status();
        PoolStatus {
            max_size: status.max_size,
            size: status.size,
            idle: status.available,
            waiting: status.waiting,
        }
    }

    /// Closes the pool.
    ///
    /// The idle sessions close. Each call to `get` fails with [`PoolError::Closed`], also a
    /// call that is in progress. A session in use works until its consumer drops it.
    pub fn close(&self) {
        self.shared.stop.cancel();
        close(&self.pool);
    }

    /// Does what [`RelayPool::close`] does. Then waits until each task of the pool has
    /// stopped: the task that keeps the warm sessions, each task that gives a session back,
    /// and each session task. When it returns, the pool has sent
    /// [`RelayEvent::SessionClosed`] for each session that it opened.
    ///
    /// It closes the pool when you call it, not when you first poll the future. A session in
    /// use works until its consumer drops it, so the future also waits for each consumer.
    /// Then each session closes in 1 second or less.
    ///
    /// A call to `get` in a task of the caller is not a task of the pool, and it can open a
    /// session after the close. So stop each call to `get` before you call this function.
    pub fn close_and_wait(&self) -> impl Future<Output = ()> + Send + use<> {
        self.close();
        let tasks = self.shared.tasks.clone();
        tasks.close();
        async move { tasks.wait().await }
    }
}

/// A session from a [`RelayPool`]. Use it as a `tokio_postgres::Client`.
///
/// When the consumer drops it, the pool resets the session, then keeps the session for
/// the next consumer. The reset removes the session state, as `DISCARD ALL` does, but it
/// keeps the prepared statements. The pool closes the session instead if the reset fails
/// (also for a transaction that is still open) or does not finish in 5 seconds, if the
/// session is closed, or if the Postgres config changed.
pub struct PooledSession {
    /// Always `Some` until the drop.
    object: Option<Object<Manager>>,
    runtime: Handle,
    /// The tasks of the pool. The task that gives the session back is one of them.
    tasks: TaskTracker,
    /// Counts as a task of the pool while the consumer holds the session. So
    /// `close_and_wait` waits for the consumer, also after the connection ended. It drops
    /// after `Drop::drop` spawned the task that gives the session back.
    _consumer: TaskTrackerToken,
}

impl PooledSession {
    /// Returns the agent that serves the session. A cancel goes to this agent.
    pub fn agent(&self) -> &AgentId {
        &self.session().agent
    }

    fn session(&self) -> &Session {
        self.object.as_ref().expect("the session is not dropped")
    }
}

impl Deref for PooledSession {
    type Target = tokio_postgres::Client;

    fn deref(&self) -> &tokio_postgres::Client {
        &self.session().client
    }
}

impl DerefMut for PooledSession {
    fn deref_mut(&mut self) -> &mut tokio_postgres::Client {
        let object = self.object.as_mut().expect("the session is not dropped");
        &mut object.client
    }
}

impl Drop for PooledSession {
    fn drop(&mut self) {
        if let Some(object) = self.object.take() {
            #[expect(
                clippy::disallowed_methods,
                reason = "a resource: RelayPool::close_and_wait stops the tasks of the pool"
            )]
            self.tasks.spawn_on(give_back(object), &self.runtime);
        }
    }
}

/// Resets a session that a consumer returned, and gives it back to its pool. Closes the
/// session if the pool cannot use it again.
async fn give_back(object: Object<Manager>) {
    let usable = |object: &Object<Manager>| {
        Object::pool(object).is_some_and(|pool| !pool.is_closed() && pool.manager().usable(object))
    };
    if usable(&object) {
        let reset = timeout(RESET_TIME_LIMIT, object.client.batch_execute(RESET)).await;
        match reset {
            // The config can change during the reset.
            Ok(Ok(())) if usable(&object) => return drop(object),
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::debug!(agent = %object.agent, %error, "the reset failed"),
            Err(_) => tracing::debug!(agent = %object.agent, "the reset did not finish in time"),
        }
    }
    // The drop of the session closes it. The pool has one session less, so wake the task
    // of the pool: the close of the stream can be earlier than this moment.
    let pool = Object::pool(&object);
    drop(Object::take(object));
    if let Some(pool) = pool {
        pool.manager().closed.notify_one();
    }
}

/// One session in the pool.
struct Session {
    client: tokio_postgres::Client,
    agent: AgentId,
    /// The Postgres config of the session.
    config: Arc<tokio_postgres::Config>,
    /// Tells the task of the connection that the pool dropped the session.
    dropped: CancellationToken,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.dropped.cancel();
    }
}

/// Opens the sessions of the pool and checks them.
struct Manager {
    relay: Arc<dyn Relay>,
    events: Emitter<RelayEvent>,
    /// The tasks of the pool. Each session task is one of them.
    tasks: TaskTracker,
    config: PostgresWatch,
    agent_wait: Duration,
    connect_attempts: usize,
    /// The task of the pool waits on this. Each session that closes wakes it, and each
    /// session that leaves the pool.
    closed: Arc<Notify>,
}

impl Manager {
    /// Returns true if the pool can give this session to a consumer.
    fn usable(&self, session: &Session) -> bool {
        !session.client.is_closed() && self.config.matches(&session.config)
    }

    /// Opens a session, and returns it with its Postgres config. If no agent is connected,
    /// waits for an agent for `agent_wait`. If a fault breaks the connect, tries again, up
    /// to `connect_attempts` times.
    async fn connect(&self) -> Result<(RelaySession, Arc<tokio_postgres::Config>), ConnectError> {
        let mut wait_left = self.agent_wait;
        let mut failures = 0;
        loop {
            // The config can change during the wait for an agent.
            let config = Arc::new(self.config.current());
            let started = Instant::now();
            match self.relay.connect(&config).await {
                Ok(session) => return Ok((session, config)),
                Err(ConnectError::NoAgents) => {}
                Err(error) => {
                    failures += 1;
                    // An agent that used its time limit did not answer. A new attempt
                    // can use that time again, so the time limit ends the attempts.
                    let slow = started.elapsed() >= AGENT_TIME_LIMIT;
                    if failures >= self.connect_attempts || slow || !from_a_fault(&error) {
                        return Err(error);
                    }
                    sleep(CONNECT_RETRY).await;
                    continue;
                }
            }
            // The time of `agent_wait` runs only during a wait for an agent. A call can
            // wait more than one time: the waits have that time together.
            let wait_start = Instant::now();
            match wait_start.checked_add(wait_left) {
                Some(deadline) => {
                    if timeout_at(deadline, self.agent_connected()).await.is_err() {
                        return Err(ConnectError::NoAgents);
                    }
                    wait_left = wait_left.saturating_sub(wait_start.elapsed());
                }
                // The time is too long to add to the clock: the wait has no limit.
                None => self.agent_connected().await,
            }
        }
    }

    /// Waits until the relay has an agent.
    async fn agent_connected(&self) {
        loop {
            let mut agents = self.relay.agents().await;
            let found = agents.wait_for(|agents| !agents.is_empty()).await.is_ok();
            if found {
                return;
            }
            // The relay dropped the sender, for example because the host made a new relay
            // client. Get the new receiver.
            sleep(AGENTS_RETRY).await;
        }
    }
}

/// Returns true if a fault can cause this error of a connect: an agent or the relay
/// stopped, or the connection broke. Then a new attempt can work. An answer of Postgres or
/// of the agent has an SQLSTATE, for example a wrong password, and a new attempt gets the
/// same answer.
fn from_a_fault(error: &ConnectError) -> bool {
    match error {
        ConnectError::NoAgents => false,
        ConnectError::Channel(_) | ConnectError::Relay(_) => true,
        ConnectError::Postgres(error) => error.code().is_none(),
    }
}

impl managed::Manager for Manager {
    type Type = Session;
    type Error = ConnectError;

    async fn create(&self) -> Result<Session, ConnectError> {
        let (session, config) = match self.connect().await {
            Ok(session) => session,
            Err(error) => {
                let event = RelayEvent::ConnectFailed {
                    error: error.to_string(),
                };
                self.events.send_and_wait(event).await;
                return Err(error);
            }
        };
        let start = Instant::now();
        let RelaySession {
            client,
            mut connection,
            agent,
            stats,
        } = session;
        let session = Session {
            client,
            agent: agent.clone(),
            config,
            dropped: CancellationToken::new(),
        };

        // This task sends the two events of the session. So the closed event follows the
        // opened event also when the caller stops `get` during the opened event.
        let events = self.events.clone();
        let closed = self.closed.clone();
        let dropped = session.dropped.clone();
        let (opened, opened_done) = oneshot::channel();
        let task = async move {
            events
                .send_and_wait(RelayEvent::SessionOpened {
                    agent: agent.clone(),
                })
                .await;
            let _ = opened.send(());
            let result = tokio::select! {
                result = &mut connection => result,
                // The pool dropped the session, and with it the client. The connection
                // ends at once, unless a query still runs.
                _ = dropped.cancelled() => timeout(CLOSE_TIME_LIMIT, &mut connection)
                    .await
                    .unwrap_or(Ok(())),
            };
            if let Err(error) = result {
                tracing::debug!(%agent, %error, "the relay session failed");
            }
            // The stream closes here, before the closed event.
            drop(connection);
            let event = RelayEvent::SessionClosed {
                agent,
                bytes_sent: stats.bytes_sent(),
                bytes_received: stats.bytes_received(),
                duration: start.elapsed(),
            };
            events.send_and_wait(event).await;
            closed.notify_one();
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "a resource: RelayPool::close_and_wait stops the tasks of the pool"
        )]
        self.tasks.spawn(task);
        // The opened event comes before `get` returns the session.
        let _ = opened_done.await;
        Ok(session)
    }

    async fn recycle(&self, session: &mut Session, _: &Metrics) -> RecycleResult<ConnectError> {
        if self.usable(session) {
            Ok(())
        } else {
            Err(RecycleError::message(
                "the session is closed or has an old config",
            ))
        }
    }
}

/// The task of the pool. It closes the idle sessions that the pool cannot use, and keeps
/// `warm` sessions open. It runs until `stop` is cancelled.
async fn maintain(
    pool: managed::Pool<Manager>,
    mut config: PostgresWatch,
    warm: usize,
    closed: Arc<Notify>,
    stop: CancellationToken,
) {
    let mut retry = RETRY_MIN;
    let mut config_open = true;
    let mut settle = false;
    loop {
        if settle {
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = sleep(SETTLE) => {}
            }
        }
        config.mark_seen();
        // The drop of the removed sessions closes them.
        drop(pool.retain(|session, _| pool.manager().usable(session)));

        let filled = tokio::select! {
            _ = stop.cancelled() => break,
            filled = fill(&pool, warm) => filled,
        };
        let wait = if filled {
            retry = RETRY_MIN;
            None
        } else {
            let wait = retry;
            retry = (retry * 2).min(RETRY_MAX);
            Some(wait)
        };
        settle = tokio::select! {
            _ = stop.cancelled() => break,
            changed = config.changed(), if config_open => {
                config_open = changed.is_ok();
                false
            }
            _ = closed.notified() => true,
            _ = sleep(wait.unwrap_or_default()), if wait.is_some() => false,
        };
    }
    close(&pool);
}

/// Closes the pool and its idle sessions.
fn close(pool: &managed::Pool<Manager>) {
    pool.close();
    // `deadpool` can keep a session that came back at the same moment. Remove it.
    drop(pool.retain(|_, _| false));
}

/// Opens sessions until the pool has `warm` sessions. Returns false if a connect failed,
/// or if the pool has no free place for a new session.
async fn fill(pool: &managed::Pool<Manager>, warm: usize) -> bool {
    // A `get` gives an idle session before it opens a new session. So the task holds each
    // idle session that it gets, until a `get` starts to open a session.
    let mut held = Vec::new();
    if pool.status().size < warm {
        // With no agent, wait here. A `get` waits for an agent too, but it has a place of
        // the pool during that time, and it sends an event when the wait ends.
        pool.manager().agent_connected().await;
    }
    while pool.status().size < warm {
        let get = pool.get();
        tokio::pin!(get);
        // Poll the `get` one time. Without `unconstrained`, tokio can make this poll wait
        // when the task did many steps, also when an idle session is there.
        let first = unconstrained(poll_fn(|cx| Poll::Ready(get.as_mut().poll(cx)))).await;
        let result = match first {
            Poll::Ready(result) => result,
            Poll::Pending => {
                // This `get` found no idle session, and it waits for its connect. Give
                // the idle sessions back, so that the consumers can get them.
                held.clear();
                match get.await {
                    // The `get` did not open a session: it waited for a place, and it got
                    // an idle session. Consumers that connect have each other place. Stop
                    // here, or this loop gets the same idle session again with no wait.
                    Ok(object) if Object::metrics(&object).recycle_count > 0 => return false,
                    result => result,
                }
            }
        };
        match result {
            Ok(object) => held.push(object),
            Err(_) => return false,
        }
    }
    true
}
