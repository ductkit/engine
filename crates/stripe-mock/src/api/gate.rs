//! The request gate (spec 9.2, 10): every request passes these checks in order before its
//! handler runs, and every response leaves with a `Request-Id`.
//!
//! 1. method: anything but `GET` is 400 (the mock is read-only);
//! 2. key: a missing or unknown bearer key is 401;
//! 3. `Stripe-Version`: an unsupported one is 400; none means the config's version;
//! 4. scope (`scope.rs`): the platform, or the connected account `Stripe-Account` or
//!    `Stripe-Context` names; an unknown or disconnected one is 403 `account_invalid`, and
//!    a platform-only endpoint in a connected scope 400. So a bad version is judged before
//!    a bad scope, and a bad scope before an unknown path;
//! 5. the path exists in the spec of the served version, else 404; a `/v2/` path in the
//!    newest version's spec, as Stripe serves `/v2/` at every version (T.7) though the
//!    acacia spec lists no `/v2/` path;
//! 6. the transport faults (`faults/transport.rs`): a forced storm, the rate-limit bucket,
//!    a drawn error, latency; each may answer an error or drop the connection instead;
//! 7. the handler, with the request's `Ticket` and `RequestId` in its extensions; an object
//!    handler's view may be stale, and a cursor list may write first (`faults::reading`).
//!
//! Every error of a `/v2/` path, from the gate, a fault, the fallback or a handler, leaves
//! in the v2 envelope (`error.rs`). A fault's error never reaches payload validation, which
//! checks the handler's 2xx bodies only.

use std::sync::Arc;

use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::resolve_path;

use crate::api::error::ApiError;
use crate::api::scope::{Scope, select};
use crate::faults::transport::{self, Conn, Verdict};
use crate::handle::Shared;

/// Set on a response by a handler that renders at a version other than the request's
/// (`/v1/events`): its payload is validated at that version.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RenderedAt(
    // Read only by payload validation.
    #[cfg_attr(not(feature = "validate-payloads"), allow(dead_code))] pub(crate) ApiVersion,
);

/// The `Request-Id` the response will carry, in the request's extensions from the gate on,
/// with its `Ticket`: what a handler's fault names in the fault log.
#[derive(Clone, Debug)]
pub(crate) struct RequestId(pub(crate) String);

/// What the gate resolved for a request, for its handler.
#[derive(Clone, Debug)]
pub(crate) struct Served {
    /// The API version the response is rendered at.
    pub(crate) version: ApiVersion,
    /// The scope the request names: a handler reads the world in `scope.resolve(world)`,
    /// under its own lock.
    pub(crate) scope: Scope,
}

