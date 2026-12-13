//! The trait that sends requests to the Stripe API, and its types (design section 3).

use std::fmt;

use bytes::Bytes;
use ductkit_stripe_schema::ApiVersion;
use http::{HeaderMap, Method, StatusCode};

/// A request to the Stripe API. The engine makes it. The [`StripeApi`] adapter adds the
/// API key and the other headers, and sends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripeRequest {
    /// The HTTP method.
    pub method: Method,
    /// The path and the query, for example `/v1/events?limit=100`. It has no host.
    pub path: String,
    /// The API version. The adapter sends it in the `Stripe-Version` header.
    pub version: ApiVersion,
    /// The connected account (`acct_...`), or `None` for the platform. For a connected
    /// account, the adapter sends it in the `Stripe-Account` header on `/v1/` and in the
    /// `Stripe-Context` header on `/v2/`.
    pub account: Option<String>,
    /// The other headers, for example `Idempotency-Key` or `Content-Type`. They do not
    /// hold the API key, the version or the account.
    pub headers: HeaderMap,
    /// The body. It is empty for a request with no body.
    pub body: Bytes,
}

impl StripeRequest {
    /// Makes a request for the platform, with no headers and no body.
    pub fn new(method: Method, path: impl Into<String>, version: ApiVersion) -> Self {
        StripeRequest {
            method,
            path: path.into(),
            version,
            account: None,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        }
    }
}

/// A response from the Stripe API. A status that is not 2xx is a response, not an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripeResponse {
    /// The HTTP status.
    pub status: StatusCode,
    /// The headers, for example `Request-Id`.
    pub headers: HeaderMap,
    /// The body.
    pub body: Bytes,
}

/// An error from a [`StripeApi`] adapter: the request got no response.
///
/// Make a temporary error, such as a connection error or a time-out, with [`Self::new`].
/// Make an error that the next try cannot fix, such as a missing API key, with
/// [`Self::permanent`]. The adapter does not retry.
#[derive(Debug, thiserror::Error)]
#[error("the Stripe request got no response: {source}")]
pub struct StripeTransportError {
    #[source]
    source: Box<dyn std::error::Error + Send + Sync>,
    retryable: bool,
}

impl StripeTransportError {
    /// Makes a temporary error: [`Self::is_retryable`] returns true.
    pub fn new(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        StripeTransportError {
            source: error.into(),
            retryable: true,
        }
    }

    /// Makes a permanent error: [`Self::is_retryable`] returns false.
    pub fn permanent(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        StripeTransportError {
            source: error.into(),
            retryable: false,
        }
    }

    /// Returns true if the error is temporary.
    pub fn is_retryable(&self) -> bool {
        self.retryable
    }
}

/// The host implements this trait. It sends the requests of the engine to the Stripe API.
///
/// The adapter holds the API key and the address of the API. For each request, it adds the
/// API key, the `Stripe-Version` header (from [`ApiVersion::as_str`]) and the header of
/// the connected account, then sends the request. To rotate the key, the adapter uses the
/// new key for the next request.
///
/// The adapter returns each response, also a response with a status that is not 2xx. It
/// returns an error only when it got no response. The engine calls
/// [`StripeApiExt::request`], which turns a response that is not 2xx into an [`ApiError`].
///
/// Neither the adapter nor [`StripeApiExt::request`] retries. The [`StripeClient`](crate::StripeClient),
/// which is built on top of this trait, does the retries.
#[async_trait::async_trait]
pub trait StripeApi: Send + Sync + 'static {
    /// Sends one request and returns its response.
    async fn send(&self, request: StripeRequest) -> Result<StripeResponse, StripeTransportError>;
}

/// The engine calls this trait. Each [`StripeApi`] gets it automatically.
#[async_trait::async_trait]
pub trait StripeApiExt: StripeApi {
    /// Sends one request. Returns the response if its status is 2xx, or else the error.
    async fn request(&self, request: StripeRequest) -> Result<StripeResponse, StripeError>;
}

