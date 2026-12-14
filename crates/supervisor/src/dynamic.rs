//! The dynamic supervisor (design section 5.6).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use ductkit_observer::Emitter;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::context::Progress;
use crate::core::{ChildId, Core, Source};
use crate::keys::Generations;
use crate::spec::{ChildDef, ChildFuture, DEFAULT_SHUTDOWN_TIMEOUT, Rule, child_future};
use crate::{
    Action, ChildContext, ChildFailure, ChildPath, Classify, Escalation, Key, KeySet, Lifetime,
    RestartLimit, ShutdownOrder, Stability, SupervisorConfig, SupervisorEvent,
};

/// The function that starts the child of a key.
type KeyStartFn<K> = Arc<dyn Fn(K, ChildContext) -> ChildFuture + Send + Sync>;

/// The rule of a template.
type KeyRule<K> = Arc<dyn Fn(&K, &ChildFailure) -> Action + Send + Sync>;

/// The children of a dynamic supervisor: one function for each key.
pub struct ChildTemplate<K> {
    lifetime: Lifetime,
    start: KeyStartFn<K>,
    shutdown_timeout: Duration,
    restart_limit: Option<RestartLimit>,
    stability: Stability,
    rule: Option<KeyRule<K>>,
}

impl<K: Key> ChildTemplate<K> {
    /// Makes a template. The supervisor calls `start` with the key of the child, for the
    /// first start and for each restart.
    pub fn new<F, Fut, E>(lifetime: Lifetime, start: F) -> Self
    where
        F: Fn(K, ChildContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
        E: Classify + Error + Send + Sync + 'static,
    {
        ChildTemplate {
            lifetime,
            start: Arc::new(move |key, ctx| child_future(start(key, ctx))),
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            restart_limit: None,
            stability: Stability::default(),
            rule: None,
        }
    }

    /// The time that each child gets to stop after its cancel. Default: 10 seconds.
    pub fn shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// The restart limit of each child, counted for each child alone. Default: the limit of
    /// the supervisor, counted for each child alone.
    pub fn restart_limit(mut self, limit: RestartLimit) -> Self {
        self.restart_limit = Some(limit);
        self
    }

    /// When a start of each child becomes stable. Default: `Stability::AfterRun`.
    pub fn stability(mut self, stability: Stability) -> Self {
        self.stability = stability;
        self
    }

    /// Replaces the default rule (`ChildFailure::default_action`). The rule gets the key of
    /// the child.
    pub fn on_failure(
        mut self,
        rule: impl Fn(&K, &ChildFailure) -> Action + Send + Sync + 'static,
    ) -> Self {
        self.rule = Some(Arc::new(rule));
        self
    }

    /// The child of a key, as the supervisor runs it.
    fn def(&self, key: &K, name: String, limit: RestartLimit) -> ChildDef {
        let start = self.start.clone();
        let start_key = key.clone();
        let rule = self.rule.clone().map(|rule| {
            let key = key.clone();
            Arc::new(move |failure: &ChildFailure| rule(&key, failure)) as Rule
        });
        ChildDef {
            name,
            lifetime: self.lifetime,
            start: Arc::new(move |ctx| start(start_key.clone(), ctx)),
            shutdown_timeout: self.shutdown_timeout,
            stop_stage: 0,
            restart_limit: Some(self.restart_limit.unwrap_or(limit)),
            stability: self.stability,
            rule,
        }
    }
}

/// A supervisor that runs one child for each key of a `KeySet`, from one template.
///
/// The key set is the only source of truth for its children. The supervisor starts a child
/// for each new key, and stops the child of each removed key. The name of a child is the
/// `Display` of its key. The supervisor rejects a key with an empty name, a name with `/`,
/// or the name of another key, and sends `SupervisorEvent::KeyRejected`.
///
/// Each child has its own restart limit. The supervisor has no limit of its own. Without
/// `shutdown_order`, it stops its children in `ShutdownOrder::Parallel` order.
#[must_use = "a supervisor does nothing until you call `run`"]
pub struct DynamicSupervisor<K> {
    path: ChildPath,
    config: SupervisorConfig,
    events: Emitter<SupervisorEvent>,
    tracker: TaskTracker,
    /// The progress signal of the context of the supervisor.
    parent: Arc<Progress>,
    keys: watch::Receiver<Generations<K>>,
    template: ChildTemplate<K>,
}

impl<K: Key> DynamicSupervisor<K> {
    /// Makes a dynamic supervisor inside a child. It runs one child for each key in
    /// `keys`, and follows each change of `keys`. Its path is the path of `parent`.
    ///
    /// From the start of `run`, the supervisor gives the stability of the start of `parent`,
    /// as `Supervisor::nested` does. A rejected key does not keep it unstable.
    ///
    /// Panics if `config.exit_when_done` is true: an empty set of keys is a normal state, not
    /// the end of the work.
    pub fn nested(
        parent: &ChildContext,
        config: SupervisorConfig,
        events: Emitter<SupervisorEvent>,
        keys: &KeySet<K>,
        template: ChildTemplate<K>,
    ) -> Self {
        assert!(
            !config.exit_when_done,
            "a DynamicSupervisor does not accept exit_when_done: an empty key set is a normal state"
        );
        DynamicSupervisor {
            path: parent.path.clone(),
            config,
            events,
            tracker: parent.tracker.clone(),
            parent: parent.progress.clone(),
            keys: keys.subscribe(),
            template,
        }
    }

