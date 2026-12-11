//! A Stripe API client that survives the mock's transport faults, and the backfill both
//! consumers start with.
//!
//! Retries, as Stripe recommends: a 429 after an exponential backoff (Stripe sends no time to
//! wait), a 500 or 503 that carries `Stripe-Should-Retry: true`, and a dropped connection (a reset, or a timeout,
//! which the suite keeps off). Requests go one at a time, so the mock's per-scope request
//! ordinals, and with them every drawn fault, are the same in every run.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use ductkit_stripe_mock::{AccountId, MockStripe, ObjectKey};
use serde_json::Value;

use crate::compare::COMPARED;

/// The key every request authenticates with (the mock's default).
const KEY: &str = "sk_test_mock";
/// The page size of every list: small enough that most lists take several pages, so a
/// backfill meets pagination writes.
const PAGE: usize = 20;
/// Gives up on a request after this many tries: a fault never fires this often in a row.
const TRIES: usize = 20;
/// The first wait after a 429. Each next 429 of the same request doubles it.
const BACKOFF_START: Duration = Duration::from_millis(500);
/// The longest wait after a 429.
const BACKOFF_MAX: Duration = Duration::from_secs(4);

/// One answer the client did not retry: a 2xx or a 404 (anything else panics).
pub struct Reply {
    pub status: u16,
    pub body: Value,
    /// The `Request-Id`, which names the request in the mock's fault log.
    pub request_id: String,
}

impl Reply {
    /// Whether the object the request asked for is gone: a 404, or a `deleted: true` stub.
    pub fn gone(&self) -> bool {
        self.status == 404 || self.body["deleted"] == true
    }
}

/// One answer, as sent.
pub struct Raw {
    pub status: u16,
    pub body: Value,
    pub should_retry: bool,
}

pub struct Client {
    http: reqwest::Client,
    base: String,
    /// How often each retry path was taken, for the run's summary.
    retries: Mutex<BTreeMap<&'static str, u64>>,
}

impl Client {
    pub fn new(m: &MockStripe) -> Client {
        Client {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .expect("an HTTP client builds"),
            base: m.api_url(),
            retries: Mutex::new(BTreeMap::new()),
        }
    }

    fn retried(&self, why: &'static str) {
        *self.retries.lock().unwrap().entry(why).or_default() += 1;
    }

    /// The retries taken so far, by reason.
    pub fn retries(&self) -> BTreeMap<&'static str, u64> {
        self.retries.lock().unwrap().clone()
    }

    /// `GET path` with `Stripe-Context: context` (none for the platform), retried past the
    /// transport faults. Panics on an answer other than 2xx or 404.
    pub async fn get(&self, path: &str, context: Option<&str>) -> Reply {
        let mut backoff = BACKOFF_START;
        for _ in 0..TRIES {
            let mut req = self
                .http
                .get(format!("{}{path}", self.base))
                .bearer_auth(KEY);
            if let Some(c) = context {
                req = req.header("Stripe-Context", c);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(_) => {
                    self.retried("connection");
                    continue;
                }
            };
            let status = resp.status().as_u16();
            let header = |name: &str| {
                resp.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            };
            let request_id = header("request-id").unwrap_or_default();
            if status == 429 {
                self.retried("429");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(BACKOFF_MAX);
                continue;
            }
            if header("stripe-should-retry").as_deref() == Some("true") {
                self.retried(if status == 503 { "503" } else { "500" });
                continue;
            }
            let Ok(body) = resp.json::<Value>().await else {
                self.retried("body");
                continue;
            };
            assert!(
                (200..300).contains(&status) || status == 404,
                "GET {path} (context {context:?}): {status} {body}"
            );
            return Reply {
                status,
                body,
                request_id,
            };
        }
        panic!("GET {path} (context {context:?}) kept failing");
    }

    /// `GET path` once, with no retry: what the mock answered.
    pub async fn get_once(&self, path: &str, context: Option<&str>) -> Raw {
        let mut req = self
            .http
            .get(format!("{}{path}", self.base))
            .bearer_auth(KEY);
        if let Some(c) = context {
            req = req.header("Stripe-Context", c);
        }
        let resp = req.send().await.expect("a response");
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let status = resp.status().as_u16();
        let should_retry = header("stripe-should-retry").as_deref() == Some("true");
        let body = resp.json().await.expect("a JSON body");
        Raw {
            status,
            body,
            should_retry,
        }
    }

    /// Every item of the list at `path` (which may carry its own query), following
    /// `starting_after` while `has_more`; each item with the `Request-Id` of its page.
    pub async fn list_all(&self, path: &str, context: Option<&str>) -> Vec<(Value, String)> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let mut all = Vec::new();
        let mut url = format!("{path}{sep}limit={PAGE}");
        loop {
            let page = self.get(&url, context).await;
            assert_eq!(page.status, 200, "GET {url}: {}", page.body);
            let data = page.body["data"].as_array().expect("a list").clone();
            let last = data.last().map(|o| o["id"].as_str().unwrap().to_string());
            all.extend(data.into_iter().map(|o| (o, page.request_id.clone())));
            match (page.body["has_more"] == true, last) {
                (true, Some(last)) => {
                    url = format!("{path}{sep}limit={PAGE}&starting_after={last}")
                }
                _ => return all,
            }
        }
    }

    /// Every compared object of every scope, each list walked with `starting_after`, with
    /// the `Request-Id` of the page that served it. Subscriptions are listed with
    /// `status=all`: the default list hides canceled ones.
    ///
    /// A cursor is a position, so a page can repeat an object an earlier page served, and
    /// objects can be created or changed while the pass runs (pagination writes): a later
    /// page's copy wins, and an object created behind the cursor is missed here and learnt
    /// from its event.
    pub async fn backfill(&self, scopes: &[Scope]) -> BTreeMap<ObjectKey, (Value, String)> {
        let mut out = BTreeMap::new();
        for scope in scopes {
            for c in COMPARED {
                for (obj, request_id) in self.list_all(c.list, scope.context()).await {
                    let key = ObjectKey {
                        scope: scope.id.clone(),
                        ty: c.ty,
                        id: obj["id"].as_str().expect("an id").to_string(),
                    };
                    out.insert(key, (obj, request_id));
                }
            }
        }
        out
    }
}

/// A scope a consumer syncs: the platform or a connected account.
#[derive(Clone, Debug)]
pub struct Scope {
    pub id: AccountId,
    pub platform: bool,
}

impl Scope {
    /// The connected scopes of `m`: the platform first.
    pub fn all(m: &MockStripe) -> Vec<Scope> {
        m.accounts()
            .into_iter()
            .filter(|a| a.connected)
            .map(|a| Scope {
                id: a.id,
                platform: a.is_platform,
            })
            .collect()
    }

    /// The `Stripe-Context` header that selects it; none for the platform.
    pub fn context(&self) -> Option<&str> {
        (!self.platform).then(|| self.id.as_str())
    }
}
