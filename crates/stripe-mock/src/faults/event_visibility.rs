//! The event faults (spec 10): visibility lag, late tail, same-second shuffle and retention.
//! They change when an event is listed and where, never the event itself or its webhooks.
//!
//! - **Visibility.** `visible_at = created + lag (+ tail)`: the lag drawn from
//!   `events.visibility_lag`, the tail, with `events.late_tail.probability`, uniform in whole
//!   milliseconds from `min` to `max`. A snapshot event and its thin twin are one record, so
//!   they share both.
//! - **Retention.** Always on: an event is listed while `created > now - retention`, the
//!   setting in force at the request (a change applies to every event at once). Generated
//!   history older than that is never listed.
//! - **Shuffle.** With `events.same_second_shuffle`, events of one scope sharing a `created`
//!   second order by a drawn tiebreak in `/v1/events`, and sharing a millisecond in
//!   `/v2/core/events`; so a snapshot event and its twin can order differently among their
//!   neighbours (two events of one second but different milliseconds keep `created` order
//!   on `/v2/`).
//! - **Draws.** Per event, never per read: `draw` names each fault's stream by the event's
//!   scope and its place among that scope's events (from 1), so the values are a pure
//!   function of the seed and the event's own scope's history, the same for every read, both
//!   APIs, and every mock of the seed whatever other scopes do (as the request faults draw
//!   per scope).
//! - **Stored once.** An event's `visible_at` and tiebreak are drawn under the settings in
//!   force when it was created and kept (`EventIndex`): changing the settings applies to
//!   events created afterwards. Its order key is fixed with them, so a cursor never moves.
//! - **Log.** When an event is stored: a `LateTail` record when its tail fired, and a
//!   `Shuffle` record when it lists below an event of its scope created before it in its
//!   second (or millisecond on `/v2/`), i.e. its position differs from timeline order. Once
//!   per event, in timeline order, whatever reads it, and before the call that created the
//!   event returns (`EventIndex` says when events are stored). The stamp is the event's
//!   `created`, raised, as every stamp, to the last record's when that is later: in virtual
//!   mode it never is (a request's record is stamped with the world's time, which no later
//!   event precedes); in wall mode a request can stamp the time real time has reached before
//!   the world catches up, and an event the catch-up then creates is stamped with that time.
//!   A plain lag is not logged.
//! - **For `settle`.** `visible_at = created + lag + tail`, the lag's cap and the tail's `max`
//!   each at most `MAX_EVENT_DELAY`, drawn and stored when the event is created: settling
//!   must wait for the latest stored `visible_at` (`EventIndex::latest_visible_at`), not for
//!   the delays the settings now in force allow, which may have been lowered since.

use std::collections::{BTreeSet, HashMap};
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::{
    AccountId, Distribution, EventRecord, RngStreams, SimRng, SimTime, World,
};
use serde::{Deserialize, Serialize};

use crate::events::served_at;
use crate::faults::{FaultKind, Faults};

/// The most `events.visibility_lag` may reach (its cap) and the most `events.late_tail.max`,
/// in simulated time. A late event models one listed minutes late (E.2: 30 s to 10 min);
/// `settle` waits out the largest delay, so the bound keeps it short.
pub const MAX_EVENT_DELAY: Duration = Duration::from_secs(3600);

/// The event faults' settings (spec 12.3, the `[events]` block). Every fault is off by
/// default; retention is always on.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(from = "crate::config::EventsToml")]
pub struct EventsConfig {
    /// The delay from an event's `created` to its first listing, drawn per event; `None`
    /// lists it at once. Its cap is at most `MAX_EVENT_DELAY`.
    pub visibility_lag: Option<Distribution>,
    /// A share of events listed late, after the lag.
    pub late_tail: Option<LateTail>,
    /// Events of one scope sharing a `created` second (`/v1/events`) or millisecond
    /// (`/v2/core/events`) list in a random, stable order rather than in timeline order.
    pub same_second_shuffle: bool,
    /// Events older than this are no longer listed; at least 1 ms. 30 days by default.
    pub retention: Duration,
}

impl Default for EventsConfig {
    fn default() -> EventsConfig {
        EventsConfig {
            visibility_lag: None,
            late_tail: None,
            same_second_shuffle: false,
            retention: Duration::from_secs(30 * 86_400),
        }
    }
}