    /// Starts a child for each key and watches them. It has the same contract as
    /// `Supervisor::run`.
    ///
    /// Returns `Ok(())` after `cancel` is cancelled and each child has ended. Returns `Err`
    /// after a failure escalates and each other child has ended.
    pub async fn run(self, cancel: CancellationToken) -> Result<(), Escalation> {
        self.parent.set_nested();
        let order = self
            .config
            .shutdown_order
            .unwrap_or(ShutdownOrder::Parallel);
        let limit = self.config.restart_limit;
        let source = KeyChildren {
            supervisor: self.path.clone(),
            events: self.events.clone(),
            receiver: self.keys,
            open: true,
            template: self.template,
            limit,
            children: BTreeMap::new(),
            retiring: HashMap::new(),
            rejected: BTreeMap::new(),
            waiting: BTreeMap::new(),
        };
        let mut core = Core::new(
            self.path,
            self.config,
            order,
            self.events,
            self.tracker,
            Some(self.parent),
        );
        core.set_source(Box::new(source));
        core.run(cancel).await
    }
}

/// The children of the keys of a dynamic supervisor.
struct KeyChildren<K> {
    supervisor: ChildPath,
    events: Emitter<SupervisorEvent>,
    receiver: watch::Receiver<Generations<K>>,
    /// False after each clone of the key set is dropped.
    open: bool,
    template: ChildTemplate<K>,
    /// The limit of the supervisor, for a template with no limit.
    limit: RestartLimit,
    /// The child of each key in the set that has a child, with the generation of the key.
    children: BTreeMap<K, (u64, ChildId)>,
    /// The child of each removed key that still stops, by name. Its name is not free yet.
    retiring: HashMap<String, ChildId>,
    /// The rejected keys that stay in the set, with their generation. Each got one
    /// `KeyRejected`.
    rejected: BTreeMap<K, u64>,
    /// The keys that hold a name and wait for the end of an old child with that name, with
    /// their generation.
    waiting: BTreeMap<K, u64>,
}

impl<K: Key> Source for KeyChildren<K> {
    fn changed(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if self.receiver.changed().await.is_err() {
                // Each clone of the key set is dropped: the set cannot change again.
                self.open = false;
            }
        })
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn waits(&self) -> bool {
        !self.waiting.is_empty()
    }

    fn on_end(&mut self, core: &mut Core) {
        if self.retiring.is_empty() {
            return;
        }
        let before = self.retiring.len();
        self.forget_ended(core);
        // An old child that ended can free the name of a waiting key.
        if self.retiring.len() != before && !self.waiting.is_empty() {
            self.apply(core);
        }
    }

    /// Applies the table of design section 5.6.
    fn apply(&mut self, core: &mut Core) {
        let keys = self.receiver.borrow_and_update().clone();

        // A removed key, or a key with a new generation: stop its child.
        let gone: Vec<K> = self
            .children
            .iter()
            .filter(|(key, (generation, _))| keys.get(*key) != Some(generation))
            .map(|(key, _)| key.clone())
            .collect();
        for key in gone {
            let (_, id) = self.children.remove(&key).expect("a known key");
            if core.stop(id) {
                self.retiring.insert(key.to_string(), id);
            } else {
                core.remove(id);
            }
        }

        self.forget_ended(core);

        // A waiting key or a rejection holds only while the key stays with its generation.
        self.waiting
            .retain(|key, generation| keys.get(key) == Some(generation));
        self.rejected
            .retain(|key, generation| keys.get(key) == Some(generation));

        // A child that runs, waits for a restart, or is done keeps its name. A key that
        // waits for an old child keeps its name too.
        let mut names: HashSet<String> = self
            .children
            .keys()
            .chain(self.waiting.keys())
            .map(K::to_string)
            .collect();
        for (key, generation) in keys {
            if self.children.contains_key(&key) {
                continue;
            }
            let name = key.to_string();
            if self.waiting.contains_key(&key) {
                if !self.retiring.contains_key(&name) {
                    self.waiting.remove(&key);
                    self.start(core, key, generation, name);
                }
                continue;
            }
            if name.is_empty() || name.contains('/') || !names.insert(name.clone()) {
                if self.rejected.get(&key) != Some(&generation) {
                    tracing::error!(
                        supervisor = %self.supervisor,
                        name,
                        "the dynamic supervisor rejected a key: its name is empty, has a '/', or is the name of another key"
                    );
                    self.events.send(SupervisorEvent::KeyRejected {
                        supervisor: self.supervisor.clone(),
                        name,
                    });
                }
                self.rejected.insert(key, generation);
                continue;
            }
            if self.retiring.contains_key(&name) {
                // The new child starts after the old child has ended.
                self.waiting.insert(key, generation);
                continue;
            }
            self.start(core, key, generation, name);
        }
    }
}

impl<K: Key> KeyChildren<K> {
    /// Starts the child of a key.
    fn start(&mut self, core: &mut Core, key: K, generation: u64, name: String) {
        self.rejected.remove(&key);
        let id = core.add(self.template.def(&key, name, self.limit));
        core.start(id);
        self.children.insert(key, (generation, id));
    }

    /// Forgets each old child that has ended. Its name is free again.
    fn forget_ended(&mut self, core: &mut Core) {
        self.retiring.retain(|_, id| {
            let ended = core.has_ended(*id);
            if ended {
                core.remove(*id);
            }
            !ended
        });
    }
}
