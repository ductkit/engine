//! In-memory `ConfigProvider` for tests.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::error::PortError;
use crate::ports::config::{ConfigProvider, VersionedSettings};
use crate::settings::{Settings, SettingsVersion};

struct State {
    current: Arc<VersionedSettings>,
    versions: u64,
    fetches: u64,
}

/// A `ConfigProvider` holding fixed settings. Clones share state.
#[derive(Clone)]
pub struct StaticConfig {
    state: Arc<Mutex<State>>,
}

impl StaticConfig {
    /// Starts at version "1".
    pub fn new(settings: Settings) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                current: Arc::new(VersionedSettings {
                    version: SettingsVersion("1".into()),
                    settings,
                }),
                versions: 1,
                fetches: 0,
            })),
        }
    }

    /// Replaces the settings under the next version ("2", "3", ...).
    pub fn set(&self, settings: Settings) {
        let mut s = self.state.lock().unwrap();
        s.versions += 1;
        s.current = Arc::new(VersionedSettings {
            version: SettingsVersion(s.versions.to_string()),
            settings,
        });
    }

    /// Number of `current` calls.
    pub fn fetches(&self) -> u64 {
        self.state.lock().unwrap().fetches
    }
}

#[async_trait]
impl ConfigProvider for StaticConfig {
    async fn current(&self) -> Result<Arc<VersionedSettings>, PortError> {
        let mut s = self.state.lock().unwrap();
        s.fetches += 1;
        Ok(s.current.clone())
    }
}
