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

mod driver;
mod log;
mod queue;
mod sender;
mod signing;

pub(crate) use driver::{advance, spawn_wall_driver};
pub use log::{AttemptOutcome, DeliveryRecord};
pub use signing::verify_signature;

use std::sync::Arc;
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::{AccountId, EventRecord, RngStreams, SimRng, SimTime, World, new_id};

use crate::config::{DestinationConfig, PayloadFormat, WebhooksConfig};
use crate::delivery::log::DeliveryLog;
use crate::delivery::queue::{JobKey, JobState, Queue, next_retry};
use crate::delivery::sender::Attempt;
use crate::events::{render_snapshot, render_thin, served_at};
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

    /// Whether the destination takes `rec`: the platform's events, and connected accounts'
    /// with `connect` (snapshot) or `@accounts` in `events_from` (thin). An account's events
    /// from before its disconnect are delivered after it too: nothing is emitted in its
    /// scope after it.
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

    /// Puts back an attempt that was prepared but whose outcome was never recorded (the
    /// step was dropped while it was out): it is due again at its own due time, with its
    /// number, and its body kept. Nothing is logged for it.
    fn unsend(&mut self, a: &Attempt) {
        if let Some(job) = self.queue.job_mut(a.key)
            && job.state == JobState::Pending
        {
            job.attempts -= 1;
            self.queue.requeue(a.key, a.due);
        }
    }

    /// When the earliest queued attempt is due.
    fn next_due(&self) -> Option<SimTime> {
        self.queue.next_due()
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
            AttemptOutcome::Delivered { .. } => {
                job.state = JobState::Delivered;
                job.body = None;
            }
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
                        job.body = None;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handle::Shared;

    /// A world with two snapshot destinations and one `customer.created` event, its two
    /// first attempts due now.
    fn shared() -> Shared {
        let mut config = Config::new(7, ApiVersion::Endive);
        for name in ["a", "b"] {
            config.destinations.push(DestinationConfig {
                name: name.to_string(),
                url: format!("http://127.0.0.1:9/{name}"),
                payload: PayloadFormat::Snapshot,
                enabled_events: vec!["*".to_string()],
                secret: "whsec_test".to_string(),
                api_version: None,
                connect: false,
                events_from: Vec::new(),
            });
        }
        let shared = Shared::new(&config);
        {
            let mut sim = shared.lock();
            let scope = sim.world.platform().clone();
            sim.world
                .run(
                    &scope,
                    ductkit_stripe_world::Flow::CreateCustomer {
                        email: None,
                        name: None,
                    },
                )
                .unwrap();
        }
        shared
    }

    fn failed() -> AttemptOutcome {
        AttemptOutcome::Failed {
            status: Some(500),
            reason: "status 500".to_string(),
        }
    }

    #[test]
    fn a_finished_job_lets_go_of_its_body() {
        let shared = shared();
        let mut sim = shared.lock();
        let crate::handle::Sim {
            world, delivery, ..
        } = &mut *sim;
        let now = world.now();
        let a = delivery.prepare(world, now).unwrap();
        let b = delivery.prepare(world, now).unwrap();
        let (ka, kb) = (a.key, b.key);
        delivery.record(a, AttemptOutcome::Delivered { status: 200 });
        assert!(delivery.queue.job_mut(ka).unwrap().body.is_none());
        // A failed attempt keeps the body for its retry; given up, it lets go.
        delivery.config.max_retry_duration = Duration::ZERO;
        delivery.record(b, failed());
        let job = delivery.queue.job_mut(kb).unwrap();
        assert_eq!(job.state, JobState::Abandoned);
        assert!(job.body.is_none());
        // Both still count where they must: one delivered, one pending.
        assert_eq!(delivery.pending_webhooks(ka.ordinal), 1);
        assert_eq!(delivery.log().len(), 3);
    }

    #[test]
    fn an_unrecorded_attempt_is_put_back_as_it_was() {
        let shared = shared();
        let mut sim = shared.lock();
        let crate::handle::Sim {
            world, delivery, ..
        } = &mut *sim;
        let now = world.now();
        let a = delivery.prepare(world, now).unwrap();
        assert_eq!(a.attempt, 1);
        delivery.unsend(&a);
        let again = delivery.prepare(world, now).unwrap();
        assert_eq!((again.key, again.attempt, again.due), (a.key, 1, a.due));
        assert_eq!(again.body, a.body, "the body rendered first is kept");
        assert!(delivery.log().is_empty());
    }
}
