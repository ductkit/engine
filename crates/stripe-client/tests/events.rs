//! The events of the client and the observer (observer design, section 6.2). The client sends
//! `Retry`, `GaveUp`, `Unauthorized` and `AccountInvalid` with `send_and_wait`, so it waits
//! for the observer. These tests use the scripted adapter and the paused Tokio time.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use common::*;
use ductkit_observer::testing::Recorder;
use ductkit_observer::{Emitter, Observer};
use ductkit_stripe_client::ratelimit::LimiterEvent;
use ductkit_stripe_client::{
    Account, AccountId, ClientError, ClientEvent, Fetched, Resource, Scope, StripeClient, Work,
    async_trait,
};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

fn fetch() -> Scope {
    Scope::new(Work::EntityFetch)
}

/// An observer that records each event. On the first event that matches its predicate, it
/// signals `seen` and waits for `release` before it returns.
struct Gate {
    matches: fn(&ClientEvent) -> bool,
    recorder: Recorder<ClientEvent>,
    seen: Notify,
    release: Notify,
    /// True after the gate has held its event.
    held: AtomicBool,
}

#[async_trait]
impl Observer<ClientEvent> for Gate {
    async fn observe(&self, event: ClientEvent) {
        let hold = (self.matches)(&event) && !self.held.swap(true, Ordering::SeqCst);
        self.recorder.observe(event).await;
        if hold {
            self.seen.notify_one();
            self.release.notified().await;
        }
    }
}

/// Starts one retrieve of a customer in `scope`, with a gate on the events that match
/// `matches`. Each request gets the reply of `reply`.
fn start(
    scope: Scope,
    matches: fn(&ClientEvent) -> bool,
    reply: impl Fn() -> Reply + Send + Sync + 'static,
) -> (
    JoinHandle<Result<Fetched, ClientError>>,
    Arc<Scripted>,
    Arc<Gate>,
) {
    let api = Scripted::new(move |_| reply());
    let gate = Arc::new(Gate {
        matches,
        recorder: Recorder::new(),
        seen: Notify::new(),
        release: Notify::new(),
        held: AtomicBool::new(false),
    });
    let (events, _drain) = Emitter::new(gate.clone());
    let client = StripeClient::new(api.clone(), config(), events).unwrap();
    let request = tokio::spawn(async move {
        client
            .scope(scope)
            .retrieve(Resource::Customer, "cus_1")
            .await
    });
    (request, api, gate)
}

/// Waits until the gate holds its event, then for much longer than each retry delay.
async fn hold(gate: &Gate) {
    gate.seen.notified().await;
    tokio::time::sleep(Duration::from_secs(10)).await;
}

#[tokio::test(start_paused = true)]
async fn the_retry_waits_until_the_observer_has_the_retry_event() {
    let n = Arc::new(AtomicUsize::new(0));
    let (request, api, gate) = start(
        fetch(),
        |e| matches!(e, ClientEvent::Retry { .. }),
        move || {
            if n.fetch_add(1, Ordering::SeqCst) == 0 {
                error(500, None, None)
            } else {
                ok(obj("customer", "cus_1"))
            }
        },
    );
    hold(&gate).await;
    assert_eq!(
        api.sent().len(),
        1,
        "the retry went before the observer returned"
    );
    gate.release.notify_one();
    let r = request.await.unwrap();
    assert!(matches!(r, Ok(Fetched::Found(_))), "{r:?}");
    assert_eq!(api.sent().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn the_error_after_gave_up_waits_until_the_observer_has_the_event() {
    let (request, api, gate) = start(
        fetch(),
        |e| matches!(e, ClientEvent::GaveUp { .. }),
        || error(500, None, None),
    );
    hold(&gate).await;
    assert!(
        !request.is_finished(),
        "the request returned before the observer"
    );
    gate.release.notify_one();
    let r = request.await.unwrap();
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 3, .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn the_error_after_unauthorized_waits_until_the_observer_has_the_event() {
    let (request, _, gate) = start(
        fetch(),
        |e| matches!(e, ClientEvent::Unauthorized { .. }),
        || error(401, None, None),
    );
    hold(&gate).await;
    assert!(
        !request.is_finished(),
        "the request returned before the observer"
    );
    gate.release.notify_one();
    let r = request.await.unwrap();
    assert!(matches!(r, Err(ClientError::Unauthorized(_))), "{r:?}");
    assert!(
        gate.recorder
            .events()
            .contains(&ClientEvent::Unauthorized { scope: fetch() })
    );
}

#[tokio::test(start_paused = true)]
async fn the_error_after_account_invalid_waits_until_the_observer_has_the_event() {
    let account = AccountId::new("acct_9").unwrap();
    let scope = fetch().on(Account::Connected(account.clone()));
    let (request, _, gate) = start(
        scope,
        |e| matches!(e, ClientEvent::AccountInvalid { .. }),
        || error(401, Some("account_invalid"), None),
    );
    hold(&gate).await;
    assert!(
        !request.is_finished(),
        "the request returned before the observer"
    );
    gate.release.notify_one();
    let r = request.await.unwrap();
    assert!(
        matches!(r, Err(ClientError::AccountInvalid { .. })),
        "{r:?}"
    );
    assert!(
        gate.recorder
            .events()
            .contains(&ClientEvent::AccountInvalid { account })
    );
}

#[tokio::test(start_paused = true)]
async fn a_limiter_event_gets_to_the_observer_in_order_with_the_events_of_the_client() {
    // Five faults open the breaker of the platform (min_failures 5). The fifth attempt is the
    // last one, so the request gives up after the breaker opens.
    let mut c = config();
    c.retry.entity_fetch.max_attempts = 5;
    let api = Scripted::new(|_| error(500, None, None));
    let events = Events::default();
    let client = StripeClient::new(api.clone(), c, events.emitter()).unwrap();
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 5, .. })),
        "{r:?}"
    );
    // The events of the client and of the limiter, in the order of the calls that made them.
    let kinds: Vec<String> = events
        .all()
        .await
        .iter()
        .map(|e| match e {
            ClientEvent::Retry { attempt, .. } => format!("Retry {attempt}"),
            ClientEvent::GaveUp { attempts, .. } => format!("GaveUp {attempts}"),
            ClientEvent::Limiter(LimiterEvent::BreakerOpened { node, .. }) => {
                format!("Limiter BreakerOpened {}", node.as_str())
            }
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "Retry 1",
            "Retry 2",
            "Retry 3",
            "Retry 4",
            "Limiter BreakerOpened platform",
            "GaveUp 5",
        ]
    );
}
