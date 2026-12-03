//! The lease keeper: acquires and renews the pipeline's lease, and publishes when the
//! instance may write (design rule 8, sections 7.5 and 9.1).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio::sync::{mpsc, watch};

use crate::engine::health::{Health, TaskName};
use crate::error::{PortError, PortErrorKind};
use crate::ids::{FencingToken, PipelineId};
use crate::ports::config::ConfigProvider;
use crate::ports::lock::{Lease, Lock};
use crate::rules::lease::{first_write_not_before, write_deadline};
use crate::settings::LeaseSettings;
use crate::time::{Clock, Timestamp};

/// Whether this instance holds the lease, and when it may write under it.
#[derive(Debug, Clone, PartialEq)]
pub enum LeaseStatus {
    Standby,
    Held {
        lease: Lease,
        writable_from: Timestamp,
        deadline: Timestamp,
    },
}

/// What a unit of work needs from the lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permit {
    pub token: FencingToken,
    pub deadline: Timestamp,
}

impl LeaseStatus {
    /// The token, if held and `writable_from <= now < deadline`.
    pub fn token_at(&self, now: Timestamp) -> Option<FencingToken> {
        self.permit_at(now).map(|permit| permit.token)
    }

    /// `Some` under the same condition as `token_at`.
    pub fn permit_at(&self, now: Timestamp) -> Option<Permit> {
        match self {
            LeaseStatus::Held {
                lease,
                writable_from,
                deadline,
            } if *writable_from <= now && now < *deadline => Some(Permit {
                token: lease.token,
                deadline: *deadline,
            }),
            _ => None,
        }
    }
}

/// The lease this keeper holds, as far as it knows. It may already be past its
/// deadline (published as `Standby`) while a renew can still win it back.
#[derive(Debug, Clone)]
struct Held {
    lease: Lease,
    writable_from: Timestamp,
    deadline: Timestamp,
    /// When the lease expires, on this engine's clock: the time before the last
    /// acquire or renew call plus the duration.
    expires: Timestamp,
    /// The lease duration last acquired or renewed with; bounds `release`.
    duration: Duration,
}

/// Keeps the pipeline's lease and publishes a `LeaseStatus`.
pub struct LeaseKeeper {
    lock: Arc<dyn Lock>,
    clock: Arc<dyn Clock>,
    pipeline: PipelineId,
    holder: String,
    status: watch::Sender<LeaseStatus>,
    held: Option<Held>,
    health: Option<Health>,
    give_ups: mpsc::UnboundedReceiver<FencingToken>,
    give_up: GiveUp,
}

/// Tells a keeper, running or not, to give up a token: see `LeaseKeeper::give_up`.
#[derive(Clone)]
pub struct GiveUp(mpsc::UnboundedSender<FencingToken>);

impl GiveUp {
    pub fn token(&self, token: FencingToken) {
        // A keeper that has ended holds nothing to give up.
        let _ = self.0.send(token);
    }
}

impl LeaseKeeper {
    pub fn new(
        lock: Arc<dyn Lock>,
        clock: Arc<dyn Clock>,
        pipeline: PipelineId,
        holder: String,
    ) -> Self {
        let (give_up, give_ups) = mpsc::unbounded_channel();
        Self {
            lock,
            clock,
            pipeline,
            holder,
            status: watch::channel(LeaseStatus::Standby).0,
            held: None,
            health: None,
            give_ups,
            give_up: GiveUp(give_up),
        }
    }

    /// Report lock errors and successes to `health`. Without one the keeper reports
    /// nowhere.
    pub fn with_health(mut self, health: Health) -> Self {
        self.health = Some(health);
        self
    }

    pub fn status(&self) -> watch::Receiver<LeaseStatus> {
        self.status.subscribe()
    }

    /// A handle that asks this keeper to give up a token, also once it runs.
    pub fn give_up_handle(&self) -> GiveUp {
        self.give_up.clone()
    }

    /// Stops using `token` if it is the one held: publishes `Standby` and forgets the
    /// lease without releasing it, so it is not renewed and expires. The next tick
    /// acquires again, which the lock refuses until the expiry; the new lease has a
    /// higher token and, as the old one was not released cleanly, its holder waits one
    /// margin before writing. For a token another writer has fenced (a session that
    /// ended `Fenced` while the lock still showed it held), and for a lease that must
    /// not be released cleanly because a write under it may still be in flight. The
    /// lock port has no call to end a lease uncleanly, so it is left to expire.
    pub fn give_up(&mut self, token: FencingToken) {
        if self.held.as_ref().is_some_and(|h| h.lease.token == token) {
            self.held = None;
            self.publish(LeaseStatus::Standby);
        }
    }

