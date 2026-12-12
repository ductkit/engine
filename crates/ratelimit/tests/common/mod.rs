//! Helpers for the tests of the limiter.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ductkit_ratelimit::{
    ConcurrencyConfig, EventSink, LimitConfig, Limiter, LimiterConfig, LimiterEvent, NodeConfig,
    Outcome, Policy, RateConfig, Request,
};
use tokio::task::JoinHandle;
use tokio::time::Instant;

pub fn quiet() -> EventSink {
    Arc::new(|_| {})
}

pub type Events = Arc<Mutex<Vec<LimiterEvent>>>;

pub fn recorder() -> (EventSink, Events) {
    let events: Events = Arc::default();
    let e = events.clone();
    (Arc::new(move |ev| e.lock().unwrap().push(ev)), events)
}

/// A node with a value for each field: weighted, weight 1, no limits, no children, no
/// template, no breaker, no backoff and no retry budget.
pub fn base_node(name: &str) -> NodeConfig {
    NodeConfig {
        name: name.to_owned(),
        policy: Policy::Weighted,
        weight: 1,
        limits: Vec::new(),
        breaker: None,
        backoff: None,
        retry_budget: None,
        children: Vec::new(),
        dynamic: None,
        idle_ttl_ms: 600_000,
        default_deadline_ms: 3_600_000,
    }
}

/// A limit with no rate and no concurrency limit. It is not valid alone: add one of them.
pub fn no_limit() -> LimitConfig {
    LimitConfig {
        rate: None,
        concurrency: None,
        idle_ttl_ms: 600_000,
    }
}

/// A configuration with a root that has no limits, and no limits.
pub fn base_config() -> LimiterConfig {
    LimiterConfig {
        root: base_node(""),
        limits: BTreeMap::new(),
        limit_templates: BTreeMap::new(),
        seed: None,
    }
}

pub fn rate(rate: f64, burst: f64) -> LimitConfig {
    LimitConfig {
        rate: Some(RateConfig {
            rate,
            burst,
            adapt: None,
        }),
        ..no_limit()
    }
}

pub fn concurrency(max: u32) -> LimitConfig {
    LimitConfig {
        concurrency: Some(ConcurrencyConfig { max, adapt: None }),
        ..no_limit()
    }
}

pub fn node(name: &str, weight: u32) -> NodeConfig {
    NodeConfig {
        weight,
        ..base_node(name)
    }
}

/// A root with the limit `account` and these children.
pub fn config(account: LimitConfig, children: Vec<NodeConfig>) -> LimiterConfig {
    let mut c = base_config();
    c.limits.insert("account".into(), account);
    c.root.limits = vec!["account".into()];
    c.root.children = children;
    c.seed = Some(1);
    c
}

pub fn limiter(config: LimiterConfig) -> Limiter {
    Limiter::new(config, quiet()).expect("valid configuration")
}

/// The grants: the leaf and the time.
pub type Log = Arc<Mutex<Vec<(String, Instant)>>>;

/// Spawns `n` callers that each send requests to `path` without a pause: acquire, record the
/// grant, finish with a success, and again.
pub fn callers(limiter: &Limiter, path: &str, n: usize, log: &Log) -> Vec<JoinHandle<()>> {
    (0..n)
        .map(|_| {
            let limiter = limiter.clone();
            let log = log.clone();
            let path = path.to_owned();
            tokio::spawn(async move {
                loop {
                    let permit = limiter.acquire(Request::new(path.as_str())).await.unwrap();
                    log.lock().unwrap().push((path.clone(), Instant::now()));
                    permit.finish(Outcome::success());
                }
            })
        })
        .collect()
}

/// The number of grants of `path` in [from, to).
pub fn count(log: &Log, path: &str, from: Instant, to: Instant) -> usize {
    log.lock()
        .unwrap()
        .iter()
        .filter(|(p, t)| p == path && *t >= from && *t < to)
        .count()
}

pub fn stop(handles: Vec<JoinHandle<()>>) {
    for h in handles {
        h.abort();
    }
}

pub fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

pub fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// Lets the driver and the spawned tasks run, with no move of the time.
pub async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}
