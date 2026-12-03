//! Maps Stripe HTTP responses and transport failures to `PortError`.

use std::time::Duration;

use ductkit_core::{PortError, PortErrorKind};
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde_json::Value;

/// The error for a response that is not a success. Never panics, whatever the
/// status, headers or body.
pub fn from_response(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> PortError {
    let detail = ErrorDetail::parse(body);
    let should_retry = header(headers, "stripe-should-retry")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    let kind = match status.as_u16() {
        401 => PortErrorKind::Unauthorized,
        403 if detail.code.as_deref() == Some("account_invalid") => {
            PortErrorKind::AccountDisconnected
        }
        403 => PortErrorKind::NotPermitted,
        // Stripe's own lock contention, not a rate limit: retry, but do not block the lanes.
        429 if detail.code.as_deref() == Some("lock_timeout") => PortErrorKind::Unavailable,
        429 => PortErrorKind::RateLimited {
            retry_after: retry_after(headers),
        },
        500..=599 => PortErrorKind::Unavailable,
        _ if should_retry => PortErrorKind::Unavailable,
        400..=499 => PortErrorKind::Invalid,
        _ => PortErrorKind::Other,
    };
    PortError::new(kind, message(status, headers, &detail.describe()))
}

/// The error for a request that got no complete response.
pub fn from_transport(e: &reqwest::Error) -> PortError {
    let kind = if e.is_timeout() {
        PortErrorKind::Timeout
    } else if e.is_builder() {
        PortErrorKind::Invalid
    } else {
        // Connect failures, resets and bodies cut short.
        PortErrorKind::Unavailable
    };
    PortError::new(kind, format!("stripe request failed: {e}"))
}

/// Parses a success body as JSON; `Other` when it is not.
pub fn parse_json(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Value, PortError> {
    serde_json::from_slice(body)
        .map_err(|e| malformed(status, headers, &format!("body is not JSON: {e}")))
}

/// `Other`, for a success response that does not have the expected shape.
pub fn malformed(status: StatusCode, headers: &HeaderMap, what: &str) -> PortError {
    PortError::new(
        PortErrorKind::Other,
        message(status, headers, &format!("unexpected response: {what}")),
    )
}

/// The `error.code` of a Stripe error envelope, if the body is one.
pub fn error_code(body: &[u8]) -> Option<String> {
    ErrorDetail::parse(body).code
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// `Retry-After` as seconds. A date or anything unparseable is `None`.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let v = header(headers, "retry-after")?.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    v.parse::<f64>()
        .ok()
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
}

fn message(status: StatusCode, headers: &HeaderMap, detail: &str) -> String {
    let mut m = format!("stripe answered {}", status.as_u16());
    if !detail.is_empty() {
        m.push_str(": ");
        m.push_str(detail);
    }
    if let Some(id) = header(headers, "request-id").filter(|id| !id.is_empty()) {
        m.push_str(" (Request-Id ");
        m.push_str(id);
        m.push(')');
    }
    m
}

#[derive(Default)]
struct ErrorDetail {
    kind: Option<String>,
    code: Option<String>,
    message: Option<String>,
}

impl ErrorDetail {
    fn parse(body: &[u8]) -> Self {
        let Ok(v) = serde_json::from_slice::<Value>(body) else {
            return Self::default();
        };
        let e = &v["error"];
        let field = |k: &str| e[k].as_str().filter(|s| !s.is_empty()).map(String::from);
        Self {
            kind: field("type"),
            code: field("code"),
            message: field("message"),
        }
    }

    fn describe(&self) -> String {
        let label: Vec<&str> = [&self.kind, &self.code]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        match (label.is_empty(), &self.message) {
            (true, None) => String::new(),
            (true, Some(m)) => m.clone(),
            (false, None) => label.join("/"),
            (false, Some(m)) => format!("{} {m}", label.join("/")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::header::{HeaderName, HeaderValue};

    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn envelope(kind: &str, code: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "error": {"type": kind, "code": code, "message": "boom"}
        }))
        .unwrap()
    }

    fn kind(status: u16, h: &HeaderMap, body: &[u8]) -> PortErrorKind {
        from_response(StatusCode::from_u16(status).unwrap(), h, body).kind
    }

    #[test]
    fn a_401_is_unauthorized() {
        let body = envelope("invalid_request_error", "api_key_invalid");
        assert_eq!(
            kind(401, &HeaderMap::new(), &body),
            PortErrorKind::Unauthorized
        );
        assert_eq!(
            kind(401, &HeaderMap::new(), b""),
            PortErrorKind::Unauthorized
        );
    }

    #[test]
    fn a_403_account_invalid_is_account_disconnected() {
        let body = envelope("invalid_request_error", "account_invalid");
        assert_eq!(
            kind(403, &HeaderMap::new(), &body),
            PortErrorKind::AccountDisconnected
        );
    }

    #[test]
    fn another_403_is_not_permitted() {
        let body = envelope("invalid_request_error", "secret_key_required");
        assert_eq!(
            kind(403, &HeaderMap::new(), &body),
            PortErrorKind::NotPermitted
        );
        assert_eq!(
            kind(403, &HeaderMap::new(), b"<html>"),
            PortErrorKind::NotPermitted
        );
    }

    #[test]
    fn a_429_is_rate_limited_with_retry_after() {
        let body = envelope("invalid_request_error", "rate_limit");
        let h = headers(&[("retry-after", "7"), ("stripe-should-retry", "true")]);
        assert_eq!(
            kind(429, &h, &body),
            PortErrorKind::RateLimited {
                retry_after: Some(Duration::from_secs(7))
            }
        );
        assert_eq!(
            kind(429, &HeaderMap::new(), &body),
            PortErrorKind::RateLimited { retry_after: None }
        );
        // Unparseable: none. Huge: returned as is (the throttle caps it).
        let h = headers(&[("retry-after", "soon")]);
        assert_eq!(
            kind(429, &h, b""),
            PortErrorKind::RateLimited { retry_after: None }
        );
        let h = headers(&[("retry-after", "18446744073709551615")]);
        assert_eq!(
            kind(429, &h, b""),
            PortErrorKind::RateLimited {
                retry_after: Some(Duration::from_secs(u64::MAX))
            }
        );
        let h = headers(&[("retry-after", "1e400")]);
        assert_eq!(
            kind(429, &h, b""),
            PortErrorKind::RateLimited { retry_after: None }
        );
    }

    #[test]
    fn a_429_lock_timeout_is_unavailable() {
        let body = envelope("invalid_request_error", "lock_timeout");
        let h = headers(&[("retry-after", "7"), ("stripe-should-retry", "true")]);
        assert_eq!(kind(429, &h, &body), PortErrorKind::Unavailable);
    }

    #[test]
    fn a_5xx_or_should_retry_is_unavailable() {
        let body = envelope("api_error", "");
        for s in [500, 502, 503, 504] {
            assert_eq!(
                kind(s, &HeaderMap::new(), &body),
                PortErrorKind::Unavailable
            );
        }
        let h = headers(&[("stripe-should-retry", "true")]);
        let body = envelope("invalid_request_error", "lock_timeout");
        assert_eq!(kind(409, &h, &body), PortErrorKind::Unavailable);
    }

    #[test]
    fn another_4xx_is_invalid() {
        let body = envelope("invalid_request_error", "parameter_unknown");
        assert_eq!(kind(400, &HeaderMap::new(), &body), PortErrorKind::Invalid);
        let h = headers(&[("stripe-should-retry", "false")]);
        assert_eq!(kind(404, &h, &body), PortErrorKind::Invalid);
    }

    #[test]
    fn the_message_names_the_request_id() {
        let h = headers(&[("request-id", "req_abc123")]);
        let e = from_response(
            StatusCode::BAD_REQUEST,
            &h,
            &envelope("invalid_request_error", "x"),
        );
        assert!(e.message.contains("req_abc123"), "{}", e.message);
        assert!(e.message.contains("boom"), "{}", e.message);
    }

    #[test]
    fn a_body_that_is_not_the_expected_json_is_other() {
        let h = headers(&[("request-id", "req_x")]);
        for body in [&b"not json"[..], &[0xff, 0xfe, 0x00][..], b""] {
            let e = parse_json(StatusCode::OK, &h, body).unwrap_err();
            assert_eq!(e.kind, PortErrorKind::Other);
            assert!(e.message.contains("req_x"), "{}", e.message);
        }
        assert_eq!(
            parse_json(StatusCode::OK, &h, br#"{"id":"x"}"#).unwrap()["id"],
            "x"
        );
        // Odd responses never panic.
        let h = headers(&[("retry-after", "-3"), ("request-id", "")]);
        for s in [100, 204, 302, 418, 451, 599] {
            let _ = kind(s, &h, &[0xc3, 0x28]);
        }
    }

    fn client(timeout: Duration) -> reqwest::Client {
        reqwest::Client::builder().timeout(timeout).build().unwrap()
    }

    #[tokio::test]
    async fn a_reqwest_timeout_is_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let e = client(Duration::from_millis(200))
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(from_transport(&e).kind, PortErrorKind::Timeout);
        hold.abort();
    }

    #[tokio::test]
    async fn a_connect_error_is_unavailable() {
        let addr = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let e = client(Duration::from_secs(5))
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(from_transport(&e).kind, PortErrorKind::Unavailable);
    }

    #[tokio::test]
    async fn a_reset_is_unavailable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (sock, _) = listener.accept().await.unwrap();
                drop(sock);
            }
        });
        let e = client(Duration::from_secs(5))
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(from_transport(&e).kind, PortErrorKind::Unavailable);
    }
}