    /// Applies the give-ups sent through the handle so far.
    fn take_give_ups(&mut self) {
        while let Ok(token) = self.give_ups.try_recv() {
            self.give_up(token);
        }
    }

    /// One step. Takes the lease settings at call time (they apply at once, design 8).
    /// Returns how long to sleep before the next step.
    ///
    /// Do not cancel it: a lease granted during a dropped call is lost to an unclean
    /// expiry. Each lock call in it is bounded.
    ///
    /// A lock call that timed out may still have been granted. The keeper then gets
    /// `None` from `acquire` until that lease expires, and takes over after it as an
    /// unclean handover.
    pub async fn tick(&mut self, lease: &LeaseSettings) -> Duration {
        self.take_give_ups();
        match self.held.take() {
            None => self.acquire(lease).await,
            Some(held) => self.renew(held, lease).await,
        }
    }

    async fn acquire(&mut self, settings: &LeaseSettings) -> Duration {
        // The lease is timed on this engine's clock (design D3): the lock may run on
        // another clock, so its own `acquired_at` and `expires_at` are not used.
        let before = self.clock.now();
        let acquired = self
            .bounded(
                settings.duration / 10,
                self.lock
                    .acquire(&self.pipeline, &self.holder, settings.duration),
            )
            .await;
        let after = self.clock.now();
        match acquired {
            Ok(Some(lease)) => {
                self.report_ok(after);
                let expires = add(before, settings.duration);
                let held = Held {
                    writable_from: first_write_not_before(
                        after,
                        settings.margin,
                        lease.previous_released_cleanly,
                    ),
                    deadline: write_deadline(expires, settings.margin),
                    expires,
                    lease,
                    duration: settings.duration,
                };
                self.hold(held);
                self.until_deadline(settings.duration / 3)
            }
            Ok(None) => {
                self.report_ok(after);
                self.publish(LeaseStatus::Standby);
                settings.duration / 4
            }
            Err(e) => {
                self.report_error(after, &e);
                self.publish(LeaseStatus::Standby);
                settings.duration / 4
            }
        }
    }

    async fn renew(&mut self, mut held: Held, settings: &LeaseSettings) -> Duration {
        // A larger margin applies at once; the deadline never moves later without a
        // successful renew.
        held.deadline = held
            .deadline
            .min(write_deadline(held.expires, settings.margin));
        if self.clock.now() >= held.deadline {
            self.publish(LeaseStatus::Standby);
        } else {
            self.publish(held_status(&held));
        }
        // Past the deadline a renew can still win the lease back, so it gets the
        // full bound there.
        let before = self.clock.now();
        let bound = match (held.deadline - before).to_std() {
            Ok(left) if !left.is_zero() => left.min(settings.duration / 10),
            _ => settings.duration / 10,
        };
        let renewed = self
            .bounded(bound, self.lock.renew(&held.lease, settings.duration))
            .await;
        match renewed {
            Ok(lease) => {
                self.report_ok(self.clock.now());
                held.expires = add(before, settings.duration);
                held.deadline = write_deadline(held.expires, settings.margin);
                held.lease = lease;
                held.duration = settings.duration;
                self.hold(held);
                self.until_deadline(settings.duration / 3)
            }
            Err(e) if e.kind == PortErrorKind::Fenced => {
                // Taken over: not a failure of the lock. Try to take it back at once.
                self.publish(LeaseStatus::Standby);
                self.acquire(settings).await
            }
            Err(e) => {
                self.report_error(self.clock.now(), &e);
                // Keep trying; the published status stops work at the deadline.
                self.held = Some(held);
                self.until_deadline(settings.duration / 10)
            }
        }
    }

    fn report_ok(&self, at: Timestamp) {
        if let Some(health) = &self.health {
            health.ok(TaskName::LeaseKeeper, at);
        }
    }

