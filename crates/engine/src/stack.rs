//! The child `stack` of the root (`docs/2026-12-14-supervisor-design.md`, sections 7 and 8.1).

use std::sync::Arc;
use std::time::Duration;

use ductkit_observer::Emitter;
use ductkit_relay_pool::{PoolConfig, Relay, RelayExt, RelayPool};
use ductkit_stripe_client::{ConfigError, StripeApi, StripeClient};
use ductkit_supervisor::{
    ChildContext, ChildSpec, Classify, Escalation, Lifetime, Severity, ShutdownOrder, Supervisor,
    SupervisorConfig,
};
use tokio::sync::watch;

use crate::{Config, Event};

/// The time that `stack` gets to stop after its cancel. `work` stops its children by stages
/// (`ShutdownOrder::Stages`), with 10 seconds for each child. So 30 seconds cover two stages,
/// plus the close of the pool and the client. Change it when `work` gets more stages.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// The resources of one start of `stack`.
#[derive(Clone)]
pub(crate) struct Resources {
    pub(crate) pool: RelayPool,
    pub(crate) client: StripeClient,
}

/// Makes the work children of `stack` from the resources of one start.
pub(crate) type WorkFn = Arc<dyn Fn(&Resources) -> Vec<ChildSpec> + Send + Sync>;

/// What `stack` needs at each start.
pub(crate) struct Deps {
    pub(crate) relay: Arc<dyn Relay>,
    pub(crate) stripe: Arc<dyn StripeApi>,
    pub(crate) config: watch::Receiver<Config>,
    pub(crate) events: Emitter<Event>,
    pub(crate) work: WorkFn,
}

/// The child that owns the relay pool and the Stripe client.
///
/// At each start, it makes a new pool and a new client from the `Config` channel, and runs
/// the nested supervisor `work` with the children of `deps.work`. When `work` returns, after
/// a cancel, an escalation or a failure of the client, it closes the pool and the client at
/// the same time, and waits until each of their tasks has stopped. So a restart of `stack`
/// gives new resources.
///
/// A Stripe configuration that is not valid fails `stack` with `StackError::Config`: at
/// the start, or when the client fails because a change is not valid. Then `stack` stops the
/// work and closes the resources first. The error is recoverable, so the root restarts
/// `stack` with the current configuration. If the configuration stays not valid, the
/// restart limit of the root stops the engine.
pub(crate) fn stack(deps: Deps) -> ChildSpec {
    let deps = Arc::new(deps);
    ChildSpec::new("stack", Lifetime::UntilCancelled, move |ctx| {
        let deps = deps.clone();
        async move { run(ctx, &deps).await }
    })
    .shutdown_timeout(SHUTDOWN_TIMEOUT)
}

async fn run(ctx: ChildContext, deps: &Deps) -> Result<(), StackError> {
    // New resources at each start.
    let pool = deps.relay.clone().make_pool(PoolConfig::follow(
        deps.config.clone(),
        |config: &Config| &config.postgres,
        deps.events.map(Event::Relay),
    ));
    let client = match StripeClient::follow(
        deps.stripe.clone(),
        deps.config.clone(),
        |config: &Config| config.stripe.clone(),
        deps.events.map(Event::StripeClient),
    ) {
        Ok(client) => client,
        Err(error) => {
            pool.close_and_wait().await;
            return Err(StackError::Config(error));
        }
    };
    let resources = Resources { pool, client };

    let config = SupervisorConfig {
        shutdown_order: Some(ShutdownOrder::Stages),
        ..SupervisorConfig::default()
    };
    let work = (deps.work)(&resources).into_iter().fold(
        Supervisor::nested(&ctx, config, deps.events.map(Event::Supervisor)),
        Supervisor::child,
    );
    // 1. The work stops. 2. Then the resources close. The order is the same for a cancel,
    // for an escalation and for a failure of the client.
    let stop = ctx.token().child_token();
    let run = work.run(stop.clone());
    tokio::pin!(run);
    let (result, invalid) = tokio::select! {
        biased;
        error = resources.client.failed() => {
            stop.cancel();
            ((&mut run).await, Some(error))
        }
        result = &mut run => {
            // On a multi-thread runtime, a work child that escalates the failure of the
            // client can end `work` between the two checks of this select. The client fails
            // before its requests do, so this check finds the failure, and the error of the
            // configuration is the cause.
            let failed = tokio::select! {
                biased;
                error = resources.client.failed() => Some(error),
                () = std::future::ready(()) => None,
            };
            (result, failed)
        }
    };
    tokio::join!(
        resources.pool.close_and_wait(),
        resources.client.close_and_wait()
    );
    // During a shutdown, the cancel is the cause: the failure of the client changes nothing.
    match invalid.filter(|_| !ctx.token().is_cancelled()) {
        Some(error) => Err(StackError::Config(error)),
        None => result.map_err(StackError::Work),
    }
}

/// The error of `stack`.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StackError {
    /// The Stripe configuration is not valid: at the start, or after a change (the client
    /// failed).
    #[error("the Stripe configuration is not valid: {0}")]
    Config(ConfigError),
    /// The supervisor `work` escalated. Not `transparent`: the supervisor finds the
    /// `Escalation` in the source chain, and uses its text in the events (design section 5.7).
    #[error("the work escalated")]
    Work(#[source] Escalation),
}

impl Classify for StackError {
    fn severity(&self) -> Severity {
        match self {
            // The host can correct the configuration before the restart. The restart limit of
            // the root stops the engine if the configuration stays not valid.
            StackError::Config(_) => Severity::Recoverable,
            // The table of design section 6.3.
            StackError::Work(escalation) => escalation.severity(),
        }
    }
}

#[cfg(test)]
#[path = "stack_tests.rs"]
mod tests;
