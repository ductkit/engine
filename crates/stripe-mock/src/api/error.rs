//! Error bodies in Stripe's envelope: `{"error": {"type", "code"?, "message", "param"?}}`.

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
}

impl ApiError {
    fn invalid_request(status: StatusCode, message: String) -> ApiError {
        ApiError {
            status,
            kind: INVALID_REQUEST,
            code: None,
            message,
            param: None,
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

    /// The body.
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
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body())).into_response()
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
