//! Webhook delivery (spec 9.5).
//!
//! - Destinations are snapshot or thin. A destination receives the events whose timeline
//!   ordinal is later than the timeline's length when it was added: so only events created
//!   at or after that simulated time, and never history (F.11).
//! - New events are matched to the destinations when the world is locked (`scan`), before
//!   any destination changes, so a change to a destination applies to later events only:
//!   a snapshot job keeps the `api_version` its destination had when it was matched, and is
//!   rendered at it whenever its first attempt is sent.
//!   A job's first attempt is due at `created + delivery_delay`, drawn in timeline order
//!   from the destination's own stream `mock/webhooks/delivery-delay/{name}` (so adding or
//!   removing a destination moves no other destination's delays), plus the reorder fault's
//!   jitter. The webhook faults (`faults/delivery.rs`) are decided there
//!   too: a duplicate is a second job of the same event and destination, its first attempt
//!   due `delivery_delay` (drawn on its own stream) after the first job's.
//! - `advance` moves the clock: it advances the world to each due time in turn (a world
//!   task, an attempt, or the target), sends each attempt due at that time with the lock
//!   released, logs its outcome, and only then goes on. Attempts go in the order (due time,
//!   destination order, event ordinal, the delivery before its duplicate); a retry due
//!   inside the step is sent inside it. An attempt to a destination in an outage fails at
//!   its due time without a request; a disabled destination's attempts are held out of the
//!   queue until it is enabled, and it is matched to no new event meanwhile.
//! - `settle` (`crate::settle`) ends with one pass (`settle_pass`): every pending delivery's
//!   next attempt is sent at once, in send order, however late it is due; a failure gives the
//!   delivery up (`AbandonedAtSettle`) instead of queueing a retry. A destination in an
//!   outage or disabled gets no request: its pending and held deliveries are given up.
//! - A dead receiver costs a whole settle at most one slow failure per destination: from the
//!   moment a settle begins until it ends, the first attempt to a destination that gets no
//!   answer (a connection failure, or no response within `response_timeout`; an answer with
//!   any status, a 500 included, is a live receiver) marks it dead. Its attempts falling due
//!   later in the settle are set aside unsent, and the final pass gives them up with the rest
//!   of its deliveries, without a request. So a settle spends at most one `connect_timeout`
//!   (or `response_timeout`) per dead destination, wherever the first failure happens.
//!   Removing a destination mid-settle drops its set-aside attempts and its mark with it.
//! - Everything that decides what is sent when is simulated; the HTTP exchange, its
//!   `response_timeout` and the signature's `t` are real (spec 10, Timing).

mod driver;
mod log;
mod queue;
mod sender;
mod signing;

pub(crate) use driver::{advance, advance_turn, settle_pass, spawn_wall_driver};
pub use log::{AttemptOutcome, DeliveryRecord};
pub use signing::verify_signature;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::{AccountId, EventRecord, RngStreams, SimRng, SimTime, World, new_id};

use crate::config::{DestinationConfig, PayloadFormat, WebhooksConfig};
use crate::delivery::log::DeliveryLog;
use crate::delivery::queue::{JobKey, JobState, Queue, next_retry};
use crate::delivery::sender::Attempt;
use crate::events::{render_snapshot, render_thin, served_at};
use crate::faults::delivery::{
    self as faults, DeliveryKey, DestinationState, DestinationStatus, SignatureFault, who,
};
use crate::faults::{FaultKind, Faults};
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
    /// Its outage and disabled state.
    pub(crate) faults: DestinationState,
    /// While disabled: its queued attempts, taken out of the send order, with their due
    /// times.
    held: VecDeque<(JobKey, SimTime)>,
    /// Its own stream of first-attempt delays, `mock/webhooks/delivery-delay/{name}`.
    delay: SimRng,
}

impl Destination {
    /// Its place in the order destinations were added.
    pub(crate) fn rank(&self) -> u64 {
        self.rank
    }