/// The late tail: with `probability`, drawn per event, the event is listed a further delay
/// uniform in whole milliseconds from `min` to `max` after its lag.
#[derive(Clone, Debug, PartialEq)]
pub struct LateTail {
    /// In 0..=1.
    pub probability: f64,
    /// At most `max`.
    pub min: Duration,
    /// At most `MAX_EVENT_DELAY`.
    pub max: Duration,
}

impl EventsConfig {
    /// Checks the values; the error is the TOML key path and a message.
    pub(crate) fn check(&self) -> Result<(), (String, String)> {
        let fail = |key: &str, message: String| Err((key.to_string(), message));
        let EventsConfig {
            visibility_lag,
            late_tail,
            same_second_shuffle: _,
            retention,
        } = self;
        if let Some(lag) = visibility_lag
            && lag.cap() > MAX_EVENT_DELAY
        {
            return fail(
                "events.visibility_lag",
                format!(
                    "its cap must be at most {MAX_EVENT_DELAY:?} of simulated time, got {:?}",
                    lag.cap()
                ),
            );
        }
        if let Some(LateTail {
            probability,
            min,
            max,
        }) = late_tail
        {
            if !(0.0..=1.0).contains(probability) {
                return fail(
                    "events.late_tail.probability",
                    format!("must be between 0 and 1, got {probability}"),
                );
            }
            if *max > MAX_EVENT_DELAY {
                return fail(
                    "events.late_tail.max",
                    format!("must be at most {MAX_EVENT_DELAY:?}, got {max:?}"),
                );
            }
            if min > max {
                return fail(
                    "events.late_tail.min",
                    format!("must be at most max ({max:?}), got {min:?}"),
                );
            }
        }
        if *retention < Duration::from_millis(1) {
            return fail(
                "events.retention",
                format!("must be at least 1ms, got {retention:?}"),
            );
        }
        Ok(())
    }
}

/// How an event's draws are named: `mock/events/<fault>/<scope>/<n>`, `n` being the event's
/// place among its own scope's events (from 1, counted by `EventIndex::scan`). Unique per
/// event: one scope's events have distinct `n`, and the scope is in the name. Independent of
/// other scopes: their events never change a scope's `n`. Each fault has its own name, so
/// one fault's setting never changes another's draws, and the prefix is not the request
/// faults' `mock/faults/`, so no event draw is a request's.
fn draw(seed: u64, fault: &str, rec: &EventRecord, n: u64) -> SimRng {
    RngStreams::new(seed).stream(&format!("mock/events/{fault}/{}/{n}", rec.scope.as_str()))
}

/// The draw names.
const LAG: &str = "visibility_lag";
const TAIL: &str = "late_tail";
const TAIL_LENGTH: &str = "late_tail_length";
const TIEBREAK: &str = "tiebreak";

/// The tiebreak of an event stored with the shuffle off: above every drawn one, so such an
/// event lists newest of its second (as in timeline order) and never below an earlier one.
const UNSHUFFLED: u64 = u64::MAX;

/// The event's lag and, if the tail fires for it, its tail, drawn under `cfg`; `n` is its
/// place in its scope.
fn delays(
    cfg: &EventsConfig,
    seed: u64,
    rec: &EventRecord,
    n: u64,
) -> (Duration, Option<Duration>) {
    let lag = cfg
        .visibility_lag
        .as_ref()
        .map_or(Duration::ZERO, |d| d.sample(&mut draw(seed, LAG, rec, n)));
    let tail = cfg.late_tail.as_ref().and_then(|t| {
        if !(t.probability > 0.0 && draw(seed, TAIL, rec, n).chance(t.probability)) {
            return None;
        }
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let length = draw(seed, TAIL_LENGTH, rec, n).range(ms(t.min)..=ms(t.max));
        Some(Duration::from_millis(length))
    });
    (lag, tail)
}

/// When the event, the `n`th of its scope, is first listed under `cfg`:
/// `created + lag (+ tail)`.
pub(crate) fn visible_at(cfg: &EventsConfig, seed: u64, rec: &EventRecord, n: u64) -> SimTime {
    let (lag, tail) = delays(cfg, seed, rec, n);
    rec.created.plus(lag + tail.unwrap_or_default())
}

