//! A supervision tree for the tasks of the engine, as in Erlang/OTP. The design is
//! `docs/2026-12-14-supervisor-design.md`.
//!
//! A [`Supervisor`] starts its children, sees how each child ends, and decides to restart
//! the child or to escalate. When it stops, it stops its children in its [`ShutdownOrder`].
//! A child is a function that the supervisor calls for each start. The function gets a
//! [`ChildContext`]. A child can run a nested supervisor with [`Supervisor::nested`].
//!
//! A [`DynamicSupervisor`] runs one child for each key of a [`KeySet`], from one
//! [`ChildTemplate`]. Code that holds the `KeySet` adds and removes keys. The supervisor
//! starts and stops the children to follow the set.
//!
//! The rule of a child gives an [`Action`] for each failure ([`ChildFailure::default_action`]
//! by default). A [`RestartLimit`] counts the restarts of a child since its last stable
//! start. A start is stable when the child calls [`ChildContext::progress`], or, with
//! [`Stability::AfterRun`], after `stable_after` with no failure. A nested supervisor is
//! stable when the children that it needs are stable.
//!
//! The supervisor sends a [`SupervisorEvent`] for each start, end, restart and escalation.

// The supervisor sees a panic of a child only with `panic = "unwind"` (design section 6.7).
#[cfg(panic = "abort")]
compile_error!(
    "ductkit-supervisor needs panic = \"unwind\": a supervisor must see the panic of a child"
);

mod config;
mod context;
mod core;
mod dynamic;
mod error;
mod event;
mod keys;
mod spec;
mod supervisor;

pub use config::{Backoff, RestartLimit, ShutdownOrder, Stability, SupervisorConfig};
pub use context::{ChildContext, ChildPath};
pub use dynamic::{ChildTemplate, DynamicSupervisor};
pub use error::{Action, ChildFailure, Classify, Escalation, Severity};
pub use event::{FailureKind, FailureSummary, SupervisorEvent};
pub use keys::{Key, KeySet};
pub use spec::{ChildSpec, Lifetime};
pub use supervisor::Supervisor;
