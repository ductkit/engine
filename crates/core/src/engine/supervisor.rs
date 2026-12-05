//! The supervisor (design 9.1 and 9.5): the `Engine` runs the lease keeper always and,
//! while this instance may write under the lease, a session of loops: one per event
//! poller, one for the notification worker and one for the backfiller. It restarts a
//! failed step with backoff, and halts a type or the whole pipeline through persisted
//! error records.
//!
//! One coordinator owns the `PipelineState` and decides what runs. The keeper and the
//! loops are spawned tasks. A loop asks the coordinator to raise an error by sending it
//! a `Message` and waiting for the answer; it reports a `Fenced` step by ending, and a
//! panic ends its task, which the coordinator sees when it joins it. Control commands
//! reach the coordinator as `Message`s too, from the control loop; on standby the
//! coordinator refuses them. `Live` holds what it and its loops know for the status
//! snapshot.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio::sync::{mpsc, oneshot, watch};

use super::control::control_loop;
use super::health::{Health, TaskName};
use super::lease_keeper::{LeaseKeeper, LeaseStatus, Permit};
use super::observers::Observers;
use super::settings_gate::SettingsGate;
use super::status::{Live, StatusHandle, StatusParts, refresh_notifications};
use super::throttle::{Lane, Throttle};
use super::{CALL_TIMEOUT, bounded_stripe};
use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityType, FencingToken, Generation, PipelineId};
use crate::ports::config::ConfigProvider;
use crate::ports::control::{Command, ControlRequest, ControlSource};
use crate::ports::datastore::Datastore;
use crate::ports::lock::Lock;
use crate::ports::notify::{NotificationSink, NotificationSource};
use crate::ports::observer::{Delivery, EventKind, Observer};
use crate::ports::stripe::StripeApi;
use crate::ports::target::Target;
use crate::settings::{Limits, SettingsVersion};
use crate::state::pipeline::ErrorScope;
use crate::time::{Clock, Timestamp};

mod loops;
mod session;
#[cfg(test)]
mod tests;

use session::{Coordinator, End};

pub struct EngineDeps {
    pub lock: Arc<dyn Lock>,
    pub clock: Arc<dyn Clock>,
    /// Unthrottled and unbounded; the engine wraps it.
    pub stripe: Arc<dyn StripeApi>,
    pub sink: Arc<dyn NotificationSink>,
    pub source: Arc<dyn NotificationSource>,
    pub store: Arc<dyn Datastore>,
    pub target: Arc<dyn Target>,
    pub config: Arc<dyn ConfigProvider>,
    pub control: Option<Arc<dyn ControlSource>>,
    pub observers: Vec<(Delivery, Arc<dyn Observer>)>,
}

pub struct EngineOptions {
    pub pipeline: PipelineId,
    pub holder: String,
    /// The worker's long-poll wait; zero under a virtual clock.
    pub long_poll: Duration,
}

/// The wait after a step's first failure; it doubles with each further one.
pub const TASK_BACKOFF_BASE: Duration = Duration::from_secs(1);
pub const TASK_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// The longest the worker sleeps after a unit that read nothing. A loop without a
/// permit also looks again after this long.
pub const WORKER_IDLE: Duration = Duration::from_secs(1);
/// How long a unit under way may take to finish when its loop is stopped.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// The wait after a rate limit that gave no `Retry-After` (D8).
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(1);

/// The sync engine for one pipeline.
pub struct Engine {
    ctx: Arc<Context>,
    keeper: LeaseKeeper,
    control: Option<Arc<dyn ControlSource>>,
    status: StatusHandle,
    messages: mpsc::UnboundedReceiver<Message>,
}

