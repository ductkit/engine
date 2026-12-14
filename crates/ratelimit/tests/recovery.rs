//! The error recovery (design sections 5.1, 5.2 and 7), the events and the snapshot, with the
//! paused Tokio time.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::*;
use ductkit_ratelimit::{
    AcquireError, AdaptConfig, BackoffConfig, BackoffIgnoredReason, BreakerConfig, BreakerSnapshot,
    ConcurrencyConfig, Effect, LimitConfig, Limiter, LimiterConfig, LimiterEvent, NodeConfig,
    Outcome, Permit, RateConfig, Request, RetryBudgetConfig, full_jitter,
};
use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until, timeout};

fn adapt(min: f64) -> AdaptConfig {
    AdaptConfig {
        decrease: 0.5,
        increase: 1.0,
        increase_interval_ms: 1000,
        min,
    }
}

fn adaptive_rate(rate: f64, burst: f64) -> LimitConfig {
    LimitConfig {
        rate: Some(RateConfig {
            rate,
            burst,
            adapt: Some(adapt(1.0)),
        }),
        ..no_limit()
    }
}

fn breaker(base_ms: u64, cap_ms: u64) -> BreakerConfig {
    BreakerConfig {
        window: 4,
        min_failures: 2,
        failure_ratio: 0.5,
        base_ms,
        cap_ms,
        restart_limits: vec![],
        restart_fraction: 1.0,
    }
}

fn rate_exceeded() -> Outcome {
    Outcome::neutral().with(Effect::RateExceeded("account".into()))
}

async fn take(events: &Events) -> Vec<LimiterEvent> {
    events.take().await
}

fn rate_of(l: &Limiter) -> f64 {
    l.snapshot().limit("account").unwrap().rate.unwrap()
}

fn breaker_of(l: &Limiter, path: &str) -> BreakerSnapshot {
    l.snapshot().node(path).unwrap().breaker.unwrap()
}

fn with_events(c: LimiterConfig) -> (Limiter, Events) {
    let (sink, events) = recorder();
    (Limiter::new(c, sink).unwrap(), events)
}

// ---- AIMD ----

