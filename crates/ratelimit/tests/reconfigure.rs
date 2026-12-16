//! The reconfiguration at run time (design section 10), with the paused Tokio time.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use common::*;
use ductkit_ratelimit::{
    AcquireError, AdaptConfig, BreakerConfig, BreakerSnapshot, Effect, LimitConfig, Limiter,
    LimiterConfig, LimiterEvent, Outcome, Policy, RateConfig, Request, RetryBudgetConfig,
};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout};

fn adaptive(rate: f64, burst: f64) -> LimitConfig {
    LimitConfig {
        rate: Some(RateConfig {
            rate,
            burst,
            adapt: Some(AdaptConfig {
                decrease: 0.5,
                increase: 1.0,
                increase_interval_ms: 1000,
                min: 1.0,
            }),
        }),
        ..no_limit()
    }
}

fn with_events(c: LimiterConfig) -> (Limiter, Events) {
    let (sink, events) = recorder();
    (Limiter::new(c, sink).unwrap(), events)
}

async fn take(events: &Events) -> Vec<LimiterEvent> {
    events.take().await
}

fn rate_of(l: &Limiter, key: &str) -> f64 {
    l.snapshot().limit(key).unwrap().rate.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_configuration_that_is_not_valid_changes_nothing() {
    let c = config(rate(10.0, 5.0), vec![node("a", 1)]);
    let (l, events) = with_events(c.clone());
    let mut bad = c.clone();
    bad.root.children[0].weight = 0;
    bad.limits
        .get_mut("account")
        .unwrap()
        .rate
        .as_mut()
        .unwrap()
        .rate = 99.0;
    let err = l.reconfigure(bad).unwrap_err();
    assert_eq!(err.problems[0].path, "root/a.weight");
    assert_eq!(rate_of(&l, "account"), 10.0);
    assert!(take(&events).await.is_empty());
    l.reconfigure(c).unwrap();
    assert_eq!(take(&events).await, [LimiterEvent::ConfigApplied]);
}

#[tokio::test(start_paused = true)]
async fn the_state_of_nodes_and_limits_that_stay_is_kept() {
    let mut c = config(adaptive(10.0, 10.0), vec![node("a", 1), node("b", 1)]);
    c.root.children[0].breaker = Some(BreakerConfig {
        window: 2,
        min_failures: 1,
        failure_ratio: 0.5,
        base_ms: 100_000,
        cap_ms: 100_000,
        restart_limits: vec![],
        restart_fraction: 1.0,
    });
    let l = limiter(c.clone());
    l.acquire(Request::new("a"))
        .await
        .unwrap()
        .finish(Outcome::fault().with(Effect::RateExceeded("account".into())));
    let open = l.snapshot().node("a").unwrap().breaker;
    assert!(matches!(open, Some(BreakerSnapshot::Open { .. })));
    assert_eq!(rate_of(&l, "account"), 5.0);
    c.root.children[1].weight = 3;
    l.reconfigure(c).unwrap();
    assert_eq!(l.snapshot().node("a").unwrap().breaker, open);
    assert_eq!(rate_of(&l, "account"), 5.0);
}

#[tokio::test(start_paused = true)]
async fn a_reconfiguration_keeps_the_pass_values() {
    // `b` has 1000 times the weight of `a`. After its first grant, `a` waits for about
    // 1000 grants of `b`, also across a reconfiguration.
    let mut c = config(rate(10.0, 1.0), vec![node("a", 1), node("b", 1000)]);
    let l = limiter(c.clone());
    let log = Log::default();
    let mut h = callers(&l, "a", 1, &log);
    h.extend(callers(&l, "b", 1, &log));
    sleep(secs(2)).await;
    c.limits.insert("unrelated".into(), rate(1.0, 1.0));
    l.reconfigure(c).unwrap();
    let t = Instant::now();
    sleep(secs(20)).await;
    assert_eq!(count(&log, "a", t, t + secs(20)), 0);
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn a_new_policy_starts_the_pass_values_again() {
    // As in the test above, `a` waits for about 1000 grants of `b`. A change of the policy
    // sets the pass values to 0, so `a` (the first child) gets the next grant.
    let mut c = config(rate(10.0, 1.0), vec![node("a", 1), node("b", 1000)]);
    let l = limiter(c.clone());
    let log = Log::default();
    let mut h = callers(&l, "a", 1, &log);
    h.extend(callers(&l, "b", 1, &log));
    sleep(secs(2)).await;
    c.root.policy = Policy::Priority;
    l.reconfigure(c.clone()).unwrap();
    c.root.policy = Policy::Weighted;
    l.reconfigure(c).unwrap();
    let t = Instant::now();
    sleep(secs(1)).await;
    assert_eq!(count(&log, "a", t, t + secs(1)), 1);
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn a_new_policy_starts_the_virtual_time_again() {
    // `a` alone gets 20 grants, so the virtual time is about 19 strides. Without a reset,
    // `b` would start at that pass and wait for about 19 grants of `a`.
    let mut c = config(rate(10.0, 1.0), vec![node("a", 1), node("b", 1)]);
    let l = limiter(c.clone());
    let log = Log::default();
    let mut h = callers(&l, "a", 1, &log);
    // Between two tokens, so that `b` starts to wait before the next grant. (A grant of `a`
    // first sets the virtual time to the new pass of `a`.)
    sleep(ms(1_950)).await;
    c.root.policy = Policy::Priority;
    l.reconfigure(c.clone()).unwrap();
    c.root.policy = Policy::Weighted;
    l.reconfigure(c).unwrap();
    h.extend(callers(&l, "b", 1, &log));
    let t = Instant::now();
    sleep(secs(2)).await;
    let b = count(&log, "b", t, t + secs(2));
    assert!(b >= 8, "b gets about half of 20 grants, got {b}");
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn a_new_seed_has_no_effect_after_the_start() {
    let mut a = node("a", 1);
    a.breaker = Some(BreakerConfig {
        window: 1,
        min_failures: 1,
        failure_ratio: 1.0,
        base_ms: 1_000_000,
        cap_ms: 1_000_000,
        restart_limits: vec![],
        restart_fraction: 1.0,
    });
    let mut c = config(rate(100.0, 10.0), vec![a]);
    c.seed = Some(5);
    // Opens the breaker twice and returns the second delay.
    async fn second_delay(l: &Limiter, reseed: Option<LimiterConfig>) -> std::time::Duration {
        l.acquire(Request::new("a"))
            .await
            .unwrap()
            .finish(Outcome::fault());
        let until = match l.snapshot().node("a").unwrap().breaker {
            Some(BreakerSnapshot::Open { until }) => until,
            other => panic!("{other:?}"),
        };
        if let Some(c) = reseed {
            l.reconfigure(c).unwrap();
        }
        tokio::time::sleep_until(until).await;
        let probe = l.acquire(Request::new("a")).await.unwrap();
        let now = Instant::now();
        probe.finish(Outcome::fault());
        match l.snapshot().node("a").unwrap().breaker {
            Some(BreakerSnapshot::Open { until }) => until - now,
            other => panic!("{other:?}"),
        }
    }
    let plain = second_delay(&limiter(c.clone()), None).await;
    let mut reseeded = c.clone();
    reseeded.seed = Some(99);
    let after = second_delay(&limiter(c), Some(reseeded)).await;
    assert_eq!(plain, after);
}

#[tokio::test(start_paused = true)]
async fn a_new_static_node_starts_at_the_virtual_time() {
    let mut c = config(rate(100.0, 1.0), vec![node("a", 1)]);
    let l = limiter(c.clone());
    let log = Log::default();
    let mut h = callers(&l, "a", 3, &log);
    sleep(secs(10)).await;
    c.root.children.push(node("b", 1));
    l.reconfigure(c).unwrap();
    let t = Instant::now();
    h.extend(callers(&l, "b", 3, &log));
    sleep(secs(2)).await;
    let a = count(&log, "a", t, t + secs(2));
    let b = count(&log, "b", t, t + secs(2));
    assert!(b <= a + 2 && a <= b + 2, "a {a}, b {b}");
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn a_removed_static_node_fails_its_waiting_requests() {
    let mut sweep = base_node("sweep");
    sweep.dynamic = Some(Box::new(base_node("")));
    let mut c = config(concurrency(2), vec![node("a", 1), sweep]);
    let l = limiter(c.clone());
    let p1 = l.acquire(Request::new("a")).await.unwrap();
    let p2 = l.acquire(Request::new("sweep/x")).await.unwrap();
    let la = l.clone();
    let wa = tokio::spawn(async move { la.acquire(Request::new("a")).await.map(|_| ()) });
    let ls = l.clone();
    let ws = tokio::spawn(async move { ls.acquire(Request::new("sweep/x")).await.map(|_| ()) });
    settle().await;
    c.root.children.truncate(1);
    l.reconfigure(c).unwrap();
    assert_eq!(
        ws.await.unwrap(),
        Err(AcquireError::NodeRemoved("sweep/x".into()))
    );
    assert!(l.snapshot().node("sweep").is_none());
    assert_eq!(
        l.acquire(Request::new("sweep/y")).await.err(),
        Some(AcquireError::UnknownNode("sweep/y".into()))
    );
    // The permits in flight stay valid.
    p2.finish(Outcome::success());
    wa.await.unwrap().unwrap();
    p1.finish(Outcome::success());
}

#[tokio::test(start_paused = true)]
async fn the_next_choice_uses_a_new_weight() {
    let mut c = config(rate(100.0, 1.0), vec![node("a", 1), node("b", 1)]);
    let l = limiter(c.clone());
    let log = Log::default();
    let mut h = callers(&l, "a", 3, &log);
    h.extend(callers(&l, "b", 3, &log));
    sleep(secs(5)).await;
    c.root.children[0].weight = 3;
    l.reconfigure(c).unwrap();
    let t = Instant::now();
    sleep(secs(10)).await;
    let a = count(&log, "a", t, t + secs(10));
    let b = count(&log, "b", t, t + secs(10));
    let share = a as f64 / (a + b) as f64;
    assert!((share - 0.75).abs() < 0.02, "a {a}, b {b}");
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn a_new_policy_applies_at_once() {
    let mut c = config(rate(100.0, 1.0), vec![node("a", 1), node("b", 1)]);
    let l = limiter(c.clone());
    let log = Log::default();
    let mut h = callers(&l, "a", 3, &log);
    h.extend(callers(&l, "b", 3, &log));
    sleep(secs(5)).await;
    c.root.policy = Policy::Priority;
    l.reconfigure(c).unwrap();
    let t = Instant::now() + ms(20);
    sleep(secs(5)).await;
    assert_eq!(count(&log, "b", t, t + secs(4)), 0);
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn the_deadlines_stay_when_a_policy_changes() {
    let mut sweep = base_node("sweep");
    sweep.policy = Policy::Deadline;
    sweep.dynamic = Some(Box::new(base_node("")));
    let mut c = config(rate(1.0, 1.0), vec![sweep]);
    let l = limiter(c.clone());
    let t0 = Instant::now();
    l.set_deadline(&"sweep/x".into(), Some(t0 + secs(60)))
        .unwrap();
    l.set_deadline(&"sweep/y".into(), Some(t0 + secs(30)))
        .unwrap();
    c.root.children[0].policy = Policy::Weighted;
    l.reconfigure(c.clone()).unwrap();
    let s = l.snapshot();
    assert_eq!(s.node("sweep/x").unwrap().deadline, Some(t0 + secs(60)));
    assert_eq!(s.node("sweep/y").unwrap().deadline, Some(t0 + secs(30)));

    // Back to `deadline`: the earliest deadline goes first again.
    c.root.children[0].policy = Policy::Deadline;
    l.reconfigure(c).unwrap();
    l.acquire(Request::new("sweep/z"))
        .await
        .unwrap()
        .finish(Outcome::success());
    let log = Log::default();
    let mut h = Vec::new();
    for p in ["sweep/x", "sweep/y"] {
        let l = l.clone();
        let log = log.clone();
        h.push(tokio::spawn(async move {
            let permit = l.acquire(Request::new(p)).await.unwrap();
            log.lock().unwrap().push((p.to_owned(), Instant::now()));
            permit.finish(Outcome::success());
        }));
        settle().await;
    }
    for h in h {
        h.await.unwrap();
    }
    let order: Vec<String> = log.lock().unwrap().iter().map(|(p, _)| p.clone()).collect();
    assert_eq!(order, ["sweep/y", "sweep/x"]);
}

#[tokio::test(start_paused = true)]
async fn existing_dynamic_children_get_the_new_template() {
    let mut sweep = base_node("sweep");
    sweep.dynamic = Some(Box::new(base_node("")));
    let mut c = config(rate(100.0, 10.0), vec![sweep]);
    c.limits.insert("slow".into(), rate(1.0, 1.0));
    let l = limiter(c.clone());
    l.set_deadline(&"sweep/x".into(), Some(Instant::now() + secs(60)))
        .unwrap();
    l.acquire(Request::new("sweep/x"))
        .await
        .unwrap()
        .finish(Outcome::success());
    c.root.children[0].dynamic.as_mut().unwrap().limits = vec!["slow".into()];
    l.reconfigure(c).unwrap();
    let t = Instant::now();
    for _ in 0..3 {
        l.acquire(Request::new("sweep/x"))
            .await
            .unwrap()
            .finish(Outcome::success());
    }
    assert!(
        Instant::now() - t >= secs(2),
        "the node uses the limit of the new template"
    );
    assert!(
        l.snapshot().node("sweep/x").unwrap().deadline.is_some(),
        "its state stays"
    );
}

#[tokio::test(start_paused = true)]
async fn a_lower_ceiling_lowers_the_rate_and_the_tokens() {
    let mut c = config(adaptive(10.0, 10.0), vec![node("a", 1)]);
    let l = limiter(c.clone());
    c.limits.insert("account".into(), adaptive(4.0, 2.0));
    l.reconfigure(c).unwrap();
    let s = l.snapshot();
    assert_eq!(s.limit("account").unwrap().rate, Some(4.0));
    assert_eq!(s.limit("account").unwrap().tokens, Some(2.0));
}

#[tokio::test(start_paused = true)]
async fn a_higher_ceiling_moves_a_rate_that_was_at_the_old_ceiling() {
    let mut c = config(adaptive(10.0, 10.0), vec![node("a", 1)]);
    c.limits.insert("other".into(), adaptive(10.0, 10.0));
    let l = limiter(c.clone());
    l.acquire(Request::new("a").limit("other"))
        .await
        .unwrap()
        .finish(Outcome::neutral().with(Effect::RateExceeded("other".into())));
    assert_eq!(rate_of(&l, "other"), 5.0);
    c.limits.insert("account".into(), adaptive(20.0, 10.0));
    c.limits.insert("other".into(), adaptive(20.0, 10.0));
    l.reconfigure(c).unwrap();
    assert_eq!(rate_of(&l, "account"), 20.0, "it was at the ceiling");
    assert_eq!(rate_of(&l, "other"), 5.0, "AIMD had decreased it");
}

#[tokio::test(start_paused = true)]
async fn aimd_increases_a_decreased_rate_above_the_old_ceiling() {
    let mut c = config(adaptive(100.0, 10.0), vec![node("a", 1)]);
    c.limits.insert("other".into(), adaptive(10.0, 1.0));
    let l = limiter(c.clone());
    l.acquire(Request::new("a").limit("other"))
        .await
        .unwrap()
        .finish(Outcome::neutral().with(Effect::RateExceeded("other".into())));
    c.limits.insert("other".into(), adaptive(20.0, 1.0));
    l.reconfigure(c).unwrap();
    let t = Instant::now();
    assert_eq!(rate_of(&l, "other"), 5.0);
    let lc = l.clone();
    let h = tokio::spawn(async move {
        loop {
            let p = lc.acquire(Request::new("a").limit("other")).await.unwrap();
            p.finish(Outcome::success());
        }
    });
    sleep_until(t + ms(7_500)).await;
    assert_eq!(rate_of(&l, "other"), 12.0);
    h.abort();
}

#[tokio::test(start_paused = true)]
async fn a_fixed_rate_follows_its_new_value() {
    let mut c = config(rate(10.0, 10.0), vec![node("a", 1)]);
    let l = limiter(c.clone());
    c.limits.insert("account".into(), rate(30.0, 10.0));
    l.reconfigure(c).unwrap();
    assert_eq!(rate_of(&l, "account"), 30.0);
}

#[tokio::test(start_paused = true)]
async fn a_lower_concurrency_limit_keeps_the_permits_in_flight() {
    let mut c = config(concurrency(3), vec![node("a", 1)]);
    let l = limiter(c.clone());
    let p: Vec<_> = vec![
        l.acquire(Request::new("a")).await.unwrap(),
        l.acquire(Request::new("a")).await.unwrap(),
        l.acquire(Request::new("a")).await.unwrap(),
    ];
    c.limits.insert("account".into(), concurrency(1));
    l.reconfigure(c).unwrap();
    assert_eq!(l.snapshot().limit("account").unwrap().in_flight, 3);
    let lw = l.clone();
    let w = tokio::spawn(async move { lw.acquire(Request::new("a")).await.map(|_| ()) });
    let mut p = p.into_iter();
    p.next().unwrap().finish(Outcome::success());
    p.next().unwrap().finish(Outcome::success());
    settle().await;
    assert!(!w.is_finished(), "2 in flight is not below the limit 1");
    p.next().unwrap().finish(Outcome::success());
    timeout(ms(10), w).await.unwrap().unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_removed_limit_fails_the_requests_that_name_it() {
    let mut c = config(rate(100.0, 10.0), vec![node("a", 1)]);
    c.limits.insert("ep".into(), concurrency(1));
    let l = limiter(c.clone());
    let p = l.acquire(Request::new("a").limit("ep")).await.unwrap();
    let lw = l.clone();
    let w =
        tokio::spawn(async move { lw.acquire(Request::new("a").limit("ep")).await.map(|_| ()) });
    settle().await;
    c.limits.remove("ep");
    l.reconfigure(c).unwrap();
    assert_eq!(
        w.await.unwrap(),
        Err(AcquireError::UnknownLimit("ep".into()))
    );
    assert_eq!(
        l.acquire(Request::new("a").limit("ep")).await.err(),
        Some(AcquireError::UnknownLimit("ep".into()))
    );
    p.finish(Outcome::success());
}

#[tokio::test(start_paused = true)]
async fn a_limit_that_comes_back_keeps_the_count_of_its_permits_in_flight() {
    let mut c = config(rate(100.0, 10.0), vec![node("a", 1)]);
    c.limits.insert("ep".into(), concurrency(1));
    let l = limiter(c.clone());
    let p1 = l.acquire(Request::new("a").limit("ep")).await.unwrap();
    let mut without = c.clone();
    without.limits.remove("ep");
    l.reconfigure(without).unwrap();
    l.reconfigure(c).unwrap();
    assert_eq!(l.snapshot().limit("ep").unwrap().in_flight, 1);
    assert!(
        timeout(ms(10), l.acquire(Request::new("a").limit("ep")))
            .await
            .is_err(),
        "the permit in flight still holds the only slot"
    );
    p1.finish(Outcome::success());
    timeout(ms(1), l.acquire(Request::new("a").limit("ep")))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_reconfiguration_fills_the_retry_budget_at_the_old_rate_first() {
    let mut c = config(rate(1000.0, 100.0), vec![node("a", 1)]);
    c.root.retry_budget = Some(RetryBudgetConfig {
        ratio: 0.0,
        min_per_second: 0.01,
        max: 3.0,
    });
    let l = limiter(c.clone());
    for _ in 0..3 {
        l.acquire(Request::new("a").attempt(1)).await.unwrap();
    }
    sleep(secs(60)).await;
    c.root.retry_budget.as_mut().unwrap().min_per_second = 10.0;
    l.reconfigure(c).unwrap();
    // 60 s at 0.01 each second: 0.6.
    let budget = l.snapshot().node("").unwrap().retry_budget.unwrap();
    assert!((budget - 0.6).abs() < 0.01, "{budget}");
}

#[tokio::test(start_paused = true)]
async fn a_new_template_applies_to_the_limits_that_it_made() {
    let mut c = config(rate(100.0, 10.0), vec![node("a", 1)]);
    c.limit_templates.insert("endpoint:".into(), rate(5.0, 5.0));
    let l = limiter(c.clone());
    l.acquire(Request::new("a").limit("endpoint:/v1/x"))
        .await
        .unwrap()
        .finish(Outcome::success());
    c.limit_templates.insert("endpoint:".into(), rate(3.0, 5.0));
    l.reconfigure(c.clone()).unwrap();
    assert_eq!(rate_of(&l, "endpoint:/v1/x"), 3.0);
    c.limit_templates.clear();
    l.reconfigure(c).unwrap();
    assert!(l.snapshot().limit("endpoint:/v1/x").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_breaker_can_be_added_and_removed() {
    let mut c = config(rate(100.0, 10.0), vec![node("a", 1)]);
    let l = limiter(c.clone());
    c.root.children[0].breaker = Some(BreakerConfig {
        window: 2,
        min_failures: 1,
        failure_ratio: 0.5,
        base_ms: 100_000,
        cap_ms: 100_000,
        restart_limits: vec![],
        restart_fraction: 1.0,
    });
    l.reconfigure(c.clone()).unwrap();
    assert_eq!(
        l.snapshot().node("a").unwrap().breaker,
        Some(BreakerSnapshot::Closed)
    );
    l.acquire(Request::new("a"))
        .await
        .unwrap()
        .finish(Outcome::fault());
    let until = match l.snapshot().node("a").unwrap().breaker {
        Some(BreakerSnapshot::Open { until }) => until,
        other => panic!("{other:?}"),
    };
    assert!(until - Instant::now() > secs(1));
    let lw = l.clone();
    let w = tokio::spawn(async move { lw.acquire(Request::new("a")).await.map(|_| ()) });
    settle().await;
    assert!(!w.is_finished());
    c.root.children[0].breaker = None;
    l.reconfigure(c).unwrap();
    timeout(ms(1), w)
        .await
        .expect("a removed breaker stops to block")
        .unwrap()
        .unwrap();
    assert_eq!(l.snapshot().node("a").unwrap().breaker, None);
}

#[tokio::test(start_paused = true)]
async fn a_lower_burst_fails_a_request_that_costs_more() {
    let mut c = config(rate(1.0, 10.0), vec![node("a", 1)]);
    let l = limiter(c.clone());
    l.acquire(Request::new("a").cost(10)).await.unwrap();
    let lw = l.clone();
    let w = tokio::spawn(async move { lw.acquire(Request::new("a").cost(8)).await.map(|_| ()) });
    settle().await;
    c.limits.insert("account".into(), rate(1.0, 5.0));
    l.reconfigure(c).unwrap();
    assert!(matches!(
        w.await.unwrap(),
        Err(AcquireError::CostTooHigh { cost: 8, .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn a_leaf_that_gets_children_fails_its_waiting_requests() {
    let mut c = config(concurrency(1), vec![node("a", 1)]);
    let l = limiter(c.clone());
    let p = l.acquire(Request::new("a")).await.unwrap();
    let lw = l.clone();
    let w = tokio::spawn(async move { lw.acquire(Request::new("a")).await.map(|_| ()) });
    settle().await;
    c.root.children[0].children = vec![node("x", 1)];
    l.reconfigure(c).unwrap();
    assert_eq!(w.await.unwrap(), Err(AcquireError::NotALeaf("a".into())));
    drop(p);
    l.acquire(Request::new("a/x")).await.unwrap();
}

// ---- follow ----

#[derive(Clone, PartialEq)]
struct HostConfig {
    name: &'static str,
    limiter: LimiterConfig,
}

fn host(rate_per_second: f64) -> HostConfig {
    HostConfig {
        name: "engine",
        limiter: config(rate(rate_per_second, 10.0), vec![node("a", 1)]),
    }
}

#[tokio::test(start_paused = true)]
async fn follow_applies_each_change_of_the_channel() {
    let (tx, rx) = watch::channel(host(10.0));
    let (sink, events) = recorder();
    let l = Limiter::follow(rx, |h: &HostConfig| h.limiter.clone(), sink).unwrap();
    assert_eq!(rate_of(&l, "account"), 10.0);
    tx.send(host(20.0)).unwrap();
    settle().await;
    assert_eq!(rate_of(&l, "account"), 20.0);
    assert_eq!(take(&events).await, [LimiterEvent::ConfigApplied]);

    // A change of the larger value only: the limiter's configuration is the same.
    tx.send(HostConfig {
        name: "other",
        ..host(20.0)
    })
    .unwrap();
    settle().await;
    assert!(take(&events).await.is_empty());
}

/// A change that is not valid fails the limiter: it does not keep the old configuration.
#[tokio::test(start_paused = true)]
async fn follow_fails_the_limiter_when_a_change_is_not_valid() {
    let (tx, rx) = watch::channel(host(10.0));
    let (sink, events) = recorder();
    let l = Limiter::follow(rx, |h: &HostConfig| h.limiter.clone(), sink).unwrap();
    // Use the whole burst, so that the next request waits.
    let mut permits = Vec::new();
    for _ in 0..10 {
        permits.push(l.acquire(Request::new("a")).await.unwrap());
    }
    let waiting = tokio::spawn({
        let l = l.clone();
        async move { l.acquire(Request::new("a")).await.map(drop) }
    });
    settle().await;
    assert!(!waiting.is_finished());

    let mut bad = host(30.0);
    bad.limiter.root.children[0].weight = 0;
    let expected = bad.limiter.validate().unwrap_err();
    tx.send(bad).unwrap();
    settle().await;
    assert_eq!(
        take(&events).await,
        [LimiterEvent::ConfigInvalid {
            error: expected.clone()
        }]
    );
    assert_eq!(
        waiting.await.unwrap(),
        Err(AcquireError::ConfigInvalid(expected.clone()))
    );
    assert_eq!(
        l.acquire(Request::new("a")).await.map(drop),
        Err(AcquireError::ConfigInvalid(expected.clone()))
    );
    assert_eq!(timeout(secs(1), l.failed()).await.unwrap(), expected);

    // The failure stays: a valid change does not bring the limiter back. The task of
    // `follow` stopped, so the channel has no receiver.
    assert!(tx.is_closed());
    tx.send_replace(host(20.0));
    settle().await;
    assert!(take(&events).await.is_empty());
    assert_eq!(
        l.acquire(Request::new("a")).await.map(drop),
        Err(AcquireError::ConfigInvalid(expected.clone()))
    );
    assert_eq!(l.reconfigure(host(20.0).limiter), Err(expected.clone()));
    // Also a configuration that is not valid gets the error of the failure.
    let mut other_bad = host(20.0).limiter;
    other_bad.root.children[0].weight = 0;
    other_bad.limits.clear();
    assert_eq!(l.reconfigure(other_bad), Err(expected.clone()));

    // A permit in flight stays valid.
    permits.pop().unwrap().finish(Outcome::success());
    drop(permits);
    settle().await;
    assert!(take(&events).await.is_empty());

    // The owner closes the failed limiter. After the close, `acquire` returns `Closed`.
    l.close_and_wait().await;
    assert_eq!(
        l.acquire(Request::new("a")).await.map(drop),
        Err(AcquireError::Closed)
    );
    assert_eq!(timeout(secs(1), l.failed()).await.unwrap(), expected);
}

#[tokio::test(start_paused = true)]
async fn failed_waits_while_the_limiter_works() {
    let (tx, rx) = watch::channel(host(10.0));
    let l = Limiter::follow(rx, |h: &HostConfig| h.limiter.clone(), quiet()).unwrap();
    tx.send(host(20.0)).unwrap();
    assert!(timeout(secs(60), l.failed()).await.is_err());
    // A limiter with no `follow` does not fail either.
    let fixed = limiter(host(10.0).limiter);
    assert!(timeout(secs(60), fixed.failed()).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn follow_compares_with_the_configuration_that_the_limiter_applied_last() {
    let (tx, rx) = watch::channel(host(10.0));
    let l = Limiter::follow(rx, |h: &HostConfig| h.limiter.clone(), quiet()).unwrap();
    l.reconfigure(host(20.0).limiter).unwrap();
    assert_eq!(rate_of(&l, "account"), 20.0);
    // The channel sends its first configuration again, in a different larger value.
    tx.send(HostConfig {
        name: "other",
        ..host(10.0)
    })
    .unwrap();
    settle().await;
    assert_eq!(rate_of(&l, "account"), 10.0);
}

#[tokio::test(start_paused = true)]
async fn follow_fails_if_the_first_configuration_is_not_valid() {
    let mut bad = host(10.0);
    bad.limiter.root.children[0].weight = 0;
    let (_tx, rx) = watch::channel(bad);
    assert!(Limiter::follow(rx, |h: &HostConfig| h.limiter.clone(), quiet()).is_err());
}

#[tokio::test(start_paused = true)]
async fn follow_stops_when_the_last_limiter_is_dropped() {
    let (tx, rx) = watch::channel(host(10.0));
    let (emitter, drain) = drained();
    let l = Limiter::follow(rx, |h: &HostConfig| h.limiter.clone(), emitter).unwrap();
    let l2 = l.clone();
    drop(l);
    settle().await;
    assert_eq!(tx.receiver_count(), 1, "a clone is alive");
    drop(l2);
    settle().await;
    assert_eq!(tx.receiver_count(), 0, "the task stopped");
    assert!(
        drains(drain).await,
        "the driver stopped and dropped the emitter"
    );
}

#[tokio::test(start_paused = true)]
async fn the_limiter_works_after_the_channel_closes() {
    let (tx, rx) = watch::channel(host(10.0));
    let (emitter, drain) = drained();
    let l = Limiter::follow(rx, |h: &HostConfig| h.limiter.clone(), emitter).unwrap();
    drop(tx);
    settle().await;
    l.acquire(Request::new("a"))
        .await
        .unwrap()
        .finish(Outcome::success());
    drop(l);
    settle().await;
    assert!(
        drains(drain).await,
        "the follow task and the driver stopped"
    );
}

#[tokio::test(start_paused = true)]
async fn the_driver_stops_when_the_last_limiter_is_dropped() {
    let (emitter, drain) = drained();
    let l = Limiter::new(config(rate(1.0, 1.0), vec![node("a", 1)]), emitter).unwrap();
    let p = l.acquire(Request::new("a")).await.unwrap();
    drop(l);
    settle().await;
    // The permit keeps the shared state, and its finish still works.
    p.finish(Outcome::success());
    assert!(drains(drain).await);
}
