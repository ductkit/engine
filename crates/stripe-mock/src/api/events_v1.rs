//! `GET /v1/events` and `GET /v1/events/{id}` (spec 9.3).
//!
//! - Events are rendered at the config's API version whatever the request's
//!   `Stripe-Version` names (D.5); the gate still refuses an unsupported one.
//! - Newest first by `created` in whole seconds, ties by timeline ordinal, later first.
//! - Filters: `type` or `types[]` (at most 20; a trailing `*` matches a prefix; both together
//!   is 400, E.4), `created`, `delivery_success`. Paging as every list (`api/list.rs`).
//! - Only the platform's events, listed ones only (E.5); a cursor or ID naming no listed
//!   event is 404 `resource_missing` (E.3).

use std::cmp::Reverse;

use axum::Json;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_world::{EventRecord, World};
use serde_json::{Value, json};

use crate::api::error::ApiError;
use crate::api::expand;
use crate::api::gate::RenderedAt;
use crate::api::list::{Created, Cursor, Paging, cut, decode};
use crate::events::{in_version, is_listed, render_snapshot};
use crate::handle::Shared;

/// The most types `types[]` takes.
const MAX_TYPES: usize = 20;

/// Webhook deliveries pending per event: none until webhooks exist.
const PENDING_WEBHOOKS: u64 = 0;

/// The parsed parameters of one events list request.
struct EventsParams {
    limit: usize,
    cursor: Option<Cursor>,
    created: Created,
    /// The `type` or `types[]` patterns; `None`: every type.
    types: Option<Vec<String>>,
    delivery_success: Option<bool>,
}

impl EventsParams {
    fn parse(pairs: &[(String, String)]) -> Result<EventsParams, ApiError> {
        let mut paging = Paging::default();
        let mut single: Option<String> = None;
        let mut types: Option<Vec<String>> = None;
        let mut delivery_success = None;
        for (key, value) in pairs {
            if paging.take(key, value, true)? {
                continue;
            }
            match key.as_str() {
                "type" => single = Some(value.clone()),
                "delivery_success" => {
                    delivery_success = Some(match value.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => return Err(ApiError::invalid_boolean(key, value)),
                    });
                }
                k if is_array_key(k, "types") => types.get_or_insert_default().push(value.clone()),
                "types" => {
                    return Err(ApiError::invalid_value(
                        "types",
                        "Invalid array: types must be given as types[]=<type>.".to_string(),
                    ));
                }
                _ => return Err(ApiError::parameter_unknown(key)),
            }
        }
        let types = match (single, types) {
            (Some(_), Some(_)) => {
                return Err(ApiError::invalid_value(
                    "types",
                    "You may only specify one of these parameters: type, types.".to_string(),
                ));
            }
            (_, Some(types)) if types.len() > MAX_TYPES => {
                return Err(ApiError::invalid_value(
                    "types",
                    format!("You may pass at most {MAX_TYPES} types."),
                ));
            }
            (Some(t), None) => Some(vec![t]),
            (None, types) => types,
        };
        let (limit, cursor, created) = paging.finish()?;
        Ok(EventsParams {
            limit,
            cursor,
            created,
            types,
            delivery_success,
        })
    }

    fn matches(&self, rec: &EventRecord) -> bool {
        // No event has been delivered until webhook deliveries exist.
        let delivered = false;
        self.created.matches(rec.created.unix_seconds())
            && self
                .types
                .as_ref()
                .is_none_or(|ts| ts.iter().any(|t| type_matches(t, rec.ty)))
            && self.delivery_success.is_none_or(|want| want == delivered)
    }
}

/// `key` is `name[]` or `name[<index>]`.
fn is_array_key(key: &str, name: &str) -> bool {
    key.strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('['))
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|index| index.bytes().all(|b| b.is_ascii_digit()))
}

/// `pattern` names `ty` exactly, or ends in `*` and is a prefix of it.
fn type_matches(pattern: &str, ty: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => ty.starts_with(prefix),
        None => pattern == ty,
    }
}

