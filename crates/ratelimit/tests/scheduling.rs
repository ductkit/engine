//! The scheduling tree and the limits (design sections 3, 4 and 5), with the paused Tokio time.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use common::*;
use ductkit_ratelimit::{
    AcquireError, LimitConfig, LimiterConfig, NodeConfig, NodePath, Outcome, Policy, Request,
};
use tokio::time::{Instant, sleep, timeout};

fn ratio(n: usize, total: usize) -> f64 {
    n as f64 / total as f64
}

#[tokio::test(start_paused = true)]
async fn one_leaf_alone_gets_the_full_rate() {
    let l = limiter(config(rate(10.0, 1.0), vec![node("a", 1), node("b", 9)]));
    let log = Log::default();
    let t0 = Instant::now();
    let h = callers(&l, "a", 5, &log);
    sleep(secs(10)).await;
    let n = count(&log, "a", t0, t0 + secs(10));
    assert!((99..=101).contains(&n), "{n} grants in 10 s at 10/s");
    stop(h);
}

async fn three_weighted_leaves(callers_each: usize) {
    let l = limiter(config(
        rate(100.0, 1.0),
        vec![node("fetch", 6), node("backfill", 3), node("sweep", 1)],
    ));
    let log = Log::default();
    let t0 = Instant::now();
    let mut h = callers(&l, "fetch", callers_each, &log);
    h.extend(callers(&l, "backfill", callers_each, &log));
    h.extend(callers(&l, "sweep", callers_each, &log));
    sleep(secs(10)).await;
    let end = t0 + secs(10);
    let (f, b, s) = (
        count(&log, "fetch", t0, end),
        count(&log, "backfill", t0, end),
        count(&log, "sweep", t0, end),
    );
    let total = f + b + s;
    assert!((995..=1005).contains(&total), "total {total}");
    assert!((ratio(f, total) - 0.6).abs() < 0.01, "fetch {f} of {total}");
    assert!(
        (ratio(b, total) - 0.3).abs() < 0.01,
        "backfill {b} of {total}"
    );
    assert!((ratio(s, total) - 0.1).abs() < 0.01, "sweep {s} of {total}");
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn grants_are_in_the_ratio_of_the_weights() {
    three_weighted_leaves(5).await;
}

#[tokio::test(start_paused = true)]
async fn weights_hold_with_callers_that_have_one_request_at_a_time() {
    three_weighted_leaves(1).await;
}

#[tokio::test(start_paused = true)]
async fn an_idle_leaf_saves_no_credit() {
    let l = limiter(config(rate(100.0, 1.0), vec![node("a", 1), node("b", 1)]));
    let log = Log::default();
    let mut h = callers(&l, "a", 3, &log);
    sleep(secs(10)).await;
    let t1 = Instant::now();
    h.extend(callers(&l, "b", 3, &log));
    sleep(secs(2)).await;
    let a = count(&log, "a", t1, t1 + secs(2));
    let b = count(&log, "b", t1, t1 + secs(2));
    assert!(
        b <= a + 2,
        "b {b}, a {a}: b must not take more than its share"
    );
    assert!(a <= b + 2, "b {b}, a {a}");
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn a_leaf_held_by_its_own_limit_saves_no_credit() {
    let mut c = config(
        rate(100.0, 1.0),
        vec![node("a", 1), node("b", 1), node("h", 1)],
    );
    c.limits.insert("ep".into(), concurrency(1));
    c.root.children[0].limits = vec!["ep".into()];
    c.root.children[2].limits = vec!["ep".into()];
    let l = limiter(c);
    // The node `h` holds the only slot of `ep` for 10 s.
    let hold = l.acquire(Request::new("h")).await.unwrap();
    let log = Log::default();
    let mut h = callers(&l, "a", 3, &log);
    h.extend(callers(&l, "b", 3, &log));
    sleep(secs(10)).await;
    let t1 = Instant::now();
    assert_eq!(count(&log, "a", t1 - secs(10), t1), 0, "a is held");
    hold.finish(Outcome::success());
    sleep(secs(2)).await;
    let a = count(&log, "a", t1, t1 + secs(2));
    let b = count(&log, "b", t1, t1 + secs(2));
    assert!(
        a <= b + 2,
        "a {a}, b {b}: a gets at most about one extra grant"
    );
    assert!(b <= a + 2, "a {a}, b {b}");
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn priority_gives_each_grant_to_the_first_waiting_child() {
    let mut c = config(rate(100.0, 1.0), vec![node("first", 1), node("second", 1)]);
    c.root.policy = Policy::Priority;
    let l = limiter(c.clone());
    let log = Log::default();
    let t0 = Instant::now();
    let mut h = callers(&l, "first", 3, &log);
    h.extend(callers(&l, "second", 3, &log));
    sleep(secs(5)).await;
    assert_eq!(count(&log, "second", t0, t0 + secs(5)), 0);
    stop(h);

    // With a rate limit on the first child, the second child gets the rest of the root rate.
    c.limits.insert("first-limit".into(), rate(10.0, 1.0));
    c.root.children[0].limits = vec!["first-limit".into()];
    let l = limiter(c);
    let log = Log::default();
    let t0 = Instant::now();
    let mut h = callers(&l, "first", 3, &log);
    h.extend(callers(&l, "second", 3, &log));
    sleep(secs(10)).await;
    let first = count(&log, "first", t0, t0 + secs(10));
    let second = count(&log, "second", t0, t0 + secs(10));
    assert!((99..=101).contains(&first), "first {first}");
    assert!((895..=905).contains(&second), "second {second}");
    stop(h);
}

/// A root with the policy `deadline`, a template, and the root limit 1/s.
fn deadline_limiter(default_deadline_ms: u64) -> ductkit_ratelimit::Limiter {
    let mut c = config(rate(1.0, 1.0), vec![]);
    c.root.policy = Policy::Deadline;
    c.root.default_deadline_ms = default_deadline_ms;
    c.root.dynamic = Some(Box::new(base_node("")));
    limiter(c)
}

/// Starts one request for each path, in this order, and returns the order of the grants.
async fn grant_order(l: &ductkit_ratelimit::Limiter, paths: &[&str]) -> Vec<String> {
    // Use the one token of the bucket, so that the next grant is in 1 s.
    l.acquire(Request::new("warm"))
        .await
        .unwrap()
        .finish(Outcome::success());
    let log = Log::default();
    let mut h = Vec::new();
    for p in paths {
        let l = l.clone();
        let log = log.clone();
        let p = p.to_string();
        h.push(tokio::spawn(async move {
            let permit = l.acquire(Request::new(p.as_str())).await.unwrap();
            log.lock().unwrap().push((p, Instant::now()));
            permit.finish(Outcome::success());
        }));
        settle().await;
    }
    for h in h {
        h.await.unwrap();
    }
    log.lock().unwrap().iter().map(|(p, _)| p.clone()).collect()
}

#[tokio::test(start_paused = true)]
async fn the_earliest_deadline_goes_first() {
    let l = deadline_limiter(2_000);
    let t0 = Instant::now();
    l.set_deadline(&"x".into(), Some(t0 + secs(10))).unwrap();
    l.set_deadline(&"y".into(), Some(t0 + secs(5))).unwrap();
    // z has no deadline: its default deadline is t0 + 2 s, the earliest.
    let order = grant_order(&l, &["x", "y", "z"]).await;
    assert_eq!(order, ["z", "y", "x"]);
}

#[tokio::test(start_paused = true)]
async fn a_cleared_deadline_becomes_the_default_deadline() {
    let l = deadline_limiter(2_000);
    let t0 = Instant::now();
    l.set_deadline(&"x".into(), Some(t0 + secs(100))).unwrap();
    l.set_deadline(&"y".into(), Some(t0 + secs(5))).unwrap();
    l.set_deadline(&"x".into(), None).unwrap();
    let order = grant_order(&l, &["y", "x"]).await;
    assert_eq!(order, ["x", "y"]);
}

#[tokio::test(start_paused = true)]
async fn a_child_with_no_deadline_does_not_starve() {
    let l = deadline_limiter(3_000);
    let log = Log::default();
    let t0 = Instant::now();
    // x always waits, with a deadline that is always 10 s after now.
    let lx = l.clone();
    let logx = log.clone();
    let hx = tokio::spawn(async move {
        loop {
            lx.set_deadline(&"x".into(), Some(Instant::now() + secs(10)))
                .unwrap();
            let p = lx.acquire(Request::new("x")).await.unwrap();
            logx.lock().unwrap().push(("x".into(), Instant::now()));
            p.finish(Outcome::success());
        }
    });
    let h = callers(&l, "z", 1, &log);
    sleep(secs(60)).await;
    assert!(count(&log, "z", t0, t0 + secs(60)) >= 10);
    hx.abort();
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn a_child_with_no_deadline_and_many_callers_does_not_starve_its_siblings() {
    let l = deadline_limiter(10_000);
    let log = Log::default();
    // x is on schedule: before each request, its deadline is 5 s after now.
    let lx = l.clone();
    let logx = log.clone();
    let hx = tokio::spawn(async move {
        loop {
            lx.set_deadline(&"x".into(), Some(Instant::now() + secs(5)))
                .unwrap();
            let p = lx.acquire(Request::new("x")).await.unwrap();
            logx.lock().unwrap().push(("x".into(), Instant::now()));
            p.finish(Outcome::success());
        }
    });
    // z has no deadline and three callers, so it always waits.
    let h = callers(&l, "z", 3, &log);
    sleep(secs(100)).await;
    let t = Instant::now();
    sleep(secs(100)).await;
    let x = count(&log, "x", t, t + secs(100));
    assert!(x >= 30, "x got {x} grants of 100");
    hx.abort();
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn a_request_that_waits_for_its_limit_does_not_block_the_others() {
    let mut c = config(rate(100.0, 10.0), vec![node("a", 1), node("b", 1)]);
    c.limits.insert("ep".into(), rate(0.001, 1.0));
    let l = limiter(c);
    // Empty the bucket of `ep`.
    l.acquire(Request::new("a").limit("ep"))
        .await
        .unwrap()
        .finish(Outcome::success());
    let la = l.clone();
    let blocked =
        tokio::spawn(async move { la.acquire(Request::new("a").limit("ep")).await.map(|_| ()) });
    settle().await;
    timeout(ms(100), l.acquire(Request::new("a")))
        .await
        .expect("a later request in the same leaf goes")
        .unwrap();
    timeout(ms(100), l.acquire(Request::new("b")))
        .await
        .expect("a request in another leaf goes")
        .unwrap();
    assert!(!blocked.is_finished());
    blocked.abort();
}

fn dynamic_config() -> LimiterConfig {
    let mut sweep = base_node("sweep");
    sweep.policy = Policy::Deadline;
    sweep.dynamic = Some(Box::new(NodeConfig {
        idle_ttl_ms: 1_000,
        ..base_node("")
    }));
    let mut c = config(rate(100.0, 10.0), vec![node("fetch", 1), sweep]);
    c.limit_templates.insert(
        "endpoint:".into(),
        LimitConfig {
            idle_ttl_ms: 1_000,
            ..rate(5.0, 5.0)
        },
    );
    c.limit_templates.insert(
        "endpoint:/v1/".into(),
        LimitConfig {
            idle_ttl_ms: 1_000,
            ..rate(7.0, 5.0)
        },
    );
    c
}

#[tokio::test(start_paused = true)]
async fn dynamic_nodes_are_made_on_use_and_removed_when_idle() {
    let l = limiter(dynamic_config());
    l.acquire(Request::new("sweep/customers"))
        .await
        .unwrap()
        .finish(Outcome::success());
    let t0 = Instant::now();
    l.set_deadline(&"sweep/subscriptions".into(), Some(t0 + secs(3600)))
        .unwrap();
    let s = l.snapshot();
    assert!(s.node("sweep/customers").is_some());
    assert_eq!(
        s.node("sweep/subscriptions").unwrap().deadline,
        Some(t0 + secs(3600))
    );
    sleep(ms(1_500)).await;
    let s = l.snapshot();
    assert!(
        s.node("sweep/customers").is_none(),
        "removed after its idle time"
    );
    assert!(
        s.node("sweep/subscriptions").is_none(),
        "removed also with a deadline"
    );
    assert!(s.node("sweep").is_some(), "a static node stays");
}

#[tokio::test(start_paused = true)]
async fn a_child_that_comes_back_is_not_behind_by_the_stride_of_its_sibling() {
    // Stride rule 3: the virtual time is the pass of `a` before its last increase. So `b`
    // starts at the pass of `a` minus one stride, and gets the next grant.
    let l = limiter(config(rate(10.0, 1.0), vec![node("a", 1), node("b", 1)]));
    let log = Log::default();
    let mut h = callers(&l, "a", 3, &log);
    sleep(ms(1_050)).await;
    h.extend(callers(&l, "b", 1, &log));
    let t = Instant::now();
    sleep(ms(100)).await;
    assert_eq!(count(&log, "b", t, t + ms(100)), 1, "b gets the next grant");
    stop(h);
}

#[tokio::test(start_paused = true)]
async fn a_dynamic_parent_waits_for_the_idle_time_of_its_children() {
    let mut c = config(rate(100.0, 10.0), vec![]);
    c.root.dynamic = Some(Box::new(NodeConfig {
        idle_ttl_ms: 1_000,
        policy: Policy::Deadline,
        dynamic: Some(Box::new(NodeConfig {
            idle_ttl_ms: 100_000,
            ..base_node("")
        })),
        ..base_node("")
    }));
    let l = limiter(c);
    let t0 = Instant::now();
    l.set_deadline(&"p/c".into(), Some(t0 + secs(3600)))
        .unwrap();
    sleep(secs(2)).await;
    assert_eq!(
        l.snapshot().node("p/c").map(|n| n.deadline),
        Some(Some(t0 + secs(3600))),
        "the child is kept for its own idle time"
    );
    sleep(secs(100)).await;
    let s = l.snapshot();
    assert!(s.node("p/c").is_none());
    assert!(s.node("p").is_none());
}

#[tokio::test(start_paused = true)]
async fn an_idle_limit_from_a_template_stays_while_a_request_waits_for_it() {
    let mut c = config(rate(100.0, 10.0), vec![node("a", 1)]);
    c.limit_templates.insert(
        "endpoint:".into(),
        LimitConfig {
            idle_ttl_ms: 1_000,
            ..rate(0.001, 1.0)
        },
    );
    let l = limiter(c);
    l.acquire(Request::new("a").limit("endpoint:/x"))
        .await
        .unwrap()
        .finish(Outcome::success());
    let lw = l.clone();
    let w = tokio::spawn(async move {
        lw.acquire(Request::new("a").limit("endpoint:/x"))
            .await
            .map(|_| ())
    });
    settle().await;
    sleep(secs(3)).await;
    assert!(l.snapshot().limit("endpoint:/x").is_some());
    assert!(!w.is_finished());
    w.abort();
}

#[tokio::test(start_paused = true)]
async fn a_node_with_a_permit_in_flight_is_not_removed() {
    let l = limiter(dynamic_config());
    let p = l.acquire(Request::new("sweep/customers")).await.unwrap();
    sleep(secs(5)).await;
    assert!(l.snapshot().node("sweep/customers").is_some());
    p.finish(Outcome::success());
    sleep(secs(2)).await;
    assert!(l.snapshot().node("sweep/customers").is_none());
}

#[tokio::test(start_paused = true)]
async fn unknown_and_wrong_paths_are_rejected() {
    let l = limiter(dynamic_config());
    let err = |r: Result<ductkit_ratelimit::Permit, AcquireError>| r.err().unwrap();
    assert_eq!(
        err(l.acquire(Request::new("fetch/x")).await),
        AcquireError::UnknownNode("fetch/x".into())
    );
    assert_eq!(
        err(l.acquire(Request::new("nope")).await),
        AcquireError::UnknownNode("nope".into())
    );
    assert_eq!(
        err(l.acquire(Request::new("sweep//x")).await),
        AcquireError::UnknownNode("sweep//x".into())
    );
    assert_eq!(
        err(l.acquire(Request::new("sweep")).await),
        AcquireError::NotALeaf("sweep".into())
    );
    assert_eq!(
        err(l.acquire(Request::new("")).await),
        AcquireError::NotALeaf("".into())
    );
    assert_eq!(
        l.remove(&"sweep".into()),
        Err(AcquireError::NotDynamic("sweep".into()))
    );
    assert_eq!(
        l.remove(&"sweep/none".into()),
        Err(AcquireError::UnknownNode("sweep/none".into()))
    );
    assert_eq!(
        l.set_deadline(&"fetch/x".into(), None),
        Err(AcquireError::UnknownNode("fetch/x".into()))
    );
    assert!(
        l.snapshot().node("sweep/x").is_none(),
        "a failed request makes no node"
    );
}

#[tokio::test(start_paused = true)]
async fn remove_fails_the_waiting_requests() {
    let mut c = dynamic_config();
    c.limits.insert("ep".into(), concurrency(1));
    let l = limiter(c);
    let hold = l
        .acquire(Request::new("sweep/x").limit("ep"))
        .await
        .unwrap();
    let lw = l.clone();
    let waiting = tokio::spawn(async move {
        lw.acquire(Request::new("sweep/x").limit("ep"))
            .await
            .map(|_| ())
    });
    settle().await;
    l.remove(&NodePath::from("sweep/x")).unwrap();
    assert_eq!(
        waiting.await.unwrap(),
        Err(AcquireError::NodeRemoved("sweep/x".into()))
    );
    assert!(l.snapshot().node("sweep/x").is_none());
    // The permit in flight stays valid.
    hold.finish(Outcome::success());
}

#[tokio::test(start_paused = true)]
async fn limits_are_made_from_templates() {
    let l = limiter(dynamic_config());
    l.acquire(Request::new("fetch").limit("endpoint:/v1/customers"))
        .await
        .unwrap()
        .finish(Outcome::success());
    l.acquire(Request::new("fetch").limit("endpoint:/v2/x"))
        .await
        .unwrap()
        .finish(Outcome::success());
    let s = l.snapshot();
    assert_eq!(
        s.limit("endpoint:/v1/customers").unwrap().rate,
        Some(7.0),
        "the longest prefix wins"
    );
    assert_eq!(s.limit("endpoint:/v2/x").unwrap().rate, Some(5.0));
    sleep(ms(1_500)).await;
    let s = l.snapshot();
    assert!(
        s.limit("endpoint:/v1/customers").is_none(),
        "removed when idle"
    );
    assert!(s.limit("account").is_some(), "a fixed limit stays");
}

#[tokio::test(start_paused = true)]
async fn unknown_limits_and_high_costs_are_rejected() {
    let l = limiter(dynamic_config());
    assert_eq!(
        l.acquire(Request::new("fetch").limit("nope")).await.err(),
        Some(AcquireError::UnknownLimit("nope".into()))
    );
    assert!(matches!(
        l.acquire(Request::new("fetch").limit("endpoint:/v1/x").cost(6))
            .await
            .err(),
        Some(AcquireError::CostTooHigh { cost: 6, .. })
    ));
    assert!(
        l.snapshot().limit("endpoint:/v1/x").is_none(),
        "a failed request makes no limit"
    );
    l.acquire(Request::new("fetch").cost(10)).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_cost_takes_tokens() {
    let l = limiter(config(rate(1.0, 5.0), vec![node("a", 1)]));
    let t0 = Instant::now();
    l.acquire(Request::new("a").cost(5)).await.unwrap();
    l.acquire(Request::new("a").cost(2)).await.unwrap();
    assert_eq!(Instant::now() - t0, secs(2));
}

#[tokio::test(start_paused = true)]
async fn not_before_delays_a_request() {
    let l = limiter(config(rate(100.0, 10.0), vec![node("a", 1)]));
    let t0 = Instant::now();
    let p = l
        .acquire(Request::new("a").not_before(t0 + secs(3)))
        .await
        .unwrap();
    assert_eq!(p.granted_at(), t0 + secs(3));
}

#[tokio::test(start_paused = true)]
async fn a_concurrency_limit_holds_requests_until_a_permit_finishes() {
    let l = limiter(config(concurrency(2), vec![node("a", 1)]));
    let p1 = l.acquire(Request::new("a")).await.unwrap();
    let p2 = l.acquire(Request::new("a")).await.unwrap();
    assert!(
        timeout(secs(10), l.acquire(Request::new("a")))
            .await
            .is_err()
    );
    assert_eq!(l.snapshot().limit("account").unwrap().in_flight, 2);
    p1.finish(Outcome::success());
    timeout(ms(1), l.acquire(Request::new("a")))
        .await
        .unwrap()
        .unwrap();
    drop(p2);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_acquire_frees_its_place() {
    let l = limiter(config(concurrency(1), vec![node("a", 1)]));
    let p = l.acquire(Request::new("a")).await.unwrap();
    assert!(timeout(ms(10), l.acquire(Request::new("a"))).await.is_err());
    let s = l.snapshot();
    assert_eq!(
        s.node("a").unwrap().waiting,
        0,
        "the dropped request does not wait"
    );
    let lb = l.clone();
    let b =
        tokio::spawn(async move { lb.acquire(Request::new("a")).await.map(|p| p.granted_at()) });
    settle().await;
    p.finish(Outcome::success());
    assert!(b.await.unwrap().is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_grant_that_the_caller_did_not_receive_returns_its_tokens_and_slots() {
    let mut c = config(rate(0.001, 1.0), vec![node("a", 1)]);
    c.limits.get_mut("account").unwrap().concurrency = Some(ductkit_ratelimit::ConcurrencyConfig {
        max: 1,
        adapt: None,
    });
    let l = limiter(c);
    let mut fut = Box::pin(l.acquire(Request::new("a")));
    // Poll the future once, so that the request waits.
    tokio::select! {
        biased;
        _ = &mut fut => panic!("the future is ready before the driver runs"),
        _ = std::future::ready(()) => {}
    }
    settle().await;
    assert_eq!(
        l.snapshot().limit("account").unwrap().in_flight,
        1,
        "the driver granted"
    );
    drop(fut);
    let s = l.snapshot();
    assert_eq!(s.limit("account").unwrap().in_flight, 0);
    assert_eq!(s.limit("account").unwrap().tokens, Some(1.0));
    assert_eq!(s.node("a").unwrap().grants, 0, "the grant does not count");
    timeout(ms(1), l.acquire(Request::new("a")))
        .await
        .expect("the token came back")
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_dropped_permit_returns_its_slots_but_not_its_tokens() {
    let mut c = config(rate(0.001, 1.0), vec![node("a", 1)]);
    c.limits.get_mut("account").unwrap().concurrency = Some(ductkit_ratelimit::ConcurrencyConfig {
        max: 1,
        adapt: None,
    });
    let l = limiter(c);
    let p = l.acquire(Request::new("a")).await.unwrap();
    drop(p);
    let s = l.snapshot();
    assert_eq!(s.limit("account").unwrap().in_flight, 0);
    assert!(s.limit("account").unwrap().tokens.unwrap() < 0.01);
    assert!(
        timeout(secs(10), l.acquire(Request::new("a")))
            .await
            .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn the_snapshot_shows_waiting_requests_and_grants() {
    let l = limiter(config(concurrency(1), vec![node("a", 1), node("b", 1)]));
    let p = l.acquire(Request::new("a")).await.unwrap();
    let lw = l.clone();
    let w = tokio::spawn(async move { lw.acquire(Request::new("b")).await.map(|_| ()) });
    settle().await;
    let s = l.snapshot();
    assert_eq!(s.node("a").unwrap().grants, 1);
    assert_eq!(s.node("a").unwrap().in_flight, 1);
    assert_eq!(s.node("b").unwrap().waiting, 1);
    assert_eq!(s.node("").unwrap().waiting, 1);
    assert_eq!(s.node("").unwrap().grants, 1);
    assert_eq!(s.limit("account").unwrap().concurrency, Some(1));
    drop(p);
    w.await.unwrap().unwrap();
}
