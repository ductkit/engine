//! `GET /v2/core/events` and `GET /v2/core/events/{id}` (spec 9.4).
//!
//! - The request's scope is the platform's, or the connected account `Stripe-Context` names
//!   (`Stripe-Account` is ignored on `/v2/`, G.1).
//! - Served at every version (T.7); the items' shape follows the request's version (see
//!   `events.rs`), list and retrieve alike. The same events are listed at every version.
//!   Bodies are validated against `v2.core.event` at the newest version that has it.
//! - Listed: the scope's events with a thin twin that are visible and inside retention
//!   (`event_visibility.rs`), newest first by `created` in milliseconds, ties by timeline
//!   ordinal, later first, or with `events.same_second_shuffle` by a drawn tiebreak (E.6).
//! - Filters: `types` (exact names, repeated, at most 20), `object_id`,
//!   `created[gt|gte|lt|lte]` (RFC 3339), `limit` (1 to 100, default 10).
//! - Paging by `next_page_url` / `previous_page_url` (E.6), paths of the observed form
//!   `/v2/core/events?page=page_<token>&limit=<n>` followed by the request's filters (T.7).
//!   The opaque token names the cursor event and its position in the order; one that does
//!   not decode, names no event listed now (expired, or another scope's) or names it at
//!   another position is 400. The paging helpers are shared with
//!   `GET /v2/core/event_destinations`.
//! - A bad parameter value is 400 `invalid_fields` naming the field (T.7); so is a repeated
//!   parameter other than `types` (assumed). A `types` value naming no thin type (unknown,
//!   or snapshot-only) matches nothing (assumed).

use std::collections::BTreeSet;

use axum::Json;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::newest_with;
use ductkit_stripe_world::{AccountId, EventRecord, SimTime};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::error::ApiError;
use crate::api::gate::RenderedAt;
use crate::api::list::decode;
use crate::api::scope::Scope;
use crate::events::render_thin_api;
use crate::faults::event_visibility::{Api, Key, Listing};
use crate::handle::{Shared, Sim};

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
pub(crate) enum Dir {
    /// Older than the cursor: the next page.
    After,
    /// Newer than the cursor: the previous page.
    Before,
}

/// What a page token holds: the ID of a listed item, the side of it the page lies on, and
/// for a thin event its position in the list's order (`Key`). The token is `page_` and this
/// as hex-encoded JSON.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageCursor {
    pub(crate) dir: Dir,
    pub(crate) id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) key: Option<Key>,
}

impl PageCursor {
    fn token(&self) -> String {
        let json = serde_json::to_vec(self).expect("a cursor serializes");
        format!("{TOKEN_PREFIX}{}", hex::encode(json))
    }

