//! Fan-out of engine events to observers (design 7.9). A required observer is waited
//! for; a best-effort observer gets its events through a bounded buffer and loses them
//! when it falls behind, so it can never slow the engine.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::mpsc;

use super::{CALL_TIMEOUT, bounded};
use crate::error::PortError;
use crate::ids::PipelineId;
use crate::ports::observer::{Delivery, Event, EventKind, Observer};
use crate::time::Clock;

/// Events a best-effort observer may have waiting before new ones are dropped.
pub const BEST_EFFORT_BUFFER: usize = 1024;

struct Inner {
    pipeline: PipelineId,
    clock: Arc<dyn Clock>,
    required: Vec<Arc<dyn Observer>>,
    best_effort: Vec<mpsc::Sender<Vec<Event>>>,
    dropped: AtomicU64,
    notices: AtomicU64,
}

/// Clones share state. `new` spawns one forwarding task per best-effort observer.
#[derive(Clone)]
pub struct Observers {
    inner: Arc<Inner>,
}

impl Observers {
    /// Spawns tokio tasks, so it must be called inside a runtime. A forwarding task ends
    /// when the last clone is dropped.
    pub fn new(
        pipeline: PipelineId,
        clock: Arc<dyn Clock>,
        observers: Vec<(Delivery, Arc<dyn Observer>)>,
    ) -> Self {
        let mut required = Vec::new();
        let mut best_effort = Vec::new();
        for (delivery, observer) in observers {
            match delivery {
                Delivery::Required => required.push(observer),
                Delivery::BestEffort => {
                    let (tx, mut rx) = mpsc::channel::<Vec<Event>>(BEST_EFFORT_BUFFER);
                    let clock = clock.clone();
                    tokio::spawn(async move {
                        while let Some(batch) = rx.recv().await {
                            // A best-effort failure is not the engine's concern.
                            let _ = bounded(
                                &*clock,
                                CALL_TIMEOUT,
                                "observer emit",
                                observer.emit(&batch),
                            )
                            .await;
                        }
                    });
                    best_effort.push(tx);
                }
            }
        }
        Self {
            inner: Arc::new(Inner {
                pipeline,
                clock,
                required,
                best_effort,
                dropped: AtomicU64::new(0),
                notices: AtomicU64::new(0),
            }),
        }
    }

    /// Stamps `at` and the pipeline.
    pub fn event(&self, id: String, kind: EventKind) -> Event {
        Event {
            id,
            at: self.inner.clock.now(),
            pipeline: self.inner.pipeline.clone(),
            kind,
        }
    }

    /// Entity events. Returns once every required observer accepted the batch, each call
    /// bounded by `CALL_TIMEOUT`; the first failure is returned. Best-effort observers
    /// get the batch through their buffer either way.
    pub async fn deliver(&self, events: Vec<Event>) -> Result<(), PortError> {
        if events.is_empty() {
            return Ok(());
        }
        for tx in &self.inner.best_effort {
            if tx.try_send(events.clone()).is_err() {
                self.inner
                    .dropped
                    .fetch_add(events.len() as u64, Ordering::Relaxed);
            }
        }
        let mut first_failure = None;
        for observer in &self.inner.required {
            let sent = bounded(
                &*self.inner.clock,
                CALL_TIMEOUT,
                "observer emit",
                observer.emit(&events),
            )
            .await;
            if let Err(e) = sent {
                first_failure.get_or_insert(e);
            }
        }
        first_failure.map_or(Ok(()), Err)
    }

    /// An event about the engine itself, ID "engine#{at micros}#{n}". Sent like `deliver`;
    /// a required observer's failure is ignored (design 7.9).
    pub async fn notice(&self, kind: EventKind) {
        let n = self.inner.notices.fetch_add(1, Ordering::Relaxed);
        let at = self.inner.clock.now();
        let id = format!("engine#{}#{n}", at.timestamp_micros());
        let _ = self.deliver(vec![self.event(id, kind)]).await;
    }

    /// Events dropped for best-effort observers since start.
    pub fn dropped(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::PortErrorKind;
    use crate::fakes::{FakeClock, RecordingObserver};
    use crate::rules::testutil::t;

    fn setup(required: &RecordingObserver, best_effort: &RecordingObserver) -> Observers {
        Observers::new(
            PipelineId("p".into()),
            Arc::new(FakeClock::new(t(0))),
            vec![
                (Delivery::Required, Arc::new(required.clone())),
                (Delivery::BestEffort, Arc::new(best_effort.clone())),
            ],
        )
    }

    fn unavailable() -> PortError {
        PortError::new(PortErrorKind::Unavailable, "down")
    }

    async fn settle() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_required_observer_is_waited_for() {
        let (req, be) = (RecordingObserver::new(), RecordingObserver::new());
        let obs = setup(&req, &be);
        let batch = vec![
            obs.event("a".into(), EventKind::PipelineStarted),
            obs.event("b".into(), EventKind::Resumed),
        ];
        obs.deliver(batch.clone()).await.unwrap();
        assert_eq!(req.events(), batch);
        settle().await;
        assert_eq!(be.events(), batch);
    }

    #[tokio::test]
    async fn a_failing_required_observer_fails_the_delivery() {
        let (req, be) = (RecordingObserver::new(), RecordingObserver::new());
        let obs = setup(&req, &be);
        req.faults().fail_next(1, unavailable());
        let batch = vec![obs.event("a".into(), EventKind::PipelineStarted)];
        let err = obs.deliver(batch.clone()).await.unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Unavailable);
        settle().await;
        assert_eq!(be.events(), batch);
    }

    #[tokio::test]
    async fn a_stuck_best_effort_observer_never_blocks() {
        let (req, be) = (RecordingObserver::new(), RecordingObserver::new());
        let obs = setup(&req, &be);
        be.faults().hold();
        for i in 0..2000 {
            let e = obs.event(format!("e{i}"), EventKind::PipelineStarted);
            obs.deliver(vec![e]).await.unwrap();
        }
        assert!(obs.dropped() > 0);
        assert_eq!(req.events().len(), 2000);
        be.faults().release();
        settle().await;
        let held = be.events().len();
        assert!(held > 0 && held <= BEST_EFFORT_BUFFER + 1, "held {held}");
    }

    #[tokio::test]
    async fn a_notice_ignores_a_required_failure() {
        let (req, be) = (RecordingObserver::new(), RecordingObserver::new());
        let obs = setup(&req, &be);
        req.faults().fail_next(1, unavailable());
        obs.notice(EventKind::PipelineStarted).await;
        obs.notice(EventKind::Resumed).await;
        settle().await;
        let ids: Vec<String> = be.events().into_iter().map(|e| e.id).collect();
        assert_eq!(
            ids,
            ["engine#1700000000000000#0", "engine#1700000000000000#1"]
        );
        assert_eq!(req.events().len(), 1);
    }
}