#[async_trait::async_trait]
impl<S: StripeApi + ?Sized> StripeApiExt for S {
    async fn request(&self, request: StripeRequest) -> Result<StripeResponse, StripeError> {
        let response = self.send(request).await?;
        if response.status.is_success() {
            Ok(response)
        } else {
            Err(StripeError::Api(Box::new(ApiError::from_response(
                response,
            ))))
        }
    }
}

/// An error from [`StripeApiExt::request`].
#[derive(Debug, thiserror::Error)]
pub enum StripeError {
    /// The request got no response.
    #[error(transparent)]
    Transport(#[from] StripeTransportError),
    /// Stripe answered with a status that is not 2xx.
    #[error(transparent)]
    Api(Box<ApiError>),
}

impl StripeError {
    /// Returns true if a caller can send the request again, after a backoff. This function
    /// only classifies the error. It does not retry.
    ///
    /// For a [`StripeTransportError`], see [`StripeTransportError::is_retryable`]. For an
    /// [`ApiError`], see [`ApiError::is_retryable`]. Send a `POST` again only with its
    /// `Idempotency-Key`.
    pub fn is_retryable(&self) -> bool {
        match self {
            StripeError::Transport(error) => error.is_retryable(),
            StripeError::Api(error) => error.is_retryable(),
        }
    }
}

/// The category of an [`ApiError`]. It comes from the error type, the code and the status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiErrorKind {
    /// The type is `card_error`: the card cannot be charged.
    Card,
    /// The type is `idempotency_error`: the `Idempotency-Key` was used with a different
    /// request.
    Idempotency,
    /// 429 with the code `lock_timeout`: another request or a Stripe process holds the
    /// object.
    LockTimeout,
    /// Another 429: the request hit a rate limit. It holds the value of the
    /// `Stripe-Rate-Limited-Reason` header, if the response has the header.
    RateLimited(Option<RateLimitReason>),
    /// 400: the request is not valid, for example a missing parameter.
    InvalidRequest,
    /// 401: no valid API key.
    Authentication,
    /// 402: the parameters were valid, but the request failed.
    RequestFailed,
    /// 403: the API key does not have the permission, or the connected account is not
    /// valid.
    PermissionDenied,
    /// 404: the object or the path does not exist.
    NotFound,
    /// 409: the request conflicts with another request.
    Conflict,
    /// 424: a dependency outside Stripe failed.
    ExternalDependency,
    /// 5xx: a problem in Stripe's servers.
    Server,
    /// Another status.
    Other,
}

/// The value of the `Stripe-Rate-Limited-Reason` header of a 429.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitReason {
    /// `global-rate`: too many requests to all endpoints.
    GlobalRate,
    /// `endpoint-rate`: too many requests to this endpoint.
    EndpointRate,
    /// `global-concurrency`: too many simultaneous requests to all endpoints.
    GlobalConcurrency,
    /// `endpoint-concurrency`: too many simultaneous requests to this endpoint.
    EndpointConcurrency,
    /// `resource-specific`: too many requests to the endpoints of one resource.
    ResourceSpecific,
    /// A value that this crate does not know.
    Other(String),
}

impl RateLimitReason {
    fn parse(value: &str) -> Self {
        match value {
            "global-rate" => RateLimitReason::GlobalRate,
            "endpoint-rate" => RateLimitReason::EndpointRate,
            "global-concurrency" => RateLimitReason::GlobalConcurrency,
            "endpoint-concurrency" => RateLimitReason::EndpointConcurrency,
            "resource-specific" => RateLimitReason::ResourceSpecific,
            other => RateLimitReason::Other(other.to_owned()),
        }
    }

    /// The value of the header.
    pub fn as_str(&self) -> &str {
        match self {
            RateLimitReason::GlobalRate => "global-rate",
            RateLimitReason::EndpointRate => "endpoint-rate",
            RateLimitReason::GlobalConcurrency => "global-concurrency",
            RateLimitReason::EndpointConcurrency => "endpoint-concurrency",
            RateLimitReason::ResourceSpecific => "resource-specific",
            RateLimitReason::Other(other) => other,
        }
    }
}

