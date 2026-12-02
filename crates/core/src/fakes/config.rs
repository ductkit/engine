//! In-memory `ConfigProvider` for tests.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::Faults;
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
    faults: Faults,
    state: Arc<Mutex<State>>,
}

impl StaticConfig {
    /// Starts at version "1".
    pub fn new(settings: Settings) -> Self {
        Self {
            faults: Faults::default(),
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

    pub fn faults(&self) -> &Faults {
        &self.faults
    }
}

#[async_trait]
impl ConfigProvider for StaticConfig {
    async fn current(&self) -> Result<Arc<VersionedSettings>, PortError> {
        self.faults.check().await?;
        let mut s = self.state.lock().unwrap();
        s.fetches += 1;
        Ok(s.current.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::PortErrorKind;

    fn settings() -> Settings {
        serde_json::from_value(serde_json::json!({
            "stripe": { "key": "env:STRIPE_KEY" },
            "mappings": {} }))
        .unwrap()
    }

    #[tokio::test]
    async fn an_injected_failure_surfaces_from_current() {
        let c = StaticConfig::new(settings());
        c.faults()
            .fail_next(1, PortError::new(PortErrorKind::Unauthorized, "no"));
        assert_eq!(
            c.current().await.unwrap_err().kind,
            PortErrorKind::Unauthorized
        );
        assert_eq!(
            c.current().await.unwrap().version,
            SettingsVersion("1".into())
        );
    }

    #[tokio::test]
    async fn a_held_call_completes_only_after_release() {
        let c = StaticConfig::new(settings());
        c.faults().hold();
        let call = tokio::spawn({
            let c = c.clone();
            async move { c.current().await.map(|v| v.version.clone()) }
        });
        // Let the call reach the gate, then give it every chance to run on.
        while c.faults().calls() < 1 {
            tokio::task::yield_now().await;
        }
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(!call.is_finished(), "a held call waits");
        assert_eq!(c.fetches(), 0);
        c.faults().release();
        assert_eq!(call.await.unwrap().unwrap(), SettingsVersion("1".into()));
        assert_eq!(c.fetches(), 1);
        // Released: later calls pass straight through.
        c.current().await.unwrap();
    }
}