    /// The ID of `rec` as this destination receives it: the snapshot event's, or the thin
    /// twin's.
    fn event_id(&self, rec: &EventRecord) -> String {
        match self.config.payload {
            PayloadFormat::Snapshot => rec.id.clone(),
            PayloadFormat::Thin => rec.thin_id.clone().expect("a thin job's event has a twin"),
        }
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
    /// In the order added.
    destinations: Vec<Destination>,
    /// How many destinations were ever added: the next rank, and the name of the next ID's
    /// random stream.
    added: u64,
    /// The timeline length up to which events have been matched to destinations.
    scanned: u64,
    /// How many of the scanned events each scope has: an event's place in its scope, the
    /// key of its webhook fault draws (as `EventIndex` counts it).
    counts: HashMap<AccountId, u64>,
    queue: Queue,
    log: DeliveryLog,
    /// While a settle runs: the ranks of the destinations found dead (an attempt got no
    /// answer: a connection failure or a timeout), and their attempts taken out of the send
    /// order unsent, which the final pass gives up. `None` outside a settle.
    settling: Option<Settling>,
}

/// The dead destinations of the settle running, and their attempts set aside.
#[derive(Default)]
struct Settling {
    dead: BTreeSet<u64>,
    parked: VecDeque<(JobKey, SimTime)>,
}

impl Delivery {
    /// The delivery state of a new world, with the config's destinations added at the
    /// world's start, after its history.
    pub(crate) fn new(config: &Config, world: &World, f: &Faults) -> Result<Delivery, MockError> {
        let streams = RngStreams::new(config.seed);
        let mut d = Delivery {
            default_version: config.api_version,
            config: config.webhooks.clone(),
            streams,
            destinations: Vec::new(),
            added: 0,
            scanned: 0,
            counts: HashMap::new(),
            queue: Queue::default(),
            log: DeliveryLog::default(),
            settling: None,
        };
        d.scan(world, f);
        for dest in &config.destinations {
            d.add(world, dest.clone())?;
        }
        Ok(d)
    }

