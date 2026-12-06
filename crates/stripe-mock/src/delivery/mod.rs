//! Webhook delivery (spec 9.5).
//!
//! - Destinations are snapshot or thin. A destination receives the events whose timeline
//!   ordinal is later than the timeline's length when it was added: so only events created
//!   at or after that simulated time, and never history (F.11).
//! - New events are matched to the destinations when the world is locked (`scan`), before
//!   any destination changes, so a change to a destination applies to later events only.
//!   A job's first attempt is due at `created + delivery_delay`, drawn in timeline order,
//!   then destination order, from the stream `mock/webhooks/delivery-delay`.
//! - `advance` moves the clock: it advances the world to each due time in turn (a world
//!   task, an attempt, or the target), sends each attempt due at that time with the lock
//!   released, logs its outcome, and only then goes on. Attempts go in the order (due time,
//!   destination order, event ordinal); a retry due inside the step is sent inside it.
//! - Everything that decides what is sent when is simulated; the HTTP exchange, its
//!   `response_timeout` and the signature's `t` are real (spec 10, Timing).

mod log;
mod queue;
mod sender;
mod signing;

pub use log::{AttemptOutcome, DeliveryRecord};
pub use signing::verify_signature;

use std::sync::Arc;
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::{
    AccountId, ClockError, EventRecord, RngStreams, SimRng, SimTime, World, new_id,
};

use crate::config::{DestinationConfig, PayloadFormat, WebhooksConfig};
use crate::delivery::log::DeliveryLog;
use crate::delivery::queue::{JobKey, JobState, Queue, next_retry};
use crate::delivery::sender::Attempt;
use crate::events::{render_snapshot, render_thin, served_at};
use crate::handle::{Shared, Sim};
use crate::{Config, MockError};

/// How long a rotated-out secret keeps signing, in simulated time.
const ROTATION_GRACE: Duration = Duration::from_secs(24 * 3600);

/// One destination and what it was given.
pub(crate) struct Destination {
    /// Its place in the order destinations were added: ties between attempts due at the
    /// same time go to the lower rank.
    rank: u64,
    pub(crate) id: String,
    pub(crate) config: DestinationConfig,
    /// It receives events with a later timeline ordinal than this.
    from_ordinal: u64,
    pub(crate) created: SimTime,
    pub(crate) updated: SimTime,
    /// Rotated-out secrets, each signing until its time.
    retiring: Vec<(String, SimTime)>,
}

impl Destination {
    /// Its place in the order destinations were added.
    pub(crate) fn rank(&self) -> u64 {
        self.rank
    }

    /// The version its snapshot events are rendered at.
    fn version(&self, default: ApiVersion) -> ApiVersion {
        self.config.api_version.unwrap_or(default)
    }

    /// The secrets that sign at `now`: the current one first, then the rotated-out ones
    /// still in their grace period.
    fn signing_secrets(&self, now: SimTime) -> Vec<String> {
        std::iter::once(self.config.secret.clone())
            .chain(
                self.retiring
                    .iter()
                    .filter(|(_, until)| *until > now)
                    .map(|(s, _)| s.clone()),
            )
            .collect()
    }

    /// Whether the destination takes `rec`. Connected accounts' events are rendered once
    /// Connect arrives; until then no event is outside the platform's scope.
    fn takes(&self, rec: &EventRecord, platform: &AccountId, default: ApiVersion) -> bool {
        if rec.ordinal <= self.from_ordinal {
            return false;
        }
        let own = rec.scope == *platform;
        let events = &self.config.enabled_events;
        match self.config.payload {
            PayloadFormat::Snapshot => {
                (own || self.config.connect)
                    && served_at(rec, self.version(default))
                    && events.iter().any(|e| e == "*" || e == rec.ty)
            }
            PayloadFormat::Thin => {
                let from = if own { "@self" } else { "@accounts" };
                rec.thin
                    && self.config.events_from().iter().any(|f| f == from)
                    && events.contains(&format!("v1.{}", rec.ty))
            }
        }
    }
}

