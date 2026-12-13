//! Observers for tests. This module is behind the feature `testing`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;

use crate::Observer;

/// The time for which the `wait_for` methods of [`Recorder`] wait before they panic.
const WAIT_LIMIT: Duration = Duration::from_secs(30);

/// An observer that keeps each event. The clones of a recorder share the events.
pub struct Recorder<E> {
    events: Arc<Mutex<Vec<E>>>,
    /// The number of events. It wakes the `wait_for` methods.
    count: Arc<watch::Sender<usize>>,
}

impl<E> Clone for Recorder<E> {
    fn clone(&self) -> Self {
        Recorder {
            events: self.events.clone(),
            count: self.count.clone(),
        }
    }
}

impl<E> Default for Recorder<E> {
    fn default() -> Self {
        Recorder {
            events: Arc::default(),
            count: Arc::new(watch::Sender::new(0)),
        }
    }
}

impl<E: Clone> Recorder<E> {
    /// Makes a recorder with no events.
    pub fn new() -> Self {
        Recorder::default()
    }

    /// Returns a copy of the events.
    pub fn events(&self) -> Vec<E> {
        self.events.lock().unwrap().clone()
    }

    /// Waits until the recorder has `count` events or more. Panics after 30 seconds of Tokio
    /// time.
    pub async fn wait_for(&self, count: usize) {
        let mut receiver = self.count.subscribe();
        tokio::time::timeout(WAIT_LIMIT, receiver.wait_for(|n| *n >= count))
            .await
            .expect("the events did not arrive in time")
            .unwrap();
    }

    /// Waits until `count` events or more match `predicate`. Panics after 30 seconds of Tokio
    /// time.
    pub async fn wait_for_matches(&self, count: usize, predicate: impl Fn(&E) -> bool) {
        let mut receiver = self.count.subscribe();
        let enough = |_: &usize| {
            let events = self.events.lock().unwrap();
            events.iter().filter(|e| predicate(e)).count() >= count
        };
        tokio::time::timeout(WAIT_LIMIT, receiver.wait_for(enough))
            .await
            .expect("the events did not arrive in time")
            .unwrap();
    }
}

#[async_trait]
impl<E: Clone + Send + 'static> Observer<E> for Recorder<E> {
    async fn observe(&self, event: E) {
        self.events.lock().unwrap().push(event);
        self.count.send_modify(|n| *n += 1);
    }
}
