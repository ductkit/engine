//! Retrieve and list for every registered type, driven by its descriptor: no per-type code.
//!
//! Each handler reads through `faults::reading`, under one world lock: the scope judged
//! again, a pagination write for a list request with a cursor, and one view, stale or not,
//! for the whole response.

use axum::Json;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_world::{
    DeleteStyle, Found, SubList, TypeDescriptor, descriptor, render, render_deleted,
};
use serde_json::{Value, json};

use crate::api::error::ApiError;
use crate::api::expand;
use crate::api::gate::Served;
use crate::api::list::{ListParams, ParentScope, decode, page, page_of};
use crate::faults::{RequestFaults, pagination_write, reading};
use crate::handle::Shared;

/// `GET <retrieve path>`: the object; a deleted one as its stub (`DeleteStyle::Stub`) or
/// 404 `resource_missing`.
pub(crate) fn retrieve(
    shared: &Shared,
    d: &'static TypeDescriptor,
    served: Served,
    request: &RequestFaults,
    id: &str,
    query: Option<&str>,
) -> Response {
    let (paths, rest) = match expand::split(decode(query)) {
        Ok(split) => split,
        Err(e) => return e.into_response(),
    };
    // `expand[]` is the only retrieve parameter.
    if let Some((key, _)) = rest.first() {
        return ApiError::parameter_unknown(key).into_response();
    }
    let tree = match expand::tree(d.ty, &paths, false) {
        Ok(t) => t,
        Err(e) => return e.into_response(),
    };
    let body: Result<Value, ApiError> = {
        let mut sim = shared.lock();
        reading(shared, &mut sim.world, &served, request, None).and_then(|read| {
            let view = read.view();
            let missing = || ApiError::resource_missing(d.object, id, "id");
            match view.find(d.ty, id) {
                Some(Found::Live(obj)) => Ok(render(&view, &obj, &tree)),
                Some(Found::Deleted(obj)) if d.delete == DeleteStyle::Stub => {
                    render_deleted(&view, &obj).ok_or_else(missing)
                }
                Some(Found::Deleted(_)) | None => Err(missing()),
            }
        })
    };
    respond(body)
}

/// `GET <list path>`: one page, `{"object": "list", "data", "has_more", "url"}`.
pub(crate) fn list(
    shared: &Shared,
    d: &'static TypeDescriptor,
    served: Served,
    request: &RequestFaults,
    path: &str,
    query: Option<&str>,
) -> Response {
    let (paths, rest) = match expand::split(decode(query)) {
        Ok(split) => split,
        Err(e) => return e.into_response(),
    };
    let tree = match expand::tree(d.ty, &paths, true) {
        Ok(t) => t,
        Err(e) => return e.into_response(),
    };
    let params = match ListParams::parse(d, &rest) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let body: Result<Value, ApiError> = {
        let mut sim = shared.lock();
        let listed = params.cursor.is_some().then_some(d.ty);
        reading(shared, &mut sim.world, &served, request, listed).and_then(|read| {
            let view = read.view();
            page(read.world, &view, d, &params).map(|(objs, has_more)| {
                let data: Vec<Value> = objs.iter().map(|o| render(&view, o, &tree)).collect();
                json!({ "object": "list", "data": data, "has_more": has_more, "url": path })
            })
        })
    };
    respond(body)
}

/// `GET <sub-list path>` (`/v1/invoices/{id}/lines`): one page of the live members of the
/// parent `parent_id` (its children, or those `SubList::by` selects) in the sub-list's
/// order, as a list. A parent the view does not see
/// live is 404 `resource_missing` with `param` the parent's object (calibration T.8).
// The route's parts (type, sub-list, scope and version, faults, parent, path, query) each
// come from a different extractor; a struct of them would only be unpacked again here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sublist(
    shared: &Shared,
    d: &'static TypeDescriptor,
    sub: &'static SubList,
    served: Served,
    request: &RequestFaults,
    parent_id: &str,
    path: &str,
    query: Option<&str>,
) -> Response {
    let (paths, rest) = match expand::split(decode(query)) {
        Ok(split) => split,
        Err(e) => return e.into_response(),
    };
    let tree = match expand::tree(d.ty, &paths, true) {
        Ok(t) => t,
        Err(e) => return e.into_response(),
    };
    let params = match ListParams::parse_sub(d, sub, &rest) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let body: Result<Value, ApiError> = {
        let mut sim = shared.lock();
        let listed = params
            .cursor
            .is_some()
            .then(|| pagination_write::sublist_type(d, sub));
        let read = match reading(shared, &mut sim.world, &served, request, listed) {
            Ok(read) => read,
            Err(e) => return e.into_response(),
        };
        let (world, view) = (read.world, read.view());
        let scope = ParentScope {
            ty: sub.parent,
            id: parent_id,
            // Stripe names the parent's object (calibration T.8).
            param: descriptor(sub.parent).object,
            by: sub.by,
        };
        scope.check(&view).and_then(|()| {
            let children = view.members(sub.parent, parent_id, d.ty, sub.by);
            page_of(
                world,
                &view,
                d,
                &params,
                children,
                sub.child_order,
                &[scope],
            )
            .map(|(objs, has_more)| {
                let data: Vec<Value> = objs.iter().map(|o| render(&view, o, &tree)).collect();
                json!({ "object": "list", "data": data, "has_more": has_more, "url": path })
            })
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