/// The place of the event, the `n`th of its scope, among the events of its `created` second
/// (or millisecond) with the shuffle on: a uniform `u64`, the same for every read, both APIs
/// and every mock of `seed`.
pub(crate) fn tiebreak(seed: u64, rec: &EventRecord, n: u64) -> u64 {
    draw(seed, TIEBREAK, rec, n).range(0..=u64::MAX)
}

/// The events API a listing is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Api {
    /// `/v1/events`, rendered at this version: the events it can show (`served_at`).
    Snapshot(ApiVersion),
    /// `/v2/core/events`: the events with a thin twin.
    Thin,
}

/// The units `created` is ordered in, in milliseconds.
const SECOND: i64 = 1000;
const MILLISECOND: i64 = 1;

impl Api {
    /// The width of the unit `created` is ordered in: a second, or a millisecond.
    fn unit_ms(self) -> i64 {
        match self {
            Api::Snapshot(_) => SECOND,
            Api::Thin => MILLISECOND,
        }
    }
}

/// An event's position in a list's order: newest first is this key descending. `at` is
/// `created` in the API's unit (whole seconds for `/v1/events`, milliseconds for
/// `/v2/core/events`); within one unit, `tiebreak` (drawn with the shuffle on, `u64::MAX`
/// with it off), then the timeline ordinal. Fixed when the event is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Key {
    pub(crate) at: i64,
    pub(crate) tiebreak: u64,
    pub(crate) ordinal: u64,
}

impl Key {
    /// The key of `rec` in a list ordered by `created` in units of `unit_ms`.
    fn of(unit_ms: i64, rec: &EventRecord, tiebreak: u64) -> Key {
        Key {
            at: rec.created.0.div_euclid(unit_ms),
            tiebreak,
            ordinal: rec.ordinal,
        }
    }

    /// The last key of its unit: everything listed newer than `self` within the unit lies in
    /// `(self, self.unit_end()]`.
    fn unit_end(self) -> Key {
        Key {
            at: self.at,
            tiebreak: u64::MAX,
            ordinal: u64::MAX,
        }
    }
}

/// What is stored of an event when the mock first sees it.
struct Stored {
    visible_at: SimTime,
    tiebreak: u64,
}

/// One scope's events in each API's order: snapshot events in `v1`, those with a thin twin
/// in `v2`.
#[derive(Default)]
struct ScopeLists {
    v1: BTreeSet<Key>,
    v2: BTreeSet<Key>,
}

/// The event faults' state, behind the world lock: each event's stored `visible_at` and
/// tiebreak, and each scope's events in list order, so a list request reads its page from a
/// sorted index rather than sorting the timeline.
///
/// **When values are stored.** `scan` stores every event the world created since the last
/// scan, under the settings in force. It runs each time the world lock is taken
/// (`Shared::lock`, right after the clock's catch-up, so before anything the holder can
/// observe: both event APIs, their retrieves, the handle's timeline, webhook delivery) and
/// each time it is released (`SimGuard`'s drop), so the events a call created (`run`, `step`,
/// a pagination write) are stored, and their faults logged, before that call returns. The
/// world creates events only while its lock is held, and `MockStripe::update_faults` takes
/// the lock (so scans) before it puts new settings in place, under that same lock: every
/// event is stored under the settings in force when it was created, whichever request first
/// looks at it.
///
/// **Memory.** One `Stored` per event and both IDs of every event in `by_id`, never pruned
/// (expired events stay): bounded by, and small beside, the world's own event store.
pub(crate) struct EventIndex {
    seed: u64,
    /// By timeline ordinal, from 1.
    stored: Vec<Stored>,
    /// Snapshot and thin IDs, to the event's ordinal.
    by_id: HashMap<String, u64>,
    scopes: HashMap<AccountId, ScopeLists>,
    /// How many events each scope has: the next event's place in its scope, less one.
    counts: HashMap<AccountId, u64>,
    /// The latest `visible_at` stored.
    latest_visible_at: Option<SimTime>,
}

impl EventIndex {
    pub(crate) fn new(seed: u64) -> EventIndex {
        EventIndex {
            seed,
            stored: Vec::new(),
            by_id: HashMap::new(),
            scopes: HashMap::new(),
            counts: HashMap::new(),
            latest_visible_at: None,
        }
    }

    /// The latest `visible_at` of the events stored so far; `None` before the first. Every
    /// event is listed once the clock reaches it (unless it expired first): what `settle`
    /// waits for.
    #[cfg_attr(not(test), allow(dead_code))] // For `settle`, which is not built yet.
    pub(crate) fn latest_visible_at(&self) -> Option<SimTime> {
        self.latest_visible_at
    }

