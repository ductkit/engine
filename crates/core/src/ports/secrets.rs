//! Secrets port: where the engine gets keys and signing secrets.

use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::settings::SecretRef;

/// A secret string. It never prints.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(String);

impl SecretValue {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret itself.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl fmt::Display for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Identifies one state of a secret, so a rejection names what was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SecretVersion(pub String);

/// The values of one secret reference: more than one while a secret is being rotated.
#[derive(Debug, Clone, PartialEq)]
pub struct Secret {
    pub values: Vec<SecretValue>,
    pub version: SecretVersion,
}

#[async_trait]
pub trait Secrets: Send + Sync {
    /// `Invalid` if the reference is unknown.
    async fn get(&self, r: &SecretRef) -> Result<Secret, PortError>;
    /// Tells the provider that Stripe refused this version of the secret.
    async fn report_rejected(
        &self,
        r: &SecretRef,
        version: &SecretVersion,
    ) -> Result<(), PortError>;
}

#[allow(dead_code)]
fn _object_safe(_: &dyn Secrets) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_values_never_print() {
        let s = Secret {
            values: vec![SecretValue::new("sk_live_abc")],
            version: SecretVersion("1".into()),
        };
        assert!(!format!("{s:?}").contains("sk_live_abc"));
        assert!(!format!("{}", s.values[0]).contains("sk_live_abc"));
        assert_eq!(s.values[0].expose(), "sk_live_abc");
    }
}
