//! The tests of the batches (design section 10, tests 15 to 24).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{Batches, capture, within};
use ductkit_observer::{Emitter, Observer};
use tokio::time::Instant;

/// An observer that implements `observe` and `max_batch`, but not `observe_batch`.
struct EachWithMax(Mutex<Vec<u32>>);

#[async_trait]
impl Observer<u32> for EachWithMax {
    async fn observe(&self, event: u32) {
        tokio::time::sleep(Duration::from_millis(1)).await;
        self.0.lock().unwrap().push(event);
    }

    fn max_batch(&self) -> usize {
        10
    }
}

// Test 15.
#[tokio::test(start_paused = true)]
async fn the_default_observe_batch_gives_each_event_to_observe_in_order() {
    let observer = Arc::new(EachWithMax(Mutex::new(Vec::new())));
    let (emitter, _drain) = Emitter::new(observer.clone());
    for n in 0..25 {
        emitter.send(n);
    }
    emitter.flush().await;
    assert_eq!(*observer.0.lock().unwrap(), (0..25).collect::<Vec<_>>());
}

// Test 16.
#[tokio::test]
async fn the_task_takes_the_waiting_events_in_batches_of_max_batch() {
    let observer = Batches::holding(10, &[0]);
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(0);
    observer.wait_started(1).await;
    for n in 1..=25 {
        emitter.send(n);
    }
    observer.release();
    within(emitter.flush()).await;
    assert_eq!(
        observer.finished(),
        vec![
            vec![0],
            (1..=10).collect::<Vec<_>>(),
            (11..=20).collect(),
            (21..=25).collect(),
        ]
    );
}

// Test 17.
#[tokio::test(start_paused = true)]
async fn the_task_does_not_wait_to_fill_a_batch() {
    let observer = Batches::new(500);
    let (emitter, _drain) = Emitter::new(observer.clone());
    let start = Instant::now();
    emitter.send_and_wait(1).await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(observer.finished(), vec![vec![1]]);
}

// Test 18.
#[tokio::test(start_paused = true)]
async fn each_send_and_wait_of_a_batch_completes_after_the_whole_batch() {
    let observer = Batches::slow(10, &[0], Duration::from_secs(1));
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(0);
    observer.wait_started(1).await;
    let waits: Vec<_> = (1..=3).map(|n| emitter.send_and_wait(n)).collect();
    observer.release();
    let checks = waits.into_iter().map(|wait| {
        let observer = observer.clone();
        async move {
            wait.await;
            observer.finished()
        }
    });
    for finished in futures_util::future::join_all(checks).await {
        assert_eq!(finished, vec![vec![0], vec![1, 2, 3]]);
    }
}

// Test 19.
#[tokio::test]
async fn a_flush_inside_a_batch_completes_after_the_batch() {
    let observer = Batches::holding(10, &[0, 1]);
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(0);
    observer.wait_started(1).await;
    emitter.send(1);
    let flush = emitter.flush();
    emitter.send(2);
    observer.release();
    observer.wait_started(2).await;
    let flush = tokio::spawn(flush);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!flush.is_finished());
    assert_eq!(observer.started()[1], vec![1, 2]);
    observer.release();
    within(flush).await.unwrap();
    assert_eq!(observer.finished(), vec![vec![0], vec![1, 2]]);
}

// Test 19.
#[tokio::test]
async fn a_queue_with_only_flush_markers_does_not_call_the_observer() {
    let observer = Batches::new(10);
    let (emitter, _drain) = Emitter::new(observer.clone());
    let first = emitter.flush();
    let second = emitter.flush();
    within(first).await;
    within(second).await;
    within(emitter.flush()).await;
    assert!(observer.started().is_empty());
}

// Test 21.
#[tokio::test]
async fn a_max_batch_of_0_gives_batches_of_one_event() {
    let observer = Batches::holding(0, &[0]);
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(0);
    observer.wait_started(1).await;
    for n in 1..=5 {
        emitter.send(n);
    }
    observer.release();
    within(emitter.flush()).await;
    assert_eq!(
        observer.finished(),
        (0..=5).map(|n| vec![n]).collect::<Vec<_>>()
    );
}

// Test 22.
#[tokio::test]
async fn observe_batch_never_gets_an_empty_vec() {
    let observer = Batches::holding(3, &[0]);
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(0);
    observer.wait_started(1).await;
    let mut flushes = Vec::new();
    for n in 1..=10 {
        flushes.push(emitter.flush());
        flushes.push(emitter.flush());
        if n % 3 == 0 {
            emitter.send(n);
        }
    }
    observer.release();
    for flush in flushes {
        within(flush).await;
    }
    within(emitter.flush()).await;
    let started = observer.started();
    assert!(started.iter().all(|batch| !batch.is_empty()));
    assert_eq!(started.concat(), vec![0, 3, 6, 9]);
}

// Test 23.
#[tokio::test]
async fn the_task_calls_max_batch_one_time() {
    let observer = Batches::new(4);
    let (emitter, _drain) = Emitter::new(observer.clone());
    for n in 0..20 {
        emitter.send(n);
        if n % 5 == 0 {
            within(emitter.flush()).await;
        }
    }
    within(emitter.flush()).await;
    assert_eq!(observer.max_calls(), 1);
}

// Test 24.
#[tokio::test]
async fn a_flush_marker_counts_as_an_item_of_the_batch() {
    let observer = Batches::holding(2, &[0, 2]);
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(0);
    observer.wait_started(1).await;
    emitter.send(1);
    let flush = emitter.flush();
    emitter.send(2);
    observer.release();
    within(flush).await;
    assert_eq!(observer.finished(), vec![vec![0], vec![1]]);
    observer.wait_started(3).await;
    assert_eq!(observer.started()[2], vec![2]);
    observer.release();
    within(emitter.flush()).await;
    assert_eq!(observer.finished(), vec![vec![0], vec![1], vec![2]]);
}

/// A batch observer that holds the batch with the event 0, and panics for a batch with 2.
struct PanicOn2 {
    hold: tokio::sync::Semaphore,
    entered: tokio::sync::Notify,
    batches: Mutex<Vec<Vec<u32>>>,
}

#[async_trait]
impl Observer<u32> for PanicOn2 {
    async fn observe(&self, event: u32) {
        self.observe_batch(vec![event]).await;
    }

    async fn observe_batch(&self, events: Vec<u32>) {
        if events.contains(&0) {
            self.entered.notify_one();
            self.hold.acquire().await.unwrap().forget();
        }
        if events.contains(&2) {
            panic!("the batch write failed");
        }
        self.batches.lock().unwrap().push(events);
    }

    fn max_batch(&self) -> usize {
        10
    }
}

// Test 20.
#[tokio::test]
async fn a_panic_in_observe_batch_logs_each_event_and_the_queue_continues() {
    let (logs, _guard) = capture();
    let observer = Arc::new(PanicOn2 {
        hold: tokio::sync::Semaphore::new(0),
        entered: tokio::sync::Notify::new(),
        batches: Mutex::new(Vec::new()),
    });
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(0);
    within(observer.entered.notified()).await;
    let waits: Vec<_> = (1..=3).map(|n| emitter.send_and_wait(n)).collect();
    observer.hold.add_permits(1);
    for wait in waits {
        within(wait).await;
    }
    within(emitter.send_and_wait(4)).await;
    assert_eq!(*observer.batches.lock().unwrap(), vec![vec![0], vec![4]]);
    let errors = logs.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("the batch write failed"), "{errors:?}");
    assert!(errors[0].contains("[1, 2, 3]"), "{errors:?}");
}