impl Engine {
    /// Must be called inside a tokio runtime: each best-effort observer gets a
    /// forwarding task.
    pub fn new(deps: EngineDeps, options: EngineOptions) -> Self {
        let clock = deps.clock;
        let health = Health::default();
        let observers = Observers::new(options.pipeline.clone(), clock.clone(), deps.observers);
        // The gate sets the configured limits when it applies the first version.
        let throttle = Throttle::new(clock.clone(), &Limits::default());
        // The Stripe client is bounded once and put under the throttle twice, on the
        // Live lane and on the Background lane: bounded under the throttle, so time
        // spent waiting for a token does not count against the bound. Events and
        // account reads draw from the events bucket whatever the lane.
        let bounded = bounded_stripe(deps.stripe, clock.clone(), CALL_TIMEOUT);
        let stripe = throttle.stripe(bounded.clone(), Lane::Live);
        let stripe_background = throttle.stripe(bounded, Lane::Background);
        let gate = Arc::new(SettingsGate::new(
            deps.config,
            clock.clone(),
            throttle.clone(),
            observers.clone(),
            health.clone(),
        ));
        let keeper = LeaseKeeper::new(
            deps.lock,
            clock.clone(),
            options.pipeline.clone(),
            options.holder.clone(),
        )
        .with_health(health.clone());
        let live = Arc::new(Mutex::new(Live::default()));
        let status = StatusHandle::new(StatusParts {
            clock: clock.clone(),
            pipeline: options.pipeline,
            holder: options.holder,
            health: health.clone(),
            gate: gate.clone(),
            throttle,
            observers: observers.clone(),
            lease: keeper.status(),
            live: live.clone(),
        });
        let (messages_tx, messages) = mpsc::unbounded_channel();
        Self {
            ctx: Arc::new(Context {
                clock,
                stripe,
                stripe_background,
                gate,
                health,
                observers,
                sink: deps.sink,
                source: deps.source,
                store: deps.store,
                target: deps.target,
                long_poll: options.long_poll,
                live,
                messages: messages_tx,
                units: Arc::new(tokio::sync::Mutex::new(())),
            }),
            keeper,
            control: deps.control,
            status,
            messages,
        }
    }

    /// The status snapshot's source. Works before `run`, on standby and after.
    pub fn status(&self) -> StatusHandle {
        self.status.clone()
    }

    /// Runs until `shutdown` resolves or a `Shutdown` command arrives. On shutdown the
    /// session's loops stop first, each letting a unit under way finish for up to
    /// `SHUTDOWN_GRACE`; only then is the lease released. A unit aborted when the grace
    /// ran out keeps the lease from a clean release: it is left to expire instead.
    /// Returns after the release.
    pub async fn run(self, shutdown: impl Future<Output = ()> + Send) {
        let Engine {
            ctx,
            keeper,
            control,
            status,
            messages,
        } = self;
        let mut lease = keeper.status();
        let give_up = keeper.give_up_handle();
        let (release, released) = oneshot::channel::<()>();
        let settings: Arc<dyn ConfigProvider> = ctx.gate.clone();
        ctx.health.set_running(TaskName::LeaseKeeper, true);
        let keeper = tokio::spawn(keeper.run(settings, async move {
            let _ = released.await;
        }));

        // The status task and the control loop run whether or not this instance holds
        // the lease. A `Shutdown` command ends `run` like `shutdown` does.
        ctx.health.set_running(TaskName::Status, true);
        let status_task = tokio::spawn(refresh_notifications(
            status,
            ctx.source.clone(),
            ctx.health.clone(),
        ));
        let (command_shutdown, shutdown_commanded) = oneshot::channel::<()>();
        let control_task = control.map(|control| {
            ctx.health.set_running(TaskName::Control, true);
            let messages = ctx.messages.clone();
            let forward = move |request: ControlRequest| {
                // Dropped with its reply if the coordinator is gone: the sender is told.
                let _ = messages.send(Message::Control(request));
            };
            tokio::spawn(control_loop(
                control,
                ctx.clock.clone(),
                ctx.health.clone(),
                forward,
                command_shutdown,
            ))
        });
        let shutdown = async move {
            tokio::select! {
                _ = shutdown => {}
                // Not when the sender is dropped without a command (no control).
                Ok(()) = shutdown_commanded => {}
            }
        };

        let mut coordinator = Coordinator::new(ctx.clone(), messages, lease.clone());
        tokio::pin!(shutdown);
        // A token whose session ended `Fenced`: not used again, even if still held. The
        // keeper is told to give it up, so it takes a new token once the lease expires,
        // or stays on standby if another holder has it.
        let mut fenced = None;
        loop {
            let permit = tokio::select! {
                biased;
                _ = &mut shutdown => break,
                permit = next_permit(&mut lease, &*ctx.clock, fenced) => permit,
                // Never resolves: answers commands while there is no session.
                () = coordinator.standby() => continue,
            };
            let end = coordinator
                .session(permit, &mut lease, shutdown.as_mut())
                .await;
            if coordinator.aborted() {
                // A unit was cut off and its target write may still land before its
                // deadline: the lease must not be released cleanly (rule 8), so the
                // next holder waits one margin. The keeper lets it expire.
                give_up.token(permit.token);
            }
            match end {
                End::Shutdown => break,
                End::Lost => fenced = None,
                End::Fenced => {
                    fenced = Some(permit.token);
                    give_up.token(permit.token);
                    let reason = PortError::new(
                        PortErrorKind::Fenced,
                        format!(
                            "token {} was fenced; the lease is given up and taken again \
                             once it expires",
                            permit.token.0
                        ),
                    );
                    // Shown in status; not a failure streak, which would span the
                    // standby that follows.
                    ctx.health
                        .noted(TaskName::Session, ctx.clock.now(), &reason);
                }
            }
        }
        // Commands that arrive from now on are dropped; their senders are told so.
        if let Some(task) = control_task {
            task.abort();
            let _ = task.await;
            ctx.health.set_running(TaskName::Control, false);
        }
        status_task.abort();
        let _ = status_task.await;
        ctx.health.set_running(TaskName::Status, false);
        // The session's loops have stopped: only now may the lease go.
        let _ = release.send(());
        let _ = keeper.await;
        ctx.health.set_running(TaskName::LeaseKeeper, false);
    }
}

