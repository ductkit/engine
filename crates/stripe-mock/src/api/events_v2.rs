//! `GET /v2/core/events` and `GET /v2/core/events/{id}` (spec 9.4).
//!
//! - Every request runs in the platform's scope for now; `Stripe-Context` selects a connected
//!   account once Connect arrives (Task 21).
//! - Served at every version (T.7); the items' shape follows the request's version (see
//!   `events.rs`), list and retrieve alike. The same events are listed at every version.
//!   Bodies are validated against `v2.core.event` at the newest version that has it.
//! - Listed: the platform's events with a thin twin, newest first by `created` in
//!   milliseconds, ties by timeline ordinal, later first (E.6).
//! - Filters: `types` (exact names, repeated, at most 20), `object_id`,
//!   `created[gt|gte|lt|lte]` (RFC 3339), `limit` (1 to 100, default 10).
//! - Paging by `next_page_url` / `previous_page_url` (E.6), paths of the observed form
//!   `/v2/core/events?page=page_<token>&limit=<n>` followed by the request's filters (T.7).
//!   The opaque token names the cursor; one that does not decode or names no listed event is
//!   400.
//! - A bad parameter value is 400 `invalid_fields` naming the field (T.7); so is a repeated
//!   parameter other than `types` (assumed). A `types` value naming no thin type (unknown,
//!   or snapshot-only) matches nothing (assumed).

use std::cmp::Reverse;

use axum::Json;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::newest_with;
use ductkit_stripe_world::{EventRecord, SimTime, World};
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
/// What every page token starts with (T.7).
const TOKEN_PREFIX: &str = "page_";
/// The names of the `created` bounds, in the order `Query::created` holds them.
const CREATED: [&str; 4] = ["created[gt]", "created[gte]", "created[lt]", "created[lte]"];

/// Which side of the cursor a page lies on.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
enum Dir {
    /// Older than the cursor: the next page.
    After,
    /// Newer than the cursor: the previous page.
    Before,
}

/// What a page token holds: a thin event ID and the side of it the page lies on. The token
/// is `page_` and this as hex-encoded JSON.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PageCursor {
    dir: Dir,
    id: String,
}

impl PageCursor {
    fn token(&self) -> String {
        let json = serde_json::to_vec(self).expect("a cursor serializes");
        format!("{TOKEN_PREFIX}{}", hex::encode(json))
    }

    fn from_token(token: &str) -> Result<PageCursor, ApiError> {
        token
            .strip_prefix(TOKEN_PREFIX)
            .and_then(|hex| hex::decode(hex).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(ApiError::invalid_page_token)
    }
}

/// A list request: its filters, limit and cursor.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Query {
    limit: usize,
    types: Vec<String>,
    object_id: Option<String>,
    /// `created` bounds in milliseconds: `gt`, `gte`, `lt`, `lte`.
    created: [Option<i64>; 4],
    cursor: Option<PageCursor>,
}