    /// Stores the events created since the last scan, under the event settings now in force,
    /// and logs the late tails and position-changing shuffles among them.
    pub(crate) fn scan(&mut self, world: &World, faults: &Faults) {
        let events = world.events();
        if self.stored.len() == events.len() {
            return;
        }
        let cfg = faults.events_config();
        for rec in &events[self.stored.len()..] {
            self.store(rec, &cfg, faults);
        }
    }

    fn store(&mut self, rec: &EventRecord, cfg: &EventsConfig, faults: &Faults) {
        debug_assert_eq!(rec.ordinal, self.stored.len() as u64 + 1);
        let count = self.counts.entry(rec.scope.clone()).or_insert(0);
        *count += 1;
        let n = *count;
        let visible_at = visible_at(cfg, self.seed, rec, n);
        self.latest_visible_at = self.latest_visible_at.max(Some(visible_at));
        let tiebreak = if cfg.same_second_shuffle {
            tiebreak(self.seed, rec, n)
        } else {
            UNSHUFFLED
        };
        self.stored.push(Stored {
            visible_at,
            tiebreak,
        });
        self.by_id.insert(rec.id.clone(), rec.ordinal);
        if let Some(thin) = &rec.thin_id {
            self.by_id.insert(thin.clone(), rec.ordinal);
        }
        let lists = self.scopes.entry(rec.scope.clone()).or_default();
        // Every event stored so far is earlier in the timeline, so one listed newer than this
        // one within its unit is one this event lists out of timeline order behind.
        let behind = |set: &mut BTreeSet<Key>, key: Key| {
            let n = set.range((Excluded(key), Included(key.unit_end()))).count();
            set.insert(key);
            n
        };
        let v1 = behind(&mut lists.v1, Key::of(SECOND, rec, tiebreak));
        let v2 = if rec.thin {
            behind(&mut lists.v2, Key::of(MILLISECOND, rec, tiebreak))
        } else {
            0
        };
        // The draws again, for the record: they are pure, so they are the ones just used.
        if let (lag, Some(tail)) = delays(cfg, self.seed, rec, n) {
            faults.record(
                rec.created,
                FaultKind::LateTail,
                &rec.id,
                format!(
                    "late tail {} ms after a lag of {} ms: listed from {}",
                    tail.as_millis(),
                    lag.as_millis(),
                    visible_at.rfc3339_millis()
                ),
            );
        }
        if v1 + v2 > 0 {
            faults.record(
                rec.created,
                FaultKind::Shuffle,
                &rec.id,
                format!(
                    "lists below {v1} earlier event(s) of its second on /v1/events and {v2} of \
                     its millisecond on /v2/core/events"
                ),
            );
        }
    }

    /// When the event is first listed, as stored. The event must have been scanned.
    pub(crate) fn visible_at(&self, rec: &EventRecord) -> SimTime {
        self.stored(rec).visible_at
    }

    fn stored(&self, rec: &EventRecord) -> &Stored {
        &self.stored[rec.ordinal as usize - 1]
    }

    /// The events `api` lists in `scope` now, `retention` being the setting now in force.
    pub(crate) fn listing<'a>(
        &'a self,
        world: &'a World,
        scope: &AccountId,
        api: Api,
        retention: Duration,
    ) -> Listing<'a> {
        let now = world.now();
        let keys = self.scopes.get(scope).map(|l| match api {
            Api::Snapshot(_) => &l.v1,
            Api::Thin => &l.v2,
        });
        Listing {
            world,
            index: self,
            keys,
            api,
            now,
            cutoff: now.minus(retention),
        }
    }
}

