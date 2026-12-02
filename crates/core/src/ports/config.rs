//! Configuration port: where the engine reads its settings from.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::settings::{Settings, SettingsVersion};

/// Settings together with the version the provider gave them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionedSettings {
    pub version: SettingsVersion,
    pub settings: Settings,
}

#[async_trait]
pub trait ConfigProvider: Send + Sync {
    async fn current(&self) -> Result<Arc<VersionedSettings>, PortError>;
}

#[allow(dead_code)]
fn _object_safe(_: &dyn ConfigProvider) {}
