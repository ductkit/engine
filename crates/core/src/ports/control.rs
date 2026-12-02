//! Control port: commands from an operator to the running engine.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::ids::{EntityKey, EntityType};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Command {
    Pause { reason: String },
    Resume,
    ClearError { error_id: Option<String> },
    Resync { key: EntityKey },
    Backfill { kind: Option<EntityType> },
    SweepNow,
    RetryParked,
    Shutdown,
}

/// A command and the way to answer it.
#[derive(Debug)]
pub struct ControlRequest {
    pub command: Command,
    pub reply: tokio::sync::oneshot::Sender<Result<(), String>>,
}

#[async_trait]
pub trait ControlSource: Send + Sync {
    /// Waits for the next command.
    async fn next(&self) -> Result<ControlRequest, PortError>;
}

#[allow(dead_code)]
fn _object_safe(_: &dyn ControlSource) {}
