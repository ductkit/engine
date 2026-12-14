//! The close of the client (observer design section 6.2). These tests use the scripted adapter
//! and the paused Tokio time.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::time::Duration;

use common::*;
use ductkit_stripe_client::ratelimit::AcquireError;
use ductkit_stripe_client::{
    ClientConfig, ClientError, ClientEvent, Resource, Scope, StripeClient, Work,
};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::time::timeout;

fn fetch() -> Scope {
    Scope::new(Work::EntityFetch)
}

/// An adapter that finds each customer.
fn found() -> Arc<Scripted> {
    Scripted::new(|_| ok(obj("customer", "cus_1")))
}

fn alive_tasks() -> usize {
    Handle::current().metrics().num_alive_tasks()
}

/// Lets the spawned tasks run.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(10)).await;
}

/// Calls `close_and_wait`. Panics if it does not complete in 10 seconds of Tokio time.
async fn close(client: &StripeClient) {
    timeout(Duration::from_secs(10), client.close_and_wait())
        .await
        .expect("close_and_wait did not complete in 10 s");
}

#[tokio::test(start_paused = true)]
async fn close_and_wait_stops_the_task_of_follow_and_closes_the_limiter() {
    let events = Events::default();
    let before = alive_tasks();
    let (tx, rx) = watch::channel(config());
    let client = StripeClient::follow(found(), rx, |c| c.clone(), events.emitter()).unwrap();
    settle().await;
    assert_eq!(
        alive_tasks(),
        before + 2,
        "the driver of the limiter and the task of follow run"
    );

    close(&client).await;
    assert_eq!(tx.receiver_count(), 0, "the task of follow stopped");
    assert_eq!(alive_tasks(), before, "the driver of the limiter stopped");

    // A change of the channel sends no event.
    let mut next = config();
    next.retry.entity_fetch.max_attempts = 4;
    tx.send_replace(next);
    settle().await;
    let after_close = events.all().await;
    assert!(
        !after_close.contains(&ClientEvent::ConfigApplied),
        "{after_close:?}"
    );

    // A later request gets `Closed` and sends no event.
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(
        matches!(r, Err(ClientError::Limiter(AcquireError::Closed))),
        "{r:?}"
    );
    assert_eq!(events.all().await, after_close);

    // A second call also completes.
    close(&client).await;
}

#[tokio::test(start_paused = true)]
async fn a_request_in_its_retry_delay_gets_closed_and_sends_gave_up() {
    let mut c = config();
    // A long delay: the request waits in it during the close.
    c.retry.entity_fetch.base_ms = 600_000;
    c.retry.entity_fetch.cap_ms = 600_000;
    let api = Scripted::new(|_| error(500, None, None));
    let events = Events::default();
    let client = StripeClient::new(api.clone(), c, events.emitter()).unwrap();
    let request = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .scope(fetch())
                .retrieve(Resource::Customer, "cus_1")
                .await
        }
    });
    events
        .recorder()
        .wait_for_matches(1, |e| matches!(e, ClientEvent::Retry { .. }))
        .await;

    close(&client).await;
    let r = timeout(Duration::from_secs(10), request)
        .await
        .expect("the request did not return in 10 s")
        .unwrap();
    assert!(
        matches!(r, Err(ClientError::Limiter(AcquireError::Closed))),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 1);
    let own = events.own().await;
    assert!(
        matches!(
            own.as_slice(),
            [
                ClientEvent::Retry { attempt: 1, .. },
                ClientEvent::GaveUp { attempts: 1, .. },
            ]
        ),
        "{own:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn two_calls_at_the_same_time_both_wait() {
    let events = Events::default();
    let before = alive_tasks();
    let (tx, rx) = watch::channel(config());
    let c1 = StripeClient::follow(found(), rx, |c| c.clone(), events.emitter()).unwrap();
    let c2 = c1.clone();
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
    let both = async { tokio::join!(stopped(c1.close_and_wait()), stopped(c2.close_and_wait())) };
    let (a, b) = timeout(Duration::from_secs(10), both)
        .await
        .expect("the two calls did not complete in 10 s");
    assert_eq!(a, (0, before), "the first call");
    assert_eq!(b, (0, before), "the second call");
}

#[tokio::test(start_paused = true)]
async fn close_and_wait_closes_the_limiter_at_the_call() {
    let events = Events::default();
    let (tx, rx) = watch::channel(config());
    let clients = [
        (
            "new",
            StripeClient::new(found(), config(), events.emitter()).unwrap(),
        ),
        (
            "follow",
            StripeClient::follow(found(), rx, |c: &ClientConfig| c.clone(), events.emitter())
                .unwrap(),
        ),
    ];
    for (kind, client) in clients {
        // The future is dropped before its first poll.
        drop(client.close_and_wait());
        let r = client
            .scope(fetch())
            .retrieve(Resource::Customer, "cus_1")
            .await;
        assert!(
            matches!(r, Err(ClientError::Limiter(AcquireError::Closed))),
            "a client from {kind}: {r:?}"
        );
    }
    // The task of `follow` stopped at the call, so a change of the channel sends no event.
    settle().await;
    assert_eq!(tx.receiver_count(), 0, "the task of follow stopped");
    let mut next = config();
    next.retry.entity_fetch.max_attempts = 4;
    tx.send_replace(next);
    settle().await;
    let after_close = events.all().await;
    assert!(
        !after_close.contains(&ClientEvent::ConfigApplied),
        "{after_close:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_and_wait_waits_until_the_task_of_follow_has_stopped() {
    let events = Events::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(2));
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let entered_tx = Mutex::new(entered_tx);
    let (tx, rx) = watch::channel(config());
    let client = StripeClient::follow(
        found(),
        rx,
        {
            let calls = calls.clone();
            let barrier = barrier.clone();
            move |c: &ClientConfig| {
                // The first call is in `follow` itself. The task of `follow` makes the second
                // call, and it blocks there until the test releases the barrier.
                if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                    entered_tx.lock().unwrap().send(()).unwrap();
                    barrier.wait();
                }
                c.clone()
            }
        },
        events.emitter(),
    )
    .unwrap();

    let mut next = config();
    next.retry.entity_fetch.max_attempts = 4;
    tx.send_replace(next);
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the task of follow did not call select in 10 s");

    let close = tokio::spawn(client.close_and_wait());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !close.is_finished(),
        "close_and_wait completed while the task of follow was blocked"
    );

    barrier.wait();
    timeout(Duration::from_secs(10), close)
        .await
        .expect("close_and_wait did not complete in 10 s")
        .unwrap();
    assert_eq!(tx.receiver_count(), 0, "the task of follow did not stop");
    // The task of `follow` was past its `select!` at the close, but it did not apply the
    // change to the closed limiter.
    let after_close = events.all().await;
    assert!(
        !after_close.contains(&ClientEvent::ConfigApplied),
        "{after_close:?}"
    );
}
