//! In-memory `Secrets` for tests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::Faults;
use crate::error::{PortError, PortErrorKind};
use crate::ports::secrets::{Secret, SecretValue, SecretVersion, Secrets};
use crate::settings::SecretRef;

#[derive(Default)]
struct State {
    secrets: HashMap<String, Secret>,
    versions: HashMap<String, u64>,
    rejected: Vec<(SecretRef, SecretVersion)>,
    gets: u64,
}

/// A `Secrets` holding fixed values. Clones share state.
#[derive(Clone, Default)]
pub struct StaticSecrets {
    faults: Faults,
    state: Arc<Mutex<State>>,
}

impl StaticSecrets {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the values of `r` and bumps its version ("1", "2", ...).
    pub fn set(&self, r: &str, values: &[&str]) {
        let mut s = self.state.lock().unwrap();
        let n = s.versions.entry(r.to_string()).or_insert(0);
        *n += 1;
        let version = SecretVersion(n.to_string());
        s.secrets.insert(
            r.to_string(),
            Secret {
                values: values.iter().map(|v| SecretValue::new(*v)).collect(),
                version,
            },
        );
    }

    /// Every `report_rejected` so far, in order.
    pub fn rejected(&self) -> Vec<(SecretRef, SecretVersion)> {
        self.state.lock().unwrap().rejected.clone()
    }

    /// Number of `get` calls.
    pub fn gets(&self) -> u64 {
        self.state.lock().unwrap().gets
    }

    pub fn faults(&self) -> &Faults {
        &self.faults
    }
}

#[async_trait]
impl Secrets for StaticSecrets {
    async fn get(&self, r: &SecretRef) -> Result<Secret, PortError> {
        self.faults.check().await?;
        let mut s = self.state.lock().unwrap();
        s.gets += 1;
        s.secrets.get(&r.0).cloned().ok_or_else(|| {
            PortError::new(PortErrorKind::Invalid, format!("unknown secret {}", r.0))
        })
    }

    async fn report_rejected(
        &self,
        r: &SecretRef,
        version: &SecretVersion,
    ) -> Result<(), PortError> {
        self.faults.check().await?;
        self.state
            .lock()
            .unwrap()
            .rejected
            .push((r.clone(), version.clone()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_injected_failure_surfaces_from_get_and_report_rejected() {
        let s = StaticSecrets::new();
        s.set("k", &["v"]);
        let r = SecretRef("k".into());
        s.faults()
            .fail_next(2, PortError::new(PortErrorKind::Unavailable, "down"));
        assert_eq!(
            s.get(&r).await.unwrap_err().kind,
            PortErrorKind::Unavailable
        );
        let v = SecretVersion("1".into());
        assert_eq!(
            s.report_rejected(&r, &v).await.unwrap_err().kind,
            PortErrorKind::Unavailable
        );
        assert!(s.rejected().is_empty(), "a failed report records nothing");
        assert_eq!(s.get(&r).await.unwrap().values[0].expose(), "v");
    }
}
