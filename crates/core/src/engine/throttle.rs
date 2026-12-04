//! Rate limits on Stripe calls (design 7.1, decision 7).
//!
//! The general limit `api_rps` is split into a Live and a Background bucket; events
//! and account reads draw from their own bucket at `events_rps`. A request takes from
//! its own lane first, borrows from the other lane only while that lane has no waiter,
//! and otherwise waits on the engine clock for the earliest refill. Waiters within a
//! lane are served in arrival order. The background share is guaranteed only while a
//! background request is waiting: an idle lane's tokens may be borrowed.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use tokio::sync::Notify;

use crate::error::{PortError, PortErrorKind};
use crate::ids::AccountId;
use crate::ports::stripe::{
    EventPage, EventsRequest, ListRequest, Page, RetrieveRequest, Retrieved, StripeApi,
};
use crate::settings::Limits;
use crate::time::{Clock, Timestamp};

tokio::task_local! {
    /// The engine clock's reading at which a throttle last let a retrieve or list through
    /// on this task, inside a `stamped` scope.
    static STAMP: Cell<Option<Timestamp>>;
}

/// Runs `call`. With its result, the engine clock's reading at which a throttle let the
/// call's last request through on this task; `None` if the call passed no throttle.
/// The reading is only visible on the task that runs `call`: a request made on a
/// spawned task is not stamped.
pub async fn stamped<T>(call: impl Future<Output = T>) -> (T, Option<Timestamp>) {
    STAMP
        .scope(Cell::new(None), async {
            let out = call.await;
            (out, STAMP.with(Cell::get))
        })
        .await
}

/// What the throttle has seen of Stripe's answers, for the status snapshot.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ThrottleStats {
    pub last_ok_at: Option<Timestamp>,
    pub last_rate_limited_at: Option<Timestamp>,
    /// Set while a 429 blocks the buckets.
    pub blocked_until: Option<Timestamp>,
    /// Retrieve and list requests let through on the Live lane, whichever bucket gave
    /// the token.
    pub live_requests: u64,
    /// Retrieve and list requests let through on the Background lane, whichever bucket
    /// gave the token.
    pub background_requests: u64,
}

/// Which share of the general limit a request draws from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Live,
    Background,
}

impl Lane {
    fn index(self) -> usize {
        match self {
            Lane::Live => 0,
            Lane::Background => 1,
        }
    }

    fn other(self) -> Lane {
        match self {
            Lane::Live => Lane::Background,
            Lane::Background => Lane::Live,
        }
    }
}

/// What a request draws from.
#[derive(Debug, Clone, Copy)]
enum Draw {
    Lane(Lane),
    Events,
}

/// Wait used when Stripe says 429 without a `Retry-After`.
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(1);
/// Longest block a 429 can impose. A larger `Retry-After` is more likely a bad header
/// than a real instruction, and an unbounded one would overflow the timestamp.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
/// Floating-point slack when deciding a bucket holds a whole token.
const EPSILON: f64 = 1e-6;
/// Shortest sleep, so a rounding remainder never turns into a busy loop.
const MIN_WAIT: Duration = Duration::from_millis(1);
/// Longest sleep for a refill, so a bucket with no or a tiny rate is looked at again
/// rather than slept on for ever (borrowing may have become possible).
const MAX_WAIT: Duration = Duration::from_secs(1);

struct Bucket {
    rate: f64,
    capacity: f64,
    tokens: f64,
}

impl Bucket {
    /// Starts full.
    fn new(rate: f64) -> Self {
        let mut b = Self {
            rate: 0.0,
            capacity: 0.0,
            tokens: f64::MAX,
        };
        b.set_rate(rate);
        b
    }

    /// A burst of one second of the rate, at least one token. A lane with a rate of 0
    /// (a share of 0 or 1) holds nothing: it can only borrow.
    fn set_rate(&mut self, rate: f64) {
        self.rate = rate;
        self.capacity = if rate > 0.0 { rate.max(1.0) } else { 0.0 };
        self.tokens = self.tokens.min(self.capacity);
    }

