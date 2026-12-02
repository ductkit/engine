//! In-memory `Lock` for tests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use super::{FakeClock, Faults};
use crate::error::{PortError, PortErrorKind};
use crate::ids::{FencingToken, PipelineId};
use crate::ports::lock::{Lease, Lock};
use crate::time::{Clock, Timestamp};

/// The latest lease granted for a pipeline.
struct Held {
    token: FencingToken,
    holder: String,
    acquired_at: Timestamp,
    expires_at: Timestamp,
    released: bool,
}

/// A `Lock` driven by a `FakeClock`. Clones share state.
#[derive(Clone)]
pub struct MemoryLock {
    clock: FakeClock,
    faults: Faults,
    pipelines: Arc<Mutex<HashMap<PipelineId, Held>>>,
}

impl MemoryLock {
    pub fn new(clock: FakeClock) -> Self {
        Self {
            clock,
            faults: Faults::default(),
            pipelines: Arc::default(),
        }
    }

    pub fn faults(&self) -> &Faults {
        &self.faults
    }
}

fn ttl_of(ttl: Duration) -> chrono::Duration {
    chrono::Duration::from_std(ttl).expect("ttl in range")
}

fn lease_of(pipeline: &PipelineId, held: &Held, previous_released_cleanly: bool) -> Lease {
    Lease {
        pipeline: pipeline.clone(),
        holder: held.holder.clone(),
        token: held.token,
        acquired_at: held.acquired_at,
        expires_at: held.expires_at,
        previous_released_cleanly,
    }
}

#[async_trait]
impl Lock for MemoryLock {
    async fn acquire(
        &self,
        pipeline: &PipelineId,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<Lease>, PortError> {
        self.faults.check().await?;
        let now = self.clock.now();
        let mut pipelines = self.pipelines.lock().unwrap();
        let (token, clean) = match pipelines.get(pipeline) {
            Some(h) if !h.released && h.expires_at > now => return Ok(None),
            Some(h) => (FencingToken(h.token.0 + 1), h.released),
            None => (FencingToken(1), true),
        };
        let held = Held {
            token,
            holder: holder.to_string(),
            acquired_at: now,
            expires_at: now + ttl_of(ttl),
            released: false,
        };
        let lease = lease_of(pipeline, &held, clean);
        pipelines.insert(pipeline.clone(), held);
        Ok(Some(lease))
    }

    async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<Lease, PortError> {
        self.faults.check().await?;
        let now = self.clock.now();
        let mut pipelines = self.pipelines.lock().unwrap();
        match pipelines.get_mut(&lease.pipeline) {
            Some(h) if h.token == lease.token && !h.released && h.expires_at > now => {
                h.expires_at = now + ttl_of(ttl);
                Ok(lease_of(
                    &lease.pipeline,
                    h,
                    lease.previous_released_cleanly,
                ))
            }
            _ => Err(PortError::new(
                PortErrorKind::Fenced,
                "the lease is no longer held",
            )),
        }
    }

    async fn release(&self, lease: &Lease) -> Result<(), PortError> {
        self.faults.check().await?;
        let now = self.clock.now();
        let mut pipelines = self.pipelines.lock().unwrap();
        // Only a lease released while still unexpired counts as a clean handover.
        if let Some(h) = pipelines.get_mut(&lease.pipeline)
            && h.token == lease.token
            && h.expires_at > now
        {
            h.released = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::contract;
    use crate::fakes::{FakeClock, MemoryLock};
    use crate::rules::testutil::t;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn memory_lock_passes_the_contract() {
        let clock = FakeClock::new(t(0));
        let lock = MemoryLock::new(clock.clone());
        contract::lock::run(&lock, |d| {
            let c = clock.clone();
            async move { c.advance(d) }
        })
        .await;
    }
}