/// The delivery state, behind the world lock.
pub(crate) struct Delivery {
    /// The account's default version: a snapshot destination's when it names none.
    default_version: ApiVersion,
    config: WebhooksConfig,
    streams: RngStreams,
    delay: SimRng,
    /// In the order added.
    destinations: Vec<Destination>,
    /// How many destinations were ever added: the next rank, and the name of the next ID's
    /// random stream.
    added: u64,
    /// The timeline length up to which events have been matched to destinations.
    scanned: u64,
    queue: Queue,
    log: DeliveryLog,
}

impl Delivery {
    /// The delivery state of a new world, with the config's destinations added at the
    /// world's start, after its history.
    pub(crate) fn new(config: &Config, world: &World) -> Result<Delivery, MockError> {
        let streams = RngStreams::new(config.seed);
        let mut d = Delivery {
            default_version: config.api_version,
            config: config.webhooks.clone(),
            delay: streams.stream("mock/webhooks/delivery-delay"),
            streams,
            destinations: Vec::new(),
            added: 0,
            scanned: 0,
            queue: Queue::default(),
            log: DeliveryLog::default(),
        };
        d.scan(world);
        for dest in &config.destinations {
            d.add(world, dest.clone())?;
        }
        Ok(d)
    }

    /// Matches the events created since the last scan to the destinations, queueing a job
    /// per match.
    pub(crate) fn scan(&mut self, world: &World) {
        let events = world.events();
        let platform = world.platform();
        for rec in &events[self.scanned as usize..] {
            for dest in &self.destinations {
                if dest.takes(rec, platform, self.default_version) {
                    let delay = self.config.delivery_delay.sample(&mut self.delay);
                    let key = JobKey {
                        ordinal: rec.ordinal,
                        rank: dest.rank,
                    };
                    let snapshot = dest.config.payload == PayloadFormat::Snapshot;
                    self.queue.add(key, snapshot, rec.created.plus(delay));
                }
            }
        }
        self.scanned = events.len() as u64;
    }

    /// `pending_webhooks` of the event with `ordinal`: the snapshot destinations that take
    /// it and have not delivered it.
    pub(crate) fn pending_webhooks(&self, ordinal: u64) -> u64 {
        self.queue.pending_snapshot(ordinal)
    }

    pub(crate) fn log(&self) -> &[DeliveryRecord] {
        self.log.records()
    }

    /// Every destination, in the order added.
    pub(crate) fn destinations(&self) -> impl Iterator<Item = &Destination> {
        self.destinations.iter()
    }

    fn find(&self, name: &str) -> Result<usize, MockError> {
        self.destinations
            .iter()
            .position(|d| d.config.name == name)
            .ok_or_else(|| config_error("name", format!("no destination is named `{name}`")))
    }

    /// Adds a destination now; it receives events created from now on. Call after `scan`.
    pub(crate) fn add(
        &mut self,
        world: &World,
        config: DestinationConfig,
    ) -> Result<(), MockError> {
        config
            .check(self.default_version)
            .map_err(|(key, message)| config_error(&key, message))?;
        if self
            .destinations
            .iter()
            .any(|d| d.config.name == config.name)
        {
            return Err(config_error(
                "name",
                format!("a destination is already named `{}`", config.name),
            ));
        }
        let rank = self.added;
        self.added += 1;
        let mut rng = self.streams.stream(&format!("mock/destinations/{rank}"));
        let id = match config.payload {
            PayloadFormat::Snapshot => new_id(&mut rng, "we_", 24),
            PayloadFormat::Thin => new_id(&mut rng, "ed_test_", 44),
        };
        let now = world.now();
        self.destinations.push(Destination {
            rank,
            id,
            config,
            from_ordinal: world.events().len() as u64,
            created: now,
            updated: now,
            retiring: Vec::new(),
        });
        Ok(())
    }

