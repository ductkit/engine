//! `Observer` that remembers what it was given.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::Faults;
use crate::error::PortError;
use crate::ports::observer::{Event, Observer};

/// An `Observer` that records events in order. Clones share state.
#[derive(Clone, Default)]
pub struct RecordingObserver {
    faults: Faults,
    events: Arc<Mutex<Vec<Event>>>,
}

impl RecordingObserver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every event emitted so far, in order.
    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    pub fn faults(&self) -> &Faults {
        &self.faults
    }
}

#[async_trait]
impl Observer for RecordingObserver {
    async fn emit(&self, events: &[Event]) -> Result<(), PortError> {
        self.faults.check().await?;
        self.events.lock().unwrap().extend_from_slice(events);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{PortError, PortErrorKind};
    use crate::ids::PipelineId;
    use crate::ports::observer::{Event, EventKind, Observer};
    use crate::rules::testutil::t;

    fn ev(id: &str) -> Event {
        Event {
            id: id.into(),
            at: t(0),
            pipeline: PipelineId("p".into()),
            kind: EventKind::PipelineStarted,
        }
    }

    #[tokio::test]
    async fn the_recording_observer_keeps_order_and_can_fail() {
        let o = RecordingObserver::new();
        o.emit(&[ev("a"), ev("b")]).await.unwrap();
        o.emit(&[ev("c")]).await.unwrap();
        let ids: Vec<String> = o.events().into_iter().map(|e| e.id).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        o.faults()
            .fail_next(1, PortError::new(PortErrorKind::Unavailable, "down"));
        assert_eq!(
            o.emit(&[ev("d")]).await.unwrap_err().kind,
            PortErrorKind::Unavailable
        );
        assert_eq!(o.events().len(), 3);
        o.emit(&[ev("e")]).await.unwrap();
        assert_eq!(o.events().len(), 4);
    }
}