/// What the coordinator and its loops share.
struct Context {
    clock: Arc<dyn Clock>,
    /// Bounded and throttled on the Live lane.
    stripe: Arc<dyn StripeApi>,
    /// The same client, bounded and throttled on the Background lane: the backfiller's.
    stripe_background: Arc<dyn StripeApi>,
    gate: Arc<SettingsGate>,
    health: Health,
    observers: Observers,
    sink: Arc<dyn NotificationSink>,
    source: Arc<dyn NotificationSource>,
    store: Arc<dyn Datastore>,
    target: Arc<dyn Target>,
    long_poll: Duration,
    live: Arc<Mutex<Live>>,
    messages: mpsc::UnboundedSender<Message>,
    /// The unit gate (rule 9): held by a worker or backfill unit while it runs, so the
    /// two never write at the same time.
    units: Arc<tokio::sync::Mutex<()>>,
}

impl Context {
    fn live(&self, f: impl FnOnce(&mut Live)) {
        f(&mut self.live.lock().unwrap_or_else(|p| p.into_inner()));
    }
}

/// What the coordinator hands the loops: the generation of each type the applied
/// mappings hold (and do not mark removed), for one settings version.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Generations {
    pub(crate) version: SettingsVersion,
    pub(crate) by_type: BTreeMap<EntityType, Generation>,
}

/// What the coordinator is told.
enum Message {
    /// Raise `raise`. `done` is answered once the change is applied and saved, or its
    /// save has failed.
    Raise {
        raise: Raise,
        done: oneshot::Sender<()>,
    },
    /// Clear every `Notice` record whose ID starts with one of `prefixes`, except those
    /// whose ID is in `keep`. `done` is answered as for `Raise`.
    ClearNotices {
        prefixes: Vec<String>,
        keep: Vec<String>,
        done: oneshot::Sender<()>,
    },
    /// A control command other than `Shutdown`, which the control loop answers itself.
    Control(ControlRequest),
}

impl Message {
    /// A `Resume` or `ClearError`: an operator asks for work to go on.
    fn wakes(&self) -> bool {
        matches!(
            self,
            Message::Control(ControlRequest {
                command: Command::Resume | Command::ClearError { .. },
                ..
            })
        )
    }
}

/// `min(TASK_BACKOFF_BASE × 2^(failures − 1), TASK_BACKOFF_MAX)`.
pub(crate) fn backoff(failures: u32) -> Duration {
    let factor = 1u32
        .checked_shl(failures.saturating_sub(1))
        .unwrap_or(u32::MAX);
    TASK_BACKOFF_BASE
        .saturating_mul(factor)
        .min(TASK_BACKOFF_MAX)
}

/// An error record to raise. The record's component is the ID's part before the first
/// `/`.
#[derive(Debug, Clone)]
struct Raise {
    id: String,
    scope: ErrorScope,
    kind: String,
    /// Identifiers, types and counts only.
    message: String,
}

impl Raise {
    fn component(&self) -> &str {
        self.id.split('/').next().unwrap_or(&self.id)
    }
}

