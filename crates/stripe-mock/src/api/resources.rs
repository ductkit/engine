//! Retrieve and list for every registered type, driven by its descriptor: no per-type code.

use axum::Json;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_world::{
    DeleteStyle, ExpandTree, Found, TypeDescriptor, render, render_deleted,
};
use serde_json::{Value, json};

use crate::api::error::ApiError;
use crate::api::gate::Served;
use crate::api::list::{ListParams, decode, page};
use crate::handle::Shared;

/// `GET <retrieve path>`: the object; a deleted one as its stub (`DeleteStyle::Stub`) or
/// 404 `resource_missing`.
pub(crate) fn retrieve(
    shared: &Shared,
    d: &'static TypeDescriptor,
    served: Served,
    id: &str,
    query: Option<&str>,
) -> Response {
    // No retrieve parameter is implemented yet (`expand[]` arrives with expansion).
    if let Some((key, _)) = decode(query).into_iter().next() {
        return ApiError::parameter_unknown(&key).into_response();
    }
    let body: Result<Value, ApiError> = {
        let sim = shared.lock();
        let world = &sim.world;
        let view = world.view(world.platform().clone(), served.version, world.truth_len());
        let missing = || ApiError::resource_missing(d.object, id, "id");
        match view.find(d.ty, id) {
            Some(Found::Live(obj)) => Ok(render(&view, &obj, &ExpandTree::default())),
            Some(Found::Deleted(obj)) if d.delete == DeleteStyle::Stub => {
                render_deleted(&view, &obj).ok_or_else(missing)
            }
            Some(Found::Deleted(_)) | None => Err(missing()),
        }
    };
    respond(body)
}

/// `GET <list path>`: one page, `{"object": "list", "data", "has_more", "url"}`.
pub(crate) fn list(
    shared: &Shared,
    d: &'static TypeDescriptor,
    served: Served,
    path: &str,
    query: Option<&str>,
) -> Response {
    let params = match ListParams::parse(d, &decode(query)) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let body: Result<Value, ApiError> = {
        let sim = shared.lock();
        let world = &sim.world;
        let view = world.view(world.platform().clone(), served.version, world.truth_len());
        page(world, &view, d, &params).map(|(objs, has_more)| {
            let data: Vec<Value> = objs
                .iter()
                .map(|o| render(&view, o, &ExpandTree::default()))
                .collect();
            json!({ "object": "list", "data": data, "has_more": has_more, "url": path })
        })
    };
    respond(body)
}

fn respond(body: Result<Value, ApiError>) -> Response {
    match body {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}
