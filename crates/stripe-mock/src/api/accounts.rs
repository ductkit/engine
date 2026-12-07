//! `GET /v1/account` and `GET /v1/accounts/{id}` (spec 9.2). `GET /v1/accounts` is the
//! registry's generic list: the accounts are the platform's objects, and a disconnected
//! one is deleted, so it is not listed (I.5).
//!
//! - `/v1/account`: the calling scope's account. The platform's own is a fixed Standard
//!   account with the platform's ID, created at the clock's start (G.4: the shape matches
//!   the accounts'); a connected account's is the platform's account object for it.
//! - `/v1/accounts/{id}` (platform only; `scope.rs` refuses it in a connected scope): a
//!   connected account; the platform's own ID, the platform's account (assumed). An
//!   unknown or disconnected account is 403 `account_invalid` (I.5, G.7), not 404.
//!
//! Both read the platform's view through `faults::reading`, so they may be stale: an account
//! connected inside the lag window is not there yet (`account_invalid`, on `/v1/account` in
//! its own scope too), and one disconnected inside it is still there. The platform's own
//! account is fixed, the same stale or not.

use axum::Json;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_world::{
    ExpandTree, Found, ObjectType, View, descriptor, render, render_platform_account,
};
use serde_json::Value;

use crate::api::error::ApiError;
use crate::api::expand;
use crate::api::gate::Served;
use crate::api::list::decode;
use crate::faults::{RequestFaults, reading};
use crate::handle::Shared;

/// `expand[]` is the only parameter, and an account has no expandable field the mock
/// expands.
fn no_parameters(query: Option<&str>) -> Result<ExpandTree, ApiError> {
    let (paths, rest) = expand::split(decode(query))?;
    if let Some((key, _)) = rest.first() {
        return Err(ApiError::parameter_unknown(key));
    }
    expand::tree(ObjectType::Account, &paths, false)
}

/// `GET /v1/account`.
pub(crate) fn own(
    shared: &Shared,
    served: Served,
    request: &RequestFaults,
    query: Option<&str>,
) -> Response {
    let tree = match no_parameters(query) {
        Ok(t) => t,
        Err(e) => return e.into_response(),
    };
    let body = {
        let mut sim = shared.lock();
        reading(shared, &mut sim.world, &served, request, None).and_then(|read| {
            let view = read.view_of(read.world.platform().clone());
            account(&view, read.scope.as_str(), &tree)
        })
    };
    respond(body)
}

/// `GET /v1/accounts/{id}`, in the platform's scope.
pub(crate) fn retrieve(
    shared: &Shared,
    served: Served,
    request: &RequestFaults,
    id: &str,
    query: Option<&str>,
) -> Response {
    let tree = match no_parameters(query) {
        Ok(t) => t,
        Err(e) => return e.into_response(),
    };
    let body = {
        let mut sim = shared.lock();
        reading(shared, &mut sim.world, &served, request, None)
            .and_then(|read| account(&read.view(), id, &tree))
    };
    respond(body)
}

/// The account `id` as the platform's view `view` sees it: the platform's own, or a
/// connected one; `account_invalid` otherwise.
fn account(view: &View, id: &str, tree: &ExpandTree) -> Result<Value, ApiError> {
    if id == view.scope.as_str() {
        return Ok(render_platform_account(view));
    }
    match view.find(descriptor(ObjectType::Account).ty, id) {
        Some(Found::Live(obj)) => Ok(render(view, &obj, tree)),
        Some(Found::Deleted(_)) | None => Err(ApiError::account_invalid(id)),
    }
}

fn respond(body: Result<Value, ApiError>) -> Response {
    match body {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}
