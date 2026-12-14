use std::time::Duration;

/// The settings of a supervisor.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// The limit for the children that have no limit of their own. In a
    /// `DynamicSupervisor`, it is the default limit of each child, counted for each child
    /// alone.
    /// Default: 5 restarts with no stable run; with `Stability::AfterRun`, a start is stable
    /// after 10 minutes with no failure.
    pub restart_limit: RestartLimit,
    /// Default: 100 ms, doubled for each restart of the same child since its last run of
    /// `stable_after` with no failure, at most 5 seconds.
    pub backoff: Backoff,
    /// `None` (the default) gives `ShutdownOrder::Reverse` for `Supervisor`, and
    /// `ShutdownOrder::Parallel` for `DynamicSupervisor`.
    pub shutdown_order: Option<ShutdownOrder>,
    /// If true, `run` returns `Ok` when each child is done, and no restart waits.
    /// Default: false. Only for `Supervisor`: `DynamicSupervisor::nested` panics if it is
    /// true.
    pub exit_when_done: bool,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        SupervisorConfig {
            restart_limit: RestartLimit {
                max_restarts: 5,
                stable_after: Duration::from_secs(10 * 60),
            },
            backoff: Backoff {
                initial: Duration::from_millis(100),
                max: Duration::from_secs(5),
            },
            shutdown_order: None,
            exit_when_done: false,
        }
    }
}

/// A limit on the restarts of a child with no stable run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartLimit {
    /// The number of restarts with no stable run that the limit allows.
    pub max_restarts: u32,
    /// The run time with no failure after which a start with `Stability::AfterRun` is stable.
    pub stable_after: Duration,
}

/// When a start of a child becomes stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stability {
    /// At the first call of `ChildContext::progress`, or after `stable_after` of run time
    /// with no failure.
    #[default]
    AfterRun,
    /// At the first call of `ChildContext::progress`. The run time has no effect.
    OnProgress,
}

/// The delay before a restart: `min(max, initial * 2^n)`, with a random part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// The delay before the first restart.
    pub initial: Duration,
    /// The longest delay.
    pub max: Duration,
}

/// The order in which a supervisor stops its children.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownOrder {
    /// Stop one child, wait until it ends, then the next one. The last child that started
    /// stops first, as in Erlang.
    Reverse,
    /// Cancel all children at the same time, and wait for all of them.
    Parallel,
    /// Stop the children of stage 0 at the same time, and wait for them. Then stage 1, and
    /// so on (`ChildSpec::stop_stage`).
    Stages,
}