    fn report_error(&self, at: Timestamp, error: &PortError) {
        if error.kind == PortErrorKind::Fenced {
            return;
        }
        if let Some(health) = &self.health {
            health.failed(TaskName::LeaseKeeper, at, error);
        }
    }

    /// `call`, or a `Timeout` error once `bound` has passed (design 7: the engine puts
    /// a timeout on every call). A timeout takes the same path as a transient error.
    async fn bounded<T>(
        &self,
        bound: Duration,
        call: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        crate::engine::bounded(&*self.clock, bound, "lock call", call).await
    }

    /// `sleep`, cut short so that a held lease gets a tick at its deadline.
    fn until_deadline(&self, sleep: Duration) -> Duration {
        let Some(held) = &self.held else {
            return sleep;
        };
        match (held.deadline - self.clock.now()).to_std() {
            Ok(left) if !left.is_zero() => sleep.min(left),
            _ => sleep,
        }
    }

    fn hold(&mut self, held: Held) {
        self.publish(held_status(&held));
        self.held = Some(held);
    }

    fn publish(&self, status: LeaseStatus) {
        self.status.send_if_modified(|current| {
            if *current == status {
                false
            } else {
                *current = status;
                true
            }
        });
    }

    /// `tick` in a loop until `shutdown` resolves, then `release`s a held lease.
    pub async fn run(
        mut self,
        settings: Arc<dyn ConfigProvider>,
        shutdown: impl Future<Output = ()> + Send,
    ) {
        tokio::pin!(shutdown);
        let mut last: Option<LeaseSettings> = None;
        loop {
            let read = tokio::select! {
                biased;
                _ = &mut shutdown => break,
                read = settings.current() => read,
            };
            if let Ok(current) = read {
                last = Some(current.settings.lease.clone());
            }
            // A tick is not cancelled by shutdown: a lease acquired mid-call would be
            // lost to an unclean expiry instead of released. Each lock call in it is
            // bounded, so shutdown waits at most one bound here and one in `release`.
            let next = match &last {
                Some(lease) => self.tick(lease).await,
                // No settings read yet: retry at a quarter of the default duration.
                None => LeaseSettings::default().duration / 4,
            };
            tokio::select! {
                biased;
                _ = &mut shutdown => break,
                // Acted on at the next tick, at once.
                Some(token) = self.give_ups.recv() => self.give_up(token),
                _ = self.clock.sleep(next) => {}
            }
        }
        // A give-up sent before the shutdown keeps the lease from a clean release.
        self.take_give_ups();
        self.release().await;
    }

    /// Stop work and hand the lease back. Publishes `Standby` before releasing.
    pub async fn release(&mut self) {
        self.publish(LeaseStatus::Standby);
        if let Some(held) = self.held.take() {
            // Ok even if the lease was lost; an error or a timeout only costs the next
            // holder a margin of waiting.
            let _ = self
                .bounded(held.duration / 10, self.lock.release(&held.lease))
                .await;
        }
    }
}

