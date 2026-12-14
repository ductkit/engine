//! The health child of the relay (`docs/2026-12-14-supervisor-design.md`, section 7.1).

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use ductkit_observer::Emitter;
use ductkit_relay_pool::RelayEvent;
use ductkit_relay_proto::{AgentId, Relay};
use ductkit_supervisor::{ChildContext, ChildSpec, Lifetime};
use tokio::sync::watch;

/// The time that the child waits before it asks the relay again for the list of the agents,
/// after the sender of the list is dropped.
const RESUBSCRIBE_DELAY: Duration = Duration::from_secs(1);

/// The health child of the relay. It sends `AgentsLost` when the list of the agents becomes
/// empty, or is empty at the start. It sends `AgentsBack` when an agent comes back. It
/// sends with `send`, and it never fails.
///
/// When the sender of the list is dropped, for example when the host changes its relay, the
/// child asks the relay for the list again after 1 second. Each wait is in a `select!` with
/// the cancel, so a slow relay does not delay the shutdown.
pub(crate) fn relay_health(relay: Arc<dyn Relay>, events: Emitter<RelayEvent>) -> ChildSpec {
    ChildSpec::new("relay-health", Lifetime::UntilCancelled, move |ctx| {
        let (relay, events) = (relay.clone(), events.clone());
        async move {
            watch_agents(&ctx, relay.as_ref(), &events).await;
            Ok::<(), Infallible>(())
        }
    })
}

/// Watches the list of the agents until the cancel.
async fn watch_agents(ctx: &ChildContext, relay: &dyn Relay, events: &Emitter<RelayEvent>) {
    let Some(mut agents) = subscribe(ctx, relay).await else {
        return;
    };
    let mut lost = false;
    loop {
        let count = agents.borrow_and_update().len();
        if count == 0 && !lost {
            events.send(RelayEvent::AgentsLost);
            lost = true;
        } else if count > 0 && lost {
            events.send(RelayEvent::AgentsBack { agents: count });
            lost = false;
        }
        tokio::select! {
            biased;
            _ = ctx.cancelled() => return,
            changed = agents.changed() => {
                if changed.is_err() {
                    tokio::select! {
                        biased;
                        _ = ctx.cancelled() => return,
                        _ = tokio::time::sleep(RESUBSCRIBE_DELAY) => {}
                    }
                    match subscribe(ctx, relay).await {
                        Some(next) => agents = next,
                        None => return,
                    }
                }
            }
        }
    }
}

/// Asks the relay for the list of the agents. Returns `None` at the cancel.
async fn subscribe(ctx: &ChildContext, relay: &dyn Relay) -> Option<watch::Receiver<Vec<AgentId>>> {
    tokio::select! {
        biased;
        _ = ctx.cancelled() => None,
        agents = relay.agents() => Some(agents),
    }
}
