//! Error bodies in Stripe's envelope: `{"error": {"type", "code"?, "message", "param"?}}` on
//! `/v1/`; on `/v2/`, `{"error": {"code", "message"}}`, with no `type` (G.5) and no `param`,
//! and for a bad field value `invalid_fields: [{field, message}]` with code `invalid_fields`
//! (T.7). The gate re-renders every error of a `/v2/` path.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_schema::ApiVersion;
use serde_json::{Map, Value, json};

const INVALID_REQUEST: &str = "invalid_request_error";

#[derive(Clone, Debug)]
pub(crate) struct ApiError {
    pub(crate) status: StatusCode,
    pub(crate) kind: &'static str,
    pub(crate) code: Option<&'static str>,
    pub(crate) message: String,
    pub(crate) param: Option<String>,
    /// A `/v2/` field error's field and its own message (`invalid_fields`, T.7). Boxed to keep
    /// the error small: every handler returns it in a `Result`.
    pub(crate) invalid_field: Option<Box<(String, String)>>,
}

impl ApiError {
    pub(crate) fn invalid_request(status: StatusCode, message: String) -> ApiError {
        ApiError {
            status,
            kind: INVALID_REQUEST,
            code: None,
            message,
            param: None,
            invalid_field: None,
        }
    }

    fn with_code(mut self, code: &'static str) -> ApiError {
        self.code = Some(code);
        self
    }

    fn with_param(mut self, param: &str) -> ApiError {
        self.param = Some(param.to_string());
        self
    }

    /// Any method but `GET`: the mock serves reads only.
    pub(crate) fn read_only(method: &str) -> ApiError {
        ApiError::invalid_request(
            StatusCode::BAD_REQUEST,
            format!("The mock is read-only: it serves GET requests only, not {method}."),
        )
    }

    /// A missing or unknown API key.
    pub(crate) fn unauthorized(given: Option<&str>) -> ApiError {
        let message = match given {
            None => "You did not provide an API key. Provide it as `Authorization: Bearer <key>`."
                .to_string(),
            Some(key) => format!("Invalid API Key provided: {}", mask(key)),
        };
        ApiError::invalid_request(StatusCode::UNAUTHORIZED, message)
    }

    /// A `Stripe-Version` the mock does not serve.
    pub(crate) fn bad_version(given: &str) -> ApiError {
        let supported: Vec<&str> = ApiVersion::ALL.iter().map(|v| v.as_str()).collect();
        ApiError::invalid_request(
            StatusCode::BAD_REQUEST,
            format!(
                "Invalid Stripe API version: {given}. The supported versions are: {}.",
                supported.join(", ")
            ),
        )
    }

    /// A path the mock does not serve at the request's version.
    pub(crate) fn unrecognized_url(method: &str, path: &str) -> ApiError {
        ApiError::invalid_request(
            StatusCode::NOT_FOUND,
            format!("Unrecognized request URL ({method}: {path})."),
        )
    }

    /// An ID in the path that does not decode, such as invalid percent-encoding.
    pub(crate) fn invalid_path() -> ApiError {
        ApiError::invalid_request(
            StatusCode::BAD_REQUEST,
            "The ID in the request path is not valid: it does not decode to UTF-8.".to_string(),
        )
    }

    /// `No such <object>: '<id>'`, naming `param` if a parameter held the ID.
    pub(crate) fn resource_missing(object: &str, id: &str, param: &str) -> ApiError {
        ApiError::invalid_request(StatusCode::NOT_FOUND, format!("No such {object}: '{id}'"))
            .with_code("resource_missing")
            .with_param(param)
    }

    /// `resource_missing` as a list answers it: 400, not 404 (calibration T.25).
    pub(crate) fn list_missing(object: &str, id: &str, param: &str) -> ApiError {
        let mut e = ApiError::resource_missing(object, id, param);
        e.status = StatusCode::BAD_REQUEST;
        e
    }

    /// A cursor that is not a member of its confined list: 400 with no `code`, `message`
    /// Stripe's (calibration T.19).
    pub(crate) fn not_a_member(param: &str, message: String) -> ApiError {
        ApiError::invalid_request(StatusCode::BAD_REQUEST, message).with_param(param)
    }

    pub(crate) fn parameter_unknown(param: &str) -> ApiError {
        ApiError::invalid_request(
            StatusCode::BAD_REQUEST,
            format!("Received unknown parameter: {param}"),
        )
        .with_code("parameter_unknown")
        .with_param(param)
    }

    pub(crate) fn parameter_missing(param: &str) -> ApiError {
        ApiError::invalid_request(
            StatusCode::BAD_REQUEST,
            format!("Missing required param: {param}."),
        )
        .with_code("parameter_missing")
        .with_param(param)
    }

    pub(crate) fn invalid_integer(param: &str, value: &str) -> ApiError {
        ApiError::invalid_request(StatusCode::BAD_REQUEST, format!("Invalid integer: {value}"))
            .with_code("parameter_invalid_integer")
            .with_param(param)
    }

    pub(crate) fn invalid_boolean(param: &str, value: &str) -> ApiError {
        ApiError::invalid_request(StatusCode::BAD_REQUEST, format!("Invalid boolean: {value}"))
            .with_code("parameter_invalid_boolean")
            .with_param(param)
    }

