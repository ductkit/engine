//! The close of the limiter (observer design section 6.1), with the paused Tokio time.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use common::*;
use ductkit_ratelimit::{
    AcquireError, BreakerConfig, Limiter, LimiterConfig, LimiterEvent, Outcome, Request,
};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::time::{sleep_until, timeout};

#[derive(Clone, PartialEq)]
struct HostConfig {
    limiter: LimiterConfig,
}

fn host(rate_per_second: f64) -> HostConfig {
    HostConfig {
        limiter: config(rate(rate_per_second, 10.0), vec![node("a", 1)]),
    }
}

/// Calls `close_and_wait`. Panics if it does not complete in 10 seconds of Tokio time.
async fn close(l: &Limiter) {
    timeout(secs(10), l.close_and_wait())
        .await
        .expect("close_and_wait completed");
}

fn alive_tasks() -> usize {
    Handle::current().metrics().num_alive_tasks()
}

#[tokio::test(start_paused = true)]
async fn close_and_wait_stops_the_driver_and_the_task_of_follow() {
    let emitter = quiet();
    let before = alive_tasks();
    let (tx, rx) = watch::channel(host(10.0));
    let l = Limiter::follow(rx, |h: &HostConfig| h.limiter.clone(), emitter).unwrap();
    settle().await;
    assert_eq!(
        alive_tasks(),
        before + 2,
        "the driver and the task of follow run"
    );

    close(&l).await;
    assert_eq!(tx.receiver_count(), 0, "the task of follow stopped");
    assert_eq!(alive_tasks(), before, "the driver stopped");

    // A second call also completes.
    close(&l).await;
}

#[tokio::test(start_paused = true)]
async fn a_waiting_acquire_and_a_later_acquire_return_closed() {
    let emitter = quiet();
    let before = alive_tasks();
    let l = Limiter::new(config(rate(1.0, 1.0), vec![node("a", 1)]), emitter).unwrap();
    l.acquire(Request::new("a"))
        .await
        .unwrap()
        .finish(Outcome::success());
    // The bucket is empty, so this request waits for 1 second.
    let waiting = tokio::spawn({
        let l = l.clone();
        async move { l.acquire(Request::new("a")).await }
    });
    settle().await;
    assert_eq!(l.snapshot().node("a").unwrap().waiting, 1);

    close(&l).await;
    let reply = timeout(secs(10), waiting)
        .await
        .expect("the waiting acquire returned")
        .unwrap();
    assert_eq!(reply.unwrap_err(), AcquireError::Closed);
    assert_eq!(alive_tasks(), before, "the driver stopped");
    assert_eq!(
        l.acquire(Request::new("a")).await.unwrap_err(),
        AcquireError::Closed
    );
}

#[tokio::test(start_paused = true)]
async fn after_close_and_wait_a_change_of_the_channel_sends_no_event() {
    let (tx, rx) = watch::channel(host(10.0));
    let (emitter, events) = recorder();
    let l = Limiter::follow(rx, |h: &HostConfig| h.limiter.clone(), emitter).unwrap();
    close(&l).await;

    // A valid configuration and a configuration that is not valid.
    tx.send_replace(host(20.0));
    settle().await;
    let mut bad = host(30.0);
    bad.limiter.root.children[0].weight = 0;
    tx.send_replace(bad);
    settle().await;
    assert!(events.take().await.is_empty());
    assert_eq!(l.snapshot().limit("account").unwrap().rate, Some(10.0));
}

#[tokio::test(start_paused = true)]
async fn two_calls_at_the_same_time_complete_after_the_tasks_stopped() {
    let emitter = quiet();
    let before = alive_tasks();
    let (tx, rx) = watch::channel(host(10.0));
    let l1 = Limiter::follow(rx, |h: &HostConfig| h.limiter.clone(), emitter).unwrap();
    let l2 = l1.clone();
    settle().await;
    assert_eq!(alive_tasks(), before + 2);

    // Each future reads the state at the time when it completes.
    let stopped = |close| {
        let tx = &tx;
        async move {
            close.await;
            (tx.receiver_count(), alive_tasks())
        }
    };
    let both = async { tokio::join!(stopped(l1.close_and_wait()), stopped(l2.close_and_wait())) };
    let (a, b) = timeout(secs(10), both).await.expect("both calls completed");
    assert_eq!(a, (0, before), "the first call");
    assert_eq!(b, (0, before), "the second call");
}

#[tokio::test(start_paused = true)]
async fn after_close_and_wait_the_driver_sends_no_event() {
    let mut a = node("a", 1);
    a.breaker = Some(BreakerConfig {
        window: 4,
        min_failures: 2,
        failure_ratio: 0.5,
        base_ms: 1_000,
        cap_ms: 10_000,
        restart_limits: vec![],
        restart_fraction: 1.0,
    });
    let (emitter, events) = recorder();
    let l = Limiter::new(config(rate(100.0, 10.0), vec![a]), emitter).unwrap();
    let p1 = l.acquire(Request::new("a")).await.unwrap();
    let p2 = l.acquire(Request::new("a")).await.unwrap();
    p1.finish(Outcome::fault());
    p2.finish(Outcome::fault());
    let until = events
        .take()
        .await
        .iter()
        .find_map(|e| match e {
            LimiterEvent::BreakerOpened { until, .. } => Some(*until),
            _ => None,
        })
        .expect("the breaker opened");

    close(&l).await;
    // Without the close, the driver sends `BreakerHalfOpen` at this time.
    sleep_until(until + ms(1)).await;
    settle().await;
    assert!(events.take().await.is_empty());
}
