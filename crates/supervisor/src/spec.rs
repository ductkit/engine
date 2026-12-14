use std::error::Error;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::context::check_name;
use crate::{Action, ChildContext, ChildFailure, Classify, RestartLimit, Severity, Stability};

/// How long a child runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifetime {
    /// The child runs until its parent cancels it. If it returns `Ok` before the cancel,
    /// this is a failure: `ChildFailure::ExitedEarly`. Example: the event poll.
    UntilCancelled,
    /// The child runs until its work is done. If it returns `Ok`, it is done, and the
    /// supervisor does not start it again. Example: the backfill of one resource.
    UntilDone,
}

/// The error of a child, with its severity.
pub(crate) type ChildError = (Severity, Arc<dyn Error + Send + Sync + 'static>);

/// The future of one start of a child.
pub(crate) type ChildFuture = Pin<Box<dyn Future<Output = Result<(), ChildError>> + Send>>;

/// The function that starts a child.
pub(crate) type StartFn = Arc<dyn Fn(ChildContext) -> ChildFuture + Send + Sync>;

/// The rule that gives the action for a failure.
pub(crate) type Rule = Arc<dyn Fn(&ChildFailure) -> Action + Send + Sync>;

/// The default time that a child gets to stop after its cancel.
pub(crate) const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// A child as the supervisor runs it. A `ChildSpec` holds one.
#[derive(Clone)]
pub(crate) struct ChildDef {
    pub(crate) name: String,
    pub(crate) lifetime: Lifetime,
    pub(crate) start: StartFn,
    pub(crate) shutdown_timeout: Duration,
    pub(crate) stop_stage: u32,
    pub(crate) restart_limit: Option<RestartLimit>,
    pub(crate) stability: Stability,
    pub(crate) rule: Option<Rule>,
}

impl ChildDef {
    /// The action for a failure: the rule of the spec, or the default rule.
    pub(crate) fn action(&self, failure: &ChildFailure) -> Action {
        match &self.rule {
            Some(rule) => rule(failure),
            None => failure.default_action(),
        }
    }
}

/// The name of a child, the function that starts it, and its settings.
pub struct ChildSpec {
    pub(crate) def: ChildDef,
}

impl ChildSpec {
    /// Makes a spec. The supervisor calls `start` for the first start and for each restart.
    ///
    /// Panics if `name` is empty or contains `/`.
    pub fn new<F, Fut, E>(name: impl Into<String>, lifetime: Lifetime, start: F) -> Self
    where
        F: Fn(ChildContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
        E: Classify + Error + Send + Sync + 'static,
    {
        let name = name.into();
        check_name(&name);
        ChildSpec {
            def: ChildDef {
                name,
                lifetime,
                start: start_fn(start),
                shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
                stop_stage: 0,
                restart_limit: None,
                stability: Stability::default(),
                rule: None,
            },
        }
    }

    /// The time that the child gets to stop after its cancel. Default: 10 seconds.
    pub fn shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.def.shutdown_timeout = timeout;
        self
    }

    /// The stage of the child for `ShutdownOrder::Stages`. Default: 0.
    pub fn stop_stage(mut self, stage: u32) -> Self {
        self.def.stop_stage = stage;
        self
    }

    /// A restart limit for this child only. By default, the child uses the limit of its
    /// supervisor.
    pub fn restart_limit(mut self, limit: RestartLimit) -> Self {
        self.def.restart_limit = Some(limit);
        self
    }

    /// When a start of this child becomes stable. Default: `Stability::AfterRun`.
    pub fn stability(mut self, stability: Stability) -> Self {
        self.def.stability = stability;
        self
    }

    /// Replaces the default rule (`ChildFailure::default_action`).
    pub fn on_failure(
        mut self,
        rule: impl Fn(&ChildFailure) -> Action + Send + Sync + 'static,
    ) -> Self {
        self.def.rule = Some(Arc::new(rule));
        self
    }
}

/// Turns the function of a spec into a function that gives a boxed future with a
/// `ChildError`.
pub(crate) fn start_fn<F, Fut, E>(start: F) -> StartFn
where
    F: Fn(ChildContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: Classify + Error + Send + Sync + 'static,
{
    Arc::new(move |ctx| child_future(start(ctx)))
}

/// Boxes the future of one start, with a `ChildError`.
pub(crate) fn child_future<Fut, E>(future: Fut) -> ChildFuture
where
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: Classify + Error + Send + Sync + 'static,
{
    Box::pin(async move {
        future.await.map_err(|error| {
            let severity = error.severity();
            let error: Arc<dyn Error + Send + Sync + 'static> = Arc::new(error);
            (severity, error)
        })
    })
}
