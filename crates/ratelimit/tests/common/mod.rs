//! Helpers for the tests of the limiter.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ductkit_ratelimit::{
    ConcurrencyConfig, EventSink, LimitConfig, Limiter, LimiterConfig, LimiterEvent, NodeConfig,
    Outcome, RateConfig, Request,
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

pub fn rate(rate: f64, burst: f64) -> LimitConfig {
    LimitConfig {
        rate: Some(RateConfig {
            rate,
            burst,
            adapt: None,
        }),
        ..LimitConfig::default()
    }
}

pub fn concurrency(max: u32) -> LimitConfig {
    LimitConfig {
        concurrency: Some(ConcurrencyConfig { max, adapt: None }),
        ..LimitConfig::default()
    }
}

pub fn node(name: &str, weight: u32) -> NodeConfig {
    NodeConfig {
        weight,
        ..NodeConfig::named(name)
    }
}

/// A root with the limit `account` and these children.
pub fn config(account: LimitConfig, children: Vec<NodeConfig>) -> LimiterConfig {
    let mut c = LimiterConfig::default();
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
