//! Helpers shared by the mock's HTTP tests.

#![allow(dead_code)]

use std::sync::OnceLock;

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
