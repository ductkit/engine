//! The coordinator's side of control commands (design 7.10): the ones that need the
//! lease. A change to the pipeline state or the pass demand is saved before it is
//! answered; a failed save is the answer and changes nothing.

use std::collections::BTreeSet;

use tokio::sync::oneshot;

use super::{Coordinator, End, Records};
use crate::engine::control::{self, NOT_READY};
use crate::engine::{CALL_TIMEOUT, bounded};
use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityKey, EntityType, FencingToken, Scope};
use crate::ports::control::{Command, ControlRequest};
use crate::ports::notify::{Notification, Source};
use crate::ports::observer::EventKind;
use crate::registry::{self, List, Retrieve};
use crate::state::passes::{Demand, PassStore};
use crate::state::pipeline::{ErrorRecord, ErrorScope, PipelineStore};

/// The scope passes run in, and so the scope of the demand.
const SCOPE: Scope = Scope::Platform;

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

    /// `Ok` once saved, else the failed save.
    fn saved(saved: Result<(), PortError>) -> Self {
        match saved {
            Ok(()) => Self::of(Ok(())),
            Err(e) => Self::failed(e),
        }
    }
}

/// The type a pass over `kind` lists: `kind` itself, or the type its parents are
/// listed under.
fn listed_type(kind: EntityType) -> EntityType {
    let mut kind = kind;
    while let List::OfParent { parent, .. } = registry::info(kind).list {
        kind = parent;
    }
    kind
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
                Command::Backfill { kind } => self.ask_for_pass(records.token, kind).await,
                Command::SweepNow => {
                    let now = self.ctx.clock.now();
                    let sweep = |demand: &mut Demand| demand.sweep = Some(now);
                    Outcome::saved(self.change_demand(records.token, sweep).await)
                }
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
        // D14: the passes the cleared type errors call for are demanded first, so the
        // demand is never lost behind a cleared error.
        let before = records.state.iter().flat_map(|s| s.errors.values());
        let cleared = before.filter(|record| !next.errors.contains_key(&record.id));
        let backfills = self.backfills_on_clearing(cleared);
        if !backfills.is_empty()
            && let Err(e) = self.demand_backfills(records.token, &backfills).await
        {
            return Outcome::failed(e);
        }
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

    /// Whether the settings in force map `kind`.
    fn mapped(&self, kind: EntityType) -> bool {
        self.applied
            .borrow()
            .as_ref()
            .is_some_and(|a| a.settings.settings.mappings.contains_key(&kind))
    }

    /// `Backfill`: asks for a pass of every type (`None`), or of the listed type that
    /// covers `kind`.
    async fn ask_for_pass(&self, token: FencingToken, kind: Option<EntityType>) -> Outcome {
        let now = self.ctx.clock.now();
        let saved = match kind {
            None => {
                let all = |demand: &mut Demand| demand.backfill_all = Some(now);
                self.change_demand(token, all).await
            }
            Some(kind) if !self.mapped(kind) => {
                return Outcome::of(Err(format!("{} is not mapped", kind.as_str())));
            }
            Some(kind) => {
                let listed = BTreeSet::from([listed_type(kind)]);
                self.demand_backfills(token, &listed).await
            }
        };
        Outcome::saved(saved)
    }

    /// D14: the listed types whose pass clearing `cleared` calls for. A cleared `Type`
    /// error of a child type calls for a pass of its listed type: its rows were not
    /// written while it was halted, and only its parent's list brings them back. A
    /// listed type's own calls for one only when it was first seen more than
    /// `offline_backfill_after` ago: the events of a shorter time are still there for
    /// the pollers. Types not mapped call for nothing.
    pub(super) fn backfills_on_clearing<'a>(
        &self,
        cleared: impl IntoIterator<Item = &'a ErrorRecord>,
    ) -> BTreeSet<EntityType> {
        let now = self.ctx.clock.now();
        let offline = self.thresholds().offline_backfill_after;
        cleared
            .into_iter()
            .filter_map(|record| {
                let ErrorScope::Type(kind) = record.scope else {
                    return None;
                };
                let listed = listed_type(kind);
                let old = (now - record.first_seen)
                    .to_std()
                    .is_ok_and(|age| age > offline);
                (listed != kind || old).then_some(listed)
            })
            .filter(|listed| self.mapped(*listed))
            .collect()
    }

    /// Sets the backfill demand of each of `listed` to now, in one fenced write.
    pub(super) async fn demand_backfills(
        &self,
        token: FencingToken,
        listed: &BTreeSet<EntityType>,
    ) -> Result<(), PortError> {
        let now = self.ctx.clock.now();
        let backfill = |demand: &mut Demand| {
            for kind in listed {
                demand.backfill.insert(*kind, now);
            }
        };
        self.change_demand(token, backfill).await
    }

    /// Reads the demand, changes it with `edit`, and saves it in one fenced write. Only
    /// the coordinator writes it, so nothing comes between the read and the write.
    async fn change_demand(
        &self,
        token: FencingToken,
        edit: impl FnOnce(&mut Demand),
    ) -> Result<(), PortError> {
        let clock = &*self.ctx.clock;
        let store = PassStore {
            store: &*self.ctx.store,
        };
        let mut demand = bounded(clock, CALL_TIMEOUT, "demand read", store.demand(&SCOPE)).await?;
        edit(&mut demand);
        let save = store.put_demand(token, &SCOPE, &demand);
        bounded(clock, CALL_TIMEOUT, "demand write", save).await
    }

    /// Publishes a `Control` notification for `key`, so the worker fetches it again.
    async fn resync(&self, key: EntityKey) -> Outcome {
        if !self.mapped(key.kind) {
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
