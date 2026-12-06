//! The read-only Stripe API over HTTP (spec 9.2). Routes come from the world's type
//! registry; every request passes the gate first.

mod error;
mod expand;
mod gate;
mod list;
mod resources;

use std::sync::Arc;

use axum::Router;
use axum::extract::rejection::PathRejection;
use axum::extract::{Extension, Path, RawQuery, Request, State};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ductkit_stripe_world::REGISTRY;

use crate::api::error::ApiError;
use crate::api::gate::Served;
use crate::handle::Shared;

/// The server's routes: a retrieve and a list per registered type that has them.
pub(crate) fn router(shared: Arc<Shared>) -> Router {
    let mut router: Router<Arc<Shared>> = Router::new();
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