/// Events take no `expand[]` path: they have no expandable field.
fn refuse_expand(pairs: Vec<(String, String)>) -> Result<Vec<(String, String)>, ApiError> {
    let (paths, rest) = expand::split(pairs)?;
    match paths.first() {
        Some(path) => Err(ApiError::invalid_value(
            "expand",
            format!("Invalid expand path: {path}. It is not an expandable field here."),
        )),
        None => Ok(rest),
    }
}

/// The list order's key: newest first is this key descending.
fn order_key(rec: &EventRecord) -> (i64, u64) {
    (rec.created.unix_seconds(), rec.ordinal)
}

/// The events served at the config's version: the platform's, listed now, of a type the
/// version has.
fn listed<'w>(world: &'w World, shared: &Shared) -> impl Iterator<Item = &'w EventRecord> {
    let now = world.now();
    let version = shared.api_version;
    let scope = world.platform().clone();
    world
        .events()
        .iter()
        .filter(move |r| r.scope == scope && is_listed(r, now) && in_version(r, version))
}

/// `GET /v1/events`.
pub(crate) fn list(shared: &Shared, query: Option<&str>) -> Response {
    let params = match refuse_expand(decode(query)).and_then(|rest| EventsParams::parse(&rest)) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let body: Result<Value, ApiError> = {
        let sim = shared.lock();
        let world = &sim.world;
        let bound = match &params.cursor {
            None => Ok(None),
            Some(c) => {
                let (param, id) = c.param_and_id();
                listed(world, shared)
                    .find(|r| r.id == id)
                    .map(|r| Some((c, order_key(r))))
                    .ok_or_else(|| ApiError::resource_missing("notification", id, param))
            }
        };
        bound.map(|bound| {
            let mut events: Vec<&EventRecord> = listed(world, shared)
                .filter(|r| params.matches(r))
                .collect();
            events.sort_by_key(|r| Reverse(order_key(r)));
            let (page, has_more) = cut(events, |r| order_key(r), bound, params.limit);
            let data: Vec<Value> = page
                .iter()
                .map(|r| render_snapshot(world, r, shared.api_version, PENDING_WEBHOOKS))
                .collect();
            json!({ "object": "list", "data": data, "has_more": has_more, "url": "/v1/events" })
        })
    };
    respond(shared, body)
}

/// `GET /v1/events/{id}`.
pub(crate) fn retrieve(shared: &Shared, id: &str, query: Option<&str>) -> Response {
    match refuse_expand(decode(query)) {
        Ok(rest) => {
            if let Some((key, _)) = rest.first() {
                return ApiError::parameter_unknown(key).into_response();
            }
        }
        Err(e) => return e.into_response(),
    }
    let body = {
        let sim = shared.lock();
        let world = &sim.world;
        listed(world, shared)
            .find(|r| r.id == id)
            .map(|r| render_snapshot(world, r, shared.api_version, PENDING_WEBHOOKS))
            .ok_or_else(|| ApiError::resource_missing("event", id, "id"))
    };
    respond(shared, body)
}

/// The body, marked as rendered at the config's version for payload validation.
fn respond(shared: &Shared, body: Result<Value, ApiError>) -> Response {
    match body {
        Ok(v) => {
            let mut r = Json(v).into_response();
            r.extensions_mut().insert(RenderedAt(shared.api_version));
            r
        }
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_match_exactly_or_by_a_trailing_star() {
        assert!(type_matches("customer.created", "customer.created"));
        assert!(!type_matches("customer", "customer.created"));
        assert!(type_matches("customer.*", "customer.subscription.created"));
        assert!(type_matches("*", "price.updated"));
        assert!(!type_matches("customer.*", "price.updated"));
    }

    #[test]
    fn array_keys() {
        assert!(is_array_key("types[]", "types"));
        assert!(is_array_key("types[12]", "types"));
        assert!(!is_array_key("types", "types"));
        assert!(!is_array_key("types[a]", "types"));
        assert!(!is_array_key("typesx[]", "types"));
    }
}
