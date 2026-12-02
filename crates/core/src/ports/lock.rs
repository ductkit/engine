//! Lock port: a lease so that only one engine instance works on a pipeline at a time.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::ids::{FencingToken, PipelineId};
use crate::time::Timestamp;

/// A held lease.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    pub pipeline: PipelineId,
    pub holder: String,
    /// Strictly greater than every earlier token for the pipeline.
    pub token: FencingToken,
    pub acquired_at: Timestamp,
    pub expires_at: Timestamp,
    /// False when the previous lease ended by expiry rather than by a `release` made
    /// while it was still unexpired.
    pub previous_released_cleanly: bool,
}

#[async_trait]
pub trait Lock: Send + Sync {
    /// `None` while any unexpired, unreleased lease exists for the pipeline, the same
    /// holder's included (a holder extends its lease with `renew`).
    async fn acquire(
        &self,
        pipeline: &PipelineId,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<Lease>, PortError>;
    /// Same token, later `expires_at`. `Fenced` if the lease is no longer the holder's.
    async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<Lease, PortError>;
    /// Ok even if the lease was already lost; never disturbs the current holder. Marks
    /// the lease cleanly released only if it was still unexpired: after expiry the call
    /// is `Ok`, but the next `acquire` reports `previous_released_cleanly = false`.
    async fn release(&self, lease: &Lease) -> Result<(), PortError>;
}

#[allow(dead_code)]
fn _object_safe(_: &dyn Lock) {}
