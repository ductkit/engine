//! The Rust handle a test holds (spec 12.1): it starts the server, moves the clock, runs
//! flows and manages webhook destinations. The server shuts down when the handle is
//! dropped.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::ops::{Deref, DerefMut, Range};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::{
    AccountId, Flow, FlowRun, ObjectKey, Rates, RngStreams, SimTime, StepRecord, World,
    WorldConfig, new_id,
};
use futures_core::Stream;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::oneshot;

use crate::clock::Clock;
use crate::config::DestinationConfig;
use crate::delivery::{self, Delivery, DeliveryRecord};
use crate::events::EventInfo;
use crate::faults::event_visibility::EventIndex;
use crate::faults::transport::{self, Conn};
use crate::faults::{DestinationStatus, FaultRecord, Faults, FaultsConfig};
use crate::settle::{self, SettleReport, SettleState};
use crate::truth::{self, SubscribeFilter, Subscribers, SubscriptionItem, TruthEntry, TruthState};
use crate::{ClockMode, Config, MockError};

/// One account of the mock, as `MockStripe::accounts` lists it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AccountInfo {
    pub id: AccountId,
    /// The platform is always connected; a disconnected account stays listed.
    pub connected: bool,
    pub is_platform: bool,
}

/// What the handle and the server share.
pub(crate) struct Shared {
    sim: Mutex<Sim>,
    pub(crate) keys: Vec<String>,
    /// The version served without a `Stripe-Version` header.
    pub(crate) api_version: ApiVersion,
    /// The platform's account ID, fixed by the config: the scope of a request without a
    /// scope header.
    pub(crate) platform: AccountId,
    request_ids: RequestIds,
    /// The fault settings, the transport faults' state and the fault log, behind their own
    /// locks: taken on their own (the transport faults decide without the world), or briefly
    /// while the world lock is held (the world, then these), never the reverse.
    pub(crate) faults: Faults,
    /// Payload validation failures (feature `validate-payloads`).
    pub(crate) failures: Mutex<Vec<String>>,
    /// Sends webhook attempts.
    pub(crate) client: reqwest::Client,
    /// Held by the one `step`, `advance_to`, `settle`, `resume` or wall-driver advance
    /// running: they release the world lock while sending, and must not interleave.
    pub(crate) stepping: tokio::sync::Mutex<()>,
    /// Wakes the wall-mode delivery driver after a handle call changed what is due.
    pub(crate) wake: tokio::sync::Notify,
    /// The panic message of the wall-mode delivery driver, once it died: `step` and
    /// `advance_to` report it from then on.
    pub(crate) driver_failure: Mutex<Option<String>>,
}

/// The world, its clock, the truth subscribers, webhook delivery, the events' stored
/// visibility and order, and the settle state, behind one lock.
pub(crate) struct Sim {
    pub(crate) world: World,
    pub(crate) clock: Clock,
    pub(crate) subscribers: Subscribers,
    pub(crate) delivery: Delivery,
    pub(crate) events: EventIndex,
    /// Where the mock stands with respect to `settle` (`settle.rs`).
    pub(crate) settle: SettleState,
    /// What the last `settle` did.
    pub(crate) last_settle: Option<SettleReport>,
}

/// The locked world. Whatever was written while it was held is published to the truth
/// subscribers when it is released, and the events created while it was held are matched to
/// the webhook destinations (`Delivery::scan`) and stored (`EventIndex::scan`), their faults
/// logged, so no writer can forget to and the records are there when the call returns.
pub(crate) struct SimGuard<'a> {
    sim: MutexGuard<'a, Sim>,
    /// The truth length up to which the subscribers have been sent the changes.
    published: u64,
    /// The fault settings the events are stored under, and the log they go to.
    faults: &'a Faults,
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
        // A panic while the lock was held poisons the world; publish and store nothing from
        // it, and do nothing that could panic a second time while unwinding.
        if !std::thread::panicking() {
            self.publish();
            let Sim {
                world,
                delivery,
                events,
                ..
            } = &mut *self.sim;
            delivery.scan(world, self.faults);
            events.scan(world, self.faults);
        }
    }
}

