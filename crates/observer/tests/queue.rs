//! The tests of the queue (design section 10, tests 1 to 14).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{Batches, Each, capture, within};
use ductkit_observer::testing::Recorder;
use ductkit_observer::{Drain, Emitter, Ignore, Observer};
use tokio::time::Instant;

// Test 1.
#[tokio::test]
async fn send_delivers_the_events_in_order() {
    let observer = Each::new(Duration::ZERO);
    let (emitter, _drain) = Emitter::new(observer.clone());
    for n in 0..100 {
        emitter.send(n);
    }
    within(emitter.flush()).await;
    assert_eq!(observer.ended(), (0..100).collect::<Vec<_>>());
}

/// An observer that records when two calls of `observe_batch` overlap.
#[derive(Default)]
struct Overlap {
    active: AtomicUsize,
    overlapped: AtomicBool,
    events: Mutex<Vec<u32>>,
}

#[async_trait]
impl Observer<u32> for Overlap {
    async fn observe(&self, event: u32) {
        self.observe_batch(vec![event]).await;
    }

    async fn observe_batch(&self, events: Vec<u32>) {
        if self.active.fetch_add(1, Ordering::SeqCst) != 0 {
            self.overlapped.store(true, Ordering::SeqCst);
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_micros(100)).await;
        self.events.lock().unwrap().extend(events);
        self.active.fetch_sub(1, Ordering::SeqCst);
    }

    fn max_batch(&self) -> usize {
        10
    }
}

// Test 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn observe_batch_never_runs_two_times_at_the_same_time() {
    let observer = Arc::new(Overlap::default());
    let (emitter, _drain) = Emitter::new(observer.clone());
    let mut tasks = Vec::new();
    for task in 0..8u32 {
        let emitter = emitter.clone();
        tasks.push(tokio::spawn(async move {
            for n in 0..50 {
                let event = task * 1000 + n;
                if n % 2 == 0 {
                    emitter.send(event);
                } else {
                    emitter.send_and_wait(event).await;
                }
            }
        }));
    }
    for task in tasks {
        within(task).await.unwrap();
    }
    within(emitter.flush()).await;
    assert!(!observer.overlapped.load(Ordering::SeqCst));
    assert_eq!(observer.events.lock().unwrap().len(), 400);
}

// Test 3.
#[tokio::test(start_paused = true)]
async fn send_and_wait_completes_after_observe_of_its_event_and_each_earlier_event() {
    let observer = Each::new(Duration::from_secs(1));
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(1);
    emitter.send(2);
    emitter.send_and_wait(3).await;
    assert_eq!(observer.ended(), vec![1, 2, 3]);
}

// Test 4.
#[tokio::test]
async fn a_dropped_send_and_wait_future_still_delivers_its_event() {
    let observer = Each::new(Duration::ZERO);
    let (emitter, _drain) = Emitter::new(observer.clone());
    drop(emitter.send_and_wait(1));
    within(emitter.flush()).await;
    assert_eq!(observer.ended(), vec![1]);
}

// Test 5.
#[tokio::test]
async fn a_dropped_flush_future_still_puts_its_marker_in_the_queue() {
    // With `max_batch` 2, the marker takes one place of a batch, so it splits 1 and 2.
    let observer = Batches::holding(2, &[0]);
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(0);
    observer.wait_started(1).await;
    drop(emitter.flush());
    emitter.send(1);
    emitter.send(2);
    observer.release();
    within(emitter.flush()).await;
    assert_eq!(observer.finished(), vec![vec![0], vec![1], vec![2]]);
    within(emitter.send_and_wait(3)).await;
    assert_eq!(
        observer.finished(),
        vec![vec![0], vec![1], vec![2], vec![3]]
    );
}

#[derive(Debug, Clone, PartialEq)]
enum Root {
    A(u32),
    B(Child),
}

#[derive(Debug, PartialEq)]
enum Child {
    C(u32),
    D(Grandchild),
}

