//! Sends one prepared attempt over HTTP, with no lock held. The only real-time parts of a
//! delivery live here: the request itself, `response_timeout`, and the signature's `t`.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::SimTime;
use reqwest::header::{CONTENT_TYPE, USER_AGENT};

use crate::delivery::log::AttemptOutcome;
use crate::delivery::queue::JobKey;
use crate::delivery::signing::sign;

/// F.10: snapshot deliveries come from `Stripe/1.0`, thin ones from `Stripe/2.0`.
const USER_AGENT_SNAPSHOT: &str = "Stripe/1.0 (+https://stripe.com/docs/webhooks)";
const USER_AGENT_THIN: &str = "Stripe/2.0 (+https://stripe.com/docs/webhooks)";

/// One attempt, prepared under the world lock and sent without it.
#[derive(Clone, Debug)]
pub(crate) struct Attempt {
    pub(crate) key: JobKey,
    pub(crate) destination: String,
    pub(crate) event_id: String,
    /// From 1.
    pub(crate) attempt: u32,
    pub(crate) due: SimTime,
    pub(crate) sent_at: SimTime,
    pub(crate) url: String,
    /// Rendered at the first attempt; every retry sends the same bytes.
    pub(crate) body: Arc<Vec<u8>>,
    pub(crate) body_seq: u64,
    /// The secrets that sign at `sent_at`, the current one first.
    pub(crate) secrets: Vec<String>,
    /// The snapshot body's version; `None` for a thin notification.
    pub(crate) version: Option<ApiVersion>,
    pub(crate) timeout: Duration,
}

fn real_unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// POSTs the attempt, signed at the real time, and waits at most its timeout.
pub(crate) async fn send(client: &reqwest::Client, a: &Attempt) -> AttemptOutcome {
    let signature = sign(real_unix_now(), &a.body, &a.secrets);
    let agent = match a.version {
        Some(_) => USER_AGENT_SNAPSHOT,
        None => USER_AGENT_THIN,
    };
    let result = client
        .post(&a.url)
        .header(CONTENT_TYPE, "application/json")
        .header(USER_AGENT, agent)
        .header("Stripe-Signature", signature)
        .body(a.body.to_vec())
        .timeout(a.timeout)
        .send()
        .await;
    match result {
        Ok(r) if r.status().is_success() => AttemptOutcome::Delivered {
            status: r.status().as_u16(),
        },
        Ok(r) => AttemptOutcome::Failed {
            status: Some(r.status().as_u16()),
            reason: format!("status {}", r.status().as_u16()),
        },
        // Fixed reasons: an error's text names ports and timings, which would make the log
        // differ between runs.
        Err(e) if e.is_timeout() => AttemptOutcome::Failed {
            status: None,
            reason: "timeout".to_string(),
        },
        Err(_) => AttemptOutcome::Failed {
            status: None,
            reason: "connection failed".to_string(),
        },
    }
}