/// The `type` of a Stripe error. A `/v2/` error can have no type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorType {
    /// `api_error`: a problem in Stripe's servers.
    Api,
    /// `card_error`: the card cannot be charged.
    Card,
    /// `idempotency_error`: the `Idempotency-Key` was used with a different request.
    Idempotency,
    /// `invalid_request_error`: the request has a problem.
    InvalidRequest,
    /// A type that this crate does not know.
    Other(String),
}

impl ErrorType {
    fn parse(value: &str) -> Self {
        match value {
            "api_error" => ErrorType::Api,
            "card_error" => ErrorType::Card,
            "idempotency_error" => ErrorType::Idempotency,
            "invalid_request_error" => ErrorType::InvalidRequest,
            other => ErrorType::Other(other.to_owned()),
        }
    }

    /// The value of the `type` field.
    pub fn as_str(&self) -> &str {
        match self {
            ErrorType::Api => "api_error",
            ErrorType::Card => "card_error",
            ErrorType::Idempotency => "idempotency_error",
            ErrorType::InvalidRequest => "invalid_request_error",
            ErrorType::Other(other) => other,
        }
    }
}

/// A response from Stripe with a status that is not 2xx.
///
/// It holds the fields of the `error` object of the body, and the headers that tell when
/// to send the request again. A field is `None` when the body does not have it, or when
/// the body is not JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    /// The category of the error.
    pub kind: ApiErrorKind,
    /// The HTTP status.
    pub status: StatusCode,
    /// The `type` field.
    pub error_type: Option<ErrorType>,
    /// The `code` field, for example `rate_limit`, `lock_timeout` or `resource_missing`.
    pub code: Option<String>,
    /// The `message` field.
    pub message: Option<String>,
    /// The `param` field: the parameter that has the problem.
    pub param: Option<String>,
    /// The `decline_code` field of a card error.
    pub decline_code: Option<String>,
    /// The `advice_code` field of a card error.
    pub advice_code: Option<String>,
    /// The `network_decline_code` field of a card error.
    pub network_decline_code: Option<String>,
    /// The `network_advice_code` field of a card error.
    pub network_advice_code: Option<String>,
    /// The `charge` field of a card error: the ID of the failed charge.
    pub charge: Option<String>,
    /// The `payment_method_type` field: the type of payment method that had the problem.
    pub payment_method_type: Option<String>,
    /// The `payment_intent` object, for an error on a request that involves a PaymentIntent.
    pub payment_intent: Option<serde_json::Value>,
    /// The `payment_method` object, for an error on a request that involves a
    /// PaymentMethod.
    pub payment_method: Option<serde_json::Value>,
    /// The `setup_intent` object, for an error on a request that involves a SetupIntent.
    pub setup_intent: Option<serde_json::Value>,
    /// The `source` object, for an error on a request that involves a source.
    pub source: Option<serde_json::Value>,
    /// The `doc_url` field.
    pub doc_url: Option<String>,
    /// The `request_log_url` field: the request in the Stripe Dashboard.
    pub request_log_url: Option<String>,
    /// The `Request-Id` header.
    pub request_id: Option<String>,
    /// The `Stripe-Should-Retry` header: `Some(true)` or `Some(false)` when Stripe says
    /// whether to send the request again, `None` when the header is absent.
    pub should_retry: Option<bool>,
    /// True if the `Idempotent-Replayed` header is `true`: Stripe sent the saved
    /// response of an earlier request with the same `Idempotency-Key`.
    pub idempotent_replayed: bool,
    /// The body, as Stripe sent it.
    pub body: Bytes,
}

