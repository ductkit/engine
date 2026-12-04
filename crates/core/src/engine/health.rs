//! In-memory health of the engine's long-running tasks.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::error::PortError;
use crate::time::Timestamp;

/// The tasks the supervisor runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskName {
    LeaseKeeper,
    PollerV1,
    PollerV2,
    Worker,
    Backfiller,
    Session,
    Control,
    Settings,
    Status,
}

impl TaskName {
    /// The snake_case name of the variant.
    pub fn as_str(self) -> &'static str {
        match self {
            TaskName::LeaseKeeper => "lease_keeper",
            TaskName::PollerV1 => "poller_v1",
            TaskName::PollerV2 => "poller_v2",
            TaskName::Worker => "worker",
            TaskName::Backfiller => "backfiller",
            TaskName::Session => "session",
            TaskName::Control => "control",
            TaskName::Settings => "settings",
            TaskName::Status => "status",
        }
    }
}

/// One task's health. The error is a message, never entity data.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskHealth {
    pub task: TaskName,
    pub running: bool,
    pub restarts: u32,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub last_error_at: Option<Timestamp>,
    pub last_ok_at: Option<Timestamp>,
    /// The first failure of the current streak of failures; `None` after a success.
    pub failing_since: Option<Timestamp>,
}

/// What every task reports into. Clones share state.
#[derive(Clone, Default)]
pub struct Health {
    tasks: Arc<Mutex<BTreeMap<TaskName, TaskHealth>>>,
}

impl Health {
    fn with<R>(&self, task: TaskName, f: impl FnOnce(&mut TaskHealth) -> R) -> R {
        let mut tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        f(tasks.entry(task).or_insert_with(|| fresh(task)))
    }

    pub fn set_running(&self, task: TaskName, running: bool) {
        self.with(task, |h| h.running = running);
    }

    /// Zeroes `consecutive_failures` and ends the failure streak.
    pub fn ok(&self, task: TaskName, at: Timestamp) {
        self.with(task, |h| {
            h.consecutive_failures = 0;
            h.failing_since = None;
            h.last_ok_at = Some(at);
        });
    }

    /// Adds one to `restarts` and `consecutive_failures`, and starts a failure streak at
    /// `at` if none is running; returns the consecutive failures.
    pub fn failed(&self, task: TaskName, at: Timestamp, error: &PortError) -> u32 {
        self.with(task, |h| {
            h.restarts = h.restarts.saturating_add(1);
            h.consecutive_failures = h.consecutive_failures.saturating_add(1);
            h.failing_since.get_or_insert(at);
            h.last_error = Some(error.to_string());
            h.last_error_at = Some(at);
            h.consecutive_failures
        })
    }

    /// Ends the task's failure streak without recording a success: the task starts a
    /// new run (a session, or a session's loops), and a streak never spans a time in
    /// which the task did not run. Counters and the last error stay for status.
    pub fn end_streak(&self, task: TaskName) {
        self.with(task, |h| h.failing_since = None);
    }

    /// When the task's current failure streak began, if it is failing.
    pub fn failing_since(&self, task: TaskName) -> Option<Timestamp> {
        self.with(task, |h| h.failing_since)
    }

    /// Records `error` as the last one without counting it as a failure (a rate limit,
    /// which only slows the task down); a failure streak neither starts nor ends.
    pub fn noted(&self, task: TaskName, at: Timestamp, error: &PortError) {
        self.with(task, |h| {
            h.last_error = Some(error.to_string());
            h.last_error_at = Some(at);
        });
    }

    /// Forgets the task's failures, errors and successes; keeps `running`.
    pub fn reset(&self, task: TaskName) {
        self.with(task, |h| {
            *h = TaskHealth {
                running: h.running,
                ..fresh(task)
            }
        });
    }

    pub fn snapshot(&self) -> Vec<TaskHealth> {
        let tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        tasks.values().cloned().collect()
    }
}

fn fresh(task: TaskName) -> TaskHealth {
    TaskHealth {
        task,
        running: false,
        restarts: 0,
        consecutive_failures: 0,
        last_error: None,
        last_error_at: None,
        last_ok_at: None,
        failing_since: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::PortErrorKind;
    use crate::rules::testutil::t;

    #[test]
    fn failures_count_until_an_ok() {
        let h = Health::default();
        let e = PortError::new(PortErrorKind::Unavailable, "down");
        assert_eq!(h.failed(TaskName::Worker, t(1), &e), 1);
        assert_eq!(h.failed(TaskName::Worker, t(2), &e), 2);
        assert_eq!(h.failing_since(TaskName::Worker), Some(t(1)));
        h.ok(TaskName::Worker, t(3));
        assert_eq!(h.failing_since(TaskName::Worker), None);
        let s = h.snapshot();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].consecutive_failures, 0);
        assert_eq!(s[0].restarts, 2);
        assert_eq!(s[0].last_ok_at, Some(t(3)));
        assert_eq!(s[0].last_error_at, Some(t(2)));
        assert_eq!(TaskName::Session.as_str(), "session");
    }

    #[test]
    fn ending_a_streak_keeps_the_counts() {
        let h = Health::default();
        let e = PortError::new(PortErrorKind::Unavailable, "down");
        h.failed(TaskName::Worker, t(1), &e);
        h.end_streak(TaskName::Worker);
        assert_eq!(h.failing_since(TaskName::Worker), None);
        let s = h.snapshot();
        assert_eq!((s[0].restarts, s[0].consecutive_failures), (1, 1));
        assert!(s[0].last_error.is_some());
        h.failed(TaskName::Worker, t(5), &e);
        assert_eq!(h.failing_since(TaskName::Worker), Some(t(5)));
    }

    #[test]
    fn a_reset_forgets_failures_but_keeps_running() {
        let h = Health::default();
        let e = PortError::new(PortErrorKind::Unavailable, "down");
        h.set_running(TaskName::Worker, true);
        h.failed(TaskName::Worker, t(1), &e);
        h.reset(TaskName::Worker);
        assert_eq!(
            h.snapshot(),
            [TaskHealth {
                running: true,
                ..fresh(TaskName::Worker)
            }]
        );
    }

    #[test]
    fn a_noted_error_is_not_counted() {
        let h = Health::default();
        let e = PortError::new(PortErrorKind::Unavailable, "down");
        h.failed(TaskName::PollerV1, t(1), &e);
        h.noted(TaskName::PollerV1, t(2), &e);
        let s = h.snapshot();
        assert_eq!((s[0].restarts, s[0].consecutive_failures), (1, 1));
        assert_eq!(s[0].last_error_at, Some(t(2)));
    }
}