#[tokio::test(start_paused = true)]
async fn a_burst_of_rate_errors_decreases_the_rate_once() {
    let (l, events) = with_events(config(adaptive_rate(10.0, 10.0), vec![node("a", 1)]));
    let mut permits = Vec::new();
    for _ in 0..5 {
        permits.push(l.acquire(Request::new("a")).await.unwrap());
    }
    for p in permits {
        p.finish(rate_exceeded());
    }
    assert_eq!(rate_of(&l), 5.0);
    assert_eq!(
        take(&events).await,
        [LimiterEvent::RateChanged {
            limit: "account".into(),
            rate: 5.0
        }]
    );
    // A permit granted after the decrease decreases the rate again.
    l.acquire(Request::new("a"))
        .await
        .unwrap()
        .finish(rate_exceeded());
    assert_eq!(rate_of(&l), 2.5);
    assert_eq!(take(&events).await.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_rate_does_not_go_below_its_min() {
    let l = limiter(config(adaptive_rate(10.0, 10.0), vec![node("a", 1)]));
    for _ in 0..10 {
        l.acquire(Request::new("a"))
            .await
            .unwrap()
            .finish(rate_exceeded());
    }
    assert_eq!(rate_of(&l), 1.0);
}

#[tokio::test(start_paused = true)]
async fn the_rate_increases_each_interval_up_to_the_ceiling() {
    let (l, events) = with_events(config(adaptive_rate(10.0, 1.0), vec![node("a", 1)]));
    l.acquire(Request::new("a"))
        .await
        .unwrap()
        .finish(rate_exceeded());
    let t0 = Instant::now();
    assert_eq!(rate_of(&l), 5.0);
    take(&events).await;
    let log = Log::default();
    let h = callers(&l, "a", 2, &log);
    for (at_ms, rate) in [
        (500, 5.0),
        (1_500, 6.0),
        (2_500, 7.0),
        (5_500, 10.0),
        (20_000, 10.0),
    ] {
        sleep_until(t0 + ms(at_ms)).await;
        assert_eq!(rate_of(&l), rate, "at {at_ms} ms");
    }
    let changes: Vec<_> = take(&events).await;
    assert_eq!(
        changes,
        [LimiterEvent::RateChanged {
            limit: "account".into(),
            rate: 10.0
        }],
        "one event when the increase reaches the ceiling"
    );
    // The bucket refills at the current rate: about 5+6+7+8+9 + 10 × 15 grants in 20 s.
    let n = count(&log, "a", t0, t0 + secs(20));
    assert!((183..=187).contains(&n), "{n} grants");
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn the_rate_does_not_increase_without_a_success() {
    let l = limiter(config(adaptive_rate(10.0, 1.0), vec![node("a", 1)]));
    l.acquire(Request::new("a"))
        .await
        .unwrap()
        .finish(rate_exceeded());
    sleep(secs(10)).await;
    assert_eq!(rate_of(&l), 5.0);
}

#[tokio::test(start_paused = true)]
async fn a_concurrency_error_decreases_the_limit_once_and_it_increases_again() {
    let account = LimitConfig {
        concurrency: Some(ConcurrencyConfig {
            max: 4,
            adapt: Some(adapt(1.0)),
        }),
        ..rate(10.0, 10.0)
    };
    let (l, events) = with_events(config(account, vec![node("a", 1)]));
    let mut permits = Vec::new();
    for _ in 0..4 {
        permits.push(l.acquire(Request::new("a")).await.unwrap());
    }
    for p in permits {
        p.finish(Outcome::neutral().with(Effect::ConcurrencyExceeded("account".into())));
    }
    assert_eq!(l.snapshot().limit("account").unwrap().concurrency, Some(2));
    assert_eq!(
        take(&events).await,
        [LimiterEvent::ConcurrencyChanged {
            limit: "account".into(),
            max: 2
        }]
    );
    // Two permits in flight now hold the next request.
    let p1 = l.acquire(Request::new("a")).await.unwrap();
    let p2 = l.acquire(Request::new("a")).await.unwrap();
    assert!(
        timeout(ms(100), l.acquire(Request::new("a")))
            .await
            .is_err()
    );
    p1.finish(Outcome::success());
    p2.finish(Outcome::success());

    let log = Log::default();
    let h = callers(&l, "a", 1, &log);
    sleep(ms(2_500)).await;
    assert_eq!(l.snapshot().limit("account").unwrap().concurrency, Some(4));
    sleep(secs(10)).await;
    assert_eq!(l.snapshot().limit("account").unwrap().concurrency, Some(4));
    assert_eq!(
        take(&events).await,
        [LimiterEvent::ConcurrencyChanged {
            limit: "account".into(),
            max: 4
        }]
    );
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn a_higher_concurrency_limit_wakes_a_waiting_request() {
    let account = LimitConfig {
        concurrency: Some(ConcurrencyConfig {
            max: 3,
            adapt: Some(adapt(1.0)),
        }),
        ..rate(100.0, 10.0)
    };
    let l = limiter(config(account, vec![node("a", 1)]));
    let p1 = l.acquire(Request::new("a")).await.unwrap();
    let p2 = l.acquire(Request::new("a")).await.unwrap();
    let p3 = l.acquire(Request::new("a")).await.unwrap();
    // 3 × 0.5 = 1.5, so the limit is 1, and a new interval starts now.
    p3.finish(Outcome::neutral().with(Effect::ConcurrencyExceeded("account".into())));
    // A success in this interval, so the limit becomes 2 when it ends.
    p2.finish(Outcome::success());
    let t0 = Instant::now();
    let lw = l.clone();
    let w =
        tokio::spawn(async move { lw.acquire(Request::new("a")).await.map(|p| p.granted_at()) });
    settle().await;
    assert!(!w.is_finished(), "1 in flight is not below the limit 1");
    // No permit finishes and no request arrives: only the end of the interval can wake it.
    let granted = timeout(secs(5), w)
        .await
        .expect("granted at the end of the interval")
        .unwrap()
        .unwrap();
    assert!(granted - t0 <= ms(1_001), "{:?}", granted - t0);
    drop(p1);
}

#[tokio::test(start_paused = true)]
async fn a_low_priority_child_does_not_starve_when_a_shared_limit_adapts() {
    let mut bulk = node("bulk", 10);
    bulk.children = vec![node("fetch", 6), node("backfill", 3), node("sweep", 1)];
    let mut account = adaptive_rate(50.0, 10.0);
    account.rate.as_mut().unwrap().adapt.as_mut().unwrap().min = 1.0;
    let l = limiter(config(account, vec![node("events", 90), bulk]));
    let log = Log::default();
    let mut h = Vec::new();
    // Each caller reports a rate-limit error, so the rate falls to its min and stays there.
    for path in ["events", "events", "bulk/fetch", "bulk/fetch"] {
        let l = l.clone();
        let log = log.clone();
        h.push(tokio::spawn(async move {
            loop {
                let p = l.acquire(Request::new(path)).await.unwrap();
                log.lock().unwrap().push((path.to_owned(), Instant::now()));
                p.finish(rate_exceeded());
            }
        }));
    }
    sleep(secs(30)).await;
    assert_eq!(rate_of(&l), 1.0);
    let t = Instant::now();
    sleep(secs(100)).await;
    let bulk = count(&log, "bulk/fetch", t, t + secs(100));
    let ev = count(&log, "events", t, t + secs(100));
    assert!((8..=12).contains(&bulk), "bulk {bulk}, events {ev}");
    stop(h);
}

// ---- The breaker ----

/// Spawns `n` requests at `path`. Each sends its permit to the channel.
fn waiters(l: &Limiter, path: &str, n: usize) -> mpsc::UnboundedReceiver<Permit> {
    let (tx, rx) = mpsc::unbounded_channel();
    for _ in 0..n {
        let l = l.clone();
        let tx = tx.clone();
        let path = path.to_owned();
        tokio::spawn(async move {
            let p = l.acquire(Request::new(path.as_str())).await.unwrap();
            let _ = tx.send(p);
        });
    }
    rx
}

/// Opens the breaker of `a` with two faults. Returns the end of the open state.
async fn open(l: &Limiter, events: &Events) -> Instant {
    let p1 = l.acquire(Request::new("a")).await.unwrap();
    let p2 = l.acquire(Request::new("a")).await.unwrap();
    p1.finish(Outcome::fault());
    p2.finish(Outcome::fault());
    let evs = take(events).await;
    let until = evs
        .iter()
        .find_map(|e| match e {
            LimiterEvent::BreakerOpened { node, until } if node.as_str() == "a" => Some(*until),
            _ => None,
        })
        .expect("the breaker opened");
    assert_eq!(breaker_of(l, "a"), BreakerSnapshot::Open { until });
    until
}

fn breaker_config(base_ms: u64, cap_ms: u64) -> LimiterConfig {
    let mut a = node("a", 1);
    a.breaker = Some(breaker(base_ms, cap_ms));
    config(adaptive_rate(100.0, 10.0), vec![a, node("b", 1)])
}

#[tokio::test(start_paused = true)]
async fn a_breaker_opens_sends_one_probe_and_closes() {
    let mut c = breaker_config(1_000, 10_000);
    let b = c.root.children[0].breaker.as_mut().unwrap();
    b.restart_limits = vec!["account".into()];
    b.restart_fraction = 0.1;
    let (l, events) = with_events(c);
    assert_eq!(breaker_of(&l, "a"), BreakerSnapshot::Closed);
    let until = open(&l, &events).await;
    let mut rx = waiters(&l, "a", 3);
    // The sibling continues.
    timeout(ms(1), l.acquire(Request::new("b")))
        .await
        .unwrap()
        .unwrap();
    assert!(
        timeout(until - Instant::now() - ms(1), rx.recv())
            .await
            .is_err(),
        "no grant while open"
    );
    sleep_until(until).await;
    let probe = timeout(ms(1), rx.recv()).await.unwrap().unwrap();
    assert_eq!(
        take(&events).await,
        [LimiterEvent::BreakerHalfOpen { node: "a".into() }]
    );
    assert_eq!(
        breaker_of(&l, "a"),
        BreakerSnapshot::HalfOpen {
            probe_in_flight: true
        }
    );
    assert!(
        timeout(secs(10), rx.recv()).await.is_err(),
        "one probe only"
    );
    probe.finish(Outcome::success());
    assert_eq!(breaker_of(&l, "a"), BreakerSnapshot::Closed);
    let evs = take(&events).await;
    assert!(
        evs.contains(&LimiterEvent::BreakerClosed { node: "a".into() }),
        "{evs:?}"
    );
    assert!(
        evs.contains(&LimiterEvent::RateChanged {
            limit: "account".into(),
            rate: 10.0
        }),
        "{evs:?}"
    );
    assert_eq!(rate_of(&l), 10.0, "slow start");
    timeout(ms(10), rx.recv()).await.unwrap().unwrap();
    timeout(ms(200), rx.recv()).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_failed_probe_opens_the_breaker_again_with_a_longer_delay() {
    let (l, events) = with_events(breaker_config(1_000, 100_000));
    let mut until = open(&l, &events).await;
    let mut rx = waiters(&l, "a", 8);
    let mut longest = Duration::ZERO;
    for n in 1..8u32 {
        sleep_until(until).await;
        let probe = timeout(ms(1), rx.recv()).await.unwrap().unwrap();
        let now = Instant::now();
        probe.finish(Outcome::fault());
        until = match take(&events).await.as_slice() {
            [
                LimiterEvent::BreakerHalfOpen { .. },
                LimiterEvent::BreakerOpened { until, .. },
            ] => *until,
            other => panic!("{other:?}"),
        };
        let delay = until - now;
        assert!(delay <= ms(1_000 << n), "delay {delay:?} for n = {n}");
        longest = longest.max(delay);
    }
    assert!(longest > ms(4_000), "the delay grows: {longest:?}");
}

#[tokio::test(start_paused = true)]
async fn neutral_outcomes_do_not_open_a_breaker() {
    let (l, _events) = with_events(breaker_config(1_000, 10_000));
    for _ in 0..10 {
        l.acquire(Request::new("a"))
            .await
            .unwrap()
            .finish(Outcome::neutral());
    }
    assert_eq!(breaker_of(&l, "a"), BreakerSnapshot::Closed);
}

#[tokio::test(start_paused = true)]
async fn a_breaker_counts_only_the_last_window() {
    let (l, _events) = with_events(breaker_config(1_000, 10_000));
    // Window 4, at least 2 faults and a ratio of 0.5. One fault, then 4 successes: no open.
    l.acquire(Request::new("a"))
        .await
        .unwrap()
        .finish(Outcome::fault());
    for _ in 0..4 {
        l.acquire(Request::new("a"))
            .await
            .unwrap()
            .finish(Outcome::success());
    }
    l.acquire(Request::new("a"))
        .await
        .unwrap()
        .finish(Outcome::fault());
    assert_eq!(breaker_of(&l, "a"), BreakerSnapshot::Closed);
    l.acquire(Request::new("a"))
        .await
        .unwrap()
        .finish(Outcome::fault());
    assert!(matches!(breaker_of(&l, "a"), BreakerSnapshot::Open { .. }));
}

#[tokio::test(start_paused = true)]
async fn a_neutral_dropped_or_lost_probe_gives_a_new_probe() {
    let (l, events) = with_events(breaker_config(1_000, 10_000));
    let until = open(&l, &events).await;
    let mut rx = waiters(&l, "a", 2);
    sleep_until(until).await;

    let probe = timeout(ms(1), rx.recv()).await.unwrap().unwrap();
    probe.finish(Outcome::neutral());
    let probe = timeout(ms(1), rx.recv()).await.unwrap().unwrap();
    drop(probe);

    // A probe grant that the caller never receives.
    let mut fut = Box::pin(l.acquire(Request::new("a")));
    tokio::select! {
        biased;
        _ = &mut fut => panic!("ready at once"),
        _ = std::future::ready(()) => {}
    }
    settle().await;
    assert_eq!(
        breaker_of(&l, "a"),
        BreakerSnapshot::HalfOpen {
            probe_in_flight: true
        }
    );
    drop(fut);
    assert_eq!(
        breaker_of(&l, "a"),
        BreakerSnapshot::HalfOpen {
            probe_in_flight: false
        }
    );

    let probe = timeout(ms(1), l.acquire(Request::new("a")))
        .await
        .unwrap()
        .unwrap();
    probe.finish(Outcome::success());
    assert_eq!(breaker_of(&l, "a"), BreakerSnapshot::Closed);
}

#[tokio::test(start_paused = true)]
async fn late_outcomes_do_not_change_the_breaker() {
    let (l, events) = with_events(breaker_config(1_000, 10_000));
    let early1 = l.acquire(Request::new("a")).await.unwrap();
    let early2 = l.acquire(Request::new("a")).await.unwrap();
    let until = open(&l, &events).await;
    early1.finish(Outcome::fault());
    assert_eq!(
        breaker_of(&l, "a"),
        BreakerSnapshot::Open { until },
        "a late fault does not extend it"
    );
    assert!(take(&events).await.is_empty());
    sleep_until(until).await;
    early2.finish(Outcome::success());
    assert_eq!(
        breaker_of(&l, "a"),
        BreakerSnapshot::HalfOpen {
            probe_in_flight: false
        },
        "a late success does not close it"
    );
    assert_eq!(
        take(&events).await,
        [LimiterEvent::BreakerHalfOpen { node: "a".into() }]
    );
}

#[tokio::test(start_paused = true)]
async fn the_same_seed_gives_the_same_delays() {
    async fn delays(seed: u64) -> (Duration, Duration) {
        let mut c = breaker_config(1_000, 100_000);
        c.seed = Some(seed);
        c.root.children[1].backoff = Some(BackoffConfig {
            base_ms: 1_000,
            cap_ms: 100_000,
        });
        let (l, events) = with_events(c);
        let t = Instant::now();
        let open_for = open(&l, &events).await - t;
        l.acquire(Request::new("b"))
            .await
            .unwrap()
            .finish(Outcome::neutral().with(Effect::Backoff("b".into())));
        let backoff_for = l.snapshot().node("b").unwrap().backoff_until.unwrap() - t;
        (open_for, backoff_for)
    }
    assert_eq!(delays(5).await, delays(5).await);
    assert_ne!(delays(5).await, delays(6).await);
}

// ---- The node backoff ----

fn sweep_config(base_ms: u64, cap_ms: u64) -> LimiterConfig {
    let mut sweep = base_node("sweep");
    sweep.dynamic = Some(Box::new(NodeConfig {
        backoff: Some(BackoffConfig { base_ms, cap_ms }),
        ..base_node("")
    }));
    config(rate(100.0, 10.0), vec![sweep])
}

async fn backoff_until(events: &Events) -> Vec<Instant> {
    take(events)
        .await
        .into_iter()
        .filter_map(|e| match e {
            LimiterEvent::NodeBackedOff { until, .. } => Some(until),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_backoff_parks_one_node_and_its_siblings_continue() {
    let (l, events) = with_events(sweep_config(10_000, 60_000));
    let mut permits = Vec::new();
    for _ in 0..3 {
        permits.push(l.acquire(Request::new("sweep/x")).await.unwrap());
    }
    for p in permits {
        p.finish(Outcome::neutral().with(Effect::Backoff("sweep/x".into())));
    }
    let until = backoff_until(&events).await;
    assert_eq!(until.len(), 1, "a burst counts once");
    let until = until[0];
    assert!(until - Instant::now() <= ms(10_000));
    assert_eq!(
        l.snapshot().node("sweep/x").unwrap().backoff_until,
        Some(until)
    );
    let lx = l.clone();
    let x = tokio::spawn(async move {
        lx.acquire(Request::new("sweep/x"))
            .await
            .map(|p| p.granted_at())
    });
    timeout(ms(1), l.acquire(Request::new("sweep/y")))
        .await
        .expect("the sibling continues")
        .unwrap();
    // The timers of Tokio have a resolution of 1 ms.
    let granted = x.await.unwrap().unwrap();
    assert!(
        granted >= until && granted - until <= ms(1),
        "{granted:?} {until:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_backoff_grows_and_a_success_resets_it() {
    let (l, events) = with_events(sweep_config(1_000, 1_000_000));
    // Without a success, each backoff can be twice as long as the one before.
    let mut longest = Duration::ZERO;
    for k in 0..8u32 {
        let p = l.acquire(Request::new("sweep/x")).await.unwrap();
        let now = Instant::now();
        p.finish(Outcome::neutral().with(Effect::Backoff("sweep/x".into())));
        let delay = backoff_until(&events).await[0] - now;
        assert!(delay <= ms(1_000 << k));
        longest = longest.max(delay);
    }
    assert!(longest > ms(8_000), "the delay grows: {longest:?}");
    // A success of a permit granted after the start resets the count.
    for _ in 0..8 {
        l.acquire(Request::new("sweep/x"))
            .await
            .unwrap()
            .finish(Outcome::success());
        let p = l.acquire(Request::new("sweep/x")).await.unwrap();
        let now = Instant::now();
        p.finish(Outcome::neutral().with(Effect::Backoff("sweep/x".into())));
        let delay = backoff_until(&events).await[0] - now;
        assert!(delay <= ms(1_000), "reset: {delay:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_success_granted_before_the_backoff_does_not_reset_it() {
    let (l, events) = with_events(sweep_config(1_000, 1_000_000));
    for _ in 0..6 {
        let early = l.acquire(Request::new("sweep/x")).await.unwrap();
        let p = l.acquire(Request::new("sweep/x")).await.unwrap();
        p.finish(Outcome::neutral().with(Effect::Backoff("sweep/x".into())));
        backoff_until(&events).await;
        // Granted before the backoff started: no reset.
        early.finish(Outcome::success());
    }
    let p = l.acquire(Request::new("sweep/x")).await.unwrap();
    let now = Instant::now();
    p.finish(Outcome::neutral().with(Effect::Backoff("sweep/x".into())));
    // k = 6 here, so the bound is 64 s. With this seed the delay is above 1 s, which a reset
    // would not allow.
    let delay = backoff_until(&events).await[0] - now;
    assert!(delay > ms(1_000), "{delay:?}");
}

#[tokio::test(start_paused = true)]
async fn a_leaf_under_a_backoff_saves_no_credit() {
    let mut c = sweep_config(100_000, 100_000);
    c.root.children[0].weight = 1;
    c.root.children.push(node("b", 1));
    let (l, events) = with_events(c);
    l.acquire(Request::new("sweep/x"))
        .await
        .unwrap()
        .finish(Outcome::neutral().with(Effect::Backoff("sweep/x".into())));
    let until = backoff_until(&events).await[0];
    assert!(
        until - Instant::now() > secs(5),
        "the hold is long enough for the test"
    );
    let log = Log::default();
    let mut h = callers(&l, "sweep/x", 3, &log);
    h.extend(callers(&l, "b", 3, &log));
    sleep_until(until + secs(2)).await;
    let a = count(&log, "sweep/x", until, until + secs(2));
    let b = count(&log, "b", until, until + secs(2));
    assert!(a <= b + 2, "sweep/x {a}, b {b}");
    assert!(b <= a + 2, "sweep/x {a}, b {b}");
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn an_idle_node_is_not_removed_while_its_backoff_is_active() {
    let mut c = sweep_config(100_000, 100_000);
    c.root.children[0].dynamic.as_mut().unwrap().idle_ttl_ms = 1_000;
    let (l, events) = with_events(c);
    l.acquire(Request::new("sweep/x"))
        .await
        .unwrap()
        .finish(Outcome::neutral().with(Effect::Backoff("sweep/x".into())));
    let until = backoff_until(&events).await[0];
    assert!(until - Instant::now() > secs(5));
    sleep(secs(3)).await;
    assert_eq!(
        l.snapshot().node("sweep/x").unwrap().backoff_until,
        Some(until)
    );
    let p = l.acquire(Request::new("sweep/x")).await.unwrap();
    assert!(p.granted_at() >= until, "the backoff still holds the node");
    drop(p);
    // When the backoff has ended and the node is idle, it is removed.
    sleep(secs(2)).await;
    assert!(l.snapshot().node("sweep/x").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_dynamic_parent_is_not_removed_while_a_child_has_a_backoff() {
    // sweep/<resource>/<range>: a template inside a template.
    let mut sweep = base_node("sweep");
    sweep.dynamic = Some(Box::new(NodeConfig {
        idle_ttl_ms: 1_000,
        dynamic: Some(Box::new(NodeConfig {
            idle_ttl_ms: 1_000,
            backoff: Some(BackoffConfig {
                base_ms: 100_000,
                cap_ms: 100_000,
            }),
            ..base_node("")
        })),
        ..base_node("")
    }));
    let (l, events) = with_events(config(rate(100.0, 10.0), vec![sweep]));
    l.acquire(Request::new("sweep/subs/range-3"))
        .await
        .unwrap()
        .finish(Outcome::neutral().with(Effect::Backoff("sweep/subs/range-3".into())));
    let until = backoff_until(&events).await[0];
    assert!(until - Instant::now() > secs(5));
    sleep(secs(3)).await;
    assert!(l.snapshot().node("sweep/subs/range-3").is_some());
    let p = l.acquire(Request::new("sweep/subs/range-3")).await.unwrap();
    assert!(p.granted_at() >= until, "the backoff still holds the node");
}

#[tokio::test(start_paused = true)]
async fn a_backoff_that_cannot_apply_is_ignored_with_an_event() {
    let (l, events) = with_events(config(rate(100.0, 10.0), vec![node("a", 1), node("b", 1)]));
    l.acquire(Request::new("a")).await.unwrap().finish(
        Outcome::neutral()
            .with(Effect::Backoff("a".into()))
            .with(Effect::Backoff("nope/x".into())),
    );
    assert_eq!(
        take(&events).await,
        [
            LimiterEvent::BackoffIgnored {
                node: "a".into(),
                reason: BackoffIgnoredReason::NotConfigured,
            },
            LimiterEvent::BackoffIgnored {
                node: "nope/x".into(),
                reason: BackoffIgnoredReason::NoSuchNode,
            },
        ]
    );
    assert_eq!(l.snapshot().node("a").unwrap().backoff_until, None);
    timeout(ms(1), l.acquire(Request::new("a")))
        .await
        .expect("the node is not parked")
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_open_breaker_keeps_an_idle_dynamic_node_and_its_parent() {
    let open_breaker = || BreakerConfig {
        window: 1,
        min_failures: 1,
        failure_ratio: 1.0,
        base_ms: 100_000,
        cap_ms: 100_000,
        restart_limits: vec![],
        restart_fraction: 1.0,
    };
    // One level: sweep/<resource>, and two levels: sweep/<resource>/<range>.
    for path in ["sweep/x", "sweep/x/range-3"] {
        let child = NodeConfig {
            idle_ttl_ms: 1_000,
            breaker: Some(open_breaker()),
            ..base_node("")
        };
        let template = if path == "sweep/x" {
            child
        } else {
            NodeConfig {
                idle_ttl_ms: 1_000,
                dynamic: Some(Box::new(child)),
                ..base_node("")
            }
        };
        let mut sweep = base_node("sweep");
        sweep.dynamic = Some(Box::new(template));
        let l = limiter(config(rate(100.0, 10.0), vec![sweep]));
        l.acquire(Request::new(path))
            .await
            .unwrap()
            .finish(Outcome::fault());
        let until = match breaker_of(&l, path) {
            BreakerSnapshot::Open { until } => until,
            other => panic!("{other:?}"),
        };
        assert!(
            until - Instant::now() > secs(5),
            "the test needs a long open time"
        );
        sleep(secs(3)).await;
        assert_eq!(
            breaker_of(&l, path),
            BreakerSnapshot::Open { until },
            "{path}"
        );
    }
}

// ---- The retry budget ----

fn budget_config(ratio: f64, min_per_second: f64, max: f64) -> LimiterConfig {
    let mut c = config(rate(1000.0, 100.0), vec![node("a", 1)]);
    c.root.retry_budget = Some(RetryBudgetConfig {
        ratio,
        min_per_second,
        max,
    });
    c
}

fn budget(l: &Limiter) -> f64 {
    l.snapshot().node("").unwrap().retry_budget.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_retry_with_no_budget_fails_at_once() {
    let l = limiter(budget_config(0.5, 0.0, 2.0));
    assert_eq!(budget(&l), 2.0, "a budget starts full");
    l.acquire(Request::new("a").attempt(1)).await.unwrap();
    l.acquire(Request::new("a").attempt(2)).await.unwrap();
    assert_eq!(
        l.acquire(Request::new("a").attempt(1)).await.err(),
        Some(AcquireError::RetryBudgetExhausted("".into()))
    );
    // Two first attempts add 2 × 0.5.
    l.acquire(Request::new("a")).await.unwrap();
    l.acquire(Request::new("a")).await.unwrap();
    assert_eq!(budget(&l), 1.0);
    l.acquire(Request::new("a").attempt(1)).await.unwrap();
    assert!(l.acquire(Request::new("a").attempt(1)).await.is_err());
    // The budget stops at max.
    for _ in 0..10 {
        l.acquire(Request::new("a")).await.unwrap();
    }
    assert_eq!(budget(&l), 2.0);
}

#[tokio::test(start_paused = true)]
async fn a_budget_fills_each_second() {
    let l = limiter(budget_config(0.0, 1.0, 3.0));
    for _ in 0..3 {
        l.acquire(Request::new("a").attempt(1)).await.unwrap();
    }
    assert!(l.acquire(Request::new("a").attempt(1)).await.is_err());
    sleep(secs(1)).await;
    l.acquire(Request::new("a").attempt(1)).await.unwrap();
    sleep(secs(100)).await;
    assert_eq!(budget(&l), 3.0);
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_retry_returns_its_reservation() {
    let mut c = budget_config(0.0, 0.0, 2.0);
    c.limits.get_mut("account").unwrap().concurrency = Some(ConcurrencyConfig {
        max: 1,
        adapt: None,
    });
    let l = limiter(c);
    let hold = l.acquire(Request::new("a")).await.unwrap();
    assert!(
        timeout(ms(10), l.acquire(Request::new("a").attempt(1)))
            .await
            .is_err()
    );
    assert_eq!(
        budget(&l),
        2.0,
        "the dropped retry returned its reservation"
    );
    let lw = l.clone();
    let w = tokio::spawn(async move { lw.acquire(Request::new("a").attempt(1)).await.map(|_| ()) });
    settle().await;
    assert_eq!(budget(&l), 1.0, "a waiting retry holds its reservation");
    w.abort();
    let _ = w.await;
    assert_eq!(budget(&l), 2.0);
    hold.finish(Outcome::success());
}

#[tokio::test(start_paused = true)]
async fn a_retry_grant_that_the_caller_did_not_receive_returns_its_reservation() {
    let l = limiter(budget_config(0.0, 0.0, 2.0));
    let mut fut = Box::pin(l.acquire(Request::new("a").attempt(1)));
    // Poll the future once, so that the request waits.
    tokio::select! {
        biased;
        _ = &mut fut => panic!("the future is ready before the driver runs"),
        _ = std::future::ready(()) => {}
    }
    settle().await;
    assert_eq!(
        l.snapshot().node("a").unwrap().grants,
        1,
        "the driver granted"
    );
    assert_eq!(budget(&l), 1.0);
    drop(fut);
    assert_eq!(budget(&l), 2.0);
}

#[tokio::test(start_paused = true)]
async fn a_first_attempt_that_the_caller_did_not_receive_adds_nothing_to_the_budget() {
    let l = limiter(budget_config(0.5, 0.0, 2.0));
    l.acquire(Request::new("a").attempt(1)).await.unwrap();
    l.acquire(Request::new("a").attempt(1)).await.unwrap();
    assert_eq!(budget(&l), 0.0);
    let mut fut = Box::pin(l.acquire(Request::new("a")));
    tokio::select! {
        biased;
        _ = &mut fut => panic!("the future is ready before the driver runs"),
        _ = std::future::ready(()) => {}
    }
    settle().await;
    assert_eq!(budget(&l), 0.5, "the grant added the ratio");
    drop(fut);
    assert_eq!(budget(&l), 0.0, "the rollback removed it");
}

#[tokio::test(start_paused = true)]
async fn a_budget_on_a_template_applies_to_each_dynamic_node() {
    let mut sweep = base_node("sweep");
    sweep.dynamic = Some(Box::new(NodeConfig {
        retry_budget: Some(RetryBudgetConfig {
            ratio: 0.0,
            min_per_second: 0.0,
            max: 1.0,
        }),
        ..base_node("")
    }));
    let l = limiter(config(rate(1000.0, 100.0), vec![sweep]));
    l.acquire(Request::new("sweep/x").attempt(1)).await.unwrap();
    assert_eq!(
        l.acquire(Request::new("sweep/x").attempt(1)).await.err(),
        Some(AcquireError::RetryBudgetExhausted("sweep/x".into()))
    );
    l.acquire(Request::new("sweep/y").attempt(1)).await.unwrap();
}

// ---- full_jitter ----

#[test]
fn full_jitter_stays_in_its_range_and_follows_the_seed() {
    let base = ms(100);
    let cap = secs(10);
    let mut rng = StdRng::seed_from_u64(3);
    for attempt in [0u32, 1, 2, 5, 10, 63, 64, 1000] {
        let bound = cap.min(base.saturating_mul(2u32.saturating_pow(attempt.min(31))));
        for _ in 0..200 {
            assert!(full_jitter(base, cap, attempt, &mut rng) <= bound);
        }
    }
    let draw = |seed| {
        let mut rng = StdRng::seed_from_u64(seed);
        (0..10)
            .map(|a| full_jitter(base, cap, a, &mut rng))
            .collect::<Vec<_>>()
    };
    assert_eq!(draw(9), draw(9));
    assert_ne!(draw(9), draw(10));
}