impl ApiError {
    /// Makes the error of a response. The status of the response is not 2xx.
    pub fn from_response(response: StripeResponse) -> Self {
        let StripeResponse {
            status,
            headers,
            body,
        } = response;
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
        };
        let json: Option<serde_json::Value> = serde_json::from_slice(&body).ok();
        let object = json.as_ref().and_then(|json| json.get("error"));
        let field = |name: &str| {
            object
                .and_then(|object| object.get(name))
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        };
        // An object field. A JSON `null` is `None`.
        let value = |name: &str| {
            object
                .and_then(|object| object.get(name))
                .filter(|value| !value.is_null())
                .cloned()
        };
        let error_type = field("type").map(|value| ErrorType::parse(&value));
        let code = field("code");
        let kind = match (&error_type, status.as_u16()) {
            (Some(ErrorType::Card), _) => ApiErrorKind::Card,
            (Some(ErrorType::Idempotency), _) => ApiErrorKind::Idempotency,
            (_, 429) if code.as_deref() == Some("lock_timeout") => ApiErrorKind::LockTimeout,
            (_, 429) => ApiErrorKind::RateLimited(
                header("stripe-rate-limited-reason")
                    .filter(|value| !value.is_empty())
                    .map(RateLimitReason::parse),
            ),
            (_, 400) => ApiErrorKind::InvalidRequest,
            (_, 401) => ApiErrorKind::Authentication,
            (_, 402) => ApiErrorKind::RequestFailed,
            (_, 403) => ApiErrorKind::PermissionDenied,
            (_, 404) => ApiErrorKind::NotFound,
            (_, 409) => ApiErrorKind::Conflict,
            (_, 424) => ApiErrorKind::ExternalDependency,
            (_, 500..=599) => ApiErrorKind::Server,
            _ => ApiErrorKind::Other,
        };
        ApiError {
            kind,
            status,
            error_type,
            code,
            message: field("message"),
            param: field("param"),
            decline_code: field("decline_code"),
            advice_code: field("advice_code"),
            network_decline_code: field("network_decline_code"),
            network_advice_code: field("network_advice_code"),
            charge: field("charge"),
            payment_method_type: field("payment_method_type"),
            payment_intent: value("payment_intent"),
            payment_method: value("payment_method"),
            setup_intent: value("setup_intent"),
            source: value("source"),
            doc_url: field("doc_url"),
            request_log_url: field("request_log_url"),
            request_id: header("request-id").map(str::to_owned),
            should_retry: match header("stripe-should-retry") {
                Some("true") => Some(true),
                Some("false") => Some(false),
                _ => None,
            },
            idempotent_replayed: header("idempotent-replayed") == Some("true"),
            body,
        }
    }

    /// Returns true if a caller can send the request again, after a backoff. This function
    /// only classifies the error. It does not retry.
    ///
    /// The `Stripe-Should-Retry` header decides, if the response has it. If not, a rate
    /// limit, a lock time-out, a conflict, a failed external dependency and a server error
    /// can be sent again, and the other errors cannot.
    pub fn is_retryable(&self) -> bool {
        match self.should_retry {
            Some(retry) => retry,
            None => matches!(
                self.kind,
                ApiErrorKind::RateLimited(_)
                    | ApiErrorKind::LockTimeout
                    | ApiErrorKind::Conflict
                    | ApiErrorKind::ExternalDependency
                    | ApiErrorKind::Server
            ),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Stripe answered {}", self.status)?;
        if let ApiErrorKind::RateLimited(Some(reason)) = &self.kind {
            write!(f, " (rate limited: {})", reason.as_str())?;
        }
        if let Some(error_type) = &self.error_type {
            write!(f, ", type {}", error_type.as_str())?;
        }
        if let Some(code) = &self.code {
            write!(f, ", code {code}")?;
        }
        if let Some(decline_code) = &self.decline_code {
            write!(f, ", decline code {decline_code}")?;
        }
        if let Some(param) = &self.param {
            write!(f, ", param {param}")?;
        }
        if let Some(message) = &self.message {
            write!(f, ": {message}")?;
        }
        if let Some(request_id) = &self.request_id {
            write!(f, " (request {request_id})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}
