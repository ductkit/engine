//! `GET /v1/events` and `GET /v1/events/{id}` (spec 9.3).
//!
//! - Events are rendered at the config's API version whatever the request's
//!   `Stripe-Version` names (D.5); the gate still refuses an unsupported one.
//! - Newest first by `created` in whole seconds, ties by timeline ordinal, later first; with
//!   `events.same_second_shuffle`, ties by a drawn tiebreak (`event_visibility.rs`).
//! - Listed: visible (`visible_at` passed) and inside retention. A cursor is a position in
//!   that order; one naming an event not listed now (not visible yet, expired, another
//!   scope's) is 400 as an unknown one, and its retrieve 404.
//! - Filters: `type` or `types[]` (at most 20; a trailing `*` matches a prefix; both together
//!   is 400, E.4), `created`, `delivery_success`. Paging as every list (`api/list.rs`).
//! - `pending_webhooks`: the snapshot destinations that take the event and have not
//!   delivered it, abandoned ones included. `delivery_success=true` lists the events with
//!   none (every webhook delivered, vacuously so with no destination), `false` the others:
//!   "still pending or have failed all delivery attempts to a webhook endpoint", as the
//!   spec's parameter description says.
//! - Only the request scope's events (`Stripe-Account` or `Stripe-Context`; the platform's by
//!   default), listed ones only (E.5), of a type the rendered version's
//!   event enum has and about an object type that version has; a cursor naming no such
//!   event is 400 `resource_missing`, an ID 404, each "No such notification" (E.3, T.6,
//!   T.25).
//! - Malformed patterns are 400 (assumed): an empty `type` or `types[]` value, a `*`
//!   anywhere but the end, a repeated `type`.

use axum::Json;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_world::{AccountId, EventRecord};
use serde_json::{Value, json};

use crate::api::error::ApiError;
use crate::api::expand;
use crate::api::gate::RenderedAt;
use crate::api::list::{Created, Cursor, Paging, decode};
use crate::api::scope::Scope;
use crate::delivery::Delivery;
use crate::events::render_snapshot;
use crate::faults::event_visibility::{Api, Key, Listing};
use crate::handle::{Shared, Sim};

/// The most types `types[]` takes.
const MAX_TYPES: usize = 20;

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
                "type" => {
                    if single.is_some() {
                        return Err(ApiError::invalid_value(
                            "type",
                            "You may only specify type once.".to_string(),
                        ));
                    }
                    single = Some(pattern("type", value)?);
                }
                "delivery_success" => {
                    delivery_success = Some(match value.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => return Err(ApiError::invalid_boolean(key, value)),
                    });
                }
                k if is_array_key(k, "types") => {
                    types.get_or_insert_default().push(pattern("types", value)?)
                }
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

    fn matches(&self, rec: &EventRecord, delivery: &Delivery) -> bool {
        let delivered = delivery.pending_webhooks(rec.ordinal) == 0;
        self.created.matches(rec.created.unix_seconds())
            && self
                .types
                .as_ref()
                .is_none_or(|ts| ts.iter().any(|t| type_matches(t, rec.ty)))
            && self.delivery_success.is_none_or(|want| want == delivered)
    }
}

/// `value` as a type pattern of `param`: a type name, or a prefix ending in `*`. An empty
/// value or a `*` anywhere but the end is a 400.
fn pattern(param: &str, value: &str) -> Result<String, ApiError> {
    if value.is_empty() {
        return Err(ApiError::invalid_value(
            param,
            format!("Invalid {param}: an event type must not be empty."),
        ));
    }
    if value.find('*').is_some_and(|i| i != value.len() - 1) {
        return Err(ApiError::invalid_value(
            param,
            format!("Invalid {param}: '{value}'. A wildcard `*` may only end a type."),
        ));
    }
    Ok(value.to_string())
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

/// The events `/v1/events` lists in `scope` now (`event_visibility.rs`): visible, inside
/// retention, and shown at the config's version (`served_at`). Listing, cursors and
/// retrieve all read through this.
fn listing<'a>(shared: &Shared, sim: &'a Sim, scope: &AccountId) -> Listing<'a> {
    let retention = shared.faults.events_config().retention;
    sim.events.listing(
        &sim.world,
        scope,
        Api::Snapshot(shared.api_version),
        retention,
    )
}

/// `GET /v1/events`.
pub(crate) fn list(shared: &Shared, scope: &Scope, query: Option<&str>) -> Response {
    let params = match refuse_expand(decode(query)).and_then(|rest| EventsParams::parse(&rest)) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let body: Result<Value, ApiError> = {
        let sim = shared.lock();
        let (world, delivery) = (&sim.world, &sim.delivery);
        scope.resolve(world).and_then(|scope| {
            let listing = listing(shared, &sim, &scope);
            let bound = match &params.cursor {
                None => None,
                Some(c) => {
                    let (param, id) = c.param_and_id();
                    let (_, key) = listing
                        .find(id)
                        .ok_or_else(|| ApiError::list_missing("notification", id, param))?;
                    Some((c, key))
                }
            };
            let wanted = |(r, _): &(&EventRecord, Key)| params.matches(r, delivery);
            let limit = params.limit;
            let (page, has_more) = match bound {
                Some((Cursor::EndingBefore(_), key)) => {
                    // The page just before the cursor: the `limit` nearest newer events.
                    let (mut page, has_more) = take(listing.newer(key).filter(wanted), limit);
                    page.reverse();
                    (page, has_more)
                }
                Some((Cursor::StartingAfter(_), key)) => {
                    take(listing.older(Some(key)).filter(wanted), limit)
                }
                None => take(listing.older(None).filter(wanted), limit),
            };
            let data: Vec<Value> = page
                .iter()
                .map(|(r, _)| {
                    let pending = delivery.pending_webhooks(r.ordinal);
                    render_snapshot(world, r, shared.api_version, pending)
                })
                .collect();
            Ok(json!({ "object": "list", "data": data, "has_more": has_more, "url": "/v1/events" }))
        })
    };
    respond(shared, body)
}

/// The first `limit` of `items`, and whether there were more (one more is taken to tell).
fn take<T>(items: impl Iterator<Item = T>, limit: usize) -> (Vec<T>, bool) {
    let mut page: Vec<T> = items.take(limit + 1).collect();
    let has_more = page.len() > limit;
    page.truncate(limit);
    (page, has_more)
}

/// `GET /v1/events/{id}`: 404 for an event not listed now (not visible yet, or expired), as
/// for an unknown one.
pub(crate) fn retrieve(shared: &Shared, scope: &Scope, id: &str, query: Option<&str>) -> Response {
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
        scope.resolve(world).and_then(|scope| {
            listing(shared, &sim, &scope)
                .find(id)
                .map(|(r, _)| {
                    let pending = sim.delivery.pending_webhooks(r.ordinal);
                    render_snapshot(world, r, shared.api_version, pending)
                })
                .ok_or_else(|| ApiError::resource_missing("notification", id, "id"))
        })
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
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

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
    fn malformed_patterns_are_refused() {
        for (param, value) in [
            ("type", ""),
            ("types", ""),
            ("type", "*.created"),
            ("types", "customer.*.x"),
            ("type", "**"),
        ] {
            let e = pattern(param, value).unwrap_err();
            assert_eq!(e.status, 400, "{param}={value}");
            assert_eq!(e.kind, "invalid_request_error");
            assert_eq!(e.param.as_deref(), Some(param));
        }
        for value in ["*", "customer.*", "customer.created"] {
            assert_eq!(pattern("type", value).unwrap(), value);
        }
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
