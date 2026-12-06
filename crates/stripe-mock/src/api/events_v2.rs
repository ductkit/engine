//! `GET /v2/core/events` and `GET /v2/core/events/{id}` (spec 9.4).
//!
//! - Every request runs in the platform's scope for now; `Stripe-Context` selects a connected
//!   account once Connect arrives (Task 21).
//! - Thin events are unversioned: the same events, rendered the same way, whatever version
//!   the request names, validated against `v2.core.event` at the newest version that has it.
//!   The gate still refuses a version whose spec has no `/v2/` paths (acacia).
//! - Listed: the platform's events with a thin twin, newest first by `created` in
//!   milliseconds, ties by timeline ordinal, later first (E.6).
//! - Filters: `types` (exact names, repeated, at most 20), `object_id`,
//!   `created[gt|gte|lt|lte]` (RFC 3339), `limit` (1 to 100, default 10; outside the range
//!   400). Items are the notification; a retrieve adds `snapshot_event` (D.9).
//! - Paging by `next_page_url` / `previous_page_url` (E.6): paths `/v2/core/events?page=<hex>`
//!   whose opaque token carries the filters, the limit and the cursor. A token that does not
//!   decode, or names no listed event, is 400 `invalid_page_token`; `page` with any other
//!   parameter is 400.

use std::cmp::Reverse;

use axum::Json;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_schema::spec::newest_with;
use ductkit_stripe_world::{EventRecord, World};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::error::ApiError;
use crate::api::gate::RenderedAt;
use crate::api::list::decode;
use crate::events::{is_listed, render_thin};
use crate::handle::Shared;

const PATH: &str = "/v2/core/events";
/// The most `types` a list takes (the spec's description of the parameter).
const MAX_TYPES: usize = 20;
const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 100;

/// Which side of the cursor a page lies on.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
enum Dir {
    /// Older than the cursor: the next page.
    After,
    /// Newer than the cursor: the previous page.
    Before,
}

/// A list request: its filters, limit and cursor. The page token is this, as hex-encoded
/// JSON. Every field is required, so a token missing one does not decode.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    limit: usize,
    types: Vec<String>,
    object_id: Option<String>,
    /// `created` bounds in milliseconds: `gt`, `gte`, `lt`, `lte`.
    created: [Option<i64>; 4],
    /// The cursor: a thin event ID and the side the page lies on.
    cursor: Option<(Dir, String)>,
}

impl Query {
    fn parse(pairs: &[(String, String)]) -> Result<Query, ApiError> {
        if let Some((_, token)) = pairs.iter().find(|(k, _)| k == "page") {
            if pairs.len() > 1 {
                return Err(ApiError::invalid_value(
                    "page",
                    "page cannot be combined with other parameters.".to_string(),
                ));
            }
            return Query::from_token(token);
        }
        let mut q = Query {
            limit: DEFAULT_LIMIT,
            types: Vec::new(),
            object_id: None,
            created: [None; 4],
            cursor: None,
        };
        for (key, value) in pairs {
            match key.as_str() {
                "limit" => {
                    let n: i64 = value
                        .parse()
                        .map_err(|_| ApiError::invalid_integer(key, value))?;
                    q.limit = usize::try_from(n).unwrap_or(0);
                }
                "object_id" => q.object_id = Some(value.clone()),
                "created[gt]" => q.created[0] = Some(timestamp(key, value)?),
                "created[gte]" => q.created[1] = Some(timestamp(key, value)?),
                "created[lt]" => q.created[2] = Some(timestamp(key, value)?),
                "created[lte]" => q.created[3] = Some(timestamp(key, value)?),
                k if is_types_key(k) => {
                    if value.is_empty() {
                        return Err(ApiError::invalid_value(
                            "types",
                            "Invalid types: an event type must not be empty.".to_string(),
                        ));
                    }
                    q.types.push(value.clone());
                }
                _ => return Err(ApiError::parameter_unknown(key)),
            }
        }
        q.check()?;
        Ok(q)
    }

