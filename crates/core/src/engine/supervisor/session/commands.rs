//! The coordinator's side of control commands (design 7.10): the ones that need the
//! lease. A change to the pipeline state is saved before it is answered; a failed save
//! is the answer and changes nothing.

use tokio::sync::oneshot;

use super::{Coordinator, End, Records};
use crate::engine::control::{self, NOT_READY};
use crate::engine::{CALL_TIMEOUT, bounded};
use crate::error::{PortError, PortErrorKind};
use crate::ids::EntityKey;
use crate::ports::control::{Command, ControlRequest};
use crate::ports::notify::{Notification, Source};
use crate::ports::observer::EventKind;
use crate::registry::{self, Retrieve};
use crate::state::pipeline::PipelineStore;

/// A command's reply and the notices that go before it. Sent once the coordinator's
/// pass is over, so the loops are stopped (pause) or started (resume, clear) first.
pub(super) struct Answer {
    pub(super) reply: oneshot::Sender<Result<(), String>>,
    pub(super) result: Result<(), String>,
    pub(super) notices: Vec<EventKind>,
}

/// What handling a command came to.
struct Outcome {
    result: Result<(), String>,
    notices: Vec<EventKind>,
    end: Option<End>,
}

impl Outcome {
    fn of(result: Result<(), String>) -> Self {
        Self {
            result,
            notices: Vec::new(),
            end: None,
        }
    }

    /// A failed port call; a fenced one also ends the session.
    fn failed(e: PortError) -> Self {
        Self {
            end: (e.kind == PortErrorKind::Fenced).then_some(End::Fenced),
            ..Self::of(Err(e.to_string()))
        }
    }
}

impl Coordinator {
    /// Handles `request` under the session and queues its answer.
    pub(super) async fn command(
        &mut self,
        records: &mut Records,
        request: ControlRequest,
    ) -> Option<End> {
        let ControlRequest { command, reply } = request;
        let outcome = if !records.loaded {
            Outcome::of(Err(NOT_READY.into()))
        } else {
            match command {
                Command::Resync { key } => self.resync(key).await,
                Command::RetryParked => {
                    let unpark = self.ctx.source.unpark(records.token, None);
                    match bounded(&*self.ctx.clock, CALL_TIMEOUT, "unpark", unpark).await {
                        Ok(_) => Outcome::of(Ok(())),
                        Err(e) => Outcome::failed(e),
                    }
                }
                command => self.change(records, &command).await,
            }
        };
        self.answers.push(Answer {
            reply,
            result: outcome.result,
            notices: outcome.notices,
        });
        outcome.end
    }

    /// `Pause`, `Resume` or `ClearError`: changes a copy of the state, saves it, and
    /// only then takes it.
    async fn change(&mut self, records: &mut Records, command: &Command) -> Outcome {
        let mut next = records.state.clone().unwrap_or_default();
        let changed = match control::change(&mut next, command, self.ctx.clock.now()) {
            Some(Ok(changed)) => changed,
            Some(Err(refused)) => return Outcome::of(Err(refused)),
            // The control loop answers the other commands itself.
            None => return Outcome::of(Err(format!("{command:?} is not handled here"))),
        };
        let store = PipelineStore {
            store: &*self.ctx.store,
        };
        let save = store.save(records.token, &next);
        if let Err(e) = bounded(&*self.ctx.clock, CALL_TIMEOUT, "pipeline state write", save).await
        {
            return Outcome::failed(e);
        }
        // Saved with any change that was still unsaved.
        records.state = Some(next);
        records.unsaved = false;
        self.publish(records);
        if matches!(command, Command::ClearError { .. }) {
            self.recheck_types = true;
        }
        if changed.reset_health {
            // The cleared tasks start counting failures from zero (ruling 6).
            for task in self.ctx.health.snapshot() {
                self.ctx.health.reset(task.task);
            }
        }
        Outcome {
            notices: changed.notices,
            ..Outcome::of(Ok(()))
        }
    }

    /// Publishes a `Control` notification for `key`, so the worker fetches it again.
    async fn resync(&self, key: EntityKey) -> Outcome {
        let mapped = self
            .applied
            .borrow()
            .as_ref()
            .is_some_and(|a| a.settings.settings.mappings.contains_key(&key.kind));
        if !mapped {
            return Outcome::of(Err(format!("{} is not mapped", key.kind.as_str())));
        }
        if matches!(registry::info(key.kind).retrieve, Retrieve::None) {
            return Outcome::of(Err("resync its parent".into()));
        }
        let note = Notification {
            key,
            source: Source::Control,
            observed_at: self.ctx.clock.now(),
            delete_seen: false,
        };
        let publish = self.ctx.sink.publish(std::slice::from_ref(&note));
        match bounded(
            &*self.ctx.clock,
            CALL_TIMEOUT,
            "notification publish",
            publish,
        )
        .await
        {
            Ok(_) => Outcome::of(Ok(())),
            Err(e) => Outcome::failed(e),
        }
    }
}
