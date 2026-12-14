use std::collections::HashSet;
use std::sync::Arc;

use ductkit_observer::Emitter;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::context::{Progress, check_name};
use crate::core::Core;
use crate::spec::ChildDef;
use crate::{
    ChildContext, ChildPath, ChildSpec, Escalation, ShutdownOrder, SupervisorConfig,
    SupervisorEvent,
};

/// A supervisor with a fixed list of children.
///
/// The children start when `run` starts, in the order of the calls of `child`. So a
/// `Supervisor` that is never run holds no task.
#[must_use = "a supervisor does nothing until you call `run`"]
pub struct Supervisor {
    path: ChildPath,
    config: SupervisorConfig,
    events: Emitter<SupervisorEvent>,
    tracker: TaskTracker,
    /// The progress signal of the context of a nested supervisor. `None` for the root.
    parent: Option<Arc<Progress>>,
    children: Vec<ChildDef>,
    names: HashSet<String>,
}

impl Supervisor {
    /// Makes the root supervisor. Only the engine calls it.
    ///
    /// Panics if `name` is empty or contains `/`.
    pub fn root(name: &str, config: SupervisorConfig, events: Emitter<SupervisorEvent>) -> Self {
        check_name(name);
        Supervisor {
            path: ChildPath::root(name),
            config,
            events,
            tracker: TaskTracker::new(),
            parent: None,
            children: Vec::new(),
            names: HashSet::new(),
        }
    }

    /// Makes a supervisor inside a child. Its path is the path of `parent`.
    ///
    /// From the start of `run`, the supervisor gives the stability of the start of `parent`
    /// (design section 6.2). It is stable when each child that runs is stable and no restart
    /// waits, except for a child that is done or in a cool-down. Then the `Stability` of the
    /// spec of `parent`, and a call of `ChildContext::progress` on `parent`, have no effect,
    /// also a call before `run`. A supervisor that is dropped before `run` has no effect on
    /// the stability of `parent`.
    pub fn nested(
        parent: &ChildContext,
        config: SupervisorConfig,
        events: Emitter<SupervisorEvent>,
    ) -> Self {
        Supervisor {
            path: parent.path.clone(),
            config,
            events,
            tracker: parent.tracker.clone(),
            parent: Some(parent.progress.clone()),
            children: Vec::new(),
            names: HashSet::new(),
        }
    }

    /// Adds a child. The children start when `run` starts, in the order of the calls.
    ///
    /// Panics if a child of this supervisor already has the name.
    pub fn child(mut self, spec: ChildSpec) -> Self {
        assert!(
            self.names.insert(spec.def.name.clone()),
            "the supervisor {} already has a child with the name {:?}",
            self.path,
            spec.def.name
        );
        self.children.push(spec.def);
        self
    }

    /// Starts the children and watches them.
    ///
    /// Returns `Ok(())` after `cancel` is cancelled and each child has ended. With
    /// `exit_when_done`, it also returns `Ok(())` when each child is done.
    /// Returns `Err` after a failure escalates and each other child has ended.
    pub async fn run(self, cancel: CancellationToken) -> Result<(), Escalation> {
        if let Some(parent) = &self.parent {
            parent.set_nested();
        }
        let order = self.config.shutdown_order.unwrap_or(ShutdownOrder::Reverse);
        let root = self.parent.is_none();
        let mut core = Core::new(
            self.path,
            self.config,
            order,
            self.events,
            self.tracker.clone(),
            self.parent,
        );
        for def in self.children {
            core.add(def);
        }
        let result = core.run(cancel).await;
        drop(core);
        if root {
            crate::core::wait_for_tree(&self.tracker).await;
        }
        result
    }
}