/// The events one API lists in one scope at one instant, in its order: the one question the
/// event handlers ask.
///
/// An event is listed when `visible_at <= now` and `created > now - retention`, and the API
/// shows it (a thin twin for `/v2/core/events`; a type and subject the rendered version has
/// for `/v1/events`). The order is `Key`'s, fixed per event, so a cursor is a position that
/// never moves: a pass by cursors never lists an event twice and never skips one listed
/// throughout the pass. An event that becomes visible late takes its place by `created`, so
/// it can appear behind a cursor a consumer has already passed.
///
/// Cost: a cursor or ID is found by a hash lookup; a page walks the scope's sorted keys from
/// the bound, skipping the events not listed now or not matching the request's filters, and
/// stops at the retention cutoff: `O(log n + walked)`, `walked` being the page (and one more,
/// to tell whether there is more) plus what it skips. A `/v2/` page with a cursor also walks
/// the other side of it until the first matching event, for `previous_page_url`; with a
/// selective filter (`types`, `object_id`) either walk can cross the scope's whole retention
/// window. Nothing is sorted per request. The index (`EventIndex`) keeps both IDs of every
/// event and is never pruned.
pub(crate) struct Listing<'a> {
    world: &'a World,
    index: &'a EventIndex,
    keys: Option<&'a BTreeSet<Key>>,
    api: Api,
    now: SimTime,
    /// `created` must be later than this.
    cutoff: SimTime,
}

impl<'a> Listing<'a> {
    /// Whether the event is listed: visible, inside retention, and shown by the API.
    fn is_listed(&self, rec: &EventRecord) -> bool {
        self.index.visible_at(rec) <= self.now
            && rec.created > self.cutoff
            && match self.api {
                Api::Snapshot(version) => served_at(rec, version),
                Api::Thin => rec.thin,
            }
    }

    fn record(&self, key: &Key) -> &'a EventRecord {
        &self.world.events()[key.ordinal as usize - 1]
    }

    /// The listed event of this scope whose ID (snapshot or thin, as the API names its
    /// events) is `id`, and its key; `None` if it is unknown, another scope's, not visible
    /// yet or expired.
    pub(crate) fn find(&self, id: &str) -> Option<(&'a EventRecord, Key)> {
        let ordinal = *self.index.by_id.get(id)?;
        let rec = &self.world.events()[ordinal as usize - 1];
        let named = match self.api {
            Api::Snapshot(_) => rec.id == id,
            Api::Thin => rec.thin_id.as_deref() == Some(id),
        };
        let key = Key::of(self.api.unit_ms(), rec, self.index.stored(rec).tiebreak);
        let ours = self.keys.is_some_and(|keys| keys.contains(&key));
        (named && ours && self.is_listed(rec)).then_some((rec, key))
    }

    /// The listed events older than `bound` (all, without one), newest first.
    pub(crate) fn older(
        &self,
        bound: Option<Key>,
    ) -> impl Iterator<Item = (&'a EventRecord, Key)> + use<'a, '_> {
        let unit = self.api.unit_ms();
        let cutoff = self.cutoff.0;
        self.keys
            .into_iter()
            .flat_map(move |keys| match bound {
                Some(b) => keys.range(..b),
                None => keys.range(..),
            })
            .rev()
            // A unit wholly at or before the cutoff holds only expired events, and so does
            // every older one.
            .take_while(move |k| k.at.saturating_add(1).saturating_mul(unit) - 1 > cutoff)
            .map(|k| (self.record(k), *k))
            .filter(|(rec, _)| self.is_listed(rec))
    }

    /// The listed events newer than `bound`, oldest first.
    pub(crate) fn newer(
        &self,
        bound: Key,
    ) -> impl Iterator<Item = (&'a EventRecord, Key)> + use<'a, '_> {
        self.keys
            .into_iter()
            .flat_map(move |keys| keys.range((Excluded(bound), Unbounded)))
            .map(|k| (self.record(k), *k))
            .filter(|(rec, _)| self.is_listed(rec))
    }
}

#[cfg(test)]
mod tests {
    use ductkit_stripe_world::Flow;

    use super::*;
    use crate::Config;
    use crate::handle::Shared;

    fn create(shared: &Shared) {
        let mut sim = shared.lock();
        let scope = sim.world.platform().clone();
        let flow = Flow::CreateCustomer {
            email: None,
            name: None,
        };
        sim.world.run(&scope, flow).unwrap();
    }

