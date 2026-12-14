//! Sends one prepared attempt over HTTP, with no lock held. The only real-time parts of a
//! delivery live here: the request itself, `response_timeout`, and the signature's `t`.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::SimTime;
use reqwest::header::{CONTENT_TYPE, USER_AGENT};

use crate::delivery::log::AttemptOutcome;
use crate::delivery::queue::JobKey;
use crate::delivery::signing::{sign, sign_wrongly};
use crate::faults::delivery::SignatureFault;

/// F.10: snapshot deliveries come from `Stripe/1.0`, thin ones from `Stripe/2.0`.
const USER_AGENT_SNAPSHOT: &str = "Stripe/1.0 (+https://stripe.com/docs/webhooks)";
const USER_AGENT_THIN: &str = "Stripe/2.0 (+https://stripe.com/docs/webhooks)";

/// One attempt, prepared under the world lock and sent without it. Its `Debug` output hides
/// the secrets.
#[derive(Clone)]
pub(crate) struct Attempt {
    pub(crate) key: JobKey,
    pub(crate) destination: String,
    pub(crate) event_id: String,
    /// From 1.
    pub(crate) attempt: u32,
    pub(crate) due: SimTime,
    pub(crate) sent_at: SimTime,
    pub(crate) url: String,
    /// Rendered at the first attempt sent; every retry, and a duplicate, sends the same
    /// bytes. Empty for an attempt failed by an outage, which sends nothing.
    pub(crate) body: Arc<Vec<u8>>,
    /// Whether `body` was rendered for this attempt: the one payload validation checks.
    pub(crate) fresh_body: bool,
    pub(crate) body_seq: u64,
    /// The secrets that sign at `sent_at`, the current one first.
    pub(crate) secrets: Vec<String>,
    /// The snapshot body's version; `None` for a thin notification.
    pub(crate) version: Option<ApiVersion>,
    pub(crate) timeout: Duration,
    /// What the signature faults make of this attempt's signature.
    pub(crate) signature: SignatureFault,
    /// Sent by `settle`'s final pass: a failure gives the delivery up rather than retry it.
    pub(crate) at_settle: bool,
}

impl std::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attempt")
            .field("key", &self.key)
            .field("destination", &self.destination)
            .field("event_id", &self.event_id)
            .field("attempt", &self.attempt)
            .field("due", &self.due)
            .field("sent_at", &self.sent_at)
            .field("url", &self.url)
            .field("body_seq", &self.body_seq)
            .field(
                "secrets",
                &format_args!("<{} redacted>", self.secrets.len()),
            )
            .field("version", &self.version)
            .field("timeout", &self.timeout)
            .field("signature", &self.signature)
            .field("at_settle", &self.at_settle)
            .finish_non_exhaustive()
    }
}

fn real_unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// POSTs the attempt, signed at the real time (less its skew, if one was drawn; with wrong
/// `v1` values, if that was drawn), and waits at most its timeout.
pub(crate) async fn send(client: &reqwest::Client, a: &Attempt) -> AttemptOutcome {
    let skew = a.signature.skew_secs.map_or(0, |s| s as i64);
    let t = real_unix_now() - skew;
    let signature = if a.signature.invalid {
        sign_wrongly(t, &a.body, &a.secrets)
    } else {
        sign(t, &a.body, &a.secrets)
    };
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
        // differ between runs. A connection not made within `connect_timeout` is a
        // connection failure, though reqwest also calls it a timeout.
        Err(e) if e.is_connect() => AttemptOutcome::Failed {
            status: None,
            reason: "connection failed".to_string(),
        },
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

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    #[test]
    fn debug_hides_the_secrets() {
        let a = Attempt {
            key: JobKey {
                ordinal: 1,
                rank: 0,
                copy: 0,
            },
            destination: "d".into(),
            event_id: "evt_1".into(),
            attempt: 1,
            due: SimTime(0),
            sent_at: SimTime(0),
            url: "http://127.0.0.1/".into(),
            body: Arc::new(b"{}".to_vec()),
            fresh_body: true,
            body_seq: 1,
            secrets: vec!["whsec_very_secret".into(), "whsec_old_secret".into()],
            version: None,
            timeout: Duration::from_secs(1),
            signature: SignatureFault::default(),
            at_settle: false,
        };
        let shown = format!("{a:?}");
        assert!(!shown.contains("whsec_"), "{shown}");
        assert!(shown.contains("<2 redacted>"), "{shown}");
    }
}