    pub(crate) fn from_token(token: &str) -> Result<PageCursor, ApiError> {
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
        let mut seen = BTreeSet::new();
        for (key, value) in pairs {
            if !is_types_key(key) {
                given_once(&mut seen, key)?;
            }
            match key.as_str() {
                "limit" => q.limit = parse_limit(value)?,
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

    /// The URL of the page on `dir`'s side of the thin event `id`, at `key`: the token, the
    /// limit, and the filters needed to continue.
    fn page_url(&self, dir: Dir, id: &str, key: Key) -> String {
        let mut filters: Vec<(&str, String)> =
            self.types.iter().map(|ty| ("types", ty.clone())).collect();
        if let Some(id) = &self.object_id {
            filters.push(("object_id", id.clone()));
        }
        for (name, bound) in CREATED.iter().zip(self.created) {
            if let Some(ms) = bound {
                filters.push((name, SimTime(ms).rfc3339_millis()));
            }
        }
        page_url(PATH, dir, id, Some(key), self.limit, &filters)
    }
}

/// Refuses a second value of `key`: every v2 list parameter but an array takes one, and a
/// repeated one is refused rather than read as its first or last value.
pub(crate) fn given_once<'a>(seen: &mut BTreeSet<&'a str>, key: &'a str) -> Result<(), ApiError> {
    if seen.insert(key) {
        Ok(())
    } else {
        Err(ApiError::invalid_field(
            key,
            "Value must be given only once",
        ))
    }
}

/// The URL of the page of the list at `path` on `dir`'s side of the item `id` (at `key`, for
/// a thin event): the token, the limit, then `filters` (form-encoded) to continue with.
pub(crate) fn page_url(
    path: &str,
    dir: Dir,
    id: &str,
    key: Option<Key>,
    limit: usize,
    filters: &[(&str, String)],
) -> String {
    let token = PageCursor {
        dir,
        id: id.to_string(),
        key,
    }
    .token();
    let mut url = format!("{path}?page={token}&limit={limit}");
    for (key, value) in filters {
        url.push('&');
        url.push_str(key);
        url.push('=');
        url.extend(form_urlencoded::byte_serialize(value.as_bytes()));
    }
    url
}

/// The page of `listed`, which is newest first (`key` descending), as `start..end`: the
/// first `limit` items without a cursor; with one, the `limit` items on its side of the
/// cursor item, whose key is the bound.
pub(crate) fn window<T, K: Ord>(
    listed: &[T],
    key: impl Fn(&T) -> K,
    cursor: Option<(Dir, K)>,
    limit: usize,
) -> (usize, usize) {
    match cursor {
        None => (0, limit.min(listed.len())),
        Some((Dir::After, bound)) => {
            let start = listed.partition_point(|r| key(r) >= bound);
            (start, (start + limit).min(listed.len()))
        }
        Some((Dir::Before, bound)) => {
            let end = listed.partition_point(|r| key(r) > bound);
            (end.saturating_sub(limit), end)
        }
    }
}

/// `next_page_url` and `previous_page_url` of the page `start..end` of `listed`: `url` of the
/// side of the page's last or first item, where there is more.
pub(crate) fn page_links<T>(
    listed: &[T],
    (start, end): (usize, usize),
    url: impl Fn(Dir, &T) -> String,
) -> (Option<String>, Option<String>) {
    let page = &listed[start..end];
    let next = (end < listed.len())
        .then(|| page.last().map(|r| url(Dir::After, r)))
        .flatten();
    let previous = (start > 0)
        .then(|| page.first().map(|r| url(Dir::Before, r)))
        .flatten();
    (next, previous)
}

/// `limit`: an integer from 1 to 100.
pub(crate) fn parse_limit(value: &str) -> Result<usize, ApiError> {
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

/// The thin events `/v2/core/events` lists in `scope` now (`event_visibility.rs`): with a
/// twin, visible and inside retention. Listing, cursors and retrieve all read through this.
fn listing<'a>(shared: &Shared, sim: &'a Sim, scope: &AccountId) -> Listing<'a> {
    let retention = shared.faults.events_config().retention;
    sim.events.listing(&sim.world, scope, Api::Thin, retention)
}

/// `GET /v2/core/events`.
pub(crate) fn list(
    shared: &Shared,
    version: ApiVersion,
    scope: &Scope,
    query: Option<&str>,
) -> Response {
    let q = match Query::parse(&decode(query)) {
        Ok(q) => q,
        Err(e) => return e.into_response(),
    };
    let body = {
        let sim = shared.lock();
        let world = &sim.world;
        scope.resolve(world).and_then(|scope| {
            let listing = listing(shared, &sim, &scope);
            // The token's event must be listed now, at the position the token names.
            let cursor = match &q.cursor {
                None => None,
                Some(PageCursor { dir, id, key }) => match listing.find(id) {
                    Some((_, at)) if *key == Some(at) => Some((*dir, at)),
                    _ => return Err(ApiError::invalid_page_token()),
                },
            };
            let wanted = |(r, _): &(&EventRecord, Key)| q.matches(r);
            let limit = q.limit;
            // The page, walked from the bound with one more event to tell whether the list
            // goes on that way; the other way, it goes on if any matching event lies past the
            // page's other end (none can without a cursor), found by an early-exit walk.
            let (page, more_older, more_newer): (Vec<(&EventRecord, Key)>, bool, bool) =
                match cursor {
                    None => {
                        let (page, more) = take(listing.older(None).filter(wanted), limit);
                        (page, more, false)
                    }
                    Some((Dir::After, at)) => {
                        let (page, more) = take(listing.older(Some(at)).filter(wanted), limit);
                        let newer = page
                            .first()
                            .is_some_and(|(_, first)| listing.newer(*first).any(|e| wanted(&e)));
                        (page, more, newer)
                    }
                    Some((Dir::Before, at)) => {
                        let (mut page, more) = take(listing.newer(at).filter(wanted), limit);
                        page.reverse();
                        let older = page.last().is_some_and(|(_, last)| {
                            listing.older(Some(*last)).any(|e| wanted(&e))
                        });
                        (page, older, more)
                    }
                };
            let url = |dir, (r, at): &(&EventRecord, Key)| {
                q.page_url(
                    dir,
                    r.thin_id.as_deref().expect("a listed event is thin"),
                    *at,
                )
            };
            let next = page
                .last()
                .filter(|_| more_older)
                .map(|last| url(Dir::After, last));
            let previous = page
                .first()
                .filter(|_| more_newer)
                .map(|first| url(Dir::Before, first));
            let data: Vec<Value> = page
                .iter()
                .map(|(r, _)| render_thin_api(world, r, version, shared.api_version))
                .collect();
            Ok(json!({ "data": data, "next_page_url": next, "previous_page_url": previous }))
        })
    };
    respond(body)
}

/// The first `limit` of `items`, and whether there were more (one more is taken to tell).
fn take<T>(items: impl Iterator<Item = T>, limit: usize) -> (Vec<T>, bool) {
    let mut page: Vec<T> = items.take(limit + 1).collect();
    let has_more = page.len() > limit;
    page.truncate(limit);
    (page, has_more)
}

/// `GET /v2/core/events/{id}`: 404 for an event not listed now (not visible yet, or
/// expired), as for an unknown one.
pub(crate) fn retrieve(
    shared: &Shared,
    version: ApiVersion,
    scope: &Scope,
    id: &str,
    query: Option<&str>,
) -> Response {
    if let Some((key, _)) = decode(query).first() {
        return ApiError::parameter_unknown(key).into_response();
    }
    let body = {
        let sim = shared.lock();
        let world = &sim.world;
        scope.resolve(world).and_then(|scope| {
            listing(shared, &sim, &scope)
                .find(id)
                .map(|(r, _)| render_thin_api(world, r, version, shared.api_version))
                .ok_or_else(|| ApiError::v2_not_found(format!("No such event: '{id}'")))
        })
    };
    respond(body)
}

/// The body, marked for payload validation at the newest version with `v2.core.event`:
/// thin events are unversioned.
fn respond(body: Result<Value, ApiError>) -> Response {
    respond_v2(body, "v2.core.event")
}

/// A `/v2/` body, marked for payload validation at the newest version with `schema`: `/v2/`
/// is served at every version (T.7), the acacia spec having no `/v2/` path.
pub(crate) fn respond_v2(body: Result<Value, ApiError>, schema: &str) -> Response {
    match body {
        Ok(v) => {
            let mut r = Json(v).into_response();
            let at = newest_with(schema).expect("a vendored spec has the schema");
            r.extensions_mut().insert(RenderedAt(at));
            r
        }
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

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
        let key = Key {
            at: 1_767_225_600_123,
            tiebreak: u64::MAX,
            ordinal: 4,
        };
        let url = q.page_url(Dir::After, "evt_test_1", key);
        assert!(url.starts_with("/v2/core/events?page=page_"), "{url}");
        let query = url.strip_prefix("/v2/core/events?").unwrap();
        let back = Query::parse(&pairs(query)).unwrap();
        assert_eq!(
            back.cursor,
            Some(PageCursor {
                dir: Dir::After,
                id: "evt_test_1".to_string(),
                key: Some(key),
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
            format!(
                "page_{}",
                hex::encode(br#"{"dir":"After","id":"x","key":{"at":1}}"#)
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
