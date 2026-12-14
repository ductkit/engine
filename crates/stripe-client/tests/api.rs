//! The tests of `StripeApiExt::request`: how it turns a Stripe response into a result.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::sync::Mutex;

use ductkit_stripe_client::{
    ApiErrorKind, ApiVersion, Bytes, ErrorType, RateLimitReason, StripeApi, StripeApiExt,
    StripeError, StripeRequest, StripeResponse, StripeTransportError, async_trait, http,
};
use http::{HeaderMap, HeaderValue, Method, StatusCode};

/// A `StripeApi` that gives one result, then panics.
struct Once(Mutex<Option<Result<StripeResponse, StripeTransportError>>>);

#[async_trait]
impl StripeApi for Once {
    async fn send(&self, _request: StripeRequest) -> Result<StripeResponse, StripeTransportError> {
        self.0.lock().unwrap().take().expect("one request only")
    }
}

fn response(status: u16, headers: &[(&'static str, &'static str)], body: &str) -> StripeResponse {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(*name, HeaderValue::from_static(value));
    }
    StripeResponse {
        status: StatusCode::from_u16(status).unwrap(),
        headers: map,
        body: Bytes::from(body.to_owned()),
    }
}

async fn request(
    result: Result<StripeResponse, StripeTransportError>,
) -> Result<StripeResponse, StripeError> {
    let api = Once(Mutex::new(Some(result)));
    api.request(StripeRequest::new(
        Method::GET,
        "/v1/customers",
        ApiVersion::Endive,
    ))
    .await
}

