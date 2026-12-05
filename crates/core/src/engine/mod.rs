//! The engine's long-running tasks (design section 9.1).

use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;

use crate::error::{PortError, PortErrorKind};
use crate::ids::AccountId;
use crate::ports::stripe::{
    EventPage, EventsRequest, ListRequest, Page, RetrieveRequest, Retrieved, StripeApi,
};
use crate::time::Clock;

pub mod account;
pub mod apply;
pub mod backfill;
pub mod control;
pub mod health;
pub mod lease_keeper;
pub mod observers;
pub mod poller;
pub mod settings_gate;
pub mod status;
pub mod supervisor;
pub mod throttle;
pub mod worker;

pub use crate::state::pipeline::{
    ErrorRecord, ErrorScope, Paused, PipelineState, PipelineStore, RunState,
};
pub use account::{AccountError, resolve_platform_account};
pub use apply::{APPLY_BATCH, Applied, SKEW_CHECK_EVERY, Writer};
pub use backfill::{
    BackfillDeps, Backfiller, Did, LEFTOVER_PAGE, LIST_PAGE_LIMIT, PASS_IDLE, PassContext,
    PassReport, REMOVE_DELETED_EVERY, REMOVE_DELETED_LIMIT,
};
pub use health::{Health, TaskHealth, TaskName};
pub use lease_keeper::{LeaseKeeper, LeaseStatus, Permit};
pub use observers::Observers;
pub use poller::{CursorRecord, EventPoller, GapReport, PollReport};
pub use settings_gate::{AppliedSettings, SettingsGate};
pub use status::{
    ConfigStatus, LeaseInfo, PassStatus, PollStatus, PollingStatus, STATUS_REFRESH, StatusHandle,
    StatusSnapshot, TargetStatus, TypeStatus,
};
pub use supervisor::{
    Engine, EngineDeps, EngineOptions, SHUTDOWN_GRACE, TASK_BACKOFF_BASE, TASK_BACKOFF_MAX,
    WORKER_IDLE,
};
pub use throttle::{Lane, Throttle, ThrottleStats};
pub use worker::{FIRST_GENERATION, Fetch, FetchedRow, Step, fetch_entity, plan, plan_sighting};

/// The bound the engine puts on each Stripe, datastore and notification call (design 7).
/// It is above the HTTP Stripe client's default request timeout (30 s), so the
/// client's own error, which says more, comes first.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// `call`, or a `Timeout` error once `bound` has passed on the engine clock (design 7:
/// the engine puts a timeout on every call). `what` names the call in the error. The
/// call is dropped on a timeout; it may still have taken effect on the other side.
pub(crate) async fn bounded<T>(
    clock: &dyn Clock,
    bound: Duration,
    what: &str,
    call: impl Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    tokio::select! {
        biased;
        result = call => result,
        _ = clock.sleep(bound) => Err(PortError::new(
            PortErrorKind::Timeout,
            format!("{what} took longer than {bound:?}"),
        )),
    }
}

/// A `StripeApi` whose every call is bounded by `bound` on `clock`. Put it under the
/// throttle (`throttle.stripe(bounded_stripe(..), lane)`), so time spent waiting for a
/// token does not count against the bound.
pub fn bounded_stripe(
    inner: Arc<dyn StripeApi>,
    clock: Arc<dyn Clock>,
    bound: Duration,
) -> Arc<dyn StripeApi> {
    Arc::new(BoundedStripe {
        inner,
        clock,
        bound,
    })
}

struct BoundedStripe {
    inner: Arc<dyn StripeApi>,
    clock: Arc<dyn Clock>,
    bound: Duration,
}

#[async_trait]
impl StripeApi for BoundedStripe {
    async fn account(&self) -> Result<AccountId, PortError> {
        bounded(
            &*self.clock,
            self.bound,
            "account read",
            self.inner.account(),
        )
        .await
    }

    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError> {
        bounded(
            &*self.clock,
            self.bound,
            "retrieve",
            self.inner.retrieve(req),
        )
        .await
    }

    async fn list(&self, req: &ListRequest) -> Result<Page, PortError> {
        bounded(&*self.clock, self.bound, "list", self.inner.list(req)).await
    }

    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        bounded(
            &*self.clock,
            self.bound,
            "events list",
            self.inner.events(req),
        )
        .await
    }
}

/// Runs the futures concurrently in this task and returns their outputs in order.
pub(crate) async fn join_all<'a, T>(
    futures: Vec<Pin<Box<dyn Future<Output = T> + Send + 'a>>>,
) -> Vec<T> {
    let mut futures: Vec<_> = futures.into_iter().map(Some).collect();
    let mut outputs: Vec<Option<T>> = futures.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (slot, output) in futures.iter_mut().zip(outputs.iter_mut()) {
            if let Some(future) = slot {
                match future.as_mut().poll(cx) {
                    Poll::Ready(value) => {
                        *output = Some(value);
                        *slot = None;
                    }
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    outputs
        .into_iter()
        .map(|o| o.expect("every future finished"))
        .collect()
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::time::Duration;

    use crate::fakes::FakeClock;
    use crate::time::Clock;

    /// Advances the clock a second at a time until `task` finishes; panics if it takes
    /// more than `within`.
    pub(crate) async fn finish<T>(
        clock: &FakeClock,
        task: tokio::task::JoinHandle<T>,
        within: Duration,
    ) -> T {
        let start = clock.now();
        loop {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            if task.is_finished() {
                return task.await.unwrap();
            }
            let spent = (clock.now() - start).to_std().unwrap();
            assert!(spent < within, "still running after {spent:?}");
            clock.advance(Duration::from_secs(1));
        }
    }
}
