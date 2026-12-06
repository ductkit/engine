//! The Rust handle a test holds (spec 12.1): it starts the server, moves the clock and runs
//! flows. The server shuts down when the handle is dropped.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::ops::{Deref, DerefMut, Range};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::{
    AccountId, Flow, FlowRun, ObjectKey, Rates, RngStreams, SimTime, World, WorldConfig, new_id,
};
use futures_core::Stream;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::oneshot;

use crate::clock::Clock;
use crate::events::EventInfo;
use crate::truth::{self, SubscribeFilter, Subscribers, SubscriptionItem, TruthEntry, TruthState};
use crate::{Config, MockError};

/// The platform's account ID until the `accounts` section arrives (spec 12.3 default).
const PLATFORM_ACCOUNT: &str = "acct_1PlatformMock000";

/// What the handle and the server share.
pub(crate) struct Shared {
    sim: Mutex<Sim>,
    pub(crate) keys: Vec<String>,
    /// The version served without a `Stripe-Version` header.
    pub(crate) api_version: ApiVersion,
    request_ids: RequestIds,
    /// Payload validation failures (feature `validate-payloads`).
    pub(crate) failures: Mutex<Vec<String>>,
}

/// The world, its clock and the truth subscribers, behind one lock.
pub(crate) struct Sim {
    pub(crate) world: World,
    clock: Clock,
    pub(crate) subscribers: Subscribers,
}

/// The locked world. Whatever was written while it was held is published to the truth
/// subscribers when it is released, so no writer can forget to.
pub(crate) struct SimGuard<'a> {
    sim: MutexGuard<'a, Sim>,
    /// The truth length up to which the subscribers have been sent the changes.
    published: u64,
}

impl SimGuard<'_> {
    /// Sends the subscribers the changes written since the last publish.
    fn publish(&mut self) {
        let Sim {
            world, subscribers, ..
        } = &mut *self.sim;
        subscribers.publish(world, self.published);
        self.published = world.truth_len();
    }
}

impl Deref for SimGuard<'_> {
    type Target = Sim;
    fn deref(&self) -> &Sim {
        &self.sim
    }
}

impl DerefMut for SimGuard<'_> {
    fn deref_mut(&mut self) -> &mut Sim {
        &mut self.sim
    }
}

impl Drop for SimGuard<'_> {
    fn drop(&mut self) {
        // A panic while the lock was held poisons the world; publish nothing from it.
        if !std::thread::panicking() {
            self.publish();
        }
    }
}

impl Shared {
    /// The world of a valid `config`, at its start.
    pub(crate) fn new(config: &Config) -> Shared {
        let platform = AccountId::parse(PLATFORM_ACCOUNT).expect("a valid account ID");
        let world = World::new(WorldConfig {
            seed: config.seed,
            start: config.clock.start,
            silent_changes: config.silent_changes,
            platform_account: platform,
            nested_list_page_size: config.payloads.nested_list_page_size,
            rates: config.rates.clone(),
            history: Some(config.history.clone()),
        });
        let clock = Clock::new(&config.clock, world.now());
        Shared {
            sim: Mutex::new(Sim {
                world,
                clock,
                subscribers: Subscribers::default(),
            }),
            keys: config.api.keys.clone(),
            api_version: config.api_version,
            request_ids: RequestIds {
                streams: RngStreams::new(config.seed),
                next: AtomicU64::new(0),
            },
            failures: Mutex::new(Vec::new()),
        }
    }

    /// The world, with the clock caught up (wall mode) and the catch-up's changes
    /// published. A panic while the lock was held may have left the world half-written, so
    /// a poisoned lock is fatal.
    pub(crate) fn lock(&self) -> SimGuard<'_> {
        let sim = self.sim.lock().unwrap_or_else(|_| {
            panic!("the mock's world is poisoned: a panic while it was locked may have left it half-written")
        });
        let published = sim.world.truth_len();
        let mut guard = SimGuard { sim, published };
        let Sim { world, clock, .. } = &mut *guard.sim;
        clock.catch_up(world);
        guard.publish();
        guard
    }

    /// The next `Request-Id`.
    pub(crate) fn request_id(&self) -> String {
        self.request_ids.next()
    }
}

/// `Request-Id` values: `req_` and 14 alphanumerics, drawn from a stream seeded by the
/// config seed and a counter. Not a world stream, so requests never change world content.
struct RequestIds {
    streams: RngStreams,
    next: AtomicU64,
}