#[derive(Debug, PartialEq)]
struct Grandchild(u32);

impl Clone for Child {
    fn clone(&self) -> Self {
        match self {
            Child::C(n) => Child::C(*n),
            Child::D(g) => Child::D(Grandchild(g.0)),
        }
    }
}

/// An observer of `Root` that implements only `observe`.
#[derive(Default)]
struct Roots(Mutex<Vec<Root>>);

#[async_trait]
impl Observer<Root> for Roots {
    async fn observe(&self, event: Root) {
        self.0.lock().unwrap().push(event);
    }
}

// Test 6.
#[tokio::test]
async fn the_events_of_root_and_mapped_handles_keep_the_order_of_the_calls() {
    let observer = Arc::new(Roots::default());
    let (root, _drain) = Emitter::new(observer.clone());
    let child = root.map(Root::B);
    let grandchild = child.map(Child::D);
    root.send(Root::A(1));
    grandchild.send(Grandchild(2));
    child.send(Child::C(3));
    let wait = grandchild.send_and_wait(Grandchild(4));
    root.send(Root::A(5));
    child.send(Child::C(6));
    within(wait).await;
    within(grandchild.flush()).await;
    assert_eq!(
        *observer.0.lock().unwrap(),
        vec![
            Root::A(1),
            Root::B(Child::D(Grandchild(2))),
            Root::B(Child::C(3)),
            Root::B(Child::D(Grandchild(4))),
            Root::A(5),
            Root::B(Child::C(6)),
        ]
    );
}

// Test 7.
#[tokio::test(start_paused = true)]
async fn flush_completes_after_observe_of_each_earlier_event() {
    let observer = Each::new(Duration::from_secs(1));
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(1);
    emitter.send(2);
    emitter.flush().await;
    assert_eq!(observer.ended(), vec![1, 2]);

    let mapped = emitter.map(|n: u32| n + 100);
    emitter.send(3);
    mapped.send(4);
    emitter.send(5);
    mapped.flush().await;
    assert_eq!(observer.ended(), vec![1, 2, 3, 104, 5]);
}

// Test 11.
#[tokio::test(start_paused = true)]
async fn drain_waits_for_each_handle_and_each_event() {
    let observer = Each::new(Duration::from_secs(1));
    let (emitter, drain) = Emitter::new(observer.clone());
    let clone = emitter.clone();
    let mapped = emitter.map(|n: u32| n * 10);
    drop(emitter);
    let wait = tokio::spawn(drain.wait());

    clone.send(1);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!wait.is_finished());

    drop(clone);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!wait.is_finished());

    mapped.send(2);
    mapped.send(3);
    drop(mapped);
    wait.await.unwrap();
    assert_eq!(observer.ended(), vec![1, 20, 30]);
}

// Test 12.
#[tokio::test(start_paused = true)]
async fn send_never_waits_and_each_event_of_a_slow_observer_arrives() {
    let observer = Each::new(Duration::from_millis(1));
    let (emitter, _drain) = Emitter::new(observer.clone());
    let start = Instant::now();
    for n in 0..100_000 {
        emitter.send(n);
    }
    assert_eq!(start.elapsed(), Duration::ZERO);
    // The time is paused, so the check above cannot fail. This check is the real check: no
    // `send` waited for the observer.
    assert!(observer.ended().is_empty());
    emitter.flush().await;
    assert_eq!(observer.ended(), (0..100_000).collect::<Vec<_>>());
}

// Test 13.
#[tokio::test(start_paused = true)]
async fn three_send_and_wait_calls_complete_one_after_the_other() {
    let observer = Each::new(Duration::from_secs(1));
    let (emitter, _drain) = Emitter::new(observer.clone());
    let start = Instant::now();
    let (first, second, third) = (
        emitter.send_and_wait(1),
        emitter.send_and_wait(2),
        emitter.send_and_wait(3),
    );
    let times = tokio::join!(
        async {
            first.await;
            start.elapsed()
        },
        async {
            second.await;
            start.elapsed()
        },
        async {
            third.await;
            start.elapsed()
        },
    );
    assert_eq!(
        times,
        (
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(3)
        )
    );
}

