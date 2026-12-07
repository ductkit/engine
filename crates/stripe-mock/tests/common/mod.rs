//! Helpers shared by the mock's HTTP tests.

#![allow(dead_code)]

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use ductkit_stripe_mock::{Config, MockStripe};
use serde_json::Value;

/// The default test key.
pub const KEY: &str = "sk_test_mock";

/// One client for every test: a client per request exhausts local ports on Windows.
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new)
}

/// Starts a mock, panicking on error.
pub async fn mock(config: Config) -> MockStripe {
    MockStripe::start(config).await.expect("mock starts")
}

/// `GET path` with the default test key.
pub async fn get(m: &MockStripe, path: &str) -> reqwest::Response {
    get_with(m, path, &[]).await
}

/// `GET path` with the default test key and extra request headers. An `Authorization`
/// header among them replaces the default one.
pub async fn get_with(m: &MockStripe, path: &str, headers: &[(&str, &str)]) -> reqwest::Response {
    send(m, reqwest::Method::GET, path, headers).await
}

/// `method path` with the default test key and extra request headers.
pub async fn send(
    m: &MockStripe,
    method: reqwest::Method,
    path: &str,
    headers: &[(&str, &str)],
) -> reqwest::Response {
    let mut req = client().request(method, format!("{}{path}", m.api_url()));
    if !headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
    {
        req = req.bearer_auth(KEY);
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    req.send().await.expect("request sent")
}

/// The JSON body.
pub async fn json(resp: reqwest::Response) -> Value {
    resp.json().await.expect("JSON body")
}

/// Every item of the list at `path` (which carries its own query, if any), following
/// `starting_after` while `has_more`.
pub async fn page_all(m: &MockStripe, path: &str) -> Vec<Value> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let mut all: Vec<Value> = Vec::new();
    let mut url = path.to_string();
    loop {
        let resp = get(m, &url).await;
        assert_eq!(resp.status(), 200, "GET {url}");
        let page = json(resp).await;
        let data = page["data"].as_array().expect("data").clone();
        let more = page["has_more"] == true;
        all.extend(data);
        if !more {
            return all;
        }
        let last = all.last().expect("has_more with an empty page")["id"]
            .as_str()
            .unwrap()
            .to_string();
        url = format!("{path}{sep}starting_after={last}");
    }
}

/// One request a [`Receiver`] got.
#[derive(Debug, Clone)]
pub struct Received {
    pub path: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Received {
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map(|v| v.to_str().expect("an ASCII header"))
            .unwrap_or_else(|| panic!("no {name} header"))
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("a JSON body")
    }
}

/// What a receiver answers its `n`th request (from 0), given the request: a status, after a
/// real delay.
type Script = dyn Fn(usize, &Received) -> (u16, Duration) + Send + Sync;

#[derive(Clone)]
struct ReceiverState {
    got: Arc<Mutex<Vec<Received>>>,
    script: Arc<Script>,
    /// A `Location` header to answer with.
    location: Option<String>,
}

/// A local webhook receiver on `127.0.0.1`: it records every request (path, headers, body)
/// and answers as its script says.
pub struct Receiver {
    addr: std::net::SocketAddr,
    got: Arc<Mutex<Vec<Received>>>,
}

async fn receive(
    State(s): State<ReceiverState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let received = Received {
        path: uri.path().to_string(),
        headers,
        body: body.to_vec(),
    };
    let n = {
        let mut got = s.got.lock().unwrap();
        got.push(received.clone());
        got.len() - 1
    };
    let (status, delay) = (s.script)(n, &received);
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let status = StatusCode::from_u16(status).unwrap();
    match s.location {
        Some(to) => (status, [(axum::http::header::LOCATION, to)]).into_response(),
        None => status.into_response(),
    }
}

impl Receiver {
    /// Starts a receiver answering by `script`. Must be called inside a tokio runtime.
    pub async fn start(
        script: impl Fn(usize) -> (u16, Duration) + Send + Sync + 'static,
    ) -> Receiver {
        Receiver::serve(Arc::new(move |n, _: &Received| script(n)), None).await
    }

    /// A receiver answering each request at once with the status `judge` gives it: one that
    /// checks the signature, say.
    pub async fn judging(judge: impl Fn(&Received) -> u16 + Send + Sync + 'static) -> Receiver {
        Receiver::serve(
            Arc::new(move |_, r: &Received| (judge(r), Duration::ZERO)),
            None,
        )
        .await
    }

    /// A receiver answering every request `status` with `Location: to`.
    pub async fn redirecting(status: u16, to: String) -> Receiver {
        Receiver::serve(
            Arc::new(move |_, _: &Received| (status, Duration::ZERO)),
            Some(to),
        )
        .await
    }

    async fn serve(script: Arc<Script>, location: Option<String>) -> Receiver {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let got = Arc::new(Mutex::new(Vec::new()));
        let state = ReceiverState {
            got: got.clone(),
            script,
            location,
        };
        let app = Router::new().fallback(receive).with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Receiver { addr, got }
    }

    /// A receiver answering every request 200 at once.
    pub async fn ok() -> Receiver {
        Receiver::start(|_| (200, Duration::ZERO)).await
    }

    /// The URL of `path` on this receiver.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// Every request so far, in arrival order.
    pub fn requests(&self) -> Vec<Received> {
        self.got.lock().unwrap().clone()
    }
}

/// Polls `cond` every 10 ms until it holds or `deadline` of real time passes; whether it
/// held.
pub async fn eventually(deadline: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    loop {
        if cond() {
            return true;
        }
        if start.elapsed() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Real Unix seconds now.
pub fn real_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
