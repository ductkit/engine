//! The one write interface (spec 8.2). Every write says how it is announced.
//!
//! The items here are `pub` inside a private module, and the crate root does not re-export
//! them. The only path to them from outside is the `testing` module, which exists only with
//! the `testing` cargo feature; that feature is off by default and enabled only by this
//! crate's own dev-dependency on itself. Without it, only this crate can write.

use std::time::Duration;

use crate::config::Rates;
use crate::events::{EventRecord, Subject, has_thin_twin};
use crate::flows::{Continues, Flow};
use crate::id::{AccountId, new_id};
use crate::registry::{Model, Object, ObjectKey, ObjectType, descriptor};
use crate::rng::SimRng;
use crate::tasks::TaskClass;
use crate::time::SimTime;
use crate::truth::{Announced, Cause, ChangeKind, Origin};
use crate::world::World;

/// How a write is announced. There is no default.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Announce {
    /// The snapshot event names this write emits.
    Events(&'static [&'static str]),
    /// A child write announced by its parent's event in the same step.
    ByParent,
    /// A scope object's write, announced by the step's `account.application.*` event (an
    /// account's, by the event of the account's own scope).
    ScopeEvent,
    /// No event.
    Silent {
        evidence: Evidence,
        when_off: WhenOff,
    },
}

/// Why a write may be silent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Evidence {
    /// A calibration row showing Stripe sends nothing.
    Calibrated(&'static str),
    /// The OpenAPI event enum has no event for this object and kind of change.
    NoEventType,
}

/// What a silent write does when `silent_changes` is off.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WhenOff {
    /// The write happens and emits this event.
    Announce(&'static str),
    /// The write does not happen.
    Skip,
    /// The flow decides by hand; it must branch on `silent_on()` before writing.
    ByHand,
}

/// An announcement after the silent switch is applied.
enum Resolved<'a> {
    Events(&'a [&'static str]),
    ByParent,
    ScopeEvent,
    Silent,
}

/// One flow step in one scope. Its events point at the truth as of the step's end.
pub struct Step<'w> {
    world: &'w mut World,
    scope: AccountId,
    /// The flow running the step: `cause.flow`, unless a task continues another flow's run.
    running: &'static str,
    cause: Cause,
    /// The truth's length when the step began: the `seq` its events' `previous_attributes`
    /// compare with.
    before_seq: u64,
    /// The request the step's events carry; `None` for a step time caused.
    request_id: Option<String>,
    first_event: usize,
    /// Objects written with events in this step.
    announced: Vec<ObjectKey>,
    /// Children written `ByParent` in this step.
    by_parent: Vec<ObjectKey>,
    /// Objects written `ScopeEvent` in this step.
    scope_writes: Vec<ObjectKey>,
}

