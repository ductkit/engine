//! Helpers shared by the tests of the client: a scripted `StripeApi` that stands for Stripe,
//! an HTTP adapter for the Stripe mock, configurations and an event recorder.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use ductkit_observer::Emitter;
use ductkit_observer::testing::Recorder;
use ductkit_stripe_client::http::{HeaderMap, HeaderValue, StatusCode};
use ductkit_stripe_client::{
    ApiVersion, Bytes, ClientConfig, ClientEvent, StripeApi, StripeClient, StripeRequest,
    StripeResponse, StripeTransportError, async_trait,
};
use serde_json::{Value, json};
use tokio::time::Instant;

/// The example configuration of the crate.
pub const EXAMPLE: &str = include_str!("../../config.example.toml");

/// The example configuration, with fast retries and rates that do not slow a test.
pub fn config() -> ClientConfig {
    let mut c: ClientConfig = toml::from_str(EXAMPLE).unwrap();
    c.seed = Some(42);
    c.limiter.seed = Some(42);
    for r in [
        &mut c.retry.event_poll,
        &mut c.retry.entity_fetch,
        &mut c.retry.backfill,
        &mut c.retry.sweep,
    ] {
        r.max_attempts = 3;
        r.base_ms = 100;
        r.cap_ms = 1000;
        r.lock_base_ms = 10;
        r.attempt_timeout_ms = 5000;
    }
    for t in c.limiter.limit_templates.values_mut() {
        if let Some(rate) = &mut t.rate {
            rate.rate = 10_000.0;
            rate.burst = 10_000.0;
            if let Some(a) = &mut rate.adapt {
                a.min = 1.0;
            }
        }
        if let Some(conc) = &mut t.concurrency {
            conc.max = 1000;
        }
    }
    c.limiter.root.retry_budget.as_mut().unwrap().max = 1000.0;
    c
}

/// Records each event: an emitter whose observer is a recorder. Make it inside a Tokio
/// runtime.
#[derive(Clone)]
pub struct Events {
    recorder: Recorder<ClientEvent>,
    emitter: Emitter<ClientEvent>,
}

impl Default for Events {
    fn default() -> Self {
        let recorder = Recorder::new();
        let (emitter, _drain) = Emitter::new(Arc::new(recorder.clone()));
        Events { recorder, emitter }
    }
}

impl Events {
    /// The emitter for a client.
    pub fn emitter(&self) -> Emitter<ClientEvent> {
        self.emitter.clone()
    }

    /// The recorder. It does not flush.
    pub fn recorder(&self) -> &Recorder<ClientEvent> {
        &self.recorder
    }

    /// Flushes the queue, then returns each event.
    pub async fn all(&self) -> Vec<ClientEvent> {
        self.emitter.flush().await;
        self.recorder.events()
    }

    /// Flushes the queue, then returns the events that are not events of the limiter.
    pub async fn own(&self) -> Vec<ClientEvent> {
        self.all()
            .await
            .into_iter()
            .filter(|e| !matches!(e, ClientEvent::Limiter(_)))
            .collect()
    }
}

/// What the scripted adapter answers.
pub enum Reply {
    Response(StripeResponse),
    Transport(StripeTransportError),
    /// The reply after a time.
    After(Duration, Box<Reply>),
    /// No reply.
    Hang,
}

/// A request that the scripted adapter got, and when.
#[derive(Debug, Clone)]
pub struct Sent {
    pub request: StripeRequest,
    pub at: Instant,
}

type Handler = Box<dyn Fn(&StripeRequest) -> Reply + Send + Sync>;

/// A `StripeApi` that stands for Stripe. A handler or a queue gives each reply. It records
/// each request.
pub struct Scripted {
    handler: Handler,
    sent: Mutex<Vec<Sent>>,
}

impl Scripted {
    /// Each request gets the reply of `handler`.
    pub fn new(handler: impl Fn(&StripeRequest) -> Reply + Send + Sync + 'static) -> Arc<Scripted> {
        Arc::new(Scripted {
            handler: Box::new(handler),
            sent: Mutex::new(Vec::new()),
        })
    }

    /// The requests get the replies in order. A request after the last reply panics.
    pub fn queue(replies: Vec<Reply>) -> Arc<Scripted> {
        let q = Mutex::new(VecDeque::from(replies));
        Scripted::new(move |r| {
            q.lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| panic!("no reply left for {}", r.path))
        })
    }

    pub fn sent(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }

    pub fn paths(&self) -> Vec<String> {
        self.sent().into_iter().map(|s| s.request.path).collect()
    }
}