pub(crate) async fn gate(
    State(shared): State<Arc<Shared>>,
    mut req: Request,
    next: Next,
) -> Response {
    let request_id = shared.request_id();
    let v2 = req.uri().path().starts_with("/v2/");
    let mut retry_after = false;
    let mut should_retry = false;
    let mut response = match check(&shared, &req) {
        Err(e) => e.into_response(),
        Ok(served) => {
            let ticket = shared.faults.ticket(served.scope.key());
            match transport::apply(&shared, &ticket, &request_id).await {
                Verdict::Pass => {
                    let version = served.version;
                    req.extensions_mut().insert(served);
                    // A fault inside a handler draws by the same ticket, and logs the
                    // response's `Request-Id`.
                    req.extensions_mut().insert(ticket);
                    req.extensions_mut().insert(RequestId(request_id.clone()));
                    let path = req.uri().path().to_string();
                    let response = next.run(req).await;
                    validate(&shared, version, &path, response).await
                }
                Verdict::Refuse(fault) => {
                    should_retry = true;
                    retry_after = fault.retry_after;
                    fault.error.into_response()
                }
                Verdict::Drop => match req.extensions().get::<ConnectInfo<Conn>>() {
                    Some(ConnectInfo(conn)) => {
                        conn.drop_now();
                        // Never written: the dropped connection fails the write and closes.
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    // Only a router driven without the mock's listener: say so rather than
                    // pretend the connection dropped.
                    None => ApiError::server_error_because(
                        "A transport fault would have dropped this connection, but the router \
                         runs without the mock's listener.",
                    )
                    .into_response(),
                },
            }
        }
    };
    if let Some(e) = response.extensions_mut().remove::<ApiError>()
        && v2
    {
        response = e.into_v2_response();
    }
    let headers = response.headers_mut();
    headers.insert(
        "Request-Id",
        HeaderValue::from_str(&request_id).expect("a request ID is a valid header value"),
    );
    if should_retry {
        headers.insert("Stripe-Should-Retry", HeaderValue::from_static("true"));
    }
    if retry_after {
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    response
}

pub(super) fn check(shared: &Shared, req: &Request) -> Result<Served, ApiError> {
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
    let scope = select(shared, req)?;
    let path = req.uri().path();
    let spec_version = if path.starts_with("/v2/") {
        ApiVersion::ALL[ApiVersion::ALL.len() - 1]
    } else {
        version
    };
    if resolve_path(spec_version, path).is_none() {
        return Err(ApiError::unrecognized_url(req.method().as_str(), path));
    }
    Ok(Served { version, scope })
}

/// With `validate-payloads`: checks a 2xx JSON body against the response schema of `path`
/// at `version` (or the version the handler marked it `RenderedAt`), and each served
/// event's `data.object`, which the event schema leaves open, against its own object's
/// schema. A violation is recorded and the request panics.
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
    let version = response
        .extensions()
        .get::<RenderedAt>()
        .map_or(version, |r| r.0);
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("a handler's body is in memory");
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Err(violations) =
            ductkit_stripe_schema::validator::validate_response(version, path, &value)
                .and_then(|()| event_objects(version, path, &value))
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

/// Checks the `data.object` of each event of an events response against the schema its
/// `object` names.
#[cfg(feature = "validate-payloads")]
fn event_objects(
    version: ApiVersion,
    path: &str,
    body: &serde_json::Value,
) -> Result<(), Vec<ductkit_stripe_schema::Violation>> {
    use ductkit_stripe_schema::Violation;
    let events: Vec<&serde_json::Value> = match path {
        "/v1/events" => body["data"].as_array().into_iter().flatten().collect(),
        p if p.starts_with("/v1/events/") => vec![body],
        _ => return Ok(()),
    };
    let violations: Vec<Violation> = events
        .into_iter()
        .enumerate()
        .flat_map(|(i, event)| data_object(version, event, &format!("[{i}].data.object")))
        .collect();
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// The violations of an event's `data.object` against the schema its `object` names,
/// reported at `at`.
#[cfg(feature = "validate-payloads")]
fn data_object(
    version: ApiVersion,
    event: &serde_json::Value,
    at: &str,
) -> Vec<ductkit_stripe_schema::Violation> {
    use ductkit_stripe_schema::Violation;
    let object = &event["data"]["object"];
    let Some(schema) = object["object"].as_str() else {
        return vec![Violation {
            path: at.to_string(),
            message: "an event's data.object has no `object`".to_string(),
        }];
    };
    // `invoice.upcoming` previews an invoice that does not exist yet: it has no `id`.
    let checked = if event["type"] == "invoice.upcoming" {
        ductkit_stripe_schema::validator::validate_schema_allowing(
            version,
            schema,
            object,
            ductkit_stripe_schema::Allowance::UpcomingInvoice,
        )
    } else {
        ductkit_stripe_schema::validator::validate_schema(version, schema, object)
    };
    match checked {
        Ok(()) => Vec::new(),
        Err(vs) => vs
            .into_iter()
            .map(|v| Violation {
                path: format!("{at}.{}", v.path),
                message: v.message,
            })
            .collect(),
    }
}

/// Checks a snapshot event body, as a webhook delivers it, against `event` at `version` and
/// its `data.object` against its own schema.
#[cfg(feature = "validate-payloads")]
pub(crate) fn validate_event(
    version: ApiVersion,
    event: &serde_json::Value,
) -> Result<(), Vec<ductkit_stripe_schema::Violation>> {
    let mut violations = ductkit_stripe_schema::validator::validate_schema(version, "event", event)
        .err()
        .unwrap_or_default();
    violations.extend(data_object(version, event, "data.object"));
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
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
        // An event's `data.object` is checked against its own schema.
        let event = serde_json::json!({
            "id": "evt_1", "object": "event", "api_version": ApiVersion::Endive.as_str(),
            "created": 1, "livemode": false, "pending_webhooks": 0, "type": "customer.created",
            "request": {"id": null, "idempotency_key": null},
            "data": {"object": {"object": "customer", "id": "cus_1"}},
        });
        let bad = axum::Json(event).into_response();
        let task = {
            let shared = shared.clone();
            tokio::spawn(async move {
                validate(&shared, ApiVersion::Endive, "/v1/events/evt_1", bad).await
            })
        };
        assert!(task.await.unwrap_err().is_panic());
        let failures = shared.failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 2);
        assert!(failures[1].contains("data.object"), "{failures:?}");
        // A thin event is checked against `v2.core.event` at the version it is marked
        // rendered at.
        let thin = serde_json::json!({
            "id": "evt_test_1", "object": "v2.core.event", "type": "v1.customer.created",
            "created": "2026-01-01T00:00:00.000Z", "livemode": false,
            "reason": {"type": "request", "request": {"id": "req_1", "idempotency_key": null}},
        });
        let mut bad = axum::Json(serde_json::json!({
            "data": [thin], "next_page_url": null, "previous_page_url": null,
        }))
        .into_response();
        bad.extensions_mut().insert(RenderedAt(ApiVersion::Endive));
        let task = {
            let shared = shared.clone();
            tokio::spawn(async move {
                validate(&shared, ApiVersion::Dahlia, "/v2/core/events", bad).await
            })
        };
        assert!(task.await.unwrap_err().is_panic());
        let failures = shared.failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 3);
        assert!(failures[2].contains("idempotency_key"), "{failures:?}");
        // An error response is not checked.
        let error = ApiError::parameter_unknown("x").into_response();
        let r = validate(&shared, ApiVersion::Endive, "/v1/customers", error).await;
        assert_eq!(r.status(), 400);
    }
}
