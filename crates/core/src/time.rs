//! Time port: the only place the system clock is read.

use std::time::Duration;

use async_trait::async_trait;

/// UTC timestamp used everywhere in the engine.
pub type Timestamp = chrono::DateTime<chrono::Utc>;

/// Source of time and sleeping.
#[async_trait]
pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
    async fn sleep(&self, d: Duration);
}

/// The real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

#[async_trait]
impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        chrono::Utc::now()
    }

    async fn sleep(&self, d: Duration) {
        tokio::time::sleep(d).await;
    }
}

#[allow(dead_code)]
fn _object_safe(_: &dyn Clock) {}