    /// The limit and the number of types are in range; a decoded token is checked too.
    fn check(&self) -> Result<(), ApiError> {
        if !(1..=MAX_LIMIT).contains(&self.limit) {
            return Err(ApiError::invalid_value(
                "limit",
                format!("Invalid limit: must be between 1 and {MAX_LIMIT}."),
            ));
        }
        if self.types.len() > MAX_TYPES {
            return Err(ApiError::invalid_value(
                "types",
                format!("You may pass at most {MAX_TYPES} types."),
            ));
        }
        Ok(())
    }

    fn token(&self) -> String {
        hex::encode(serde_json::to_vec(self).expect("a query serializes"))
    }

    fn from_token(token: &str) -> Result<Query, ApiError> {
        let q: Query = hex::decode(token)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(ApiError::invalid_page_token)?;
        q.check().map_err(|_| ApiError::invalid_page_token())?;
        Ok(q)
    }

    fn matches(&self, rec: &EventRecord) -> bool {
        let t = rec.created.0;
        let [gt, gte, lt, lte] = self.created;
        (self.types.is_empty() || self.types.iter().any(|ty| thin_type(rec) == *ty))
            && self
                .object_id
                .as_deref()
                .is_none_or(|id| object_id(rec) == Some(id))
            && gt.is_none_or(|v| t > v)
            && gte.is_none_or(|v| t >= v)
            && lt.is_none_or(|v| t < v)
            && lte.is_none_or(|v| t <= v)
    }

    /// The URL of the page on `dir`'s side of the thin event `id`, with this query.
    fn page_url(&self, dir: Dir, id: &str) -> String {
        let q = Query {
            cursor: Some((dir, id.to_string())),
            ..self.clone()
        };
        format!("{PATH}?page={}", q.token())
    }
}

/// `types`, `types[]` or `types[<index>]`.
fn is_types_key(key: &str) -> bool {
    key == "types"
        || key
            .strip_prefix("types[")
            .and_then(|rest| rest.strip_suffix(']'))
            .is_some_and(|index| index.bytes().all(|b| b.is_ascii_digit()))
}

/// An RFC 3339 time, in milliseconds.
fn timestamp(param: &str, value: &str) -> Result<i64, ApiError> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|t| t.timestamp_millis())
        .map_err(|_| {
            ApiError::invalid_value(
                param,
                format!("Invalid {param}: '{value}' is not an RFC 3339 timestamp."),
            )
        })
}

fn thin_type(rec: &EventRecord) -> String {
    format!("v1.{}", rec.ty)
}

/// The ID of the event's related object.
fn object_id(rec: &EventRecord) -> Option<&str> {
    match &rec.subject {
        ductkit_stripe_world::Subject::Object(key) => Some(&key.id),
        _ => None,
    }
}

/// The list order's key: newest first is this key descending.
fn order_key(rec: &EventRecord) -> (i64, u64) {
    (rec.created.0, rec.ordinal)
}

/// The thin events listed now: the platform's events with a twin. Listing, cursors and
/// retrieve all read through this.
fn listed(world: &World) -> impl Iterator<Item = &EventRecord> {
    let now = world.now();
    let scope = world.platform().clone();
    world
        .events()
        .iter()
        .filter(move |r| r.scope == scope && r.thin_id.is_some() && is_listed(r, now))
}