/// An observer that implements only `observe`, and panics for the event 777.
#[derive(Default)]
struct PanicOn777(Mutex<Vec<u32>>);

#[async_trait]
impl Observer<u32> for PanicOn777 {
    async fn observe(&self, event: u32) {
        if event == 777 {
            panic!("the write failed");
        }
        self.0.lock().unwrap().push(event);
    }
}

// Test 8.
#[tokio::test]
async fn a_panic_in_observe_does_not_stop_the_queue() {
    let (logs, _guard) = capture();
    let observer = Arc::new(PanicOn777::default());
    let (emitter, _drain) = Emitter::new(observer.clone());
    emitter.send(1);
    within(emitter.send_and_wait(777)).await;
    emitter.send(3);
    within(emitter.flush()).await;
    assert_eq!(*observer.0.lock().unwrap(), vec![1, 3]);
    let errors = logs.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("the write failed"), "{errors:?}");
    assert!(errors[0].contains("[777]"), "{errors:?}");
}

/// What an observer saw when it called the methods of its own queue.
#[derive(Default)]
struct Inner {
    emitter: Mutex<Option<Emitter<u32>>>,
    drain: Mutex<Option<Drain>>,
    events: Mutex<Vec<u32>>,
    /// For each call (`send_and_wait`, `flush`, `Drain::wait`): true if it completed in time.
    completed: Mutex<Vec<bool>>,
}

impl Inner {
    /// Records the event. For the event 1, it calls the methods of its own queue.
    async fn record(&self, event: u32) {
        self.events.lock().unwrap().push(event);
        if event != 1 {
            return;
        }
        let emitter = self.emitter.lock().unwrap().clone().unwrap();
        let limit = Duration::from_secs(2);
        let wait = tokio::time::timeout(limit, emitter.send_and_wait(100)).await;
        let flush = tokio::time::timeout(limit, emitter.flush()).await;
        let drain = self.drain.lock().unwrap().take().unwrap();
        let drained = tokio::time::timeout(limit, drain.wait()).await;
        *self.completed.lock().unwrap() = vec![wait.is_ok(), flush.is_ok(), drained.is_ok()];
    }
}

/// An observer that implements only `observe`, with the default `observe_batch`.
#[derive(Default)]
struct InnerEach(Inner);

#[async_trait]
impl Observer<u32> for InnerEach {
    async fn observe(&self, event: u32) {
        self.0.record(event).await;
    }
}

/// An observer that overrides `observe_batch`.
#[derive(Default)]
struct InnerBatch(Inner);

#[async_trait]
impl Observer<u32> for InnerBatch {
    async fn observe(&self, event: u32) {
        self.observe_batch(vec![event]).await;
    }

    async fn observe_batch(&self, events: Vec<u32>) {
        for event in events {
            self.0.record(event).await;
        }
    }

    fn max_batch(&self) -> usize {
        10
    }
}

/// Sends the event 1 to an observer that calls the methods of its own queue, and checks
/// that each call logs an error and completes at once.
async fn check_calls_inside_the_observer(observer: Arc<dyn Observer<u32>>, inner: &Inner) {
    let (logs, _guard) = capture();
    let (emitter, drain) = Emitter::new(observer);
    *inner.emitter.lock().unwrap() = Some(emitter.clone());
    *inner.drain.lock().unwrap() = Some(drain);
    within(emitter.send_and_wait(1)).await;
    within(emitter.flush()).await;
    assert_eq!(*inner.completed.lock().unwrap(), vec![true, true, true]);
    assert_eq!(*inner.events.lock().unwrap(), vec![1, 100]);
    let errors = logs.errors();
    assert_eq!(errors.len(), 3, "{errors:?}");
    assert!(errors[0].contains("send_and_wait"), "{errors:?}");
    assert!(errors[1].contains("flush"), "{errors:?}");
    assert!(errors[2].contains("Drain::wait"), "{errors:?}");
    inner.emitter.lock().unwrap().take();
}

