//! Control input (design 7.10): the loop that reads commands, and the changes they
//! make to the pipeline state.
//!
//! The loop answers `Shutdown`, `Backfill` and `SweepNow` itself and hands every other
//! command to the coordinator, the only owner of the `PipelineState`. The coordinator
//! answers it once the change is saved (or refuses it on standby).

use std::sync::Arc;

use tokio::sync::oneshot;

use super::health::{Health, TaskName};
use super::supervisor::backoff;
use crate::ports::control::{Command, ControlRequest, ControlSource};
use crate::ports::observer::EventKind;
use crate::state::pipeline::{Paused, PipelineState};
use crate::time::{Clock, Timestamp};

/// The answer to a command that needs the lease, on standby.
pub const STANDBY: &str = "standby: this instance does not hold the lease";
/// The answer to `Backfill` and `SweepNow` until stage 4.
pub const NOT_BUILT: &str = "not available: backfill and sweeps are not built yet";
/// The answer to a command that changes the state before the session has read it.
pub const NOT_READY: &str = "not ready: the pipeline state is not loaded yet";

/// Reads commands until it is aborted. A failed read is recorded under
/// `TaskName::Control` and tried again after the task backoff. `forward` takes every
/// command the coordinator answers; `shutdown` is fired after a `Shutdown` is answered.
pub(crate) async fn control_loop(
    control: Arc<dyn ControlSource>,
    clock: Arc<dyn Clock>,
    health: Health,
    mut forward: impl FnMut(ControlRequest),
    shutdown: oneshot::Sender<()>,
) {
    let mut shutdown = Some(shutdown);
    loop {
        // A waiting call: bounded by its own wait (and by the abort at shutdown).
        let request = match control.next().await {
            Ok(request) => request,
            Err(e) => {
                let failures = health.failed(TaskName::Control, clock.now(), &e);
                clock.sleep(backoff(failures)).await;
                continue;
            }
        };
        health.ok(TaskName::Control, clock.now());
        match request.command {
            Command::Shutdown => {
                let _ = request.reply.send(Ok(()));
                if let Some(shutdown) = shutdown.take() {
                    let _ = shutdown.send(());
                }
            }
            Command::Backfill { .. } | Command::SweepNow => {
                let _ = request.reply.send(Err(NOT_BUILT.into()));
            }
            _ => forward(request),
        }
    }
}

/// What a state-changing command did: the notices to send once it is saved, and
/// whether the tasks' failure counts are to be reset.
#[derive(Debug, PartialEq)]
pub(crate) struct Changed {
    pub(crate) notices: Vec<EventKind>,
    pub(crate) reset_health: bool,
}

/// Applies `Pause`, `Resume` or `ClearError` to `state`; `None` for any other command.
/// An `Err` is the reply, and `state` is then unchanged.
pub(crate) fn change(
    state: &mut PipelineState,
    command: &Command,
    now: Timestamp,
) -> Option<Result<Changed, String>> {
    let changed = |notices| -> Result<Changed, String> {
        Ok(Changed {
            notices,
            reset_health: false,
        })
    };
    Some(match command {
        Command::Pause { reason } => {
            state.paused = Some(Paused {
                reason: reason.clone(),
                at: now,
            });
            changed(vec![EventKind::Paused {
                reason: reason.clone(),
            }])
        }
        Command::Resume => {
            state.paused = None;
            changed(vec![EventKind::Resumed])
        }
        Command::ClearError { error_id } => {
            if let Some(id) = error_id
                && !state.errors.contains_key(id)
            {
                return Some(Err(format!("no such error: {id}")));
            }
            let notices = state
                .clear(error_id.as_deref())
                .into_iter()
                .map(|record| EventKind::ErrorCleared {
                    error_id: record.id,
                })
                .collect();
            Ok(Changed {
                notices,
                reset_health: true,
            })
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::testutil::t;
    use crate::state::pipeline::ErrorScope;

    fn with_errors(ids: &[&str]) -> PipelineState {
        let mut state = PipelineState::default();
        for id in ids {
            state.raise(id, ErrorScope::Pipeline, "worker", "x", "m", t(1));
        }
        state
    }

    #[test]
    fn a_pause_replaces_an_earlier_reason() {
        let mut state = PipelineState::default();
        let pause = |reason: &str| Command::Pause {
            reason: reason.into(),
        };
        change(&mut state, &pause("first"), t(1)).unwrap().unwrap();
        let changed = change(&mut state, &pause("second"), t(2)).unwrap().unwrap();
        assert_eq!(
            state.paused,
            Some(Paused {
                reason: "second".into(),
                at: t(2)
            })
        );
        assert_eq!(
            changed.notices,
            [EventKind::Paused {
                reason: "second".into()
            }]
        );
        assert!(!changed.reset_health);
    }

    #[test]
    fn resume_is_ok_when_not_paused() {
        let mut state = PipelineState::default();
        let changed = change(&mut state, &Command::Resume, t(1)).unwrap().unwrap();
        assert_eq!(changed.notices, [EventKind::Resumed]);
        assert_eq!(state.paused, None);
    }

    #[test]
    fn clearing_one_all_or_an_unknown_error() {
        let mut state = with_errors(&["a", "b"]);
        let unknown = Command::ClearError {
            error_id: Some("zzz".into()),
        };
        assert_eq!(
            change(&mut state, &unknown, t(2)).unwrap(),
            Err("no such error: zzz".into())
        );
        assert_eq!(state.errors.len(), 2);

        let one = Command::ClearError {
            error_id: Some("a".into()),
        };
        let changed = change(&mut state, &one, t(2)).unwrap().unwrap();
        assert_eq!(
            changed.notices,
            [EventKind::ErrorCleared {
                error_id: "a".into()
            }]
        );
        assert!(changed.reset_health);

        let all = Command::ClearError { error_id: None };
        let changed = change(&mut state, &all, t(2)).unwrap().unwrap();
        assert_eq!(changed.notices.len(), 1);
        assert!(state.errors.is_empty());
        let changed = change(&mut state, &all, t(2)).unwrap().unwrap();
        assert!(changed.notices.is_empty(), "Ok when there were none");
    }

    #[test]
    fn other_commands_change_no_state() {
        let mut state = PipelineState::default();
        assert!(change(&mut state, &Command::RetryParked, t(1)).is_none());
        assert_eq!(state, PipelineState::default());
    }
}