/// `GET /v2/core/events`.
pub(crate) fn list(shared: &Shared, query: Option<&str>) -> Response {
    let q = match Query::parse(&decode(query)) {
        Ok(q) => q,
        Err(e) => return e.into_response(),
    };
    let body = {
        let sim = shared.lock();
        let world = &sim.world;
        let mut events: Vec<&EventRecord> = listed(world).filter(|r| q.matches(r)).collect();
        events.sort_by_key(|r| Reverse(order_key(r)));
        let window = match &q.cursor {
            None => Ok((0, q.limit.min(events.len()))),
            Some((dir, id)) => listed(world)
                .find(|r| r.thin_id.as_deref() == Some(id))
                .map(|c| {
                    let bound = order_key(c);
                    match dir {
                        Dir::After => {
                            let start = events.partition_point(|r| order_key(r) >= bound);
                            (start, (start + q.limit).min(events.len()))
                        }
                        Dir::Before => {
                            let end = events.partition_point(|r| order_key(r) > bound);
                            (end.saturating_sub(q.limit), end)
                        }
                    }
                })
                .ok_or_else(ApiError::invalid_page_token),
        };
        window.map(|(start, end)| {
            let page = &events[start..end];
            let thin_id = |r: &EventRecord| r.thin_id.clone().expect("a listed event is thin");
            let next = (end < events.len())
                .then(|| page.last().map(|r| q.page_url(Dir::After, &thin_id(r))))
                .flatten();
            let previous = (start > 0)
                .then(|| page.first().map(|r| q.page_url(Dir::Before, &thin_id(r))))
                .flatten();
            let data: Vec<Value> = page
                .iter()
                .map(|r| render_thin(world, r, false, false))
                .collect();
            json!({ "data": data, "next_page_url": next, "previous_page_url": previous })
        })
    };
    respond(body)
}

/// `GET /v2/core/events/{id}`.
pub(crate) fn retrieve(shared: &Shared, id: &str, query: Option<&str>) -> Response {
    if let Some((key, _)) = decode(query).first() {
        return ApiError::parameter_unknown(key).into_response();
    }
    let body = {
        let sim = shared.lock();
        let world = &sim.world;
        listed(world)
            .find(|r| r.thin_id.as_deref() == Some(id))
            .map(|r| render_thin(world, r, true, false))
            .ok_or_else(|| ApiError::v2_not_found(format!("No such event: '{id}'")))
    };
    respond(body)
}

/// The body, marked for payload validation at the newest version with `v2.core.event`:
/// thin events are unversioned.
fn respond(body: Result<Value, ApiError>) -> Response {
    match body {
        Ok(v) => {
            let mut r = Json(v).into_response();
            let at = newest_with("v2.core.event").expect("a vendored spec has v2.core.event");
            r.extensions_mut().insert(RenderedAt(at));
            r
        }
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(q: &str) -> Vec<(String, String)> {
        decode(Some(q))
    }

    #[test]
    fn a_token_round_trips_and_a_tampered_one_is_refused() {
        let q = Query::parse(&pairs(
            "limit=3&types=v1.customer.created&object_id=cus_1&created[gte]=2026-01-01T00:00:00.000Z",
        ))
        .unwrap();
        assert_eq!(q.created[1], Some(1_767_225_600_000));
        let url = q.page_url(Dir::After, "evt_test_1");
        let token = url.strip_prefix("/v2/core/events?page=").unwrap();
        let back = Query::parse(&pairs(&format!("page={token}"))).unwrap();
        assert_eq!(back.cursor, Some((Dir::After, "evt_test_1".to_string())));
        assert_eq!(back.types, q.types);
        for bad in [
            "",
            "zz",
            "7b7d",
            &hex::encode(br#"{"limit":0,"types":[],"object_id":null,"created":[null,null,null,null],"cursor":null}"#),
            &hex::encode(br#"{"limit":5,"types":[],"object_id":null,"created":[null,null,null,null],"cursor":["Sideways","x"]}"#),
        ] {
            let e = Query::parse(&pairs(&format!("page={bad}"))).unwrap_err();
            assert_eq!(e.status, 400, "{bad}");
            assert_eq!(e.code, Some("invalid_page_token"), "{bad}");
        }
    }

    #[test]
    fn types_keys() {
        assert!(is_types_key("types"));
        assert!(is_types_key("types[]"));
        assert!(is_types_key("types[3]"));
        assert!(!is_types_key("types[a]"));
        assert!(!is_types_key("type"));
    }
}