impl Query {
    fn parse(pairs: &[(String, String)]) -> Result<Query, ApiError> {
        let mut q = Query {
            limit: DEFAULT_LIMIT,
            types: Vec::new(),
            object_id: None,
            created: [None; 4],
            cursor: None,
        };
        // Every parameter but `types` takes one value; a repeated one is refused rather than
        // read as its first or last value.
        let mut seen = std::collections::BTreeSet::new();
        for (key, value) in pairs {
            if !is_types_key(key) && !seen.insert(key.as_str()) {
                return Err(ApiError::invalid_field(
                    key,
                    "Value must be given only once",
                ));
            }
            match key.as_str() {
                "limit" => q.limit = limit(value)?,
                "page" => q.cursor = Some(PageCursor::from_token(value)?),
                "object_id" => q.object_id = Some(value.clone()),
                k if CREATED.contains(&k) => {
                    let i = CREATED
                        .iter()
                        .position(|c| *c == k)
                        .expect("a created bound");
                    q.created[i] = Some(timestamp(key, value)?);
                }
                k if is_types_key(k) => {
                    if value.is_empty() {
                        return Err(ApiError::invalid_field("types", "Value must not be empty"));
                    }
                    q.types.push(value.clone());
                }
                _ => return Err(ApiError::parameter_unknown(key)),
            }
        }
        if q.types.len() > MAX_TYPES {
            return Err(ApiError::invalid_field(
                "types",
                &format!("At most {MAX_TYPES} types may be given"),
            ));
        }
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

    /// The URL of the page on `dir`'s side of the thin event `id`: the token, the limit, and
    /// the filters needed to continue.
    fn page_url(&self, dir: Dir, id: &str) -> String {
        let token = PageCursor {
            dir,
            id: id.to_string(),
        }
        .token();
        let mut url = format!("{PATH}?page={token}&limit={}", self.limit);
        let mut push = |key: &str, value: &str| {
            url.push('&');
            url.push_str(key);
            url.push('=');
            url.extend(form_urlencoded::byte_serialize(value.as_bytes()));
        };
        for ty in &self.types {
            push("types", ty);
        }
        if let Some(id) = &self.object_id {
            push("object_id", id);
        }
        for (name, bound) in CREATED.iter().zip(self.created) {
            if let Some(ms) = bound {
                push(name, &SimTime(ms).rfc3339_millis());
            }
        }
        url
    }
}

/// `limit`: an integer from 1 to 100.
fn limit(value: &str) -> Result<usize, ApiError> {
    let n: i64 = value
        .parse()
        .map_err(|_| ApiError::invalid_field("limit", "Value must be an integer"))?;
    if n < 1 {
        return Err(ApiError::invalid_field(
            "limit",
            "Value must be greater than 0",
        ));
    }
    if n > MAX_LIMIT as i64 {
        return Err(ApiError::invalid_field(
            "limit",
            &format!("Value must be at most {MAX_LIMIT}"),
        ));
    }
    Ok(n as usize)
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
        .map_err(|_| ApiError::invalid_field(param, "Value must be an RFC 3339 timestamp"))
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
pub(crate) fn list(shared: &Shared, version: ApiVersion, query: Option<&str>) -> Response {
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
            Some(PageCursor { dir, id }) => listed(world)
                .find(|r| r.thin_id.as_deref() == Some(id.as_str()))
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
                .map(|r| render_thin(world, r, true, false, version))
                .collect();
            json!({ "data": data, "next_page_url": next, "previous_page_url": previous })
        })
    };
    respond(body)
}

/// `GET /v2/core/events/{id}`.
pub(crate) fn retrieve(
    shared: &Shared,
    version: ApiVersion,
    id: &str,
    query: Option<&str>,
) -> Response {
    if let Some((key, _)) = decode(query).first() {
        return ApiError::parameter_unknown(key).into_response();
    }
    let body = {
        let sim = shared.lock();
        let world = &sim.world;
        listed(world)
            .find(|r| r.thin_id.as_deref() == Some(id))
            .map(|r| render_thin(world, r, true, false, version))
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
    fn a_page_url_round_trips_and_a_tampered_token_is_refused() {
        let q = Query::parse(&pairs(
            "limit=3&types=v1.customer.created&object_id=cus_1&created[gte]=2026-01-01T00:00:00Z",
        ))
        .unwrap();
        assert_eq!(q.created[1], Some(1_767_225_600_000));
        let url = q.page_url(Dir::After, "evt_test_1");
        assert!(url.starts_with("/v2/core/events?page=page_"), "{url}");
        let query = url.strip_prefix("/v2/core/events?").unwrap();
        let back = Query::parse(&pairs(query)).unwrap();
        assert_eq!(
            back.cursor,
            Some(PageCursor {
                dir: Dir::After,
                id: "evt_test_1".to_string()
            })
        );
        assert_eq!(
            Query {
                cursor: None,
                ..back
            },
            q
        );
        for bad in [
            "".to_string(),
            "page_".to_string(),
            "page_zz".to_string(),
            hex::encode(br#"{"dir":"After","id":"x"}"#),
            format!("page_{}", hex::encode(br#"{"dir":"Sideways","id":"x"}"#)),
            format!("page_{}", hex::encode(br#"{"dir":"After"}"#)),
            format!(
                "page_{}",
                hex::encode(br#"{"dir":"After","id":"x","more":1}"#)
            ),
        ] {
            let e = Query::parse(&pairs(&format!("page={bad}"))).unwrap_err();
            assert_eq!(e.status, 400, "{bad}");
            assert_eq!(e.code, Some("invalid_fields"), "{bad}");
            assert_eq!(e.param.as_deref(), Some("page"), "{bad}");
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