impl Shared {
    /// The world of a valid `config`, at its start, with the config's destinations.
    pub(crate) fn new(config: &Config) -> Shared {
        let world = World::new(WorldConfig {
            seed: config.seed,
            start: config.clock.start,
            silent_changes: config.silent_changes,
            accounts: config.accounts.clone(),
            nested_list_page_size: config.payloads.nested_list_page_size,
            rates: config.rates.clone(),
            history: Some(config.history.clone()),
        });
        let clock = Clock::new(&config.clock, world.now());
        let faults = Faults::new(
            config.seed,
            config.faults(),
            config.webhooks.signature_tolerance,
        );
        let delivery = Delivery::new(config, &world, &faults)
            .expect("a valid config's destinations are valid");
        Shared {
            sim: Mutex::new(Sim {
                world,
                clock,
                subscribers: Subscribers::default(),
                delivery,
                events: EventIndex::new(config.seed),
                settle: SettleState::Running,
                last_settle: None,
            }),
            keys: config.api.keys.clone(),
            api_version: config.api_version,
            platform: config.accounts.platform_account.clone(),
            request_ids: RequestIds {
                streams: RngStreams::new(config.seed),
                next: AtomicU64::new(0),
            },
            faults,
            failures: Mutex::new(Vec::new()),
            // A redirect is an answer like any other: a non-2xx one fails the attempt.
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(config.webhooks.connect_timeout)
                .build()
                .expect("an HTTP client builds"),
            stepping: tokio::sync::Mutex::new(()),
            wake: tokio::sync::Notify::new(),
            driver_failure: Mutex::new(None),
        }
    }

