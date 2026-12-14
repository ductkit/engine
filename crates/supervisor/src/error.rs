use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::{ChildPath, FailureKind, FailureSummary};

/// What a new start can do for an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// A new start of the child can work. Example: the connection to the agent was lost.
    Recoverable,
    /// A new start cannot work. Example: Stripe refused the API key.
    Fatal,
}

/// Gives the severity of an error. Each error type of a child implements it.
///
/// Give the severity of each variant with an exhaustive `match`, with no `_` arm. Then a
/// new variant does not compile until it gets a severity.
///
/// A child whose error type does not implement `Classify` does not compile. (Only a nightly
/// rustdoc checks the error code of a `compile_fail` test. The test was checked by hand: it
/// fails with E0277.)
///
/// ```compile_fail,E0277
/// use ductkit_supervisor::{ChildSpec, Lifetime};
///
/// #[derive(Debug)]
/// struct NoSeverity;
/// impl std::fmt::Display for NoSeverity {
///     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
///         f.write_str("no severity")
///     }
/// }
/// impl std::error::Error for NoSeverity {}
///
/// let _ = ChildSpec::new("child", Lifetime::UntilCancelled, |_ctx| async {
///     Err::<(), _>(NoSeverity)
/// });
/// ```
pub trait Classify {
    /// The severity of this error.
    fn severity(&self) -> Severity;
}

impl Classify for std::convert::Infallible {
    fn severity(&self) -> Severity {
        match *self {}
    }
}

/// How a child failed. `Display` writes one line, for example `panicked: index out of bounds`.
/// For an error with an `Escalation` in its `source()` chain, `Display` writes the
/// `Escalation`, not the error.
#[derive(Debug, Clone)]
pub enum ChildFailure {
    /// The child returned an error.
    Error {
        /// The severity that the error gave.
        severity: Severity,
        /// The error.
        error: Arc<dyn Error + Send + Sync + 'static>,
    },
    /// The task of the child panicked. The message is the panic payload, if it is a string.
    Panicked {
        /// The panic payload.
        message: String,
    },
    /// A child with `Lifetime::UntilCancelled` returned `Ok` before its cancel.
    ExitedEarly,
    /// A restart exceeded a restart limit: the child restarted `restarts` times with no
    /// stable run. `last` is the failure that asked for the restart.
    TooManyRestarts {
        /// The `max_restarts` of the limit that the restart exceeded.
        restarts: u32,
        /// The failure that asked for the restart.
        last: Box<ChildFailure>,
    },
}

impl ChildFailure {
    /// The action of the default rule for this failure.
    ///
    /// | Failure | Action |
    /// |---|---|
    /// | `Error` with `Severity::Recoverable` | `Restart` |
    /// | `Error` with `Severity::Fatal` | `Escalate` |
    /// | `Panicked` | `Escalate` |
    /// | `ExitedEarly` | `Restart` |
    /// | `TooManyRestarts` | `Escalate` |
    pub fn default_action(&self) -> Action {
        match self {
            ChildFailure::Error {
                severity: Severity::Recoverable,
                ..
            } => Action::Restart,
            ChildFailure::Error {
                severity: Severity::Fatal,
                ..
            } => Action::Escalate,
            ChildFailure::Panicked { .. } => Action::Escalate,
            ChildFailure::ExitedEarly => Action::Restart,
            ChildFailure::TooManyRestarts { .. } => Action::Escalate,
        }
    }

    /// The variant of this failure.
    pub(crate) fn kind(&self) -> FailureKind {
        match self {
            ChildFailure::Error { .. } => FailureKind::Error,
            ChildFailure::Panicked { .. } => FailureKind::Panicked,
            ChildFailure::ExitedEarly => FailureKind::ExitedEarly,
            ChildFailure::TooManyRestarts { .. } => FailureKind::TooManyRestarts,
        }
    }