/// The snake_case name of an error kind, without its fields.
fn kind_name(kind: PortErrorKind) -> &'static str {
    match kind {
        PortErrorKind::Unavailable => "unavailable",
        PortErrorKind::Timeout => "timeout",
        PortErrorKind::RateLimited { .. } => "rate_limited",
        PortErrorKind::Unauthorized => "unauthorized",
        PortErrorKind::NotPermitted => "not_permitted",
        PortErrorKind::Fenced => "fenced",
        PortErrorKind::Invalid => "invalid",
        PortErrorKind::AccountDisconnected => "account_disconnected",
        PortErrorKind::Other => "other",
    }
}

/// What a failed step leads to.
enum Failed {
    Retry(Duration),
    Halt(Raise),
}

/// The policy for a failed step of `task` (never `Fenced`, which ends the session).
/// A rate limit is recorded without counting and waited out (D8): it neither starts
/// nor ends a failure streak. Any other error is counted; it halts the pipeline with
/// `{task}/{kind}` when `permanent`, or when the task has been failing for at least
/// `halt_after` (since the first failure of its streak), and is otherwise retried with
/// backoff after a `TaskRestarted`.
async fn step_failed(
    ctx: &Context,
    task: TaskName,
    error: &PortError,
    kind: &str,
    permanent: bool,
    halt_after: Duration,
) -> Failed {
    let now = ctx.clock.now();
    if let PortErrorKind::RateLimited { retry_after } = error.kind {
        ctx.health.noted(task, now, error);
        let retry_after_ms = retry_after.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        ctx.observers
            .notice(EventKind::RateLimited { retry_after_ms })
            .await;
        return Failed::Retry(retry_after.unwrap_or(RATE_LIMIT_WAIT));
    }
    let failures = ctx.health.failed(task, now, error);
    let since = ctx.health.failing_since(task).unwrap_or(now);
    let failing_for = (now - since).to_std().unwrap_or_default();
    if permanent || failing_for >= halt_after {
        return Failed::Halt(Raise {
            id: format!("{}/{kind}", task.as_str()),
            scope: ErrorScope::Pipeline,
            kind: kind.to_owned(),
            message: error.to_string(),
        });
    }
    ctx.observers
        .notice(EventKind::TaskRestarted {
            task: task.as_str().to_owned(),
            restarts: failures,
        })
        .await;
    Failed::Retry(backoff(failures))
}

/// `at + d`, saturating at the end of time.
fn add(at: Timestamp, d: Duration) -> Timestamp {
    TimeDelta::from_std(d)
        .ok()
        .and_then(|d| at.checked_add_signed(d))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

async fn sleep_until(clock: &dyn Clock, at: Timestamp) {
    let left = (at - clock.now()).to_std().unwrap_or_default();
    clock.sleep(left).await;
}

/// Waits for a permit whose token is not `skip`. While the lease is held but not yet
/// writable, sleeps on the clock until it is.
async fn next_permit(
    lease: &mut watch::Receiver<LeaseStatus>,
    clock: &dyn Clock,
    skip: Option<FencingToken>,
) -> Permit {
    loop {
        let status = lease.borrow_and_update().clone();
        let now = clock.now();
        if let Some(permit) = status.permit_at(now)
            && Some(permit.token) != skip
        {
            return permit;
        }
        let writable_from = match &status {
            LeaseStatus::Held {
                lease,
                writable_from,
                ..
            } if *writable_from > now && Some(lease.token) != skip => Some(*writable_from),
            _ => None,
        };
        let changed = async {
            if lease.changed().await.is_err() {
                // The keeper has ended: no permit will come.
                std::future::pending::<()>().await;
            }
        };
        match writable_from {
            Some(at) => tokio::select! {
                _ = changed => {}
                _ = sleep_until(clock, at) => {}
            },
            None => changed.await,
        }
    }
}

/// Resolves once the lease no longer gives `token` a permit.
async fn lease_gone(
    lease: &mut watch::Receiver<LeaseStatus>,
    clock: &dyn Clock,
    token: FencingToken,
) {
    loop {
        let status = lease.borrow_and_update().clone();
        let Some(permit) = status
            .permit_at(clock.now())
            .filter(|permit| permit.token == token)
        else {
            return;
        };
        tokio::select! {
            changed = lease.changed() => if changed.is_err() { return },
            _ = sleep_until(clock, permit.deadline) => {}
        }
    }
}