    fn refill(&mut self, secs: f64) {
        self.tokens = (self.tokens + self.rate * secs).min(self.capacity);
    }

    fn ready(&self) -> bool {
        self.tokens >= 1.0 - EPSILON
    }

    fn take(&mut self) {
        self.tokens -= 1.0;
    }

    /// At most `MAX_WAIT`; a bucket that never refills waits that long.
    fn until_ready(&self) -> Duration {
        if self.rate <= 0.0 {
            return MAX_WAIT;
        }
        let secs = ((1.0 - self.tokens) / self.rate).max(0.0);
        Duration::from_secs_f64(secs.min(MAX_WAIT.as_secs_f64()))
    }
}

/// A usable `api_rps` or `events_rps`: settings validation forbids zero or less, but
/// never panic on one.
fn sane(rate: f64) -> f64 {
    if rate.is_finite() && rate > 0.0 {
        rate
    } else {
        1.0
    }
}

/// Live, Background and events rates. The lanes split the general rate exactly, so
/// together they never exceed it; either may be 0.
fn rates(limits: &Limits) -> (f64, f64, f64) {
    let general = sane(limits.api_rps);
    let share = if limits.backfill_reserved_share.is_finite() {
        limits.backfill_reserved_share.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (
        general * (1.0 - share),
        general * share,
        sane(limits.events_rps),
    )
}

struct State {
    /// Indexed by `Lane::index`.
    lanes: [Bucket; 2],
    events: Bucket,
    /// Ids of the requests of each lane waiting for a token, in arrival order.
    queues: [VecDeque<u64>; 2],
    next_waiter: u64,
    refilled_at: Timestamp,
    /// Set by a 429: nothing is taken before then.
    blocked_until: Option<Timestamp>,
    /// When a call through the throttle last returned `Ok`.
    last_ok_at: Option<Timestamp>,
    /// When a call through the throttle last returned a 429.
    last_rate_limited_at: Option<Timestamp>,
    /// Requests let through per lane, indexed by `Lane::index`.
    requests: [u64; 2],
}

impl State {
    fn refill(&mut self, now: Timestamp) {
        if now <= self.refilled_at {
            return;
        }
        let secs = (now - self.refilled_at)
            .to_std()
            .map_or(0.0, |d| d.as_secs_f64());
        self.lanes.iter_mut().for_each(|b| b.refill(secs));
        self.events.refill(secs);
        self.refilled_at = now;
    }

    fn apply(&mut self, limits: &Limits) {
        let (live, background, events) = rates(limits);
        self.lanes[Lane::Live.index()].set_rate(live);
        self.lanes[Lane::Background.index()].set_rate(background);
        self.events.set_rate(events);
    }

    /// Takes a token, or says how long to wait before trying again.
    fn try_take(
        &mut self,
        draw: Draw,
        now: Timestamp,
        waiter: Option<u64>,
    ) -> Result<(), Duration> {
        if let Some(until) = self.blocked_until {
            if now < until {
                return Err((until - now).to_std().unwrap_or(MIN_WAIT).max(MIN_WAIT));
            }
            self.blocked_until = None;
        }
        let wait = match draw {
            Draw::Events => {
                if self.events.ready() {
                    self.events.take();
                    return Ok(());
                }
                self.events.until_ready()
            }
            Draw::Lane(lane) => {
                let (own, other) = (lane.index(), lane.other().index());
                // Only the longest-waiting request of a lane may take.
                if self.queues[own].front().is_some_and(|f| Some(*f) != waiter) {
                    return Err(self.lanes[own].until_ready().max(MIN_WAIT));
                }
                if self.lanes[own].ready() {
                    self.lanes[own].take();
                    self.requests[own] += 1;
                    return Ok(());
                }
                // Borrow only while the other lane has nobody waiting for its tokens.
                let may_borrow = self.queues[other].is_empty();
                if may_borrow && self.lanes[other].ready() {
                    self.lanes[other].take();
                    self.requests[own] += 1;
                    return Ok(());
                }
                let own_wait = self.lanes[own].until_ready();
                if may_borrow {
                    own_wait.min(self.lanes[other].until_ready())
                } else {
                    own_wait
                }
            }
        };
        Err(wait.max(MIN_WAIT))
    }
}

struct Shared {
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
    /// Wakes waiters to look again: new limits, or a lane stopped waiting.
    changed: Notify,
}

/// Holds a request's place in its lane's queue while alive, so a cancelled wait still
/// frees the place and lets the other lane borrow again.
struct Waiting {
    shared: Arc<Shared>,
    lane: Lane,
    id: u64,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut s = self.shared.state.lock().unwrap();
        s.queues[self.lane.index()].retain(|id| *id != self.id);
        drop(s);
        // The next in line may take now, and the other lane may borrow again.
        self.shared.changed.notify_waiters();
    }
}