    /// Replaces the destination's settings; its ID and queue stay. New `enabled_events`
    /// apply to events created from now on. Call after `scan`.
    pub(crate) fn update(
        &mut self,
        now: SimTime,
        name: &str,
        config: DestinationConfig,
    ) -> Result<(), MockError> {
        let i = self.find(name)?;
        if config.name != name {
            return Err(config_error(
                "name",
                format!(
                    "an update keeps the name `{name}`; `{}` would rename it",
                    config.name
                ),
            ));
        }
        config
            .check(self.default_version)
            .map_err(|(key, message)| config_error(&key, message))?;
        if config.payload != self.destinations[i].config.payload {
            return Err(config_error(
                "payload",
                "an update keeps the payload format".to_string(),
            ));
        }
        let d = &mut self.destinations[i];
        d.config = config;
        d.updated = now;
        Ok(())
    }

    /// Removes the destination and drops its pending attempts.
    pub(crate) fn remove(&mut self, name: &str) -> Result<(), MockError> {
        let i = self.find(name)?;
        let d = self.destinations.remove(i);
        self.queue.drop_destination(d.rank);
        Ok(())
    }

    /// Makes `secret` the destination's secret; the old one signs too for 24 simulated
    /// hours.
    pub(crate) fn rotate(
        &mut self,
        now: SimTime,
        name: &str,
        secret: String,
    ) -> Result<(), MockError> {
        let i = self.find(name)?;
        if secret.is_empty() {
            return Err(config_error("secret", "must not be empty".to_string()));
        }
        let d = &mut self.destinations[i];
        d.retiring.retain(|(_, until)| *until > now);
        let old = std::mem::replace(&mut d.config.secret, secret);
        d.retiring.push((old, now.plus(ROTATION_GRACE)));
        d.updated = now;
        Ok(())
    }

    /// Takes the first attempt due at or before `now` and prepares it: the body is rendered
    /// at the first attempt and kept for the retries.
    fn prepare(&mut self, world: &World, now: SimTime) -> Option<Attempt> {
        let (key, due) = self.queue.pop_due(now)?;
        let dest = self
            .destinations
            .iter()
            .find(|d| d.rank == key.rank)
            .expect("a removed destination's jobs are dropped");
        let rec = &world.events()[key.ordinal as usize - 1];
        let pending = self.queue.pending_snapshot(key.ordinal);
        let job = self.queue.job_mut(key).expect("a queued job exists");
        job.attempts += 1;
        let version = match dest.config.payload {
            PayloadFormat::Snapshot => Some(dest.version(self.default_version)),
            PayloadFormat::Thin => None,
        };
        let body = job
            .body
            .get_or_insert_with(|| {
                let body = match version {
                    Some(v) => render_snapshot(world, rec, v, pending),
                    None => render_thin(world, rec, false, true, self.default_version),
                };
                Arc::new(serde_json::to_vec(&body).expect("a body serializes"))
            })
            .clone();
        let event_id = match version {
            Some(_) => rec.id.clone(),
            None => rec.thin_id.clone().expect("a thin job's event has a twin"),
        };
        Some(Attempt {
            key,
            destination: dest.config.name.clone(),
            event_id,
            attempt: job.attempts,
            due,
            sent_at: now,
            url: dest.config.url.clone(),
            body,
            body_seq: rec.seq,
            secrets: dest.signing_secrets(now),
            version,
            timeout: self.config.response_timeout,
        })
    }