impl<'w> Step<'w> {
    pub(crate) fn new(
        world: &'w mut World,
        scope: AccountId,
        running: &'static str,
        cause: Cause,
        request_id: Option<&str>,
    ) -> Step<'w> {
        let first_event = world.events.len();
        let before_seq = world.truth.len();
        let request_id = match cause.origin {
            Origin::Request => request_id.map(str::to_owned),
            Origin::Time => None,
        };
        Step {
            world,
            scope,
            running,
            cause,
            before_seq,
            request_id,
            first_event,
            announced: Vec::new(),
            by_parent: Vec::new(),
            scope_writes: Vec::new(),
        }
    }

    /// Checks the step's announcement rules and points its events at the step's last `seq`.
    pub(crate) fn finish(self) {
        let world = self.world;
        let events = &world.events[self.first_event..];
        // Checked in every build: a scope write with no scope event would leave the change
        // unannounced.
        if let Some(key) = self.scope_writes.first()
            && !events
                .iter()
                .any(|e| e.ty.starts_with("account.application."))
        {
            panic!(
                "Announce::ScopeEvent on {key:?}, but the step emitted no account.application.* event"
            );
        }
        // An account is announced in its own scope.
        for key in self
            .scope_writes
            .iter()
            .filter(|k| k.ty == ObjectType::Account)
        {
            assert!(
                events
                    .iter()
                    .any(|e| e.ty.starts_with("account.application.") && e.scope.as_str() == key.id),
                "Announce::ScopeEvent on {key:?}, but no account.application.* event of its scope"
            );
        }
        // A child change is a parent change (spec 6.1).
        for child in &self.by_parent {
            let Some(parent) = &descriptor(child.ty).parent else {
                continue;
            };
            let state = &world.truth.latest(child).expect("child was written").state;
            let parent_key = ObjectKey {
                scope: child.scope.clone(),
                ty: parent.ty,
                id: (parent.link)(state).to_owned(),
            };
            if !self.announced.contains(&parent_key) {
                panic!(
                    "Announce::ByParent on {child:?}, but the step did not write its parent \
                     {parent_key:?} with Events (update or touch it)"
                );
            }
        }
        let last = world.truth.len();
        for e in &mut world.events[self.first_event..] {
            e.seq = last;
        }
    }

    pub fn now(&self) -> SimTime {
        self.world.now
    }

    /// The object's current state; `None` if it does not exist or is deleted.
    pub fn get<T: Model>(&self, id: &str) -> Option<&T> {
        self.world
            .truth
            .live(&self.key(T::TYPE, id))
            .and_then(T::of)
    }

    /// The object's latest state, deleted or not (a deleted object's entry keeps its last
    /// state); `None` if it never existed.
    pub(crate) fn last<T: Model>(&self, id: &str) -> Option<&T> {
        self.world
            .truth
            .latest(&self.key(T::TYPE, id))
            .and_then(|e| T::of(&e.state))
    }

    pub fn create<T: Model>(&mut self, id: String, obj: T, how: Announce) {
        let key = ObjectKey {
            scope: self.scope.clone(),
            ty: T::TYPE,
            id,
        };
        if self.world.truth.latest(&key).is_some() {
            panic!("create of {key:?}, which already exists");
        }
        if let Some(how) = self.resolve(T::TYPE, &how) {
            self.record(key, ChangeKind::Created, obj.into(), how);
        }
    }

    /// Applies `f` to the live object. Returns `false` if nothing changed (or the write was
    /// skipped), in which case nothing is recorded.
    pub fn update<T: Model>(&mut self, id: &str, f: impl FnOnce(&mut T), how: Announce) -> bool {
        let Some(how) = self.resolve(T::TYPE, &how) else {
            return false;
        };
        let key = self.key(T::TYPE, id);
        let current = self.live(&key);
        let mut obj = T::of(current)
            .unwrap_or_else(|| panic!("{key:?} holds another type"))
            .clone();
        f(&mut obj);
        let new: Object = obj.into();
        if new == *current {
            return false;
        }
        self.record(key, ChangeKind::Updated, new, how);
        true
    }

    /// Deletes the live object; its entry keeps the last state.
    pub fn delete(&mut self, ty: ObjectType, id: &str, how: Announce) {
        let Some(how) = self.resolve(ty, &how) else {
            return;
        };
        let key = self.key(ty, id);
        let state = self.live(&key).clone();
        self.record(key, ChangeKind::Deleted, state, how);
    }

    /// Records a new version of the live object with its state unchanged.
    pub fn touch(&mut self, ty: ObjectType, id: &str, how: Announce) {
        let Some(how) = self.resolve(ty, &how) else {
            return;
        };
        let key = self.key(ty, id);
        let state = self.live(&key).clone();
        self.record(key, ChangeKind::Updated, state, how);
    }

    /// An event with no write of its own (`invoice.upcoming`, `account.application.*`).
    pub fn emit(&mut self, event: &'static str, subject: Subject) {
        let scope = self.scope.clone();
        self.push_event(&scope, event, subject, None);
    }

    /// `emit`, of an event of another scope: a connected account's `account.application.*`,
    /// emitted by the platform's step that writes the account. Its IDs come from that
    /// scope's streams.
    pub(crate) fn emit_in(&mut self, scope: &AccountId, event: &'static str, subject: Subject) {
        self.push_event(scope, event, subject, None);
    }

    /// Queues `flow` to run `after` from now in this step's scope, continuing this step's
    /// run, caused by time: its steps are numbered after the run's last when it runs (spec
    /// 8.5). In debug and test builds, panics inside a `FillIn` task: a fill-in queues
    /// nothing.
    pub(crate) fn queue(&mut self, after: Duration, class: TaskClass, flow: Flow) {
        let continues = Continues {
            flow: self.cause.flow,
            run: self.cause.run,
            step: self.cause.step,
        };
        let at = self.world.now.plus(after);
        self.world
            .queue_task(at, &self.scope, class, flow, continues);
    }

    /// Whether silent writes stay silent in this run.
    pub fn silent_on(&self) -> bool {
        self.world.config.silent_changes
    }

    /// The step's scope's random stream called `name`: the world's stream `"{scope}/{name}"`.
    pub(crate) fn rng(&mut self, name: &str) -> &mut SimRng {
        let name = format!("{}/{name}", self.scope.as_str());
        self.world.rng(&name)
    }

    /// The running flow's random stream called `name`: the world's stream
    /// `"{scope}/{flow}/{name}"`, so that a draw shared by several flows (a payment's
    /// outcome) is drawn per flow, and one flow's rate never moves another's draws.
    pub(crate) fn flow_rng(&mut self, name: &str) -> &mut SimRng {
        let name = format!("{}/{name}", self.running);
        self.rng(&name)
    }

    /// A new ID for an object of type `ty`, drawn from `"{scope}/ids/{object}"` as
    /// `Run::new_id` draws it.
    pub(crate) fn new_id(&mut self, ty: ObjectType) -> String {
        let d = descriptor(ty);
        new_id(self.rng(&format!("ids/{}", d.object)), d.prefix, 14)
    }

    /// The current states of the scope's live objects of type `T` whose field `link` is
    /// `owner`, in creation order (`Truth::live_owned`).
    pub(crate) fn all_by<T: Model>(&self, link: &'static str, owner: &str) -> Vec<&T> {
        self.world.truth.live_owned::<T>(&self.scope, link, owner)
    }

    /// The generator's rates in force.
    pub(crate) fn rates(&self) -> &Rates {
        self.world.generator.rates()
    }

    fn key(&self, ty: ObjectType, id: &str) -> ObjectKey {
        ObjectKey {
            scope: self.scope.clone(),
            ty,
            id: id.to_owned(),
        }
    }

    fn live(&self, key: &ObjectKey) -> &Object {
        self.world
            .truth
            .live(key)
            .unwrap_or_else(|| panic!("write to {key:?}, which does not exist or is deleted"))
    }

    /// Checks the announcement of a write to a `ty` and applies the silent switch; `None`
    /// means the write is skipped.
    fn resolve<'a>(&self, ty: ObjectType, how: &'a Announce) -> Option<Resolved<'a>> {
        let names: &[&'static str] = match how {
            Announce::Events(names) => names,
            Announce::Silent {
                when_off: WhenOff::Announce(name),
                ..
            } => std::slice::from_ref(name),
            _ => &[],
        };
        if matches!(how, Announce::Events(_)) && names.is_empty() {
            panic!(
                "Announce::Events(&[]) on a {ty:?} write: an unannounced write must be \
                 Silent with its evidence"
            );
        }
        let declared = descriptor(ty).events;
        if let Some(name) = names.iter().find(|n| !declared.contains(n)) {
            panic!(
                "event {name:?} announced on a {ty:?} write, but the {ty:?} descriptor \
                 does not declare it"
            );
        }
        if matches!(how, Announce::ScopeEvent) && !descriptor(ty).scope_object {
            panic!(
                "Announce::ScopeEvent on a {ty:?} write, but {ty:?} is not a scope object \
                 (its descriptor's scope_object is false)"
            );
        }
        Some(match how {
            Announce::Events(names) => Resolved::Events(names),
            Announce::ByParent => Resolved::ByParent,
            Announce::ScopeEvent => Resolved::ScopeEvent,
            Announce::Silent { .. } if self.silent_on() => Resolved::Silent,
            Announce::Silent { when_off, .. } => match when_off {
                WhenOff::Announce(name) => Resolved::Events(std::slice::from_ref(name)),
                WhenOff::Skip => return None,
                WhenOff::ByHand => panic!(
                    "a WhenOff::ByHand write was reached with silent_changes off; \
                     the flow must branch on silent_on() before it"
                ),
            },
        })
    }

    fn record(&mut self, key: ObjectKey, kind: ChangeKind, state: Object, how: Resolved<'_>) {
        let announced = match how {
            Resolved::Events(names) => {
                let seq = self.world.truth.len() + 1;
                let scope = self.scope.clone();
                let ordinals = names
                    .iter()
                    .map(|name| {
                        self.push_event(&scope, name, Subject::Object(key.clone()), Some(seq))
                    })
                    .collect();
                self.announced.push(key.clone());
                Announced::Events(ordinals)
            }
            Resolved::ByParent => {
                if cfg!(debug_assertions) && descriptor(key.ty).parent.is_none() {
                    panic!("Announce::ByParent on {key:?}, whose type has no parent");
                }
                self.by_parent.push(key.clone());
                Announced::ByParent
            }
            Resolved::ScopeEvent => {
                self.scope_writes.push(key.clone());
                Announced::ScopeEvent
            }
            Resolved::Silent => Announced::Silent,
        };
        let at = self.world.now;
        self.world
            .truth
            .append(at, key, kind, state, announced, self.cause);
    }

    /// Appends an event to the timeline and returns its ordinal. Its `seq` is set when the
    /// step finishes.
    fn push_event(
        &mut self,
        scope: &AccountId,
        ty: &'static str,
        subject: Subject,
        write_seq: Option<u64>,
    ) -> u64 {
        let ordinal = self.world.events.len() as u64 + 1;
        let stream = format!("{}/ids/event", scope.as_str());
        let id = new_id(self.world.rng(&stream), "evt_", 24);
        let thin = has_thin_twin(ty);
        let thin_id = thin.then(|| {
            let stream = format!("{}/ids/thin_event", scope.as_str());
            new_id(self.world.rng(&stream), "evt_test_", 46)
        });
        self.world.events.push(EventRecord {
            ordinal,
            id,
            ty,
            scope: scope.clone(),
            created: self.world.now,
            subject,
            write_seq,
            seq: 0,
            before_seq: self.before_seq,
            origin: self.cause.origin,
            request_id: self.request_id.clone(),
            thin,
            thin_id,
        });
        ordinal
    }
}