/// Rate limits from `Limits`, enforced on the engine clock. Clones share state.
#[derive(Clone)]
pub struct Throttle {
    shared: Arc<Shared>,
}

impl Throttle {
    pub fn new(clock: Arc<dyn Clock>, limits: &Limits) -> Self {
        let (live, background, events) = rates(limits);
        let state = State {
            lanes: [Bucket::new(live), Bucket::new(background)],
            events: Bucket::new(events),
            queues: [VecDeque::new(), VecDeque::new()],
            next_waiter: 0,
            refilled_at: clock.now(),
            blocked_until: None,
            last_ok_at: None,
            last_rate_limited_at: None,
            requests: [0; 2],
        };
        Self {
            shared: Arc::new(Shared {
                clock,
                state: Mutex::new(state),
                changed: Notify::new(),
            }),
        }
    }

    /// Takes effect at once (design 8).
    pub fn set_limits(&self, limits: &Limits) {
        {
            let mut s = self.shared.state.lock().unwrap();
            // Tokens earned so far were earned at the old rates.
            s.refill(self.shared.clock.now());
            s.apply(limits);
        }
        self.shared.changed.notify_waiters();
    }

    /// What the throttle has seen of Stripe's answers so far.
    pub fn stats(&self) -> ThrottleStats {
        let now = self.shared.clock.now();
        let s = self.shared.state.lock().unwrap();
        ThrottleStats {
            last_ok_at: s.last_ok_at,
            last_rate_limited_at: s.last_rate_limited_at,
            blocked_until: s.blocked_until.filter(|until| *until > now),
            live_requests: s.requests[Lane::Live.index()],
            background_requests: s.requests[Lane::Background.index()],
        }
    }

    /// A `StripeApi` whose retrieve/list draw from `lane` and whose events/account draw
    /// from the events bucket.
    pub fn stripe(&self, inner: Arc<dyn StripeApi>, lane: Lane) -> Arc<dyn StripeApi> {
        Arc::new(Throttled {
            throttle: self.clone(),
            inner,
            lane,
        })
    }

    /// Waits on the clock until `draw` yields a token.
    async fn acquire(&self, draw: Draw) {
        let shared = &self.shared;
        let mut waiting: Option<Waiting> = None;
        loop {
            // Registered before looking, so a change between the look and the sleep
            // is not missed.
            let changed = shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let wait = {
                let mut s = shared.state.lock().unwrap();
                let now = shared.clock.now();
                s.refill(now);
                match s.try_take(draw, now, waiting.as_ref().map(|w| w.id)) {
                    Ok(()) => None,
                    Err(wait) => {
                        if let (None, Draw::Lane(lane)) = (&waiting, draw) {
                            let id = s.next_waiter;
                            s.next_waiter += 1;
                            s.queues[lane.index()].push_back(id);
                            waiting = Some(Waiting {
                                shared: shared.clone(),
                                lane,
                                id,
                            });
                        }
                        Some(wait)
                    }
                }
            };
            // The state lock is released here, before `waiting` can drop.
            let Some(wait) = wait else {
                return;
            };
            tokio::select! {
                () = shared.clock.sleep(wait) => {}
                () = &mut changed => {}
            }
        }
    }

