//! Errors returned by ports.

use std::time::Duration;

/// Whether retrying an operation can help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    Transient,
    Permanent,
}

/// What went wrong in a port call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortErrorKind {
    Unavailable,
    Timeout,
    RateLimited { retry_after: Option<Duration> },
    Unauthorized,
    NotPermitted,
    Fenced,
    Invalid,
    Other,
}

/// Error returned by every port trait.
#[derive(thiserror::Error, Debug, Clone, PartialEq)]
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
        for k in [Unauthorized, NotPermitted, Fenced, Invalid, Other] {
            assert_eq!(PortError::new(k, "x").class(), ErrorClass::Permanent);
        }
    }
}