    /// Any other bad value of `param`.
    pub(crate) fn invalid_value(param: &str, message: String) -> ApiError {
        ApiError::invalid_request(StatusCode::BAD_REQUEST, message).with_param(param)
    }

    /// A scope header naming an account the platform has not, or no longer has, connected:
    /// `api_error` / `account_invalid` (calibration G.2), 403 (assumed: G.2 did not read
    /// the status). `given` is the header's value as sent.
    pub(crate) fn account_invalid(given: &str) -> ApiError {
        ApiError {
            status: StatusCode::FORBIDDEN,
            kind: "api_error",
            code: Some("account_invalid"),
            message: format!(
                "The provided key does not have access to account '{given}' (or that account \
                 does not exist). Application access may have been revoked."
            ),
            param: None,
            invalid_field: None,
        }
    }

    /// An endpoint only the platform may call, called in a connected account's scope:
    /// `message` says which (G.3).
    pub(crate) fn platform_only(message: &str) -> ApiError {
        ApiError::invalid_request(StatusCode::BAD_REQUEST, message.to_string())
    }

    /// A request a rate limit refused: 429 `invalid_request_error` / `rate_limit`. The type
    /// is one the spec's error enum allows (it has no `rate_limit_error`); the code and the
    /// message are assumed (G.6 saw no 429).
    pub(crate) fn rate_limited() -> ApiError {
        ApiError::invalid_request(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests hit the API too quickly. We recommend an exponential backoff of \
             your requests."
                .to_string(),
        )
        .with_code("rate_limit")
    }

    /// A drawn 500: `api_error`, no code (assumed: no 500 was observed).
    pub(crate) fn server_error() -> ApiError {
        ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            kind: "api_error",
            code: None,
            message: "An unknown error occurred while processing the request.".to_string(),
            param: None,
            invalid_field: None,
        }
    }

    /// A 500 `api_error` with its own message.
    pub(crate) fn server_error_because(message: &str) -> ApiError {
        ApiError {
            message: message.to_string(),
            ..ApiError::server_error()
        }
    }

    /// A drawn 503: `api_error`, no code (assumed: no 503 was observed).
    pub(crate) fn unavailable() -> ApiError {
        ApiError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "The service is temporarily unavailable. Please try again later.".to_string(),
            ..ApiError::server_error()
        }
    }

    /// A `/v2/` retrieve of an unknown ID: 404 `not_found` (G.5).
    pub(crate) fn v2_not_found(message: String) -> ApiError {
        ApiError::invalid_request(StatusCode::NOT_FOUND, message).with_code("not_found")
    }

    /// A bad value of the `/v2/` parameter `field`, `message` saying what is wrong with it
    /// (T.7).
    pub(crate) fn invalid_field(field: &str, message: &str) -> ApiError {
        let mut e = ApiError::invalid_request(
            StatusCode::BAD_REQUEST,
            format!("Some fields in the request were invalid: '{field}: {message}'"),
        )
        .with_code("invalid_fields")
        .with_param(field);
        e.invalid_field = Some(Box::new((field.to_string(), message.to_string())));
        e
    }

    /// A `/v2/` list `page` token that does not decode or names no listed item (T.7).
    pub(crate) fn invalid_page_token() -> ApiError {
        ApiError::invalid_field("page", "Invalid value for page token parameter.")
    }

    /// The `/v1/` body.
    pub(crate) fn body(&self) -> Value {
        let mut error = Map::new();
        error.insert("type".into(), json!(self.kind));
        if let Some(code) = self.code {
            error.insert("code".into(), json!(code));
        }
        error.insert("message".into(), json!(self.message));
        if let Some(param) = &self.param {
            error.insert("param".into(), json!(param));
        }
        json!({ "error": error })
    }

    /// The `/v2/` body: `code` (by status where the error has none, as the schema requires
    /// one) and `message`.
    pub(crate) fn v2_body(&self) -> Value {
        let code = self.code.unwrap_or(match self.status {
            StatusCode::BAD_REQUEST => "bad_request",
            StatusCode::UNAUTHORIZED => "unauthorized",
            StatusCode::FORBIDDEN => "forbidden",
            StatusCode::NOT_FOUND => "not_found",
            StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
            _ => "internal_server_error",
        });
        let mut error = json!({ "code": code, "message": self.message });
        if let Some((field, message)) = self.invalid_field.as_deref() {
            error["invalid_fields"] = json!([{ "field": field, "message": message }]);
        }
        json!({ "error": error })
    }

    /// The response with the `/v2/` body.
    pub(crate) fn into_v2_response(self) -> Response {
        (self.status, Json(self.v2_body())).into_response()
    }
}

impl IntoResponse for ApiError {
    /// The `/v1/` response. The error rides along in the extensions, so the gate can
    /// re-render it on a `/v2/` path.
    fn into_response(self) -> Response {
        let mut r = (self.status, Json(self.body())).into_response();
        r.extensions_mut().insert(self);
        r
    }
}

/// The key as Stripe shows it in an error: all but the last four characters starred.
fn mask(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    let keep = chars.len().saturating_sub(4);
    chars
        .iter()
        .enumerate()
        .map(|(i, c)| if i < keep { '*' } else { *c })
        .collect()
}