#[async_trait]
impl StripeApi for Scripted {
    async fn send(&self, request: StripeRequest) -> Result<StripeResponse, StripeTransportError> {
        self.sent.lock().unwrap().push(Sent {
            request: request.clone(),
            at: Instant::now(),
        });
        let mut reply = (self.handler)(&request);
        loop {
            match reply {
                Reply::Response(r) => return Ok(r),
                Reply::Transport(e) => return Err(e),
                Reply::After(d, next) => {
                    tokio::time::sleep(d).await;
                    reply = *next;
                }
                Reply::Hang => std::future::pending::<()>().await,
            }
        }
    }
}

/// A response with a status, headers and a JSON body.
pub fn response(
    status: u16,
    headers: &[(&'static str, &'static str)],
    body: &Value,
) -> StripeResponse {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        map.insert(*k, HeaderValue::from_static(v));
    }
    StripeResponse {
        status: StatusCode::from_u16(status).unwrap(),
        headers: map,
        body: Bytes::from(serde_json::to_vec(body).unwrap()),
    }
}

/// A 200 with a JSON body.
pub fn ok(body: Value) -> Reply {
    Reply::Response(response(200, &[], &body))
}

/// A Stripe error.
pub fn error(status: u16, code: Option<&str>, param: Option<&str>) -> Reply {
    error_with(status, code, param, &[])
}

/// A Stripe error with headers.
pub fn error_with(
    status: u16,
    code: Option<&str>,
    param: Option<&str>,
    headers: &[(&'static str, &'static str)],
) -> Reply {
    let mut e = json!({ "type": "invalid_request_error", "message": "scripted" });
    if let Some(c) = code {
        e["code"] = json!(c);
    }
    if let Some(p) = param {
        e["param"] = json!(p);
    }
    Reply::Response(response(status, headers, &json!({ "error": e })))
}

/// A list object.
pub fn list(url: &str, data: Vec<Value>, has_more: bool) -> Value {
    json!({ "object": "list", "url": url, "has_more": has_more, "data": data })
}

/// A simple object.
pub fn obj(object: &str, id: &str) -> Value {
    json!({ "id": id, "object": object })
}

/// The query of a path, as pairs, with no decoding.
pub fn query(path: &str) -> Vec<(String, String)> {
    path.split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (k.to_owned(), v.to_owned())
        })
        .collect()
}

/// The value of a query key of a path.
pub fn query_value(path: &str, key: &str) -> Option<String> {
    query(path)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

/// A client with the test config.
pub fn client(api: Arc<dyn StripeApi>, events: &Events) -> StripeClient {
    StripeClient::new(api, config(), events.emitter()).unwrap()
}

/// A client with the test config at a version.
pub fn client_at(api: Arc<dyn StripeApi>, events: &Events, v: ApiVersion) -> StripeClient {
    let mut c = config();
    c.api_version = v;
    StripeClient::new(api, c, events.emitter()).unwrap()
}

/// The `StripeApi` adapter for the mock: it sends each request over HTTP, with the test key,
/// the version header and the account header.
pub struct Http {
    base: String,
}

pub const KEY: &str = "sk_test_mock";

/// One client for every test: a client per request exhausts local ports on Windows.
fn reqwest_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new)
}

impl Http {
    pub fn new(base: String) -> Arc<Http> {
        Arc::new(Http { base })
    }
}

#[async_trait]
impl StripeApi for Http {
    async fn send(&self, request: StripeRequest) -> Result<StripeResponse, StripeTransportError> {
        let method = reqwest::Method::from_bytes(request.method.as_str().as_bytes()).unwrap();
        let mut req = reqwest_client()
            .request(method, format!("{}{}", self.base, request.path))
            .bearer_auth(KEY)
            .header("Stripe-Version", request.version.as_str());
        if let Some(a) = &request.account {
            req = req.header("Stripe-Account", a.as_str());
        }
        for (k, v) in &request.headers {
            req = req.header(k.as_str(), v.as_bytes());
        }
        let resp = req.send().await.map_err(StripeTransportError::new)?;
        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
        let mut headers = HeaderMap::new();
        for (k, v) in resp.headers() {
            if let (Ok(name), Ok(value)) = (
                ductkit_stripe_client::http::HeaderName::from_bytes(k.as_str().as_bytes()),
                HeaderValue::from_bytes(v.as_bytes()),
            ) {
                headers.append(name, value);
            }
        }
        let body = resp.bytes().await.map_err(StripeTransportError::new)?;
        Ok(StripeResponse {
            status,
            headers,
            body: Bytes::from(body.to_vec()),
        })
    }
}