/// Sends one request that gets `response`, and returns the API error.
async fn api_error(response: StripeResponse) -> ductkit_stripe_client::ApiError {
    match request(Ok(response)).await {
        Err(StripeError::Api(error)) => *error,
        other => panic!("expected an API error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_2xx_response_is_ok() {
    let ok = response(200, &[], r#"{"id":"cus_1"}"#);
    assert_eq!(request(Ok(ok.clone())).await.unwrap(), ok);
}

#[tokio::test]
async fn a_transport_error_is_a_transport_error() {
    let error = request(Err(StripeTransportError::new("connection reset")))
        .await
        .unwrap_err();
    assert!(matches!(error, StripeError::Transport(_)), "{error:?}");
    assert!(
        error.is_retryable(),
        "a request with no response can be sent again"
    );
}

#[tokio::test]
async fn a_rate_limit_has_its_reason_and_the_retry_headers() {
    let error = api_error(response(
        429,
        &[
            ("stripe-rate-limited-reason", "endpoint-concurrency"),
            ("stripe-should-retry", "true"),
            ("request-id", "req_abc"),
        ],
        r#"{"error":{"type":"invalid_request_error","code":"rate_limit","message":"Too many requests."}}"#,
    ))
    .await;
    assert_eq!(
        error.kind,
        ApiErrorKind::RateLimited(Some(RateLimitReason::EndpointConcurrency))
    );
    assert_eq!(error.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error.error_type, Some(ErrorType::InvalidRequest));
    assert_eq!(error.code.as_deref(), Some("rate_limit"));
    assert_eq!(error.message.as_deref(), Some("Too many requests."));
    assert_eq!(error.should_retry, Some(true));
    assert_eq!(error.request_id.as_deref(), Some("req_abc"));
    assert!(error.is_retryable());
}

#[tokio::test]
async fn each_rate_limit_reason_is_parsed() {
    let cases = [
        ("global-rate", RateLimitReason::GlobalRate),
        ("endpoint-rate", RateLimitReason::EndpointRate),
        ("global-concurrency", RateLimitReason::GlobalConcurrency),
        ("endpoint-concurrency", RateLimitReason::EndpointConcurrency),
        ("resource-specific", RateLimitReason::ResourceSpecific),
        (
            "something-new",
            RateLimitReason::Other("something-new".to_owned()),
        ),
    ];
    for (header, reason) in cases {
        let mut r = response(429, &[], "{}");
        r.headers.insert(
            "stripe-rate-limited-reason",
            HeaderValue::from_static(header),
        );
        assert_eq!(
            api_error(r).await.kind,
            ApiErrorKind::RateLimited(Some(reason))
        );
    }
}

#[tokio::test]
async fn a_429_with_no_reason_header_is_a_rate_limit_with_no_reason() {
    let error = api_error(response(
        429,
        &[],
        r#"{"error":{"type":"invalid_request_error","code":"rate_limit","message":"x"}}"#,
    ))
    .await;
    assert_eq!(error.kind, ApiErrorKind::RateLimited(None));
    assert!(error.is_retryable());
}

#[tokio::test]
async fn a_429_with_an_empty_reason_header_is_a_rate_limit_with_no_reason() {
    for value in ["", "  "] {
        let mut r = response(429, &[], "{}");
        r.headers.insert(
            "stripe-rate-limited-reason",
            HeaderValue::from_static(value),
        );
        assert_eq!(
            api_error(r).await.kind,
            ApiErrorKind::RateLimited(None),
            "{value:?}"
        );
    }
}

#[tokio::test]
async fn a_lock_timeout_is_not_a_rate_limit() {
    let error = api_error(response(
        429,
        &[],
        r#"{"error":{"type":"invalid_request_error","code":"lock_timeout","message":"x"}}"#,
    ))
    .await;
    assert_eq!(error.kind, ApiErrorKind::LockTimeout);
    assert!(error.is_retryable());
}

#[tokio::test]
async fn a_card_error_has_the_decline_fields() {
    let error = api_error(response(
        402,
        &[],
        r#"{"error":{"type":"card_error","code":"card_declined","decline_code":"insufficient_funds",
            "advice_code":"try_again_later","network_decline_code":"51","network_advice_code":"02",
            "charge":"ch_1","param":"card","doc_url":"https://stripe.com/docs/error-codes/card-declined",
            "request_log_url":"https://dashboard.stripe.com/logs/req_1","message":"Your card was declined."}}"#,
    ))
    .await;
    assert_eq!(error.kind, ApiErrorKind::Card);
    assert_eq!(error.error_type, Some(ErrorType::Card));
    assert_eq!(error.code.as_deref(), Some("card_declined"));
    assert_eq!(error.decline_code.as_deref(), Some("insufficient_funds"));
    assert_eq!(error.advice_code.as_deref(), Some("try_again_later"));
    assert_eq!(error.network_decline_code.as_deref(), Some("51"));
    assert_eq!(error.network_advice_code.as_deref(), Some("02"));
    assert_eq!(error.charge.as_deref(), Some("ch_1"));
    assert_eq!(error.param.as_deref(), Some("card"));
    assert_eq!(
        error.doc_url.as_deref(),
        Some("https://stripe.com/docs/error-codes/card-declined")
    );
    assert_eq!(
        error.request_log_url.as_deref(),
        Some("https://dashboard.stripe.com/logs/req_1")
    );
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn each_status_has_its_kind() {
    let cases = [
        (400, ApiErrorKind::InvalidRequest, false),
        (401, ApiErrorKind::Authentication, false),
        (402, ApiErrorKind::RequestFailed, false),
        (403, ApiErrorKind::PermissionDenied, false),
        (404, ApiErrorKind::NotFound, false),
        (409, ApiErrorKind::Conflict, true),
        (424, ApiErrorKind::ExternalDependency, true),
        (500, ApiErrorKind::Server, true),
        (502, ApiErrorKind::Server, true),
        (503, ApiErrorKind::Server, true),
        (504, ApiErrorKind::Server, true),
        (418, ApiErrorKind::Other, false),
    ];
    for (status, kind, retryable) in cases {
        let error = api_error(response(status, &[], "{}")).await;
        assert_eq!(error.kind, kind, "status {status}");
        assert_eq!(error.is_retryable(), retryable, "status {status}");
    }
}

#[tokio::test]
async fn an_idempotency_error_is_not_retryable() {
    let error = api_error(response(
        400,
        &[],
        r#"{"error":{"type":"idempotency_error","message":"Keys for idempotent requests can only be used with the same parameters they were first used with."}}"#,
    ))
    .await;
    assert_eq!(error.kind, ApiErrorKind::Idempotency);
    assert_eq!(error.error_type, Some(ErrorType::Idempotency));
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn the_should_retry_header_wins_over_the_status() {
    let no = api_error(response(500, &[("stripe-should-retry", "false")], "{}")).await;
    assert_eq!(no.should_retry, Some(false));
    assert!(!no.is_retryable());

    let yes = api_error(response(400, &[("stripe-should-retry", "true")], "{}")).await;
    assert_eq!(yes.should_retry, Some(true));
    assert!(yes.is_retryable());
}

#[tokio::test]
async fn a_v2_error_has_a_code_and_no_type() {
    let error = api_error(response(
        404,
        &[],
        r#"{"error":{"code":"not_found","message":"No such object."}}"#,
    ))
    .await;
    assert_eq!(error.kind, ApiErrorKind::NotFound);
    assert_eq!(error.error_type, None);
    assert_eq!(error.code.as_deref(), Some("not_found"));
}

#[tokio::test]
async fn an_unknown_error_type_is_kept() {
    let error = api_error(response(
        400,
        &[],
        r#"{"error":{"type":"temporary_session_expired","message":"x"}}"#,
    ))
    .await;
    assert_eq!(
        error.error_type,
        Some(ErrorType::Other("temporary_session_expired".to_owned()))
    );
}

#[tokio::test]
async fn a_body_that_is_not_json_keeps_the_status_and_the_body() {
    let error = api_error(response(502, &[], "<html>Bad gateway</html>")).await;
    assert_eq!(error.kind, ApiErrorKind::Server);
    assert_eq!(error.message, None);
    assert_eq!(&error.body[..], b"<html>Bad gateway</html>");
}

#[tokio::test]
async fn an_idempotent_replay_is_marked() {
    let error = api_error(response(402, &[("idempotent-replayed", "true")], "{}")).await;
    assert!(error.idempotent_replayed);
    let fresh = api_error(response(402, &[], "{}")).await;
    assert!(!fresh.idempotent_replayed);
}

#[tokio::test]
async fn the_message_of_the_error_has_the_main_facts() {
    let error = request(Ok(response(
        429,
        &[("request-id", "req_abc"), ("stripe-rate-limited-reason", "global-rate")],
        r#"{"error":{"type":"invalid_request_error","code":"rate_limit","message":"Too many requests."}}"#,
    )))
    .await
    .unwrap_err();
    let text = error.to_string();
    for part in [
        "429",
        "rate_limit",
        "Too many requests.",
        "req_abc",
        "global-rate",
    ] {
        assert!(text.contains(part), "{text:?} does not contain {part:?}");
    }
}

#[tokio::test]
async fn a_card_error_has_the_object_fields() {
    let error = api_error(response(
        402,
        &[],
        r#"{"error":{"type":"card_error","code":"card_declined","payment_method_type":"card",
            "payment_intent":{"id":"pi_1","object":"payment_intent"},
            "payment_method":{"id":"pm_1","object":"payment_method"},
            "setup_intent":{"id":"seti_1","object":"setup_intent"},
            "source":{"id":"src_1","object":"source"}}}"#,
    ))
    .await;
    assert_eq!(error.payment_method_type.as_deref(), Some("card"));
    let id = |value: &Option<serde_json::Value>| {
        value
            .as_ref()
            .and_then(|v| v["id"].as_str())
            .map(str::to_owned)
    };
    assert_eq!(id(&error.payment_intent).as_deref(), Some("pi_1"));
    assert_eq!(id(&error.payment_method).as_deref(), Some("pm_1"));
    assert_eq!(id(&error.setup_intent).as_deref(), Some("seti_1"));
    assert_eq!(id(&error.source).as_deref(), Some("src_1"));
}

#[tokio::test]
async fn an_error_with_no_objects_has_none() {
    let error = api_error(response(402, &[], r#"{"error":{"type":"card_error"}}"#)).await;
    assert_eq!(error.payment_method_type, None);
    assert_eq!(error.payment_intent, None);
    assert_eq!(error.payment_method, None);
    assert_eq!(error.setup_intent, None);
    assert_eq!(error.source, None);
}

#[tokio::test]
async fn a_permanent_transport_error_is_not_retryable() {
    let error = request(Err(StripeTransportError::permanent(
        "no API key is configured",
    )))
    .await
    .unwrap_err();
    assert!(matches!(error, StripeError::Transport(_)), "{error:?}");
    assert!(!error.is_retryable());
}