    /// Logs the attempt's outcome and queues the retry, or gives the job up. A job whose
    /// destination was removed while the attempt was out is only logged.
    fn record(&mut self, a: Attempt, outcome: AttemptOutcome) {
        let record = |outcome| DeliveryRecord {
            destination: a.destination.clone(),
            event_id: a.event_id.clone(),
            attempt: a.attempt,
            due: a.due,
            sent_at: a.sent_at,
            outcome,
            body_seq: a.body_seq,
            duplicate: false,
        };
        self.log.push(record(outcome.clone()));
        let Some(job) = self.queue.job_mut(a.key) else {
            return;
        };
        match outcome {
            AttemptOutcome::Delivered { .. } => job.state = JobState::Delivered,
            _ => {
                let retry = next_retry(
                    &self.config.retry_schedule,
                    a.attempt,
                    a.sent_at,
                    job.first_due,
                    self.config.max_retry_duration,
                );
                match retry {
                    Some(due) => self.queue.requeue(a.key, due),
                    None => {
                        job.state = JobState::Abandoned;
                        self.log.push(record(AttemptOutcome::AbandonedAfterRetries));
                    }
                }
            }
        }
    }
}

fn config_error(key: &str, message: String) -> MockError {
    MockError::Config {
        key: key.to_string(),
        message,
    }
}

/// Moves the clock to `target(now)`, interleaving the world's activity with the attempts
/// that fall due on the way; returns once every attempt due by then has been sent and
/// logged. One advance runs at a time.
pub(crate) async fn advance(
    shared: &Shared,
    target: impl FnOnce(SimTime) -> SimTime,
) -> Result<(), MockError> {
    let _turn = shared.stepping.lock().await;
    let t = {
        let sim = shared.lock();
        let now = sim.world.now();
        let t = target(now);
        if t < now {
            return Err(ClockError::InThePast { now, target: t }.into());
        }
        if t > sim.world.time_limit() {
            return Err(ClockError::TooFar { now, target: t }.into());
        }
        t
    };
    loop {
        let attempt = {
            let mut guard = shared.lock();
            let Sim {
                world,
                clock,
                delivery,
                ..
            } = &mut *guard;
            loop {
                let now = world.now();
                if let Some(a) = delivery.prepare(world, now) {
                    break Some(a);
                }
                if now >= t {
                    clock.anchor(now);
                    break None;
                }
                // Nothing is due by `now`, so each candidate is later than it.
                let next = [delivery.queue.next_due(), world.next_due()]
                    .into_iter()
                    .flatten()
                    .filter(|at| *at > now)
                    .fold(t, SimTime::min);
                world.advance_to(next)?;
                delivery.scan(world);
            }
        };
        let Some(attempt) = attempt else {
            return Ok(());
        };
        validate(shared, &attempt);
        let outcome = sender::send(&shared.client, &attempt).await;
        shared.lock().delivery.record(attempt, outcome);
    }
}

/// With `validate-payloads`: checks a first attempt's body, a snapshot event against
/// `event` (and its `data.object` against its own schema) at its version, a thin
/// notification against `v2.core.event`. A violation is recorded and panics, as a served
/// body's does.
#[cfg(feature = "validate-payloads")]
fn validate(shared: &Shared, a: &Attempt) {
    use ductkit_stripe_schema::spec::newest_with;
    use ductkit_stripe_schema::validator::validate_schema;
    if a.attempt != 1 {
        return;
    }
    let body: serde_json::Value = serde_json::from_slice(&a.body).expect("a JSON body");
    let (version, result) = match a.version {
        Some(v) => (v, crate::api::validate_event(v, &body)),
        None => {
            let v = newest_with("v2.core.event").expect("a vendored spec has v2.core.event");
            (v, validate_schema(v, "v2.core.event", &body))
        }
    };
    if let Err(violations) = result {
        let failure = format!(
            "delivery to {} at {}: {violations:?}\n{body:#}",
            a.destination,
            version.as_str()
        );
        shared
            .failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(failure.clone());
        panic!("the mock delivered a payload its spec refuses: {failure}");
    }
}

#[cfg(not(feature = "validate-payloads"))]
fn validate(_: &Shared, _: &Attempt) {}
