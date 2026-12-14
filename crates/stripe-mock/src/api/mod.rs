//! The read-only Stripe API over HTTP (spec 9.2). Routes come from the world's type
//! registry; every request passes the gate first.

mod accounts;
mod checkout;
mod destinations;
pub(crate) mod error;
mod events_v1;
mod events_v2;
mod expand;
pub(crate) mod gate;
mod list;
mod resources;
mod scope;

use std::sync::Arc;

use axum::Router;
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, RawQuery, Request, State};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ductkit_stripe_world::{ObjectType, REGISTRY};

use crate::api::error::ApiError;
use crate::api::gate::{RequestId, Served};
use crate::faults::{RequestFaults, Ticket};
use crate::handle::Shared;

#[cfg(feature = "validate-payloads")]
pub(crate) use gate::validate_event;

/// The server's routes: a retrieve and a list per registered type that has them, and the
/// snapshot and thin events.
pub(crate) fn router(shared: Arc<Shared>) -> Router {
    let mut router: Router<Arc<Shared>> = Router::new()
        .route(
            "/v1/events",
            get(
                |State(s): State<Arc<Shared>>,
                 Extension(served): Extension<Served>,
                 RawQuery(q): RawQuery| async move {
                    events_v1::list(&s, &served.scope, q.as_deref())
                },
            ),
        )
        .route(
            "/v1/events/{id}",
            get(
                |State(s): State<Arc<Shared>>,
                 Extension(served): Extension<Served>,
                 id: Result<Path<String>, PathRejection>,
                 RawQuery(q): RawQuery| async move {
                    match id {
                        Ok(Path(id)) => events_v1::retrieve(&s, &served.scope, &id, q.as_deref()),
                        Err(_) => ApiError::invalid_path().into_response(),
                    }
                },
            ),
        )
        .route(
            "/v2/core/events",
            get(
                |State(s): State<Arc<Shared>>,
                 Extension(served): Extension<Served>,
                 RawQuery(q): RawQuery| async move {
                    events_v2::list(&s, served.version, &served.scope, q.as_deref())
                },
            ),
        )
        .route(
            "/v2/core/events/{id}",
            get(
                |State(s): State<Arc<Shared>>,
                 Extension(served): Extension<Served>,
                 id: Result<Path<String>, PathRejection>,
                 RawQuery(q): RawQuery| async move {
                    match id {
                        Ok(Path(id)) => events_v2::retrieve(
                            &s,
                            served.version,
                            &served.scope,
                            &id,
                            q.as_deref(),
                        ),
                        Err(_) => ApiError::invalid_path().into_response(),
                    }
                },
            ),
        )
        .route(
            "/v1/account",
            get(
                |State(s): State<Arc<Shared>>,
                 Extension(served): Extension<Served>,
                 Extension(ticket): Extension<Ticket>,
                 Extension(RequestId(request_id)): Extension<RequestId>,
                 RawQuery(q): RawQuery| async move {
                    let request = RequestFaults { ticket, request_id };
                    accounts::own(&s, served, &request, q.as_deref())
                },
            ),
        )
        .route(
            "/v1/webhook_endpoints",
            get(
                |State(s): State<Arc<Shared>>, RawQuery(q): RawQuery| async move {
                    destinations::list_v1(&s, q.as_deref())
                },
            ),
        )
        .route(
            "/v1/webhook_endpoints/{id}",
            get(
                |State(s): State<Arc<Shared>>,
                 id: Result<Path<String>, PathRejection>,
                 RawQuery(q): RawQuery| async move {
                    match id {
                        Ok(Path(id)) => destinations::retrieve_v1(&s, &id, q.as_deref()),
                        Err(_) => ApiError::invalid_path().into_response(),
                    }
                },
            ),
        )
        .route(
            checkout::PATH,
            get(
                |State(s): State<Arc<Shared>>,
                 Extension(served): Extension<Served>,
                 Extension(ticket): Extension<Ticket>,
                 Extension(RequestId(request_id)): Extension<RequestId>,
                 id: Result<Path<String>, PathRejection>,
                 uri: axum::http::Uri,
                 RawQuery(q): RawQuery| async move {
                    let request = RequestFaults { ticket, request_id };
                    match id {
                        Ok(Path(id)) => checkout::line_items(
                            &s,
                            served,
                            &request,
                            &id,
                            uri.path(),
                            q.as_deref(),
                        ),
                        Err(_) => ApiError::invalid_path().into_response(),
                    }
                },
            ),
        )
        .route(
            "/v2/core/event_destinations",
            get(
                |State(s): State<Arc<Shared>>, RawQuery(q): RawQuery| async move {
                    destinations::list_v2(&s, q.as_deref())
                },
            ),
        )
        .route(
            "/v2/core/event_destinations/{id}",
            get(
                |State(s): State<Arc<Shared>>,
                 id: Result<Path<String>, PathRejection>,
                 RawQuery(q): RawQuery| async move {
                    match id {
                        Ok(Path(id)) => destinations::retrieve_v2(&s, &id, q.as_deref()),
                        Err(_) => ApiError::invalid_path().into_response(),
                    }
                },
            ),
        );
    for &d in REGISTRY {
        if let Some(path) = d.retrieve {
            router = router.route(
                path,
                get(
                    move |State(s): State<Arc<Shared>>,
                          Extension(served): Extension<Served>,
                          Extension(ticket): Extension<Ticket>,
                          Extension(RequestId(request_id)): Extension<RequestId>,
                          id: Result<Path<String>, PathRejection>,
                          RawQuery(q): RawQuery| async move {
                        let request = RequestFaults { ticket, request_id };
                        match id {
                            // An unknown or disconnected account is `account_invalid`.
                            Ok(Path(id)) if d.ty == ObjectType::Account => {
                                accounts::retrieve(&s, served, &request, &id, q.as_deref())
                            }
                            Ok(Path(id)) => {
                                resources::retrieve(&s, d, served, &request, &id, q.as_deref())
                            }
                            Err(_) => ApiError::invalid_path().into_response(),
                        }
                    },
                ),
            );
        }
        if let Some(list) = &d.list {
            let path = list.path;
            router = router.route(
                path,
                get(
                    move |State(s): State<Arc<Shared>>,
                          Extension(served): Extension<Served>,
                          Extension(ticket): Extension<Ticket>,
                          Extension(RequestId(request_id)): Extension<RequestId>,
                          RawQuery(q): RawQuery| async move {
                        let request = RequestFaults { ticket, request_id };
                        resources::list(&s, d, served, &request, path, q.as_deref())
                    },
                ),
            );
        }
        for sub in d.sublists {
            router = router.route(
                sub.path,
                get(
                    move |State(s): State<Arc<Shared>>,
                          Extension(served): Extension<Served>,
                          Extension(ticket): Extension<Ticket>,
                          Extension(RequestId(request_id)): Extension<RequestId>,
                          id: Result<Path<String>, PathRejection>,
                          uri: axum::http::Uri,
                          RawQuery(q): RawQuery| async move {
                        let request = RequestFaults { ticket, request_id };
                        match id {
                            Ok(Path(id)) => resources::sublist(
                                &s,
                                resources::SubRoute { d, sub },
                                served,
                                &request,
                                &id,
                                uri.path(),
                                q.as_deref(),
                            ),
                            Err(_) => ApiError::invalid_path().into_response(),
                        }
                    },
                ),
            );
        }
    }
    router
        .fallback(unrecognized)
        .layer(middleware::from_fn_with_state(shared.clone(), gate::gate))
        .with_state(shared)
}

