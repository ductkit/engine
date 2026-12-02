//! Errors returned by ports.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Whether retrying an operation can help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    Transient,
    Permanent,
}

/// What went wrong in a port call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum PortErrorKind {
    Unavailable,
    Timeout,
    RateLimited {
        retry_after: Option<Duration>,
    },
    Unauthorized,
    NotPermitted,
    /// The lease was lost: the caller should go to standby. A normal outcome of a
    /// handover, not an error condition to raise.
    Fenced,
    Invalid,
    /// The Stripe account is no longer connected to the platform.
    AccountDisconnected,
    Other,
}

/// Error returned by every port trait.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[error("{kind:?}: {message}")]
pub struct PortError {
    pub kind: PortErrorKind,
    pub message: String,
}

impl PortError {
    pub fn new(kind: PortErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// Transient for unavailable, timeout and rate-limited; permanent otherwise.
    pub fn class(&self) -> ErrorClass {
        match self.kind {
            PortErrorKind::Unavailable
            | PortErrorKind::Timeout
            | PortErrorKind::RateLimited { .. } => ErrorClass::Transient,
            PortErrorKind::Unauthorized
            | PortErrorKind::NotPermitted
            | PortErrorKind::Fenced
            | PortErrorKind::Invalid
            | PortErrorKind::AccountDisconnected
            | PortErrorKind::Other => ErrorClass::Permanent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_classes() {
        use PortErrorKind::*;
        for k in [Unavailable, Timeout, RateLimited { retry_after: None }] {
            assert_eq!(PortError::new(k, "x").class(), ErrorClass::Transient);
        }
        for k in [
            Unauthorized,
            NotPermitted,
            Fenced,
            Invalid,
            AccountDisconnected,
            Other,
        ] {
            assert_eq!(PortError::new(k, "x").class(), ErrorClass::Permanent);
        }
    }

    #[test]
    fn a_port_error_round_trips_through_serde() {
        let e = PortError::new(
            PortErrorKind::RateLimited {
                retry_after: Some(Duration::from_millis(1500)),
            },
            "slow down",
        );
        let back: PortError = serde_json::from_value(serde_json::to_value(&e).unwrap()).unwrap();
        assert_eq!(back, e);
    }
}