    /// Notes the time of an `Ok` or a 429 for `stats`. A 429 blocks every bucket until
    /// `now + retry_after`, at most `MAX_RETRY_AFTER`, and empties them, so they refill
    /// from the block's end at their rates.
    fn observe<T>(&self, result: &Result<T, PortError>) {
        let now = self.shared.clock.now();
        let retry_after = match result {
            Ok(_) => {
                self.shared.state.lock().unwrap().last_ok_at = Some(now);
                return;
            }
            Err(PortError {
                kind: PortErrorKind::RateLimited { retry_after },
                ..
            }) => retry_after,
            Err(_) => return,
        };
        let pause = retry_after
            .unwrap_or(DEFAULT_RETRY_AFTER)
            .min(MAX_RETRY_AFTER);
        let until = chrono::Duration::from_std(pause)
            .ok()
            .and_then(|d| now.checked_add_signed(d))
            .unwrap_or(Timestamp::MAX_UTC);
        let mut s = self.shared.state.lock().unwrap();
        s.last_rate_limited_at = Some(now);
        let until = s.blocked_until.map_or(until, |b| b.max(until));
        s.blocked_until = Some(until);
        // Every bucket ramps up from empty at the block's end: tokens earned during
        // the block would all go at once there, and likely bring the next 429.
        s.lanes.iter_mut().for_each(|b| b.tokens = 0.0);
        s.events.tokens = 0.0;
        s.refilled_at = s.refilled_at.max(until);
    }
}

struct Throttled {
    throttle: Throttle,
    inner: Arc<dyn StripeApi>,
    lane: Lane,
}

impl Throttled {
    async fn call<T>(
        &self,
        draw: Draw,
        stamp: bool,
        f: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        self.throttle.acquire(draw).await;
        if stamp {
            // Outside a `stamped` scope there is no cell and nothing is set.
            let now = self.throttle.shared.clock.now();
            let _ = STAMP.try_with(|cell| cell.set(Some(now)));
        }
        let result = f.await;
        self.throttle.observe(&result);
        result
    }
}

#[async_trait]
impl StripeApi for Throttled {
    async fn account(&self) -> Result<AccountId, PortError> {
        self.call(Draw::Events, false, self.inner.account()).await
    }

    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError> {
        self.call(Draw::Lane(self.lane), true, self.inner.retrieve(req))
            .await
    }