    /// Poisons the world lock, as a panic while it was held would.
    #[cfg(test)]
    pub(crate) fn poison(&self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _sim = self.sim.lock().unwrap();
            std::panic::resume_unwind(Box::new("poisoning the world on purpose"));
        }));
        assert!(self.sim.is_poisoned());
    }

    /// The wall-mode driver's panic message, if it died.
    pub(crate) fn driver_failure(&self) -> Option<String> {
        self.driver_failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// `MockError::Driver` once the wall-mode driver has died.
    pub(crate) fn check_driver(&self) -> Result<(), MockError> {
        match self.driver_failure() {
            Some(message) => Err(MockError::Driver(message)),
            None => Ok(()),
        }
    }

    /// The world, with the clock caught up (wall mode), the catch-up's changes published,
    /// every event matched to the webhook destinations, and every event's visibility and
    /// order stored under the event settings in force (`EventIndex::scan`). A panic while
    /// the lock was held may have left the world half-written, so a poisoned lock is fatal.
    pub(crate) fn lock(&self) -> SimGuard<'_> {
        let sim = self.sim.lock().unwrap_or_else(|_| {
            panic!("the mock's world is poisoned: a panic while it was locked may have left it half-written")
        });
        let published = sim.world.truth_len();
        let mut guard = SimGuard {
            sim,
            published,
            faults: &self.faults,
        };
        let Sim {
            world,
            clock,
            delivery,
            events,
            ..
        } = &mut *guard.sim;
        clock.catch_up(world);
        delivery.scan(world, &self.faults);
        events.scan(world, &self.faults);
        guard.publish();
        guard
    }

    /// The world lock alone: no catch-up, no delivery scan, no publish, so nothing that can
    /// panic; `None` where the lock is poisoned. For a drop guard that may run while a panic
    /// unwinds, and must do no more than put its own state back.
    pub(crate) fn raw_if_sound(&self) -> Option<MutexGuard<'_, Sim>> {
        self.sim.lock().ok()
    }

    /// The simulated time now, without moving the world: in wall mode, the time real time
    /// has reached, which the next `lock` would catch the world up to. Waits only for the
    /// world lock's holder (such as a `step` moving the world), never for an attempt being
    /// sent, and does no world work itself. A poisoned world still tells the time.
    pub(crate) fn sim_now(&self) -> SimTime {
        let sim = self.sim.lock().unwrap_or_else(|e| e.into_inner());
        sim.clock.now(&sim.world)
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
    /// Stops the wall-mode delivery driver; `None` in virtual mode.
    stop_driver: Option<oneshot::Sender<()>>,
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
        // Each connection carries a `Conn`, through which a transport fault drops it.
        let listener = transport::Listener(listener);
        let app = crate::api::router(shared.clone()).into_make_service_with_connect_info::<Conn>();
        #[expect(
            clippy::disallowed_methods,
            reason = "not in the supervision tree yet: a test fixture"
        )]
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
        });
        let stop_driver = match config.clock.mode {
            ClockMode::Virtual => None,
            ClockMode::Wall => {
                let (stop, stopped) = oneshot::channel();
                delivery::spawn_wall_driver(shared.clone(), config.clock.speed, stopped);
                Some(stop)
            }
        };
        Ok(MockStripe {
            shared,
            addr,
            shutdown: Some(tx),
            stop_driver,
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

    /// Moves the clock ahead by `d`, running everything due on the way: world tasks, and
    /// webhook attempts, each at its due time. Returns once every attempt due by then has
    /// been sent and its outcome logged. After `settle` it ends the settled state and leaves
    /// activity off: nothing is generated and scheduled tasks stay frozen until `resume`.
    pub async fn step(&self, d: Duration) -> Result<(), MockError> {
        delivery::advance(&self.shared, |now| now.plus(d), true).await
    }

    /// Moves the clock to `t`, running everything due on the way, as `step` does (a settled
    /// state ends the same way). Earlier than now is an error; now sends the attempts due
    /// now.
    pub async fn advance_to(&self, t: SimTime) -> Result<(), MockError> {
        delivery::advance(&self.shared, |_| t, true).await
    }

    /// The platform's account ID.
    pub fn platform(&self) -> AccountId {
        self.shared.lock().world.platform().clone()
    }

    /// Connects a new account now: its account object is written in the platform's scope,
    /// `account.application.authorized` is emitted in its own, and its generator runs at the
    /// config's rates from now. Its ID is new, never a disconnected account's. Refused with
    /// `MockError::Settled` while settling or settled.
    pub fn connect_account(&self) -> Result<AccountId, MockError> {
        let mut sim = self.shared.lock();
        sim.settle.refuse_activity()?;
        let id = sim.world.connect_account();
        drop(sim);
        self.shared.wake.notify_one();
        Ok(id)
    }

    /// Brings the mock to a quiet, fully visible state (spec 11.2; `settle.rs` has the
    /// algorithm): activity off, then simulated time moves forward until every pending
    /// fill-in has run, every event is listed, every read equals the truth even when stale,
    /// and every webhook delivery has been delivered or given up (logged
    /// `AttemptOutcome::AbandonedAtSettle`; `last_settle` counts them). Returns `Ok` when
    /// settled, deliveries given up included; settled already, it does nothing. Waits for a
    /// running `step`, `advance_to` or `settle`. `MockError::Driver` once the wall-mode
    /// driver has died.
    pub async fn settle(&self) -> Result<(), MockError> {
        settle::settle(&self.shared).await
    }

    /// Turns activity back on after `settle`, whether still settled or stepped since: the
    /// generator draws from now and the scheduled tasks that fell due run at once, in due
    /// order. `MockError::NotSettled` when activity is on: a mock never settled, or resumed
    /// already; `MockError::Driver` once the wall-mode driver has died.
    pub async fn resume(&self) -> Result<(), MockError> {
        settle::resume(&self.shared).await
    }

    /// Whether the mock is settled: `settle` returned, and no `step`, `advance_to` or
    /// `resume` came since.
    pub fn is_settled(&self) -> bool {
        self.shared.lock().settle == SettleState::Settled
    }

    /// What the last `settle` that ran did; `None` before the first.
    pub fn last_settle(&self) -> Option<SettleReport> {
        self.shared.lock().last_settle.clone()
    }

    /// Disconnects the connected account `id` now: `account.application.deauthorized` is
    /// emitted in its scope, its generator and queued tasks are dropped, and its scope
    /// answers `account_invalid` from now on. Its objects stay in the truth, and its events
    /// already emitted are still delivered. The platform, an unknown account and one already
    /// disconnected are refused before anything is written; so is every account while
    /// settling or settled (`MockError::Settled`).
    pub fn disconnect_account(&self, id: &AccountId) -> Result<(), MockError> {
        let mut sim = self.shared.lock();
        sim.settle.refuse_activity()?;
        sim.world.disconnect_account(id)?;
        drop(sim);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Every account: the platform first, then every account that ever connected, in
    /// connection order.
    pub fn accounts(&self) -> Vec<AccountInfo> {
        let sim = self.shared.lock();
        let platform = sim.world.platform().clone();
        sim.world
            .scopes()
            .into_iter()
            .map(|(id, connected)| AccountInfo {
                is_platform: id == platform,
                id,
                connected,
            })
            .collect()
    }

    /// Runs `flow` in `scope` now. Refused with `MockError::Settled` while settling or
    /// settled.
    pub fn run(&self, scope: &AccountId, flow: Flow) -> Result<FlowRun, MockError> {
        let mut sim = self.shared.lock();
        sim.settle.refuse_activity()?;
        let run = sim.world.run(scope, flow)?;
        drop(sim);
        self.shared.wake.notify_one();
        Ok(run)
    }

    /// Replaces the generator's rates from now on; while activity is off (after `settle`),
    /// from `resume` on. The rates are validated as `start` validates `config.rates`
    /// (`MockError::Config` names the key); refused, the old rates stay in force.
    pub fn update_rates(&self, rates: Rates) -> Result<(), MockError> {
        crate::config::check_rates(&rates)
            .map_err(|(key, message)| MockError::Config { key, message })?;
        self.shared.lock().world.set_rates(rates);
        self.shared.wake.notify_one();
        Ok(())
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
    ///
    /// Each change is its own object's rendering at that entry. An object that embeds
    /// another (a subscription or subscription item embedding its price; at acacia also
    /// `plan` and invoice lines) gets no entry when only the embedded object changes; nor
    /// does a draft invoice when its customer's email or name changes (a draft renders them
    /// from its customer: the name is T.11, the email is the API reference). So a consumer that keeps the last message per object holds
    /// stale bodies: compare against `state(v)`, not the accumulated messages.
    pub fn subscribe(
        &self,
        v: ApiVersion,
        filter: SubscribeFilter,
    ) -> impl Stream<Item = SubscriptionItem> + use<> {
        truth::subscribe(&self.shared, v, filter)
    }

    /// Every event of the timeline, in timeline order, whatever its type or visibility (each
    /// with its `visible_at`): what a test compares the events a consumer saw with.
    pub fn event_timeline(&self) -> Vec<EventInfo> {
        let sim = self.shared.lock();
        crate::events::timeline(&sim.world, &sim.events)
    }

    /// Every flow step the world has taken, in order: which declared step of which flow,
    /// and the outcome its events fitted. What a test checks a scenario's coverage with.
    pub fn steps_taken(&self) -> Vec<StepRecord> {
        self.shared.lock().world.steps().to_vec()
    }

    /// Adds a webhook destination now. It receives the events created from now on, its
    /// attempts sent by `step` and `advance_to`. A name in use, or an invalid destination,
    /// is a `Config` error naming the key.
    pub fn add_destination(&self, d: DestinationConfig) -> Result<(), MockError> {
        self.shared.check_driver()?;
        let mut sim = self.shared.lock();
        let Sim {
            world, delivery, ..
        } = &mut *sim;
        delivery.add(world, d)?;
        drop(sim);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Replaces the settings of the destination `name`; `d.name` must be `name`. Its ID and
    /// pending attempts stay; new `enabled_events` apply to events created from now on.
    pub fn update_destination(&self, name: &str, d: DestinationConfig) -> Result<(), MockError> {
        self.shared.check_driver()?;
        let mut sim = self.shared.lock();
        let now = sim.world.now();
        sim.delivery.update(now, name, d)?;
        drop(sim);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Removes the destination `name`; its pending attempts are dropped.
    pub fn remove_destination(&self, name: &str) -> Result<(), MockError> {
        self.shared.check_driver()?;
        self.shared.lock().delivery.remove(name)?;
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Makes `new_secret` the signing secret of the destination `name`. Deliveries are
    /// signed with both secrets for 24 simulated hours, then with the new one.
    pub fn rotate_secret(&self, name: &str, new_secret: String) -> Result<(), MockError> {
        self.shared.check_driver()?;
        let mut sim = self.shared.lock();
        let now = sim.world.now();
        sim.delivery.rotate(now, name, new_secret)?;
        drop(sim);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Starts an outage of the destination `destination` now: until `end_outage`, every
    /// attempt to it fails at its due time without a request, logged as `Failed { status:
    /// None, reason: "outage" }`, and its retries are scheduled as for any failure. An
    /// outage already running goes on. An unknown name is a `Config` error.
    pub fn start_outage(&self, destination: &str) -> Result<(), MockError> {
        self.shared.check_driver()?;
        self.shared.lock().delivery.set_outage(destination, true)?;
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Ends the outage of the destination `destination`: the retries built up during it keep
    /// their schedule and are sent as they fall due. Ending none changes nothing. An unknown
    /// name is a `Config` error.
    pub fn end_outage(&self, destination: &str) -> Result<(), MockError> {
        self.shared.check_driver()?;
        self.shared.lock().delivery.set_outage(destination, false)?;
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Enables the destination `destination` again after `disable_after` disabled it: the
    /// attempts held while it was disabled are due again (at once, if their time has
    /// passed), and it receives the events created from now on; those created while it was
    /// disabled are never delivered to it. An enabled destination is left as it is; an
    /// unknown name is a `Config` error.
    pub fn enable_destination(&self, destination: &str) -> Result<(), MockError> {
        self.shared.check_driver()?;
        let mut sim = self.shared.lock();
        let now = sim.world.now();
        sim.delivery.enable(now, destination)?;
        drop(sim);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Whether the destination `destination` is disabled, and whether it is in an outage. An
    /// unknown name is a `Config` error.
    pub fn destination_status(&self, destination: &str) -> Result<DestinationStatus, MockError> {
        self.shared.lock().delivery.status(destination)
    }

    /// Every webhook attempt so far, in the order sent, with a record after the last
    /// attempt of a delivery given up. Panics, with the driver's panic message, once the
    /// wall-mode delivery driver has died: the log would silently stop growing.
    pub fn delivery_log(&self) -> Vec<DeliveryRecord> {
        if let Err(e) = self.shared.check_driver() {
            panic!("{e}");
        }
        self.shared.lock().delivery.log().to_vec()
    }

    /// The wall-mode delivery driver's panic message, once it has died; always `None` in
    /// virtual mode.
    pub fn driver_failure(&self) -> Option<String> {
        self.shared.driver_failure()
    }

    /// Every fault firing so far, in firing order.
    pub fn fault_log(&self) -> Vec<FaultRecord> {
        self.shared.faults.log()
    }

    /// Changes the fault settings from now on: `f` edits a copy of the current ones, which
    /// replaces them if valid, at once, while the server runs. An invalid result is a
    /// `Config` error naming the TOML key, such as `api.errors.p500`, and changes nothing.
    /// A changed `rate_limit` refills every scope's bucket. New event settings apply to
    /// events created from now on: every event created so far keeps the visibility drawn
    /// under the settings it was created with. New webhook settings apply to deliveries
    /// scheduled from now on (every event created so far is already matched), but a new
    /// `disable_after` to every outcome recorded from now on. While settled, settings under
    /// which a stale read could reach before the last truth change (a `stale_read.max_lag`
    /// longer than the time since it) are `MockError::Settled`, and change nothing: reads
    /// stay the latest truth while settled.
    pub fn update_faults(&self, f: impl FnOnce(&mut FaultsConfig)) -> Result<(), MockError> {
        let config = self.shared.faults.prepare(f)?;
        // Locking stores every event created so far under the settings in force (no event
        // is created while the lock is held); the new ones go in place under the same lock.
        let sim = self.shared.lock();
        if sim.settle == SettleState::Settled
            && !settle::reads_stay_current(&sim.world, &config.api.stale_read)
        {
            return Err(MockError::Settled);
        }
        self.shared.faults.install(config);
        drop(sim);
        Ok(())
    }

    /// Answers every request that passes the gate, in every scope, 429 for `real` of real
    /// time from now (a rate-limit storm). A storm already running ends at the later end.
    pub fn force_rate_limit(&self, real: Duration) {
        transport::force_rate_limit(&self.shared, real);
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

impl Drop for MockStripe {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.stop_driver.take() {
            let _ = tx.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;
    use crate::config::PayloadFormat;

    /// A request to a scope already disconnected is refused by the gate: it takes no
    /// ticket, so it reaches no draw; the scopes that passed took theirs.
    #[tokio::test]
    async fn a_disconnected_scope_takes_no_ticket() {
        let mut config = Config::new(7, ApiVersion::Endive);
        config.accounts.initial = 1;
        config.api.faults.errors.p500 = 1.0;
        let m = MockStripe::start(config).await.unwrap();
        let acct = m.accounts()[1].id.clone();
        m.disconnect_account(&acct).unwrap();
        let client = reqwest::Client::new();
        let get = |scope: Option<&str>| {
            let mut req = client
                .get(format!("{}/v1/customers", m.api_url()))
                .bearer_auth("sk_test_mock");
            if let Some(s) = scope {
                req = req.header("Stripe-Account", s);
            }
            req.send()
        };
        assert_eq!(get(Some(acct.as_str())).await.unwrap().status(), 403);
        assert_eq!(get(None).await.unwrap().status(), 500);
        assert_eq!(m.shared.faults.tickets_taken(&acct), 0);
        assert_eq!(m.shared.faults.tickets_taken(&m.platform()), 1);
        assert_eq!(m.fault_log().len(), 1);
    }

    /// Once the wall driver died, every handle call that relies on it says so: `step` and
    /// `advance_to`, the destination calls, `delivery_log` (by panicking, as it returns no
    /// `Result`) and `driver_failure`.
    #[tokio::test]
    async fn a_dead_wall_driver_is_reported_by_the_handle() {
        let mut config = Config::new(7, ApiVersion::Endive);
        config.clock.mode = ClockMode::Wall;
        let m = MockStripe::start(config).await.unwrap();
        assert_eq!(m.driver_failure(), None);
        m.shared.poison();
        m.shared.wake.notify_one();
        let start = std::time::Instant::now();
        while m.driver_failure().is_none() && start.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let failure = m.driver_failure().expect("the driver's panic is kept");
        let is_driver =
            |r: Result<(), MockError>| matches!(r, Err(MockError::Driver(ref f)) if *f == failure);
        assert!(is_driver(m.step(Duration::from_secs(1)).await));
        assert!(is_driver(m.advance_to(SimTime(0)).await));
        assert!(is_driver(m.settle().await));
        assert!(is_driver(m.resume().await));
        let d = DestinationConfig {
            name: "a".to_string(),
            url: "http://127.0.0.1:9/a".to_string(),
            payload: PayloadFormat::Snapshot,
            enabled_events: vec!["*".to_string()],
            secret: "whsec_test".to_string(),
            api_version: None,
            connect: false,
            events_from: Vec::new(),
        };
        assert!(is_driver(m.add_destination(d.clone())));
        assert!(is_driver(m.update_destination("a", d)));
        assert!(is_driver(m.remove_destination("a")));
        assert!(is_driver(m.rotate_secret("a", "whsec_new".to_string())));
        let log = catch_unwind(AssertUnwindSafe(|| m.delivery_log()));
        let payload = log.expect_err("delivery_log panics");
        let message = payload.downcast_ref::<String>().expect("a message");
        assert!(message.contains(&failure), "{message}");
    }
}