    /// The draws are the world's named-stream hash under `mock/events/<fault>/<scope>/<n>`,
    /// pinned; each fault draws from its own stream, so turning the tail on leaves the lag
    /// as it was; the `n`th event of another scope draws differently.
    #[test]
    fn draws_are_pinned_and_each_fault_has_its_own() {
        let shared = Shared::new(&Config::new(7, ApiVersion::Endive));
        create(&shared);
        let rec = shared.lock().world.events()[0].clone();
        assert_eq!(rec.ordinal, 1);
        let t = tiebreak(7, &rec, 1);
        assert_eq!(
            t,
            RngStreams::new(7)
                .stream("mock/events/tiebreak/acct_1PlatformMock000/1")
                .range(0..=u64::MAX)
        );
        assert_ne!(t, tiebreak(8, &rec, 1));
        assert_ne!(t, tiebreak(7, &rec, 2));
        let elsewhere = EventRecord {
            scope: AccountId::parse("acct_1Connected000001").unwrap(),
            ..rec.clone()
        };
        assert_ne!(t, tiebreak(7, &elsewhere, 1));
        let lag = EventsConfig {
            visibility_lag: Some(Distribution::Lognormal {
                median_ms: 200,
                p99_ms: 5_000,
                max_ms: 60_000,
            }),
            ..EventsConfig::default()
        };
        let lagged = visible_at(&lag, 7, &rec, 1);
        let mut rng =
            RngStreams::new(7).stream("mock/events/visibility_lag/acct_1PlatformMock000/1");
        let want = lag.visibility_lag.as_ref().unwrap().sample(&mut rng);
        assert_eq!(lagged, rec.created.plus(want));
        let tailed = EventsConfig {
            late_tail: Some(LateTail {
                probability: 1.0,
                min: Duration::from_secs(60),
                max: Duration::from_secs(60),
            }),
            ..lag.clone()
        };
        assert_eq!(
            visible_at(&tailed, 7, &rec, 1),
            lagged.plus(Duration::from_secs(60))
        );
        // Every fault off: listed at `created`, nothing drawn.
        assert_eq!(
            visible_at(&EventsConfig::default(), 7, &rec, 1),
            rec.created
        );
    }

    /// The index tracks the latest stored `visible_at`, under the settings each event was
    /// created with: lowering the lag later does not lower it.
    #[test]
    fn latest_visible_at_is_the_latest_stored() {
        let mut config = Config::new(7, ApiVersion::Endive);
        config.events.visibility_lag = Some(Distribution::Fixed { ms: 60_000 });
        let shared = Shared::new(&config);
        assert_eq!(shared.lock().events.latest_visible_at(), None);
        let t0 = shared.lock().world.now();
        create(&shared);
        let first = Some(t0.plus(Duration::from_secs(60)));
        assert_eq!(shared.lock().events.latest_visible_at(), first);
        {
            let sim = shared.lock();
            let mut events = shared.faults.config();
            events.events.visibility_lag = None;
            shared.faults.install(events);
            drop(sim);
        }
        shared
            .lock()
            .world
            .advance_to(t0.plus(Duration::from_secs(1)))
            .unwrap();
        create(&shared);
        assert_eq!(shared.lock().events.latest_visible_at(), first);
    }

    /// Retention cuts inside a second: `/v1/events` orders by whole seconds, and of two
    /// events of one second only the one after the cutoff is listed; an event exactly at the
    /// cutoff is not.
    #[test]
    fn retention_cuts_at_the_millisecond_inside_a_second() {
        let shared = Shared::new(&Config::new(7, ApiVersion::Endive));
        let t0 = shared.lock().world.now();
        assert_eq!(t0.0 % 1000, 0);
        create(&shared);
        shared
            .lock()
            .world
            .advance_to(t0.plus(Duration::from_millis(500)))
            .unwrap();
        create(&shared);
        let retention = Duration::from_secs(1);
        let listed = |at: i64, api: Api| -> Vec<u64> {
            let mut sim = shared.lock();
            sim.world.advance_to(SimTime(t0.0 + at)).unwrap();
            drop(sim);
            let sim = shared.lock();
            let scope = sim.world.platform().clone();
            let listing = sim.events.listing(&sim.world, &scope, api, retention);
            listing.older(None).map(|(r, _)| r.ordinal).collect()
        };
        let v1 = Api::Snapshot(ApiVersion::Endive);
        assert_eq!(listed(999, v1), [2, 1]);
        // The cutoff is t0: the first event, at exactly t0, is gone.
        assert_eq!(listed(1000, v1), [2]);
        assert_eq!(listed(1000, Api::Thin), [2]);
        assert_eq!(listed(1499, v1), [2]);
        assert_eq!(listed(1500, v1), Vec::<u64>::new());
        assert_eq!(listed(1500, Api::Thin), Vec::<u64>::new());
    }
}
