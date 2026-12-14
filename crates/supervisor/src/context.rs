use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::mpsc;
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};
use tokio_util::task::TaskTracker;

/// The names from the root to a child, joined with `/`. `Display` writes the path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChildPath(Arc<str>);

impl ChildPath {
    /// The path of a root with this name.
    pub(crate) fn root(name: &str) -> ChildPath {
        ChildPath(Arc::from(name))
    }

    /// The path of a child with this name, under this path.
    pub(crate) fn join(&self, name: &str) -> ChildPath {
        ChildPath(Arc::from(format!("{}/{name}", self.0)))
    }
}

impl fmt::Display for ChildPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Panics if `name` is not a valid name of a child: empty, or with a `/`.
pub(crate) fn check_name(name: &str) {
    assert!(
        !name.is_empty(),
        "the name of a child or a supervisor must not be empty"
    );
    assert!(
        !name.contains('/'),
        "the name of a child or a supervisor must not contain '/': {name:?}"
    );
}

/// The progress signal of one start (design section 6.1). The first report of each source
/// sets its flag, and sends the number of the start to the supervisor.
#[derive(Debug)]
pub(crate) struct Progress {
    /// Set by `ChildContext::progress`.
    child: AtomicBool,
    /// Set by a nested supervisor that became stable.
    supervisor: AtomicBool,
    /// True when the child runs a nested supervisor. Then the supervisor accepts only the
    /// report of the nested supervisor.
    nested: AtomicBool,
    start: u64,
    sender: mpsc::UnboundedSender<u64>,
}

impl Progress {
    pub(crate) fn new(start: u64, sender: mpsc::UnboundedSender<u64>) -> Progress {
        Progress {
            child: AtomicBool::new(false),
            supervisor: AtomicBool::new(false),
            nested: AtomicBool::new(false),
            start,
            sender,
        }
    }

    /// The report of the child (`ChildContext::progress`). Later calls cost little.
    pub(crate) fn report_child(&self) {
        self.report(&self.child);
    }

    /// The report of a nested supervisor that became stable. Later calls cost little.
    pub(crate) fn report_nested(&self) {
        self.report(&self.supervisor);
    }

    fn report(&self, flag: &AtomicBool) {
        if !flag.swap(true, Ordering::AcqRel) {
            // The supervisor holds the receiver while a start runs. After its end, the
            // supervisor ignores the message, so a send error has no effect.
            let _ = self.sender.send(self.start);
        }
    }

    /// Gives `(reported, nested)`. `reported` is true if the supervisor accepts a report of
    /// this start: the report of the nested supervisor if there is one, or else the report
    /// of the child. The function reads the nested flag one time, so the two values agree
    /// when the child sets the flag at the same time.
    pub(crate) fn state(&self) -> (bool, bool) {
        let nested = self.is_nested();
        let flag = if nested {
            &self.supervisor
        } else {
            &self.child
        };
        (flag.load(Ordering::Acquire), nested)
    }

    /// Gives the stability of this start to a nested supervisor (design section 6.2).
    pub(crate) fn set_nested(&self) {
        self.nested.store(true, Ordering::Release);
    }

    /// True if a nested supervisor gives the stability of this start.
    pub(crate) fn is_nested(&self) -> bool {
        self.nested.load(Ordering::Acquire)
    }
}

/// What a child gets at each start. Only a supervisor can make it.
///
/// Code outside this crate cannot make a context. The fields are private. The type of
/// `progress` is private too, so this test also fails if only the fields become public.
///
/// Only a nightly rustdoc checks the error code of a `compile_fail` test. The test was
/// checked by hand: it fails with E0451.
///
/// ```compile_fail,E0451
/// let ctx = ductkit_supervisor::ChildContext {
///     cancel: todo!(),
///     path: todo!(),
///     attempt: 0,
///     tracker: todo!(),
///     progress: todo!(),
/// };
/// ```
#[derive(Debug)]
pub struct ChildContext {
    pub(crate) cancel: CancellationToken,
    pub(crate) path: ChildPath,
    pub(crate) attempt: u32,
    pub(crate) tracker: TaskTracker,
    pub(crate) progress: Arc<Progress>,
}

impl ChildContext {
    /// Completes when the parent cancels this child.
    pub fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.cancel.cancelled()
    }

    /// A child token of the cancel of this child. A child gives it to a function, or to a
    /// nested supervisor. If the child cancels it, only the holders of this token see it.
    pub fn token(&self) -> CancellationToken {
        self.cancel.child_token()
    }

    /// The path of this child, for example `engine/accounts/acct_123`.
    pub fn path(&self) -> &ChildPath {
        &self.path
    }

    /// 0 for the first start, 1 for the first restart, and so on.
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Reports progress that lasts: the saved cursor of the child moved past the point where
    /// this start began, or a request from the saved cursor gave no data after it.
    ///
    /// Call it only after all the work for that request is done, including each write of its
    /// results. Do not call it for a part of the work that each start does again: then a
    /// failure that stays never escalates. A child with no cursor can call it after a round
    /// that each start does in full, if a failure that stays fails the first round.
    ///
    /// The first call makes the current start stable, with each `Stability`. Later calls cost
    /// little and have no effect.
    ///
    /// If this context was given to `Supervisor::nested` or `DynamicSupervisor::nested`, and
    /// the nested supervisor runs, the nested supervisor gives the stability of this start.
    /// Then this call has no effect, also a call before the run.
    pub fn progress(&self) {
        if !self.progress.is_nested() {
            self.progress.report_child();
        }
    }
}