/// A path the spec has but the mock does not serve.
async fn unrecognized(req: Request) -> Response {
    ApiError::unrecognized_url(req.method().as_str(), req.uri().path()).into_response()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use axum::body::Body;
    use axum::http::StatusCode;
    use ductkit_stripe_schema::ApiVersion;
    use ductkit_stripe_world::{ObjectType, descriptor};

    use super::*;
    use crate::Config;

    /// The gate judged the scope under one lock; a handler's own lock can run a disconnect
    /// the wall clock had due (`Shared::lock` catches the clock up) before it reads. Every
    /// handler that reads a scope's data then answers `account_invalid`, not the data: it
    /// judges the scope again under the lock it reads with (`Scope::resolve`).
    ///
    /// Wall mode cannot place a generated disconnect between the two locks on purpose (it
    /// falls wherever real time puts it), so this runs the gate's check, makes the
    /// disconnect the handler's catch-up would have run, and then calls each handler.
    #[test]
    fn a_disconnect_between_the_gate_and_the_handler_is_account_invalid() {
        let mut config = Config::new(7, ApiVersion::Endive);
        config.accounts.initial = 1;
        let shared = Shared::new(&config);
        let acct = shared.lock().world.scopes()[1].0.clone();
        let served = |path: &str, header: &str| {
            let req = Request::builder()
                .uri(path)
                .header("Authorization", format!("Bearer {}", shared.keys[0]))
                .header(header, acct.as_str())
                .body(Body::empty())
                .unwrap();
            gate::check(&shared, &req).expect("the gate passes a connected scope")
        };
        let v1 = served("/v1/customers", "Stripe-Account");
        let v2 = served("/v2/core/events", "Stripe-Context");
        let customers = descriptor(ObjectType::Customer);
        let (owner, sub) = REGISTRY
            .iter()
            .find_map(|d| d.sublists.first().map(|s| (*d, s)))
            .expect("a type has a sub-list");
        let calls = |s: &Shared| -> Vec<(&str, Response)> {
            let r = RequestFaults {
                ticket: s.faults.ticket(v1.scope.key()),
                request_id: "req_test".to_string(),
            };
            vec![
                (
                    "list",
                    resources::list(s, customers, v1.clone(), &r, "/v1/customers", None),
                ),
                (
                    "retrieve",
                    resources::retrieve(s, customers, v1.clone(), &r, "cus_x", None),
                ),
                (
                    "sublist",
                    resources::sublist(
                        s,
                        resources::SubRoute { d: owner, sub },
                        v1.clone(),
                        &r,
                        "x",
                        sub.path,
                        None,
                    ),
                ),
                ("account", accounts::own(s, v1.clone(), &r, None)),
                ("events v1", events_v1::list(s, &v1.scope, None)),
                ("event v1", events_v1::retrieve(s, &v1.scope, "evt_x", None)),
                ("events v2", events_v2::list(s, v2.version, &v2.scope, None)),
                (
                    "event v2",
                    events_v2::retrieve(s, v2.version, &v2.scope, "evt_x", None),
                ),
            ]
        };
        // Before the disconnect, the lists and the account answer from the scope.
        for (name, r) in calls(&shared) {
            assert_ne!(
                r.status(),
                StatusCode::FORBIDDEN,
                "{name} before the disconnect"
            );
        }
        shared.lock().world.disconnect_account(&acct).unwrap();
        for (name, r) in calls(&shared) {
            assert_eq!(
                r.status(),
                StatusCode::FORBIDDEN,
                "{name} after the disconnect"
            );
            let e = r
                .extensions()
                .get::<ApiError>()
                .unwrap_or_else(|| panic!("{name}: the error is kept for its envelope"));
            assert_eq!(e.code, Some("account_invalid"), "{name}");
        }
    }
}