// Test 9.
#[tokio::test]
async fn calls_inside_observe_on_its_own_queue_log_an_error_and_complete() {
    let observer = Arc::new(InnerEach::default());
    check_calls_inside_the_observer(observer.clone(), &observer.0).await;
}

// Test 9.
#[tokio::test]
async fn calls_inside_observe_batch_on_its_own_queue_log_an_error_and_complete() {
    let observer = Arc::new(InnerBatch::default());
    check_calls_inside_the_observer(observer.clone(), &observer.0).await;
}

// Test 10.
#[test]
fn the_methods_on_a_closed_queue_log_and_complete_at_once() {
    let (logs, _guard) = capture();
    let first = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let observer = Arc::new(Roots::default());
    let root = first.block_on(async { Emitter::new(observer.clone()).0 });
    let child = root.map(Root::B);
    drop(first);

    root.send(Root::A(41));
    child.send(Child::C(42));
    let wait = root.send_and_wait(Root::A(43));
    let child_wait = child.send_and_wait(Child::C(44));
    let flush = child.flush();

    let second = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    second.block_on(async {
        within(wait).await;
        within(child_wait).await;
        within(flush).await;
    });
    assert!(observer.0.lock().unwrap().is_empty());
    let errors = logs.errors();
    assert_eq!(errors.len(), 5, "{errors:?}");
    assert!(errors[0].contains("A(41)"), "{errors:?}");
    assert!(errors[1].contains("B(C(42))"), "{errors:?}");
    assert!(errors[2].contains("A(43)"), "{errors:?}");
    assert!(errors[3].contains("B(C(44))"), "{errors:?}");
    assert!(errors[4].contains("a flush marker"), "{errors:?}");
}

// Test 14.
#[tokio::test(start_paused = true)]
async fn the_wait_for_methods_of_recorder_complete_when_the_events_arrive() {
    let recorder = Recorder::new();
    let (emitter, _drain) = Emitter::new(Arc::new(recorder.clone()));
    let start = Instant::now();
    let waits = tokio::spawn({
        let recorder = recorder.clone();
        async move {
            recorder.wait_for(3).await;
            recorder.wait_for_matches(2, |n: &u32| n % 2 == 1).await;
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!waits.is_finished());
    emitter.send(1);
    emitter.send(2);
    emitter.send(3);
    waits.await.unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    assert_eq!(recorder.events(), vec![1, 2, 3]);
}

// Test 14.
#[tokio::test(start_paused = true)]
async fn the_wait_for_methods_of_recorder_panic_after_30_seconds() {
    let recorder = Recorder::new();
    let (emitter, _drain) = Emitter::new(Arc::new(recorder.clone()));
    emitter.send(1u32);
    emitter.flush().await;

    let wait = tokio::spawn({
        let recorder = recorder.clone();
        async move { recorder.wait_for(2).await }
    });
    let matches = tokio::spawn({
        let recorder = recorder.clone();
        async move { recorder.wait_for_matches(1, |n: &u32| *n == 2).await }
    });
    tokio::time::sleep(Duration::from_secs(29)).await;
    assert!(!wait.is_finished());
    assert!(!matches.is_finished());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(wait.await.unwrap_err().is_panic());
    assert!(matches.await.unwrap_err().is_panic());
}

#[tokio::test]
async fn an_emitter_of_ignore_completes_and_its_debug_form_has_no_fields() {
    let (emitter, _drain) = Emitter::new(Arc::new(Ignore));
    within(emitter.send_and_wait(1u32)).await;
    assert_eq!(format!("{emitter:?}"), "Emitter");
}
