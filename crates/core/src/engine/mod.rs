//! The engine's long-running tasks (design section 9.1).

use std::time::Duration;

use crate::error::{PortError, PortErrorKind};
use crate::time::Clock;

pub mod account;
pub mod lease_keeper;
pub mod poller;
pub mod throttle;

pub use account::{AccountError, resolve_platform_account};
pub use lease_keeper::{LeaseKeeper, LeaseStatus};
pub use poller::{CursorRecord, EventPoller, GapReport, PollReport};
pub use throttle::{Lane, Throttle};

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