/// `at + duration`, saturating at the end of time.
fn add(at: Timestamp, duration: Duration) -> Timestamp {
    TimeDelta::from_std(duration)
        .ok()
        .and_then(|delta| at.checked_add_signed(delta))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

fn held_status(held: &Held) -> LeaseStatus {
    LeaseStatus::Held {
        lease: held.lease.clone(),
        writable_from: held.writable_from,
        deadline: held.deadline,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::testutil::finish;
    use crate::error::{PortError, PortErrorKind};
    use crate::fakes::{FakeClock, MemoryLock, StaticConfig};
    use crate::rules::testutil::t;
    use crate::settings::Settings;

    const S: fn(u64) -> Duration = Duration::from_secs;

    fn lease_settings() -> LeaseSettings {
        LeaseSettings {
            duration: S(30),
            margin: S(5),
        }
    }

    struct World {
        clock: FakeClock,
        lock: MemoryLock,
    }

    impl World {
        fn new() -> Self {
            let clock = FakeClock::new(t(0));
            let lock = MemoryLock::new(clock.clone());
            Self { clock, lock }
        }

        fn keeper(&self, holder: &str) -> LeaseKeeper {
            LeaseKeeper::new(
                Arc::new(self.lock.clone()),
                Arc::new(self.clock.clone()),
                PipelineId("p".into()),
                holder.into(),
            )
        }

        fn now(&self) -> Timestamp {
            self.clock.now()
        }

        /// Advance the clock to `t(seconds)`.
        fn at(&self, seconds: i64) {
            let d = t(seconds) - self.now();
            self.clock.advance(d.to_std().expect("time moves forward"));
        }
    }

    fn held(status: &LeaseStatus) -> (Lease, Timestamp, Timestamp) {
        match status {
            LeaseStatus::Held {
                lease,
                writable_from,
                deadline,
            } => (lease.clone(), *writable_from, *deadline),
            LeaseStatus::Standby => panic!("expected Held, got Standby"),
        }
    }

    #[tokio::test]
    async fn a_free_lock_is_taken_and_writable_after_a_clean_start() {
        let w = World::new();
        let mut k = w.keeper("a");
        let next = k.tick(&lease_settings()).await;
        assert_eq!(next, S(10));
        let status = k.status().borrow().clone();
        let (lease, writable_from, deadline) = held(&status);
        assert!(lease.previous_released_cleanly);
        assert_eq!(writable_from, lease.acquired_at);
        assert_eq!(deadline, lease.acquired_at + S(25));
        assert_eq!(status.token_at(w.now()), Some(lease.token));
    }

    #[tokio::test]
    async fn after_an_unclean_handover_the_new_holder_waits_one_margin() {
        let w = World::new();
        let mut a = w.keeper("a");
        a.tick(&lease_settings()).await;
        held(&a.status().borrow());
        // A never renews or releases; its lease expires.
        w.at(30);
        let mut b = w.keeper("b");
        assert_eq!(b.tick(&lease_settings()).await, S(10));
        let status = b.status().borrow().clone();
        let (lease, writable_from, deadline) = held(&status);
        assert!(!lease.previous_released_cleanly);
        assert_eq!(lease.acquired_at, t(30));
        assert_eq!(writable_from, lease.acquired_at + S(5));
        assert_eq!(deadline, t(55));
        assert_eq!(status.token_at(t(30)), None);
        assert_eq!(status.token_at(t(34)), None);
        assert_eq!(status.token_at(t(35)), Some(lease.token));
        assert_eq!(status.token_at(t(54)), Some(lease.token));
        assert_eq!(status.token_at(t(55)), None);
    }

    #[tokio::test]
    async fn renewals_keep_the_lease_and_move_the_deadline() {
        let w = World::new();
        let mut k = w.keeper("a");
        let mut token = None;
        for (second, deadline) in [(0, 25), (10, 35), (20, 45)] {
            w.at(second);
            assert_eq!(k.tick(&lease_settings()).await, S(10));
            let (lease, writable_from, d) = held(&k.status().borrow());
            assert_eq!(*token.get_or_insert(lease.token), lease.token);
            assert_eq!(writable_from, t(0));
            assert_eq!(lease.expires_at, t(second + 30));
            assert_eq!(d, t(deadline));
        }
    }

    #[tokio::test]
    async fn a_failing_renew_goes_to_standby_at_the_deadline() {
        let w = World::new();
        let mut k = w.keeper("a");
        k.tick(&lease_settings()).await;
        let (lease, _, _) = held(&k.status().borrow());
        w.lock
            .faults()
            .fail_next(100, PortError::new(PortErrorKind::Unavailable, "down"));

        for second in [10, 22] {
            w.at(second);
            assert_eq!(k.tick(&lease_settings()).await, S(3));
            let status = k.status().borrow().clone();
            let (l, _, deadline) = held(&status);
            assert_eq!(l, lease, "a failed renew changes nothing");
            assert_eq!(deadline, t(25), "the deadline never moves without a renew");
            assert_eq!(status.token_at(w.now()), Some(lease.token));
        }

        // duration / 10 would overshoot the deadline: tick at the deadline instead.
        w.at(23);
        assert_eq!(k.tick(&lease_settings()).await, S(2));
        assert!(matches!(*k.status().borrow(), LeaseStatus::Held { .. }));

        w.at(25);
        k.tick(&lease_settings()).await;
        assert_eq!(*k.status().borrow(), LeaseStatus::Standby);
        assert_eq!(k.status().borrow().token_at(w.now()), None);

        w.at(27);
        k.tick(&lease_settings()).await;
        assert_eq!(*k.status().borrow(), LeaseStatus::Standby);
    }

    #[tokio::test]
    async fn a_renew_just_past_the_deadline_wins_the_lease_back() {
        let w = World::new();
        let mut k = w.keeper("a");
        k.tick(&lease_settings()).await;
        let (lease, _, _) = held(&k.status().borrow());
        w.at(26);
        assert_eq!(k.tick(&lease_settings()).await, S(10));
        let (l, _, deadline) = held(&k.status().borrow());
        assert_eq!(l.token, lease.token);
        assert_eq!(deadline, t(51));
    }

    #[tokio::test]
    async fn a_larger_margin_shortens_the_deadline_at_once() {
        let w = World::new();
        let mut k = w.keeper("a");
        k.tick(&lease_settings()).await;
        w.lock
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::Unavailable, "down"));
        w.at(10);
        let wider = LeaseSettings {
            duration: S(30),
            margin: S(8),
        };
        k.tick(&wider).await;
        let (_, _, deadline) = held(&k.status().borrow());
        assert_eq!(deadline, t(22));
    }

    #[tokio::test]
    async fn a_taken_over_lease_is_fenced_to_standby() {
        let w = World::new();
        let mut a = w.keeper("a");
        a.tick(&lease_settings()).await;
        w.at(30);
        let mut b = w.keeper("b");
        b.tick(&lease_settings()).await;
        let (b_lease, _, _) = held(&b.status().borrow());

        w.at(31);
        let next = a.tick(&lease_settings()).await;
        assert_eq!(*a.status().borrow(), LeaseStatus::Standby);
        assert_eq!(next, Duration::from_millis(7500));
        // A's later ticks try to acquire and find B's lease.
        a.tick(&lease_settings()).await;
        assert_eq!(*a.status().borrow(), LeaseStatus::Standby);
        assert_eq!(held(&b.status().borrow()).0, b_lease);
    }

    #[tokio::test]
    async fn a_failing_acquire_stays_on_standby() {
        let w = World::new();
        w.lock
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::Timeout, "slow"));
        let mut k = w.keeper("a");
        assert_eq!(k.tick(&lease_settings()).await, Duration::from_millis(7500));
        assert_eq!(*k.status().borrow(), LeaseStatus::Standby);
        k.tick(&lease_settings()).await;
        held(&k.status().borrow());
    }

    #[tokio::test]
    async fn release_on_shutdown_is_a_clean_handover() {
        let w = World::new();
        let mut a = w.keeper("a");
        a.tick(&lease_settings()).await;
        w.at(10);
        a.release().await;
        assert_eq!(*a.status().borrow(), LeaseStatus::Standby);

        let mut b = w.keeper("b");
        b.tick(&lease_settings()).await;
        let (lease, writable_from, _) = held(&b.status().borrow());
        assert!(lease.previous_released_cleanly);
        assert_eq!(lease.acquired_at, t(10));
        assert_eq!(writable_from, lease.acquired_at);
    }

    /// A `MemoryLock` whose calls never return while `hang` is set.
    #[derive(Clone)]
    struct HangingLock {
        inner: MemoryLock,
        hang: Arc<std::sync::atomic::AtomicBool>,
    }

    impl HangingLock {
        fn hang(&self) {
            self.hang.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        async fn gate(&self) {
            if self.hang.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
        }
    }

    #[async_trait::async_trait]
    impl Lock for HangingLock {
        async fn acquire(
            &self,
            pipeline: &PipelineId,
            holder: &str,
            ttl: Duration,
        ) -> Result<Option<Lease>, PortError> {
            self.gate().await;
            self.inner.acquire(pipeline, holder, ttl).await
        }

        async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<Lease, PortError> {
            self.gate().await;
            self.inner.renew(lease, ttl).await
        }

        async fn release(&self, lease: &Lease) -> Result<(), PortError> {
            self.gate().await;
            self.inner.release(lease).await
        }
    }

    fn hanging(w: &World) -> (LeaseKeeper, HangingLock) {
        let lock = HangingLock {
            inner: w.lock.clone(),
            hang: Arc::default(),
        };
        let keeper = LeaseKeeper::new(
            Arc::new(lock.clone()),
            Arc::new(w.clock.clone()),
            PipelineId("p".into()),
            "a".into(),
        );
        (keeper, lock)
    }

    #[tokio::test]
    async fn a_hung_acquire_times_out_to_standby() {
        let w = World::new();
        let (mut k, lock) = hanging(&w);
        lock.hang();
        let task = tokio::spawn(async move {
            let next = k.tick(&lease_settings()).await;
            (k, next)
        });
        let (k, next) = finish(&w.clock, task, S(4)).await;
        assert_eq!(w.now(), t(3), "bounded by duration / 10");
        assert_eq!(
            next,
            Duration::from_millis(7500),
            "the transient-failure sleep"
        );
        assert_eq!(*k.status().borrow(), LeaseStatus::Standby);
    }

    #[tokio::test]
    async fn a_hung_renew_returns_by_the_deadline() {
        let w = World::new();
        let (mut k, lock) = hanging(&w);
        k.tick(&lease_settings()).await;
        let (lease, _, deadline) = held(&k.status().borrow());
        assert_eq!(deadline, t(25));
        lock.hang();
        w.at(23);
        let task = tokio::spawn(async move {
            k.tick(&lease_settings()).await;
            k
        });
        let mut k = finish(&w.clock, task, S(3)).await;
        assert_eq!(w.now(), t(25), "bounded by the time left to the deadline");
        let status = k.status().borrow().clone();
        assert_eq!(held(&status).0, lease, "a timed-out renew changes nothing");
        assert_eq!(status.token_at(w.now()), None, "past the deadline");

        // The next tick, still hung, goes to standby and still returns.
        let task = tokio::spawn(async move {
            k.tick(&lease_settings()).await;
            k
        });
        let k = finish(&w.clock, task, S(4)).await;
        assert_eq!(*k.status().borrow(), LeaseStatus::Standby);
    }

    #[tokio::test]
    async fn a_hung_release_returns() {
        let w = World::new();
        let (mut k, lock) = hanging(&w);
        k.tick(&lease_settings()).await;
        lock.hang();
        let task = tokio::spawn(async move {
            k.release().await;
            k
        });
        let k = finish(&w.clock, task, S(4)).await;
        assert_eq!(*k.status().borrow(), LeaseStatus::Standby);
    }

    #[tokio::test]
    async fn run_exits_promptly_on_shutdown_with_a_hung_lock() {
        let w = World::new();
        let config = StaticConfig::new(settings());
        let (keeper, lock) = hanging(&w);
        let rx = keeper.status();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(keeper.run(Arc::new(config), async move {
            let _ = stopped.await;
        }));
        advance_until(&w.clock, &rx, |s| matches!(s, LeaseStatus::Held { .. })).await;
        lock.hang();
        // Let a renew start and hang.
        w.clock.advance(S(10));
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        stop.send(()).unwrap();
        finish(&w.clock, task, S(7)).await;
        assert_eq!(*rx.borrow(), LeaseStatus::Standby);
    }

    fn settings() -> Settings {
        serde_json::from_value(serde_json::json!({
            "stripe": { "key": "env:STRIPE_KEY" },
            "lease": { "duration": "30s", "margin": "5s" },
            "mappings": {} }))
        .unwrap()
    }

    /// Advance the clock a second at a time, letting the keeper task run, until
    /// `done` holds for its status.
    async fn advance_until(
        clock: &FakeClock,
        rx: &watch::Receiver<LeaseStatus>,
        done: impl Fn(&LeaseStatus) -> bool,
    ) {
        for _ in 0..1000 {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            if done(&rx.borrow()) {
                return;
            }
            clock.advance(S(1));
        }
        panic!("condition never held; status {:?}", *rx.borrow());
    }

    #[tokio::test]
    async fn run_acquires_renews_and_releases_on_shutdown() {
        let w = World::new();
        let config = StaticConfig::new(settings());
        let keeper = w.keeper("a");
        let rx = keeper.status();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(keeper.run(Arc::new(config.clone()), async move {
            let _ = stopped.await;
        }));

        advance_until(&w.clock, &rx, |s| matches!(s, LeaseStatus::Held { .. })).await;
        let (first, _, _) = held(&rx.borrow());
        // Renews keep pushing the deadline out, under the same token.
        advance_until(
            &w.clock,
            &rx,
            |s| matches!(s, LeaseStatus::Held { lease, .. } if lease.expires_at > first.expires_at),
        )
        .await;
        let (renewed, _, _) = held(&rx.borrow());
        assert_eq!(renewed.token, first.token);
        assert!(config.fetches() >= 2, "settings are read on every tick");

        stop.send(()).unwrap();
        task.await.unwrap();
        assert_eq!(*rx.borrow(), LeaseStatus::Standby);
        let mut b = w.keeper("b");
        b.tick(&lease_settings()).await;
        let (lease, writable_from, _) = held(&b.status().borrow());
        assert!(lease.previous_released_cleanly);
        assert_eq!(writable_from, lease.acquired_at);
    }

    #[tokio::test]
    async fn a_lock_clock_ahead_of_the_engine_still_gives_a_writable_window() {
        let engine = FakeClock::new(t(0));
        let lock = MemoryLock::new(FakeClock::new(t(3600)));
        let mut k = LeaseKeeper::new(
            Arc::new(lock),
            Arc::new(engine.clone()),
            PipelineId("p".into()),
            "a".into(),
        );
        k.tick(&lease_settings()).await;
        let status = k.status().borrow().clone();
        let (lease, _, deadline) = held(&status);
        assert_eq!(status.token_at(engine.now()), Some(lease.token));
        assert_eq!(deadline, engine.now() + chrono::Duration::seconds(25));
    }

    #[tokio::test]
    async fn a_slow_grant_shortens_the_window() {
        let w = World::new();
        let mut k = w.keeper("a");
        w.lock.faults().hold();
        let task = tokio::spawn(async move {
            k.tick(&lease_settings()).await;
            k
        });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        w.clock.advance(S(2));
        w.lock.faults().release();
        let k = finish(&w.clock, task, S(1)).await;
        let (_, writable_from, deadline) = held(&k.status().borrow());
        assert_eq!(deadline, t(25));
        assert_eq!(writable_from, t(2));
    }

    #[tokio::test]
    async fn a_fenced_renew_acquires_again_in_the_same_tick() {
        let w = World::new();
        let mut a = w.keeper("a");
        a.tick(&lease_settings()).await;
        let (first, _, _) = held(&a.status().borrow());
        w.at(30);
        let mut b = w.keeper("b");
        b.tick(&lease_settings()).await;
        b.release().await;

        w.at(31);
        a.tick(&lease_settings()).await;
        let (lease, _, _) = held(&a.status().borrow());
        assert!(lease.token > first.token);
        assert_eq!(lease.holder, "a");
    }

    /// A lock that grants the lease in the inner lock and then never returns, while
    /// `hang` is set.
    struct GrantThenHang {
        inner: MemoryLock,
        hang: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl Lock for GrantThenHang {
        async fn acquire(
            &self,
            pipeline: &PipelineId,
            holder: &str,
            ttl: Duration,
        ) -> Result<Option<Lease>, PortError> {
            let granted = self.inner.acquire(pipeline, holder, ttl).await;
            if self.hang.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            granted
        }

        async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<Lease, PortError> {
            self.inner.renew(lease, ttl).await
        }

        async fn release(&self, lease: &Lease) -> Result<(), PortError> {
            self.inner.release(lease).await
        }
    }

    #[tokio::test]
    async fn a_grant_that_timed_out_is_recovered_after_the_lease_expires() {
        let w = World::new();
        let hang = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut k = LeaseKeeper::new(
            Arc::new(GrantThenHang {
                inner: w.lock.clone(),
                hang: hang.clone(),
            }),
            Arc::new(w.clock.clone()),
            PipelineId("p".into()),
            "a".into(),
        );
        let task = tokio::spawn(async move {
            k.tick(&lease_settings()).await;
            k
        });
        let mut k = finish(&w.clock, task, S(4)).await;
        assert_eq!(*k.status().borrow(), LeaseStatus::Standby);
        hang.store(false, std::sync::atomic::Ordering::SeqCst);

        for second in [10, 20, 29] {
            w.at(second);
            k.tick(&lease_settings()).await;
            assert_eq!(*k.status().borrow(), LeaseStatus::Standby, "at {second}");
        }
        w.at(30);
        k.tick(&lease_settings()).await;
        let (lease, writable_from, _) = held(&k.status().borrow());
        assert!(!lease.previous_released_cleanly);
        assert_eq!(writable_from, t(35));
    }

    #[tokio::test]
    async fn lock_errors_reach_health() {
        let w = World::new();
        let health = Health::default();
        let mut k = w.keeper("a").with_health(health.clone());
        w.lock
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::Invalid, "bad ttl"));
        k.tick(&lease_settings()).await;
        let snapshot = health.snapshot();
        let task = snapshot
            .iter()
            .find(|h| h.task == TaskName::LeaseKeeper)
            .unwrap();
        assert_eq!(task.consecutive_failures, 1);
        assert!(task.last_error.is_some());

        k.tick(&lease_settings()).await;
        let snapshot = health.snapshot();
        let task = snapshot
            .iter()
            .find(|h| h.task == TaskName::LeaseKeeper)
            .unwrap();
        assert_eq!(task.consecutive_failures, 0);
    }

    #[tokio::test]
    async fn a_given_up_token_is_left_to_expire_and_a_new_one_taken() {
        let w = World::new();
        let mut k = w.keeper("a");
        k.tick(&lease_settings()).await;
        let (first, _, _) = held(&k.status().borrow());
        // Another token is ignored.
        k.give_up(FencingToken(first.token.0 + 1));
        held(&k.status().borrow());

        k.give_up_handle().token(first.token);
        w.at(10);
        k.tick(&lease_settings()).await;
        assert_eq!(*k.status().borrow(), LeaseStatus::Standby, "not renewed");
        w.at(29);
        k.tick(&lease_settings()).await;
        assert_eq!(
            *k.status().borrow(),
            LeaseStatus::Standby,
            "not yet expired"
        );
        w.at(30);
        k.tick(&lease_settings()).await;
        let (lease, writable_from, _) = held(&k.status().borrow());
        assert!(lease.token > first.token);
        assert!(!lease.previous_released_cleanly, "not released cleanly");
        assert_eq!(writable_from, t(35));
    }

    #[tokio::test]
    async fn a_give_up_before_shutdown_prevents_the_clean_release() {
        let w = World::new();
        let config = StaticConfig::new(settings());
        let keeper = w.keeper("a");
        let rx = keeper.status();
        let give_up = keeper.give_up_handle();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(keeper.run(Arc::new(config), async move {
            let _ = stopped.await;
        }));
        advance_until(&w.clock, &rx, |s| matches!(s, LeaseStatus::Held { .. })).await;
        let (first, _, _) = held(&rx.borrow());
        give_up.token(first.token);
        stop.send(()).unwrap();
        task.await.unwrap();
        assert_eq!(*rx.borrow(), LeaseStatus::Standby);
        let mut b = w.keeper("b");
        b.tick(&lease_settings()).await;
        assert_eq!(*b.status().borrow(), LeaseStatus::Standby, "not released");
        w.at(30);
        b.tick(&lease_settings()).await;
        assert!(!held(&b.status().borrow()).0.previous_released_cleanly);
    }

    #[tokio::test]
    async fn permit_at_matches_token_at() {
        let w = World::new();
        let mut a = w.keeper("a");
        assert_eq!(a.status().borrow().permit_at(t(0)), None);
        a.tick(&lease_settings()).await;
        let status = a.status().borrow().clone();
        let (lease, _, deadline) = held(&status);
        for second in [-1, 0, 24, 25, 26] {
            assert_eq!(
                status.permit_at(t(second)),
                status
                    .token_at(t(second))
                    .map(|token| Permit { token, deadline })
            );
        }
        assert_eq!(
            status.permit_at(t(0)),
            Some(Permit {
                token: lease.token,
                deadline: t(25)
            })
        );
    }

    #[tokio::test]
    async fn run_without_readable_settings_stays_on_standby() {
        let w = World::new();
        let config = StaticConfig::new(settings());
        config
            .faults()
            .fail_next(3, PortError::new(PortErrorKind::Unavailable, "no config"));
        let keeper = w.keeper("a");
        let rx = keeper.status();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(keeper.run(Arc::new(config.clone()), async move {
            let _ = stopped.await;
        }));
        // While the settings fail, the lock is never asked.
        advance_until(&w.clock, &rx, |_| config.faults().calls() >= 3).await;
        assert_eq!(w.lock.faults().calls(), 0);
        assert_eq!(*rx.borrow(), LeaseStatus::Standby);
        // Once they can be read, the keeper takes the lease.
        advance_until(&w.clock, &rx, |s| matches!(s, LeaseStatus::Held { .. })).await;
        stop.send(()).unwrap();
        task.await.unwrap();
    }
}
