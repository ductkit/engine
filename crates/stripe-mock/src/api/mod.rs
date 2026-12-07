//! The read-only Stripe API over HTTP (spec 9.2). Routes come from the world's type
//! registry; every request passes the gate first.

mod accounts;
mod destinations;
mod error;
mod events_v1;
mod events_v2;
mod expand;
mod gate;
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
use crate::api::gate::Served;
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
                 RawQuery(q): RawQuery| async move {
                    accounts::own(&s, served, q.as_deref())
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
                          id: Result<Path<String>, PathRejection>,
                          RawQuery(q): RawQuery| async move {
                        match id {
                            // An unknown or disconnected account is `account_invalid`.
                            Ok(Path(id)) if d.ty == ObjectType::Account => {
                                accounts::retrieve(&s, served, &id, q.as_deref())
                            }
                            Ok(Path(id)) => resources::retrieve(&s, d, served, &id, q.as_deref()),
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
                          RawQuery(q): RawQuery| async move {
                        resources::list(&s, d, served, path, q.as_deref())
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
                          id: Result<Path<String>, PathRejection>,
                          uri: axum::http::Uri,
                          RawQuery(q): RawQuery| async move {
                        match id {
                            Ok(Path(id)) => resources::sublist(
                                &s,
                                d,
                                sub,
                                served,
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