impl RequestIds {
    fn next(&self) -> String {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let mut rng = self.streams.stream(&format!("mock/request-id/{n}"));
        new_id(&mut rng, "req_", 14)
    }
}

/// A running mock. Dropping it shuts the server down.
pub struct MockStripe {
    shared: Arc<Shared>,
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
}

impl MockStripe {
    /// Validates `config`, builds the world and starts the server on `127.0.0.1:0`. Must be
    /// called inside a tokio runtime.
    pub async fn start(config: Config) -> Result<MockStripe, MockError> {
        config.validate()?;
        let shared = Arc::new(Shared::new(&config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (tx, rx) = oneshot::channel::<()>();
        let app = crate::api::router(shared.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
        });
        Ok(MockStripe {
            shared,
            addr,
            shutdown: Some(tx),
        })
    }

    /// The base URL of the Stripe API, `http://127.0.0.1:<port>`.
    pub fn api_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The simulated time.
    pub fn now(&self) -> SimTime {
        self.shared.lock().world.now()
    }

    /// Moves the clock ahead by `d`, running everything due on the way.
    pub async fn step(&self, d: Duration) -> Result<(), MockError> {
        let mut sim = self.shared.lock();
        let t = sim.world.now().plus(d);
        advance(&mut sim, t)
    }

    /// Moves the clock to `t`, running everything due on the way. Earlier than now is an
    /// error; now is a no-op.
    pub async fn advance_to(&self, t: SimTime) -> Result<(), MockError> {
        advance(&mut self.shared.lock(), t)
    }

    /// The platform's account ID.
    pub fn platform(&self) -> AccountId {
        self.shared.lock().world.platform().clone()
    }

    /// Runs `flow` in `scope` now.
    pub fn run(&self, scope: &AccountId, flow: Flow) -> Result<FlowRun, MockError> {
        Ok(self.shared.lock().world.run(scope, flow)?)
    }

    /// Replaces the generator's rates from now on.
    pub fn update_rates(&self, rates: Rates) {
        self.shared.lock().world.set_rates(rates);
    }

    /// The truth log's entries with `seq` in `range.start + 1..=range.end` (the convention
    /// of `World::entries`: `0..n` is the first `n` entries), rendered at `v`. A range
    /// reaching past the log is cut to it. Entries of types `v` does not have are left out.
    pub fn truth_log(&self, v: ApiVersion, range: Range<u64>) -> Vec<TruthEntry> {
        truth::truth_log(&self.shared.lock().world, v, range)
    }

    /// The latest state of every object that ever existed, in every scope, rendered at `v`;
    /// types `v` does not have are left out. What a verifier compares against.
    pub fn state(&self, v: ApiVersion) -> BTreeMap<ObjectKey, TruthState> {
        truth::state(&self.shared.lock().world, v)
    }

    /// The latest state of one object at `v`; `None` if it never existed or `v` does not
    /// have its type.
    pub fn object(&self, v: ApiVersion, key: &ObjectKey) -> Option<TruthState> {
        truth::object(&self.shared.lock().world, v, key)
    }

    /// The latest state of every object matching `filter`, in key order (deleted ones as
    /// `Deleted`), then `Synced`, then every matching change in `seq` order, rendered at `v`.
    /// Up to 1,024 changes wait for the consumer; past that the stream ends with `Lagged`.
    pub fn subscribe(
        &self,
        v: ApiVersion,
        filter: SubscribeFilter,
    ) -> impl Stream<Item = SubscriptionItem> + use<> {
        truth::subscribe(&self.shared, v, filter)
    }

    /// Every event of the timeline, in timeline order, whatever its type or visibility: what
    /// a test compares the events a consumer saw with.
    pub fn event_timeline(&self) -> Vec<EventInfo> {
        crate::events::timeline(&self.shared.lock().world)
    }

    /// The payload validation failures so far: always empty without the
    /// `validate-payloads` feature.
    pub fn validation_failures(&self) -> Vec<String> {
        self.shared
            .failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

fn advance(sim: &mut Sim, t: SimTime) -> Result<(), MockError> {
    let Sim { world, clock, .. } = sim;
    Ok(clock.advance_to(world, t)?)
}

impl Drop for MockStripe {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}
