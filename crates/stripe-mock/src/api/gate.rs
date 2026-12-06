//! The request gate (spec 9.2, 10): every request passes these checks in order before its
//! handler runs, and every response leaves with a `Request-Id`.
//!
//! 1. method: anything but `GET` is 400 (the mock is read-only);
//! 2. key: a missing or unknown bearer key is 401;
//! 3. `Stripe-Version`: an unsupported one is 400; none means the config's version;
//! 4. scope: the platform (connected-account scopes arrive later; their headers are
//!    ignored until then);
//! 5. the path exists in the spec of the served version, else 404;
//! 6. the handler.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::resolve_path;

use crate::api::error::ApiError;
use crate::handle::Shared;

/// What the gate resolved for a request, for its handler.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Served {
    /// The API version the response is rendered at.
    pub(crate) version: ApiVersion,
}

pub(crate) async fn gate(
    State(shared): State<Arc<Shared>>,
    mut req: Request,
    next: Next,
) -> Response {
    let request_id = shared.request_id();
    let mut response = match check(&shared, &req) {
        Err(e) => e.into_response(),
        Ok(served) => {
            req.extensions_mut().insert(served);
            let path = req.uri().path().to_string();
            let response = next.run(req).await;
            validate(&shared, served.version, &path, response).await
        }
    };
    response.headers_mut().insert(
        "Request-Id",
        HeaderValue::from_str(&request_id).expect("a request ID is a valid header value"),
    );
    response
}

fn check(shared: &Shared, req: &Request) -> Result<Served, ApiError> {
    if req.method() != Method::GET {
        return Err(ApiError::read_only(req.method().as_str()));
    }
    let auth = req
        .headers()
        .get(header::AUTHORIZATION)
        .map(|v| v.to_str().unwrap_or(""));
    match auth.map(|a| a.strip_prefix("Bearer ")) {
        None => return Err(ApiError::unauthorized(None)),
        Some(None) => return Err(ApiError::unauthorized(Some(""))),
        Some(Some(key)) if !shared.keys.iter().any(|k| k == key) => {
            return Err(ApiError::unauthorized(Some(key)));
        }
        Some(Some(_)) => {}
    }
    let version = match req.headers().get("Stripe-Version") {
        None => shared.api_version,
        Some(v) => {
            let given = String::from_utf8_lossy(v.as_bytes());
            ApiVersion::parse(&given).ok_or_else(|| ApiError::bad_version(&given))?
        }
    };
    // Scope: the platform. `Stripe-Account` and `Stripe-Context` are not read yet.
    let path = req.uri().path();
    if resolve_path(version, path).is_none() {
        return Err(ApiError::unrecognized_url(req.method().as_str(), path));
    }
    Ok(Served { version })
}

/// With `validate-payloads`: checks a 2xx JSON body against the response schema of `path`
/// at `version`. A violation is recorded and the request panics.
#[cfg(feature = "validate-payloads")]
async fn validate(
    shared: &Shared,
    version: ApiVersion,
    path: &str,
    response: Response,
) -> Response {
    if !response.status().is_success() {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("a handler's body is in memory");
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Err(violations) =
            ductkit_stripe_schema::validator::validate_response(version, path, &value)
    {
        let failure = format!(
            "GET {path} at {}: {violations:?}\n{value:#}",
            version.as_str()
        );
        shared
            .failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(failure.clone());
        panic!("the mock served a payload its spec refuses: {failure}");
    }
    Response::from_parts(parts, axum::body::Body::from(bytes))
}

#[cfg(not(feature = "validate-payloads"))]
async fn validate(_: &Shared, _: ApiVersion, _: &str, response: Response) -> Response {
    response
}

#[cfg(all(test, feature = "validate-payloads"))]
mod tests {
    use super::*;
    use crate::Config;

    #[tokio::test]
    async fn a_body_the_spec_refuses_is_recorded_and_panics() {
        let shared = Arc::new(Shared::new(&Config::new(1, ApiVersion::Endive)));
        let bad = axum::Json(serde_json::json!({"object": "customer"})).into_response();
        let task = {
            let shared = shared.clone();
            tokio::spawn(async move {
                validate(&shared, ApiVersion::Endive, "/v1/customers/cus_1", bad).await
            })
        };
        assert!(task.await.unwrap_err().is_panic());
        let failures = shared.failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("/v1/customers/cus_1"), "{failures:?}");
        // An error response is not checked.
        let error = ApiError::parameter_unknown("x").into_response();
        let r = validate(&shared, ApiVersion::Endive, "/v1/customers", error).await;
        assert_eq!(r.status(), 400);
    }
}
