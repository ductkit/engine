//! A webhook endpoint as a consumer runs one: it verifies the signature, queues each event
//! it accepts, and answers at once. It fails the first attempt of about a third of events,
//! chosen by a hash of the event ID, so their retries arrive late with outdated bodies.
//!
//! The mock sends attempts one at a time and waits for each answer, so the queue's order is
//! the mock's send order; the consumer drains it when the test says, never in the
//! background.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use ductkit_stripe_mock::verify_signature;
use serde_json::Value;

/// The signing secret of every destination the suite configures.
pub const SECRET: &str = "whsec_acceptance";
/// The age of a signature's `t` the endpoint accepts, Stripe's libraries' default.
const TOLERANCE: Duration = Duration::from_secs(300);

/// Whether the endpoint answers the first attempt of `event_id` with a 500: FNV-1a 64 of
/// the ID, divisible by 3.
pub fn fails_first(event_id: &str) -> bool {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in event_id.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h.is_multiple_of(3)
}

#[derive(Default)]
struct Inner {
    /// Accepted events not yet taken, in arrival order.
    queue: Vec<Value>,
    /// Event IDs whose first attempt was failed already.
    failed_once: BTreeSet<String>,
    /// Requests refused for a bad signature.
    refused: u64,
}

#[derive(Clone)]
struct HookState {
    inner: Arc<Mutex<Inner>>,
    fail_first: bool,
}

async fn receive(State(s): State<HookState>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let sig = headers
        .get("stripe-signature")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let mut inner = s.inner.lock().unwrap();
    if !verify_signature(SECRET, sig, &body, TOLERANCE, real_now()) {
        inner.refused += 1;
        return StatusCode::BAD_REQUEST;
    }
    let Ok(event) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    let id = event["id"].as_str().unwrap_or_default().to_string();
    if s.fail_first && fails_first(&id) && inner.failed_once.insert(id) {
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    inner.queue.push(event);
    StatusCode::OK
}

/// A running endpoint on `127.0.0.1`.
pub struct Hooks {
    addr: std::net::SocketAddr,
    inner: Arc<Mutex<Inner>>,
}

impl Hooks {
    /// Starts an endpoint; with `fail_first`, it fails the first attempt of the events
    /// `fails_first` picks. Must be called inside a tokio runtime.
    pub async fn start(fail_first: bool) -> Hooks {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let inner = Arc::new(Mutex::new(Inner::default()));
        let state = HookState {
            inner: inner.clone(),
            fail_first,
        };
        let app = Router::new().fallback(receive).with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Hooks { addr, inner }
    }

    pub fn url(&self) -> String {
        format!("http://{}/hooks", self.addr)
    }

    /// The events accepted since the last call, in arrival order.
    pub fn take(&self) -> Vec<Value> {
        std::mem::take(&mut self.inner.lock().unwrap().queue)
    }

    /// How many requests failed signature verification.
    pub fn refused(&self) -> u64 {
        self.inner.lock().unwrap().refused
    }
}

/// Real Unix seconds now: a signature's `t` is real time.
fn real_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
