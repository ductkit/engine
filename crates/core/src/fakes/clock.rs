//! Manually advanced clock.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Notify;

use crate::time::{Clock, Timestamp};

struct Inner {
    now: Mutex<Timestamp>,
    advanced: Notify,
}

/// A clock that only moves when `advance` is called. Clones share state.
#[derive(Clone)]
pub struct FakeClock {
    inner: Arc<Inner>,
}

impl FakeClock {
    pub fn new(start: Timestamp) -> Self {
        Self {
            inner: Arc::new(Inner {
                now: Mutex::new(start),
                advanced: Notify::new(),
            }),
        }
    }

    /// Move time forward and wake every sleeper whose deadline has passed.
    pub fn advance(&self, d: Duration) {
        let delta = chrono::Duration::from_std(d).expect("duration in range");
        *self.inner.now.lock().unwrap() += delta;
        self.inner.advanced.notify_waiters();
    }
}

#[async_trait]
impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        *self.inner.now.lock().unwrap()
    }

    async fn sleep(&self, d: Duration) {
        let deadline = self.now() + chrono::Duration::from_std(d).expect("duration in range");
        loop {
            // Register interest before checking, so an advance between the
            // check and the await is not missed.
            let notified = self.inner.advanced.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.now() >= deadline {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t0() -> Timestamp {
        chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    #[tokio::test]
    async fn fake_clock_sleep_resolves_only_after_advance() {
        let clock = FakeClock::new(t0());
        let c = clock.clone();
        let sleeper = tokio::spawn(async move {
            c.sleep(Duration::from_secs(10)).await;
            c.now()
        });
        tokio::task::yield_now().await;
        clock.advance(Duration::from_secs(9));
        tokio::task::yield_now().await;
        assert!(!sleeper.is_finished());
        clock.advance(Duration::from_secs(1));
        assert_eq!(sleeper.await.unwrap(), t0() + chrono::Duration::seconds(10));
    }
}