    async fn list(&self, req: &ListRequest) -> Result<Page, PortError> {
        self.call(Draw::Lane(self.lane), true, self.inner.list(req))
            .await
    }

    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        self.call(Draw::Events, false, self.inner.events(req)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::error::PortErrorKind;
    use crate::fakes::{FakeClock, FakeStripe};
    use crate::ids::{ApiVersion, EntityType, Scope};
    use crate::ports::stripe::EventStream;
    use crate::rules::testutil::t;
    use crate::time::Timestamp;

    const STEP: Duration = Duration::from_millis(10);

    fn limits(api_rps: f64, share: f64) -> Limits {
        Limits {
            api_rps,
            events_rps: 5.0,
            backfill_reserved_share: share,
            worker_concurrency: 8,
        }
    }

    struct World {
        clock: FakeClock,
        stripe: FakeStripe,
        throttle: Throttle,
    }

    impl World {
        fn new(limits: &Limits) -> Self {
            let clock = FakeClock::new(t(0));
            let throttle = Throttle::new(Arc::new(clock.clone()), limits);
            Self {
                clock,
                stripe: FakeStripe::new(AccountId("acct_p".into())),
                throttle,
            }
        }

        fn lane(&self, lane: Lane) -> Arc<dyn StripeApi> {
            self.throttle.stripe(Arc::new(self.stripe.clone()), lane)
        }

        fn since(&self, start: Timestamp) -> Duration {
            (self.clock.now() - start).to_std().unwrap()
        }
    }

    fn retrieve(id: &str) -> RetrieveRequest {
        RetrieveRequest {
            scope: Scope::Platform,
            kind: EntityType::Customer,
            id: id.into(),
            api_version: ApiVersion("2025-01-01".into()),
        }
    }

    fn events() -> EventsRequest {
        EventsRequest {
            scope: Scope::Platform,
            stream: EventStream::V1,
            created_gte: None,
            cursor: None,
            limit: 10,
        }
    }

    /// Let every ready task run.
    async fn settle() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    /// The driver: advance the clock `STEP` at a time, letting the tasks run, until
    /// `done` holds. Returns the fake time spent; panics after `max`.
    async fn drive(clock: &FakeClock, max: Duration, done: impl Fn() -> bool) -> Duration {
        let start = clock.now();
        let steps = max.as_millis() / STEP.as_millis();
        for _ in 0..=steps {
            settle().await;
            if done() {
                return (clock.now() - start).to_std().unwrap();
            }
            clock.advance(STEP);
        }
        panic!("not done within {max:?}");
    }

    /// `workers` tasks that each retrieve in a loop (bounded), recording when each
    /// call finished.
    fn load(
        api: &Arc<dyn StripeApi>,
        clock: &FakeClock,
        workers: usize,
        done: &Arc<Mutex<Vec<Timestamp>>>,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        (0..workers)
            .map(|w| {
                let (api, clock, done) = (api.clone(), clock.clone(), done.clone());
                tokio::spawn(async move {
                    for i in 0..10_000 {
                        api.retrieve(&retrieve(&format!("cus_{w}_{i}")))
                            .await
                            .unwrap();
                        done.lock().unwrap().push(clock.now());
                    }
                })
            })
            .collect()
    }

    /// How many of `done` finished in `(from, to]` seconds after t(0).
    fn finished_between(done: &Arc<Mutex<Vec<Timestamp>>>, from: i64, to: i64) -> usize {
        done.lock()
            .unwrap()
            .iter()
            .filter(|at| **at > t(from) && **at <= t(to))
            .count()
    }

    #[tokio::test]
    async fn waiters_in_a_lane_are_served_in_arrival_order() {
        let w = World::new(&limits(1.0, 0.0));
        let live = w.lane(Lane::Live);
        // The burst token.
        live.retrieve(&retrieve("cus_burst")).await.unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut calls = Vec::new();
        for i in 0..5 {
            let (live, order) = (live.clone(), order.clone());
            calls.push(tokio::spawn(async move {
                live.retrieve(&retrieve(&format!("cus_{i}"))).await.unwrap();
                order.lock().unwrap().push(i);
            }));
            // Each is waiting before the next starts.
            settle().await;
        }
        drive(&w.clock, Duration::from_secs(10), || {
            order.lock().unwrap().len() == 5
        })
        .await;
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3, 4]);
        for c in calls {
            c.await.unwrap();
        }
    }

    #[test]
    fn only_the_longest_waiting_request_of_a_lane_may_take() {
        let w = World::new(&limits(10.0, 0.0));
        let mut s = w.throttle.shared.state.lock().unwrap();
        s.queues[Lane::Live.index()].extend([1, 2]);
        let draw = Draw::Lane(Lane::Live);
        // The bucket is full, yet a newcomer and the second in line must wait.
        assert!(s.try_take(draw, t(0), None).is_err());
        assert!(s.try_take(draw, t(0), Some(2)).is_err());
        assert!(s.try_take(draw, t(0), Some(1)).is_ok());
    }

    #[tokio::test]
    async fn live_calls_are_spaced_at_the_live_rate() {
        // api_rps 10, share 0.2: Live runs at 8/s. Background is kept busy so Live
        // cannot borrow its share, which would lift Live to 10/s.
        let w = World::new(&limits(10.0, 0.2));
        let live = w.lane(Lane::Live);
        // The burst: one second of the Live rate goes at once, on a frozen clock.
        // It goes first: idle Live tokens would otherwise flow to Background.
        for i in 0..8 {
            live.retrieve(&retrieve(&format!("cus_burst_{i}")))
                .await
                .unwrap();
        }
        let background = Arc::new(Mutex::new(Vec::new()));
        let bg = load(&w.lane(Lane::Background), &w.clock, 3, &background);
        settle().await;
        let finished = Arc::new(AtomicUsize::new(0));
        let calls: Vec<_> = (0..16)
            .map(|i| {
                let (live, finished) = (live.clone(), finished.clone());
                tokio::spawn(async move {
                    live.retrieve(&retrieve(&format!("cus_{i}"))).await.unwrap();
                    finished.fetch_add(1, Ordering::SeqCst);
                })
            })
            .collect();
        let start = w.clock.now();
        let spent = drive(&w.clock, Duration::from_secs(5), || {
            finished.load(Ordering::SeqCst) == 16
        })
        .await;
        assert!(
            spent >= Duration::from_millis(1950) && spent <= Duration::from_millis(2050),
            "16 Live calls at 8/s took {spent:?}"
        );
        assert_eq!(w.since(start), spent);
        for c in calls {
            c.await.unwrap();
        }
        bg.iter().for_each(|h| h.abort());
    }

    #[tokio::test]
    async fn background_keeps_its_share_under_live_load() {
        let w = World::new(&limits(10.0, 0.2));
        let live_done = Arc::new(Mutex::new(Vec::new()));
        let bg_done = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = load(&w.lane(Lane::Live), &w.clock, 8, &live_done);
        tasks.extend(load(&w.lane(Lane::Background), &w.clock, 3, &bg_done));
        drive(&w.clock, Duration::from_secs(7), || w.clock.now() >= t(6)).await;
        let bg = finished_between(&bg_done, 1, 6);
        assert!((9..=11).contains(&bg), "Background did {bg} in 5 s");
        let live = finished_between(&live_done, 1, 6);
        assert!((39..=41).contains(&live), "Live did {live} in 5 s");
        tasks.iter().for_each(|h| h.abort());
    }

    #[tokio::test]
    async fn idle_capacity_flows_to_the_other_lane() {
        let w = World::new(&limits(10.0, 0.2));
        let bg_done = Arc::new(Mutex::new(Vec::new()));
        let tasks = load(&w.lane(Lane::Background), &w.clock, 3, &bg_done);
        drive(&w.clock, Duration::from_secs(7), || w.clock.now() >= t(6)).await;
        let bg = finished_between(&bg_done, 1, 6);
        assert!((48..=52).contains(&bg), "Background did {bg} in 5 s");
        tasks.iter().for_each(|h| h.abort());
    }

    #[tokio::test]
    async fn a_429_pauses_every_bucket() {
        let w = World::new(&limits(10.0, 0.2));
        w.stripe.faults().fail_next(
            1,
            PortError::new(
                PortErrorKind::RateLimited {
                    retry_after: Some(Duration::from_secs(3)),
                },
                "slow down",
            ),
        );
        let err = w
            .lane(Lane::Background)
            .retrieve(&retrieve("cus_0"))
            .await
            .unwrap_err();
        assert!(matches!(err.kind, PortErrorKind::RateLimited { .. }));
        assert!(w.stripe.requests().is_empty());

        let start = w.clock.now();
        let live = w.lane(Lane::Live);
        let a = tokio::spawn(async move { live.retrieve(&retrieve("cus_1")).await });
        let ev = w.lane(Lane::Live);
        let b = tokio::spawn(async move { ev.events(&events()).await });
        let stripe = w.stripe.clone();
        let spent = drive(&w.clock, Duration::from_secs(5), || {
            !stripe.requests().is_empty()
        })
        .await;
        // The buckets ramp from empty at the block's end: Live's first token comes
        // 1/8 s later, the events bucket's 1/5 s later.
        assert!(
            spent >= Duration::from_millis(3125) && spent <= Duration::from_millis(3150),
            "the first call after the 429 reached Stripe after {spent:?}"
        );
        drive(&w.clock, Duration::from_secs(1), || {
            w.stripe.requests().len() == 2
        })
        .await;
        assert!(w.since(start) <= Duration::from_millis(3220));
        a.await.unwrap().unwrap();
        b.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn stats_show_the_last_ok_and_the_last_429() {
        let w = World::new(&limits(10.0, 0.2));
        assert_eq!(w.throttle.stats(), ThrottleStats::default());
        let live = w.lane(Lane::Live);
        live.retrieve(&retrieve("cus_0")).await.unwrap();
        assert_eq!(w.throttle.stats().last_ok_at, Some(t(0)));

        w.clock.advance(Duration::from_secs(1));
        w.stripe.faults().fail_next(
            1,
            PortError::new(
                PortErrorKind::RateLimited {
                    retry_after: Some(Duration::from_secs(3)),
                },
                "slow down",
            ),
        );
        live.retrieve(&retrieve("cus_1")).await.unwrap_err();
        assert_eq!(
            w.throttle.stats(),
            ThrottleStats {
                last_ok_at: Some(t(0)),
                last_rate_limited_at: Some(t(1)),
                blocked_until: Some(t(4)),
                live_requests: 2,
                background_requests: 0,
            }
        );
        // After the block, another error is neither an ok nor a 429.
        w.clock.advance(Duration::from_secs(4));
        w.stripe
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::Unavailable, "down"));
        live.retrieve(&retrieve("cus_2")).await.unwrap_err();
        assert_eq!(
            w.throttle.stats(),
            ThrottleStats {
                last_ok_at: Some(t(0)),
                last_rate_limited_at: Some(t(1)),
                blocked_until: None,
                live_requests: 3,
                background_requests: 0,
            }
        );
    }

    #[tokio::test]
    async fn the_end_of_a_429_block_releases_no_burst() {
        // api_rps 10: Live 8/s, and Background idle, so Live can borrow up to 10/s.
        let w = World::new(&limits(10.0, 0.2));
        w.stripe.faults().fail_next(
            1,
            PortError::new(
                PortErrorKind::RateLimited {
                    retry_after: Some(Duration::from_secs(3)),
                },
                "slow down",
            ),
        );
        let live = w.lane(Lane::Live);
        live.retrieve(&retrieve("cus_0")).await.unwrap_err();
        let done = Arc::new(Mutex::new(Vec::new()));
        let tasks = load(&live, &w.clock, 10, &done);
        drive(&w.clock, Duration::from_secs(6), || {
            w.clock.now() >= t(4) + chrono::Duration::milliseconds(500)
        })
        .await;
        assert!(
            done.lock().unwrap().iter().all(|at| *at >= t(3)),
            "blocked until t(3)"
        );
        // At up to 10/s from empty: about 2 in the first 200 ms, never the 10 that a
        // full second of tokens would release at once.
        let first = done
            .lock()
            .unwrap()
            .iter()
            .filter(|at| **at <= t(3) + chrono::Duration::milliseconds(200))
            .count();
        assert!(
            first <= 3,
            "{first} calls in the first 200 ms after the block"
        );
        let second = finished_between(&done, 3, 4);
        assert!(
            (9..=11).contains(&second),
            "{second} calls in the first second after the block"
        );
        tasks.iter().for_each(|h| h.abort());
    }

    #[tokio::test]
    async fn a_cancelled_waiter_stops_counting() {
        let w = World::new(&limits(1.0, 0.5));
        let background = w.lane(Lane::Background);
        // Drains both buckets: its own token, then the idle Live token.
        background.retrieve(&retrieve("cus_a")).await.unwrap();
        background.retrieve(&retrieve("cus_b")).await.unwrap();
        let waiter = tokio::spawn(async move { background.retrieve(&retrieve("cus_c")).await });
        settle().await;
        assert_eq!(
            w.throttle
                .shared
                .state
                .lock()
                .unwrap()
                .queues
                .each_ref()
                .map(|q| q.len()),
            [0, 1]
        );
        waiter.abort();
        settle().await;
        assert_eq!(
            w.throttle
                .shared
                .state
                .lock()
                .unwrap()
                .queues
                .each_ref()
                .map(|q| q.len()),
            [0, 0]
        );
    }

    #[tokio::test]
    async fn a_zero_share_never_exceeds_the_total_rate() {
        // share 0: Background has no rate of its own; share 1: Live has none.
        for (share, saturated, starved) in [
            (0.0, Lane::Live, Lane::Background),
            (1.0, Lane::Background, Lane::Live),
        ] {
            // Saturating demand on the lane that owns the whole rate, plus demand on
            // the other: together they get at most api_rps.
            let w = World::new(&limits(10.0, share));
            let busy_done = Arc::new(Mutex::new(Vec::new()));
            let other_done = Arc::new(Mutex::new(Vec::new()));
            let mut tasks = load(&w.lane(saturated), &w.clock, 8, &busy_done);
            tasks.extend(load(&w.lane(starved), &w.clock, 3, &other_done));
            drive(&w.clock, Duration::from_secs(7), || w.clock.now() >= t(6)).await;
            let total = finished_between(&busy_done, 1, 6) + finished_between(&other_done, 1, 6);
            assert!(
                (49..=51).contains(&total),
                "share {share}: {total} calls in 5 s at api_rps 10"
            );
            tasks.iter().for_each(|h| h.abort());

            // Alone, the lane without a rate still completes by borrowing.
            let w = World::new(&limits(10.0, share));
            let done = Arc::new(Mutex::new(Vec::new()));
            let tasks = load(&w.lane(starved), &w.clock, 3, &done);
            drive(&w.clock, Duration::from_secs(7), || w.clock.now() >= t(6)).await;
            let alone = finished_between(&done, 1, 6);
            assert!(
                (49..=51).contains(&alone),
                "share {share}: {starved:?} alone did {alone} in 5 s"
            );
            tasks.iter().for_each(|h| h.abort());
        }
    }

    #[tokio::test]
    async fn an_absurd_retry_after_is_capped_not_a_panic() {
        for retry_after in [Duration::from_secs(u64::MAX), Duration::MAX] {
            let w = World::new(&limits(10.0, 0.2));
            w.stripe.faults().fail_next(
                1,
                PortError::new(
                    PortErrorKind::RateLimited {
                        retry_after: Some(retry_after),
                    },
                    "slow down",
                ),
            );
            let live = w.lane(Lane::Live);
            let err = live.retrieve(&retrieve("cus_0")).await.unwrap_err();
            assert!(matches!(err.kind, PortErrorKind::RateLimited { .. }));
            let call = tokio::spawn(async move { live.retrieve(&retrieve("cus_1")).await });
            settle().await;
            w.clock.advance(Duration::from_secs(3599));
            settle().await;
            assert!(w.stripe.requests().is_empty(), "still blocked before 1 h");
            w.clock.advance(Duration::from_secs(1));
            settle().await;
            // The block is over; Live ramps from empty, a token every 1/8 s.
            w.clock.advance(Duration::from_millis(125));
            settle().await;
            assert_eq!(w.stripe.requests(), ["retrieve customer cus_1"]);
            call.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn new_limits_apply_at_once() {
        let slow = Limits {
            events_rps: 1.0,
            ..limits(1.0, 0.2)
        };
        let w = World::new(&slow);
        let live = w.lane(Lane::Live);
        // The Live burst, then the idle Background token.
        live.retrieve(&retrieve("cus_a")).await.unwrap();
        live.retrieve(&retrieve("cus_b")).await.unwrap();
        let l = live.clone();
        let waiting = tokio::spawn(async move { l.retrieve(&retrieve("cus_c")).await });
        drive(&w.clock, Duration::from_secs(1), || {
            w.clock.now() >= t(0) + chrono::Duration::milliseconds(100)
        })
        .await;
        assert!(!waiting.is_finished(), "at 1/s the third call waits");

        w.throttle.set_limits(&limits(100.0, 0.2));
        let spent = drive(&w.clock, Duration::from_secs(2), || waiting.is_finished()).await;
        assert!(
            spent <= Duration::from_millis(50),
            "the waiting call took {spent:?} more"
        );
        waiting.await.unwrap().unwrap();

        let finished = Arc::new(AtomicUsize::new(0));
        for i in 0..20 {
            let (live, finished) = (live.clone(), finished.clone());
            tokio::spawn(async move {
                live.retrieve(&retrieve(&format!("cus_{i}"))).await.unwrap();
                finished.fetch_add(1, Ordering::SeqCst);
            });
        }
        let spent = drive(&w.clock, Duration::from_secs(30), || {
            finished.load(Ordering::SeqCst) == 20
        })
        .await;
        assert!(
            spent <= Duration::from_millis(500),
            "20 calls at 100/s took {spent:?}"
        );
    }
}
