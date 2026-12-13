//! Observers and helpers for the tests of the queue.

#![allow(dead_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ductkit_observer::Observer;
use tokio::sync::{Semaphore, watch};

/// An observer that implements only `observe`. It records the start and the end of each call.
pub struct Each {
    /// `observe` waits for this time before it returns.
    delay: Duration,
    /// The events for which `observe` started.
    started: watch::Sender<Vec<u32>>,
    /// The events for which `observe` returned.
    ended: Mutex<Vec<u32>>,
}

impl Each {
    pub fn new(delay: Duration) -> Arc<Self> {
        Arc::new(Each {
            delay,
            started: watch::Sender::new(Vec::new()),
            ended: Mutex::new(Vec::new()),
        })
    }

    pub fn started(&self) -> Vec<u32> {
        self.started.borrow().clone()
    }

    pub fn ended(&self) -> Vec<u32> {
        self.ended.lock().unwrap().clone()
    }
}

#[async_trait]
impl Observer<u32> for Each {
    async fn observe(&self, event: u32) {
        self.started.send_modify(|s| s.push(event));
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        self.ended.lock().unwrap().push(event);
    }
}

/// An observer that overrides `observe_batch` and `max_batch`. It records each batch.
pub struct Batches {
    max: usize,
    /// A batch that holds one of these events waits for a permit of `permits`.
    hold: Vec<u32>,
    permits: Semaphore,
    /// `observe_batch` waits for this time before it returns.
    delay: Duration,
    /// The batches for which `observe_batch` started.
    started: watch::Sender<Vec<Vec<u32>>>,
    /// The batches for which `observe_batch` returned.
    finished: Mutex<Vec<Vec<u32>>>,
    /// The number of calls of `max_batch`.
    max_calls: AtomicUsize,
}

impl Batches {
    pub fn new(max: usize) -> Arc<Self> {
        Batches::holding(max, &[])
    }

    /// Makes an observer whose batch waits for `release` when it holds one of `hold`.
    pub fn holding(max: usize, hold: &[u32]) -> Arc<Self> {
        Batches::build(max, hold, Duration::ZERO)
    }

    /// Makes an observer whose `observe_batch` returns after `delay`.
    pub fn slow(max: usize, hold: &[u32], delay: Duration) -> Arc<Self> {
        Batches::build(max, hold, delay)
    }

    fn build(max: usize, hold: &[u32], delay: Duration) -> Arc<Self> {
        Arc::new(Batches {
            max,
            hold: hold.to_vec(),
            permits: Semaphore::new(0),
            delay,
            started: watch::Sender::new(Vec::new()),
            finished: Mutex::new(Vec::new()),
            max_calls: AtomicUsize::new(0),
        })
    }

    /// Lets one held batch continue.
    pub fn release(&self) {
        self.permits.add_permits(1);
    }

    pub fn started(&self) -> Vec<Vec<u32>> {
        self.started.borrow().clone()
    }

    pub fn finished(&self) -> Vec<Vec<u32>> {
        self.finished.lock().unwrap().clone()
    }

    pub fn max_calls(&self) -> usize {
        self.max_calls.load(Ordering::SeqCst)
    }

    /// Waits until `observe_batch` has started `count` batches or more.
    pub async fn wait_started(&self, count: usize) {
        let mut receiver = self.started.subscribe();
        tokio::time::timeout(
            Duration::from_secs(30),
            receiver.wait_for(|b| b.len() >= count),
        )
        .await
        .expect("the batches did not start in time")
        .unwrap();
    }
}

#[async_trait]
impl Observer<u32> for Batches {
    async fn observe(&self, event: u32) {
        self.observe_batch(vec![event]).await;
    }

    async fn observe_batch(&self, events: Vec<u32>) {
        self.started.send_modify(|b| b.push(events.clone()));
        if events.iter().any(|e| self.hold.contains(e)) {
            self.permits.acquire().await.unwrap().forget();
        }
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        self.finished.lock().unwrap().push(events);
    }

    fn max_batch(&self) -> usize {
        self.max_calls.fetch_add(1, Ordering::SeqCst);
        self.max
    }
}

/// The log output of a test.
#[derive(Clone, Default)]
pub struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// The lines of the log at level `ERROR`.
    pub fn errors(&self) -> Vec<String> {
        self.text()
            .lines()
            .filter(|line| line.contains("ERROR"))
            .map(str::to_owned)
            .collect()
    }
}

impl std::io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;

    fn make_writer(&'a self) -> Logs {
        self.clone()
    }
}

/// Sends the logs of this thread to a buffer until the guard is dropped. Use it with a
/// runtime that runs on the current thread, so that the queue task logs to the buffer too.
pub fn capture() -> (Logs, tracing::subscriber::DefaultGuard) {
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}

/// Runs `future` with a time limit of 10 seconds, so that a hang fails the test.
pub async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("the future did not complete in time")
}
