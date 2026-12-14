use std::time::Duration;

use crate::{Action, ChildPath, Severity};

/// An event of a supervisor. The supervisor sends it with `Emitter::send`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SupervisorEvent {
    /// A start of a child. `attempt` is 0 for the first start.
    ChildStarted { path: ChildPath, attempt: u32 },
    /// A child with `Lifetime::UntilDone` returned `Ok`.
    ChildDone { path: ChildPath },
    /// The supervisor cancelled the child, and the child ended.
    ChildStopped { path: ChildPath },
    /// The child did not end in its time limit `after`, and the supervisor aborted it.
    ChildAborted { path: ChildPath, after: Duration },
    /// `action` is the action of the rule, or `None` for a failure after the cancel of
    /// the child. If the restart limit changes a `Restart`, a second `ChildFailed` with
    /// `TooManyRestarts` follows.
    ChildFailed {
        path: ChildPath,
        failure: FailureSummary,
        action: Option<Action>,
    },
    /// `delay` is the time that the supervisor waits: the backoff after the random wait, or
    /// the delay of `RestartAfter`, at least `backoff.initial`.
    ChildRestarting {
        path: ChildPath,
        attempt: u32,
        delay: Duration,
    },
    /// The current start of the child became stable, and its restart count became 0.
    /// One time for each start, at most.
    ChildStable { path: ChildPath },
    /// A dynamic supervisor did not start a child for a key.
    KeyRejected { supervisor: ChildPath, name: String },
    /// `supervisor` is the supervisor that escalates. `path` and `failure` are those of
    /// the `Escalation`.
    Escalated {
        supervisor: ChildPath,
        path: ChildPath,
        failure: FailureSummary,
    },
}

/// A copy of a `ChildFailure` that events can compare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureSummary {
    /// The variant of the failure.
    pub kind: FailureKind,
    /// `Some` for `FailureKind::Error` only.
    pub severity: Option<Severity>,
    /// The `Display` of the failure. For an error with an `Escalation` in its `source()`
    /// chain, the `Display` of the `Escalation`.
    pub message: String,
}

/// The variant of a `ChildFailure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// `ChildFailure::Error`.
    Error,
    /// `ChildFailure::Panicked`.
    Panicked,
    /// `ChildFailure::ExitedEarly`.
    ExitedEarly,
    /// `ChildFailure::TooManyRestarts`.
    TooManyRestarts,
}