    /// The summary of this failure for the events. The message is the `Display` of the
    /// failure.
    pub(crate) fn summary(&self) -> FailureSummary {
        let severity = match self {
            ChildFailure::Error { severity, .. } => Some(*severity),
            _ => None,
        };
        FailureSummary {
            kind: self.kind(),
            severity,
            message: self.to_string(),
        }
    }
}

impl fmt::Display for ChildFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // A wrapped `Escalation` gives the path and the cause of the failure at the
            // bottom, not the message of the wrapper (design section 5.7).
            ChildFailure::Error { error, .. } => match find_escalation(error.as_ref()) {
                Some(escalation) => write!(f, "{escalation}"),
                None => write!(f, "{error}"),
            },
            ChildFailure::Panicked { message } => write!(f, "panicked: {message}"),
            ChildFailure::ExitedEarly => f.write_str("exited before its cancel"),
            ChildFailure::TooManyRestarts { restarts, last } => {
                write!(
                    f,
                    "too many restarts ({restarts} with no stable run), last: {last}"
                )
            }
        }
    }
}

/// What the supervisor does after a failure. No action discards the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Start the child again after the backoff, if the restart limit allows it.
    Restart,
    /// Start the child again after this delay (a cool-down). The restart limit does not
    /// count it.
    RestartAfter(Duration),
    /// Stop the other children, and return the failure to the parent.
    Escalate,
}

/// The error that a supervisor returns to its parent.
///
/// `source()` gives the error inside `ChildFailure::Error`, if there is one. For
/// `ChildFailure::TooManyRestarts`, it gives the error inside `last`, if there is one.
///
/// A child can wrap the `Escalation` of its nested supervisor in its own error type. Then
/// the variant must give the `Escalation` as its source, with `#[source]` or `#[from]` and a
/// message of its own. Do not use `#[error(transparent)]`: it forwards `source()` to the
/// source of the `Escalation`, so the supervisor does not find the `Escalation`.
#[derive(Debug, Clone)]
pub struct Escalation {
    /// The child that failed first, at the bottom of the tree.
    pub path: ChildPath,
    /// The failure of that child.
    pub failure: ChildFailure,
}

impl Escalation {
    /// The escalation of the failure of the child at `path`. If the failure is an error with
    /// an `Escalation` in its `source()` chain, it is that `Escalation`, as it is.
    pub(crate) fn of(path: &ChildPath, failure: ChildFailure) -> Escalation {
        if let ChildFailure::Error { error, .. } = &failure
            && let Some(escalation) = find_escalation(error.as_ref())
        {
            return escalation.clone();
        }
        Escalation {
            path: path.clone(),
            failure,
        }
    }
}

// `Display` and `Error` are written by hand: the derive of `thiserror` cannot give the
// `source()` of design section 5.7 (the error inside `ChildFailure::Error`).
impl fmt::Display for Escalation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.failure)
    }
}

impl Error for Escalation {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        let mut failure = &self.failure;
        loop {
            match failure {
                ChildFailure::Error { error, .. } => return Some(error.as_ref()),
                ChildFailure::TooManyRestarts { last, .. } => failure = last,
                ChildFailure::Panicked { .. } | ChildFailure::ExitedEarly => return None,
            }
        }
    }
}

impl Classify for Escalation {
    /// The severity of the failure at the bottom.
    fn severity(&self) -> Severity {
        match &self.failure {
            ChildFailure::Error { severity, .. } => *severity,
            ChildFailure::Panicked { .. } => Severity::Fatal,
            ChildFailure::ExitedEarly => Severity::Recoverable,
            ChildFailure::TooManyRestarts { .. } => Severity::Recoverable,
        }
    }
}

/// The first `Escalation` in the error and its `source()` chain.
fn find_escalation<'a>(error: &'a (dyn Error + Send + Sync + 'static)) -> Option<&'a Escalation> {
    let mut current: Option<&'a (dyn Error + 'static)> = Some(error);
    while let Some(error) = current {
        if let Some(escalation) = error.downcast_ref::<Escalation>() {
            return Some(escalation);
        }
        current = error.source();
    }
    None
}