    /// Matches the events created since the last scan to the destinations, queueing a job
    /// per match (and its duplicate, if drawn) under the webhook faults in force, and logs the
    /// reorder and duplicate firings, stamped with the event's `created`. A disabled
    /// destination is matched to nothing, though its delay is still drawn, so that disabling
    /// one destination never moves another's delays.
    pub(crate) fn scan(&mut self, world: &World, f: &Faults) {
        let events = world.events();
        if self.scanned as usize == events.len() {
            return;
        }
        let cfg = f.webhooks_config();
        let platform = world.platform();
        for rec in &events[self.scanned as usize..] {
            let count = self.counts.entry(rec.scope.clone()).or_insert(0);
            *count += 1;
            let n = *count;
            for dest in &mut self.destinations {
                if !dest.takes(rec, platform, self.default_version) {
                    continue;
                }
                let delay = self.config.delivery_delay.sample(&mut dest.delay);
                if dest.faults.disabled {
                    continue;
                }
                let name = &dest.config.name;
                let draws = DeliveryKey {
                    scope: &rec.scope,
                    n,
                    destination: name,
                };
                let decided =
                    faults::schedule(&cfg, &self.config.delivery_delay, &self.streams, &draws);
                let key = JobKey {
                    ordinal: rec.ordinal,
                    rank: dest.rank,
                    copy: 0,
                };
                // The version is fixed now: a later change to the destination applies to
                // later events only.
                let version = match dest.config.payload {
                    PayloadFormat::Snapshot => Some(dest.version(self.default_version)),
                    PayloadFormat::Thin => None,
                };
                let due = rec.created.plus(delay + decided.jitter);
                self.queue.add(key, version, due, n, decided.odds);
                let event_id = dest.event_id(rec);
                if !decided.jitter.is_zero() {
                    f.record(
                        rec.created,
                        FaultKind::Reorder,
                        &event_id,
                        format!(
                            "{}: first attempt due {} ms later",
                            who(name, 0, None),
                            decided.jitter.as_millis()
                        ),
                    );
                }
                if let Some(after) = decided.duplicate {
                    let dup = key.sibling();
                    self.queue
                        .add(dup, version, due.plus(after), n, decided.odds);
                    f.record(
                        rec.created,
                        FaultKind::Duplicate,
                        &event_id,
                        format!(
                            "{}: a second delivery, due {} ms after the first",
                            who(name, 0, None),
                            after.as_millis()
                        ),
                    );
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

    /// The outage and disabled state of the destination `name`.
    pub(crate) fn status(&self, name: &str) -> Result<DestinationStatus, MockError> {
        let i = self.find(name)?;
        Ok(self.destinations[i].faults.status())
    }

    /// Starts (`true`) or ends an outage of the destination `name`: while it lasts, every
    /// attempt to it fails at its due time without a request. Starting one already started,
    /// or ending none, changes nothing.
    pub(crate) fn set_outage(&mut self, name: &str, outage: bool) -> Result<(), MockError> {
        let i = self.find(name)?;
        self.destinations[i].faults.outage = outage;
        Ok(())
    }

    /// Enables the destination `name` again, if disabled: its held attempts are due again,
    /// each at its own due time or `now` if that has passed, and it is matched to events
    /// created from now on. An enabled destination is left as it is.
    pub(crate) fn enable(&mut self, now: SimTime, name: &str) -> Result<(), MockError> {
        let i = self.find(name)?;
        let d = &mut self.destinations[i];
        if !d.faults.disabled {
            return Ok(());
        }
        d.faults.enable();
        d.updated = now;
        for (key, due) in d.held.drain(..) {
            self.queue.requeue(key, due.max(now));
        }
        Ok(())
    }

    /// Queues the job's next attempt at `due`, or holds it while its destination is
    /// disabled.
    fn requeue(&mut self, key: JobKey, due: SimTime) {
        match self.destinations.iter_mut().find(|d| d.rank == key.rank) {
            Some(d) if d.faults.disabled => d.held.push_back((key, due)),
            _ => self.queue.requeue(key, due),
        }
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
        let delay = self
            .streams
            .stream(&format!("mock/webhooks/delivery-delay/{}", config.name));
        self.destinations.push(Destination {
            rank,
            id,
            config,
            from_ordinal: world.events().len() as u64,
            created: now,
            updated: now,
            retiring: Vec::new(),
            faults: DestinationState::default(),
            held: VecDeque::new(),
            delay,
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

    /// Removes the destination and drops its pending attempts: queued, held, and (while a
    /// settle runs) set aside as dead, with its dead mark. Ranks are never reused, so no
    /// destination added later takes up anything of it.
    pub(crate) fn remove(&mut self, name: &str) -> Result<(), MockError> {
        let i = self.find(name)?;
        let d = self.destinations.remove(i);
        self.queue.drop_destination(d.rank);
        if let Some(settling) = &mut self.settling {
            settling.dead.remove(&d.rank);
            settling.parked.retain(|(key, _)| key.rank != d.rank);
        }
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

    /// Takes the first attempt due at or before `now` and prepares it (`start`). An attempt
    /// due to a destination in an outage is failed and recorded here, with no request, and
    /// the next is taken; so is, while a settle runs, an attempt due to a destination found
    /// dead in it, set aside unsent for the final pass to give up.
    fn prepare(&mut self, world: &World, now: SimTime, f: &Faults) -> Option<Attempt> {
        loop {
            let (key, due) = self.queue.pop_due(now)?;
            if let Some(settling) = &mut self.settling
                && settling.dead.contains(&key.rank)
            {
                settling.parked.push_back((key, due));
                continue;
            }
            if self.destination(key.rank).faults.outage {
                let attempt = self.start(world, key, due, now, false);
                let outcome = AttemptOutcome::Failed {
                    status: None,
                    reason: "outage".to_string(),
                };
                self.record(attempt, outcome, f);
                continue;
            }
            return Some(self.start(world, key, due, now, true));
        }
    }

    /// The destination of rank `rank`, which has a job taken from the queue: a removed
    /// destination's jobs are dropped with it.
    fn destination(&self, rank: u64) -> &Destination {
        destination(&self.destinations, rank)
    }

    /// Starts the job's next attempt, taken from the queue (due at `due`), at `now`: its
    /// number is counted, and with `request` (a request goes out) its secrets, signature
    /// faults and body are prepared. The body is rendered, at the version fixed when the event
    /// was matched to the destination, at the first attempt sent of the job or its duplicate
    /// and kept for both and their retries; the signature faults are drawn for the attempt.
    fn start(
        &mut self,
        world: &World,
        key: JobKey,
        due: SimTime,
        now: SimTime,
        request: bool,
    ) -> Attempt {
        let dest = destination(&self.destinations, key.rank);
        let rec = &world.events()[key.ordinal as usize - 1];
        let pending = self.queue.pending_snapshot(key.ordinal);
        let job = self.queue.job_mut(key).expect("a queued job exists");
        let version = job.version;
        job.attempts += 1;
        let mut attempt = Attempt {
            key,
            destination: dest.config.name.clone(),
            event_id: dest.event_id(rec),
            attempt: job.attempts,
            due,
            sent_at: now,
            url: dest.config.url.clone(),
            body: Arc::default(),
            fresh_body: false,
            body_seq: rec.seq,
            secrets: Vec::new(),
            version,
            timeout: self.config.response_timeout,
            signature: SignatureFault::default(),
            at_settle: false,
        };
        if !request {
            return attempt;
        }
        attempt.secrets = dest.signing_secrets(now);
        attempt.signature = faults::signature(
            &job.odds,
            self.config.signature_tolerance,
            &self.streams,
            &DeliveryKey {
                scope: &rec.scope,
                n: job.n,
                destination: &dest.config.name,
            },
            key.copy,
            attempt.attempt,
        );
        match &job.body {
            Some(body) => attempt.body = body.clone(),
            None => {
                let body = match version {
                    Some(v) => render_snapshot(world, rec, v, pending),
                    None => render_thin(world, rec, false, true, self.default_version),
                };
                let body = Arc::new(serde_json::to_vec(&body).expect("a body serializes"));
                job.body = Some(body.clone());
                // The other copy, not sent yet, sends the same bytes.
                if let Some(other) = self.queue.job_mut(key.sibling())
                    && other.state == JobState::Pending
                    && other.body.is_none()
                {
                    other.body = Some(body.clone());
                }
                attempt.body = body;
                attempt.fresh_body = true;
            }
        }
        attempt
    }

    /// Whether any delivery is pending: an attempt queued, held for a disabled destination,
    /// or set aside for a dead one while a settle runs.
    pub(crate) fn pending(&self) -> bool {
        self.queue.next_due().is_some()
            || self.destinations.iter().any(|d| !d.held.is_empty())
            || self.settling.as_ref().is_some_and(|s| !s.parked.is_empty())
    }

    /// A settle begins: from now until `end_settle`, a destination whose attempt gets no
    /// answer is dead, and its attempts are set aside unsent.
    pub(crate) fn begin_settle(&mut self) {
        self.settling = Some(Settling::default());
    }

    /// The settle ended (or was interrupted): no destination is dead any more, and the
    /// attempts set aside, if any are left, are queued again at their due times.
    pub(crate) fn end_settle(&mut self) {
        if let Some(settling) = self.settling.take() {
            for (key, due) in settling.parked {
                self.requeue(key, due);
            }
        }
    }

    /// The latest due time of a queued first attempt; `None` when every delivery has had
    /// its first attempt (or is held for a disabled destination). What `settle` waits for.
    pub(crate) fn latest_first_due(&self) -> Option<SimTime> {
        self.queue.latest_first_due()
    }

    /// `settle`'s final pass: the next pending delivery to attempt now, whenever its attempt
    /// is due, prepared and marked `at_settle`; `None` once nothing is pending. Queued
    /// attempts go in send order, then those set aside for dead destinations, then those held
    /// for disabled ones. A delivery to a destination in an outage, disabled or dead is given
    /// up here without a request (`AttemptOutcome::AbandonedAtSettle`), and the next is
    /// taken.
    pub(crate) fn settle_next(&mut self, world: &World, now: SimTime) -> Option<Attempt> {
        loop {
            let next = self.queue.pop_first().or_else(|| {
                self.settling
                    .as_mut()
                    .and_then(|s| s.parked.pop_front())
                    .or_else(|| {
                        self.destinations
                            .iter_mut()
                            .find_map(|d| d.held.pop_front())
                    })
            });
            let (key, due) = next?;
            let dest = self.destination(key.rank);
            let dead = self
                .settling
                .as_ref()
                .is_some_and(|s| s.dead.contains(&key.rank));
            if dest.faults.outage || dest.faults.disabled || dead {
                self.abandon_at_settle(world, key, due, now);
                continue;
            }
            let mut attempt = self.start(world, key, due, now, true);
            attempt.at_settle = true;
            return Some(attempt);
        }
    }

    /// Gives the delivery up at `now` without a request: its record names its event and
    /// destination, the number of the last attempt made (0 if none was) and the due time of
    /// the attempt it would have made.
    fn abandon_at_settle(&mut self, world: &World, key: JobKey, due: SimTime, now: SimTime) {
        let dest = destination(&self.destinations, key.rank);
        let rec = &world.events()[key.ordinal as usize - 1];
        let job = self.queue.job_mut(key).expect("a pending job exists");
        job.state = JobState::Abandoned;
        job.body = None;
        self.log.push(DeliveryRecord {
            destination: dest.config.name.clone(),
            event_id: dest.event_id(rec),
            attempt: job.attempts,
            due,
            sent_at: now,
            outcome: AttemptOutcome::AbandonedAtSettle,
            body_seq: rec.seq,
            duplicate: key.copy == 1,
        });
    }

    /// Puts back an attempt that was prepared but whose outcome was never recorded (the
    /// step was dropped while it was out): it is due again at its own due time, with its
    /// number, and its body kept. Nothing is logged for it, and its signature faults are
    /// drawn again, the same, when it is prepared again.
    fn unsend(&mut self, a: &Attempt) {
        if let Some(job) = self.queue.job_mut(a.key)
            && job.state == JobState::Pending
        {
            job.attempts -= 1;
            self.requeue(a.key, a.due);
        }
    }

    /// When the earliest queued attempt is due.
    fn next_due(&self) -> Option<SimTime> {
        self.queue.next_due()
    }

    /// Logs the attempt's outcome and its fault firings (an outage, a skewed or invalid
    /// signature), queues the retry or gives the job up, and counts the outcome towards
    /// disabling the destination under the `disable_after` in force. A job whose destination
    /// was removed while the attempt was out is only logged. An attempt of `settle`'s final
    /// pass (`at_settle`) that failed gives its job up at once (`AbandonedAtSettle`, after
    /// the attempt's record), and counts toward no disabling: no attempt follows it; one
    /// delivered there ends the destination's run of failures, as any delivery does. While a
    /// settle runs, an attempt that got no answer (a connection failure or a timeout) marks
    /// its destination dead (`settle_next`, `prepare`).
    fn record(&mut self, a: Attempt, outcome: AttemptOutcome, f: &Faults) {
        let record = |outcome| DeliveryRecord {
            destination: a.destination.clone(),
            event_id: a.event_id.clone(),
            attempt: a.attempt,
            due: a.due,
            sent_at: a.sent_at,
            outcome,
            body_seq: a.body_seq,
            duplicate: a.key.copy == 1,
        };
        self.log.push(record(outcome.clone()));
        let who = who(&a.destination, a.key.copy, Some(a.attempt));
        let failed = !matches!(outcome, AttemptOutcome::Delivered { .. });
        // While a settle runs, no answer at all (not a status, not an outage) marks the
        // destination dead for the rest of it; one removed while the attempt was out has
        // nothing left to mark.
        if let (
            Some(settling),
            AttemptOutcome::Failed {
                status: None,
                reason,
            },
        ) = (&mut self.settling, &outcome)
            && reason != "outage"
            && self.destinations.iter().any(|d| d.rank == a.key.rank)
        {
            settling.dead.insert(a.key.rank);
        }
        if matches!(&outcome, AttemptOutcome::Failed { reason, .. } if reason == "outage") {
            let detail = format!("{who}: failed without a request (outage)");
            f.record(a.sent_at, FaultKind::Outage, &a.event_id, detail);
        }
        if let Some(secs) = a.signature.skew_secs {
            let detail = format!(
                "{who}: t shifted {secs} s into the past (tolerance {} s)",
                self.config.signature_tolerance.as_secs()
            );
            f.record(a.sent_at, FaultKind::SignatureSkew, &a.event_id, detail);
        }
        if a.signature.invalid {
            let detail = format!("{who}: every v1 is wrong");
            f.record(a.sent_at, FaultKind::InvalidSignature, &a.event_id, detail);
        }
        let Some(job) = self.queue.job_mut(a.key) else {
            return;
        };
        match outcome {
            AttemptOutcome::Delivered { .. } => {
                job.state = JobState::Delivered;
                job.body = None;
            }
            _ if a.at_settle => {
                job.state = JobState::Abandoned;
                job.body = None;
                self.log.push(record(AttemptOutcome::AbandonedAtSettle));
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
                    Some(due) => self.requeue(a.key, due),
                    None => {
                        job.state = JobState::Abandoned;
                        job.body = None;
                        self.log.push(record(AttemptOutcome::AbandonedAfterRetries));
                    }
                }
            }
        }
        let rule = f.webhooks_config().disable_after;
        let Some(d) = self.destinations.iter_mut().find(|d| d.rank == a.key.rank) else {
            return;
        };
        if a.at_settle {
            // A delivery in the final pass ends the destination's run of failures; a failure
            // there counts toward nothing: no attempt follows it.
            if !failed {
                d.faults.note(false, a.sent_at, rule);
            }
            return;
        }
        if d.faults.note(failed, a.sent_at, rule) {
            d.updated = a.sent_at;
            d.held.extend(self.queue.hold_destination(d.rank));
            let rule = rule.expect("only a rule disables");
            let detail = format!(
                "destination {}: disabled after {} consecutive failed attempts within {:?}",
                a.destination, rule.failures, rule.within
            );
            f.record(a.sent_at, FaultKind::Disabled, &a.event_id, detail);
        }
    }
}

/// The destination of rank `rank` among `destinations`, which has a job taken from the
/// queue: a removed destination's jobs are dropped with it.
fn destination(destinations: &[Destination], rank: u64) -> &Destination {
    destinations
        .iter()
        .find(|d| d.rank == rank)
        .expect("a removed destination's jobs are dropped")
}

fn config_error(key: &str, message: String) -> MockError {
    MockError::Config {
        key: key.to_string(),
        message,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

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
        let a = delivery.prepare(world, now, &shared.faults).unwrap();
        let b = delivery.prepare(world, now, &shared.faults).unwrap();
        let (ka, kb) = (a.key, b.key);
        delivery.record(a, AttemptOutcome::Delivered { status: 200 }, &shared.faults);
        assert!(delivery.queue.job_mut(ka).unwrap().body.is_none());
        // A failed attempt keeps the body for its retry; given up, it lets go.
        delivery.config.max_retry_duration = Duration::ZERO;
        delivery.record(b, failed(), &shared.faults);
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
        let a = delivery.prepare(world, now, &shared.faults).unwrap();
        assert_eq!(a.attempt, 1);
        delivery.unsend(&a);
        let again = delivery.prepare(world, now, &shared.faults).unwrap();
        assert_eq!((again.key, again.attempt, again.due), (a.key, 1, a.due));
        assert_eq!(again.body, a.body, "the body rendered first is kept");
        assert!(delivery.log().is_empty());
    }

    /// A no-answer failure, which marks the destination dead while a settle runs.
    fn no_answer() -> AttemptOutcome {
        AttemptOutcome::Failed {
            status: None,
            reason: "connection refused".to_string(),
        }
    }

    /// `shared()` with a second `customer.created`; inside a settle, destination `a` found
    /// dead at the first event, its attempt for the second set aside (parked), and both of
    /// `b`'s attempts delivered.
    fn settle_with_a_parked_attempt(shared: &Shared) {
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
        let mut sim = shared.lock();
        let crate::handle::Sim {
            world, delivery, ..
        } = &mut *sim;
        let now = world.now();
        delivery.begin_settle();
        let a1 = delivery.prepare(world, now, &shared.faults).unwrap();
        assert_eq!(a1.destination, "a");
        delivery.record(a1, no_answer(), &shared.faults);
        for _ in 0..2 {
            let b = delivery.prepare(world, now, &shared.faults).unwrap();
            assert_eq!(b.destination, "b", "a's attempt is parked, not sent");
            delivery.record(b, AttemptOutcome::Delivered { status: 200 }, &shared.faults);
        }
        assert!(delivery.prepare(world, now, &shared.faults).is_none());
        let parked = delivery.settling.as_ref().unwrap().parked.len();
        assert_eq!(parked, 1);
    }

    #[test]
    fn removing_a_dead_destination_drops_its_parked_attempts() {
        let shared = shared();
        settle_with_a_parked_attempt(&shared);
        let mut sim = shared.lock();
        let crate::handle::Sim {
            world, delivery, ..
        } = &mut *sim;
        let now = world.now();
        delivery.remove("a").unwrap();
        // The final pass finds nothing of `a` left to give up, and nothing pending.
        let logged = delivery.log().len();
        assert!(delivery.settle_next(world, now).is_none());
        assert_eq!(delivery.log().len(), logged);
        let settling = delivery.settling.as_ref().unwrap();
        assert!(settling.parked.is_empty() && settling.dead.is_empty());
        assert!(!delivery.pending());
        delivery.end_settle();
        assert!(!delivery.pending());
    }

    #[test]
    fn removing_a_dead_destination_then_interrupting_the_settle_leaves_nothing_queued() {
        let shared = shared();
        settle_with_a_parked_attempt(&shared);
        let mut sim = shared.lock();
        let crate::handle::Sim {
            world, delivery, ..
        } = &mut *sim;
        delivery.remove("a").unwrap();
        // An interrupted settle puts back what is parked: nothing of `a`.
        delivery.end_settle();
        let later = world.now().plus(Duration::from_secs(30 * 24 * 3600));
        assert!(delivery.prepare(world, later, &shared.faults).is_none());
        assert!(!delivery.pending());
        // A destination added after it gets a new rank: no dead mark, no parked attempts.
        delivery.begin_settle();
        assert!(delivery.settling.as_ref().unwrap().dead.is_empty());
    }
}
