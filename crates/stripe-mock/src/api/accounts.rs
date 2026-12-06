//! `GET /v2/core/accounts` and `GET /v2/core/accounts/{id}` (spec section 5.4).
//!
//! `/v1/accounts` is an ordinary resource (`resources::ACCOUNTS`). Both read the
//! platform's Account objects through a [`View`], so stale reads apply.

use std::sync::Arc;

use axum::extract::{Path, RawQuery, State};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};

use crate::api::events_v2::{decode_token, encode_token};
use crate::api::list::decode;
use crate::api::resources::{View, stale_at};
use crate::api::{ApiError, RequestScope};
use crate::control::ControlOp;
use crate::engine::store::StoredObject;
use crate::engine::{ChangeKind, StateUpdate};
use crate::handle::{Shared, Sim};
use crate::model::account::{self, AccountMeta};
use crate::stripe;
use crate::{AccountApi, Configuration, ObjectType};
use serde_json::Value;

/// Filters and cursor, carried inside the opaque page token.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Query {
    limit: usize,
    closed: bool,
    applied_configurations: Vec<String>,
    /// `"after"` or `"before"`, with `cursor`.
    dir: Option<String>,
    cursor: Option<String>,
}

fn bad(message: impl Into<String>, code: &'static str, param: &str) -> ApiError {
    ApiError::bad_request(message, Some(code), Some(param))
}

fn parse_query(pairs: Vec<(String, String)>) -> Result<Query, ApiError> {
    if let Some((_, token)) = pairs.iter().find(|(k, _)| k == "page") {
        if pairs.len() > 1 {
            return Err(ApiError::bad_request(
                "page cannot be combined with other parameters",
                None,
                Some("page"),
            ));
        }
        return decode_token(token);
    }
    let mut q = Query {
        limit: 10,
        ..Query::default()
    };
    for (key, value) in pairs {
        match key.as_str() {
            "limit" => {
                // Calibration J.1: `/v2/core/accounts` allows a `limit` up to 20.
                q.limit = value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=20).contains(n))
                    .ok_or_else(|| {
                        bad(
                            "limit must be an integer between 1 and 20.",
                            "parameter_invalid_integer",
                            "limit",
                        )
                    })?;
            }
            "closed" => {
                q.closed = match value.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => {
                        return Err(bad(
                            "Invalid boolean: closed",
                            "parameter_invalid_boolean",
                            "closed",
                        ));
                    }
                };
            }
            "applied_configurations" => {
                for name in value.split(',').filter(|n| !n.is_empty()) {
                    if ![
                        Configuration::Customer,
                        Configuration::Merchant,
                        Configuration::Recipient,
                    ]
                    .iter()
                    .any(|c| c.as_str() == name)
                    {
                        return Err(bad(
                            format!("Invalid configuration: {name}"),
                            "parameter_invalid",
                            "applied_configurations",
                        ));
                    }
                    q.applied_configurations.push(name.to_string());
                }
            }
            _ => {
                return Err(bad(
                    format!("Received unknown parameter: {key}"),
                    "parameter_unknown",
                    &key,
                ));
            }
        }
    }
    Ok(q)
}

fn page_url(q: &Query, dir: &str, cursor: &str) -> String {
    let token = Query {
        dir: Some(dir.to_string()),
        cursor: Some(cursor.to_string()),
        ..q.clone()
    };
    format!("/v2/core/accounts?page={}", encode_token(&token))
}

/// The version of `o` this view shows, and whether the account is closed in it. A
/// closed (disconnected) account shows its last live version.
fn live_version<'a>(view: &View<'a>, o: &'a StoredObject) -> Option<(&'a StateUpdate, bool)> {
    let shown = view.state(o)?;
    if shown.kind != ChangeKind::Deleted {
        return Some((shown, false));
    }
    let log = view.engine.log();
    let last = o
        .versions
        .iter()
        .rev()
        .map(|&pos| &log[pos])
        .find(|u| u.kind != ChangeKind::Deleted)?;
    Some((last, true))
}

fn no_such(id: &str) -> ApiError {
    ApiError::v2_not_found(format!("No such account: '{id}'"))
}

/// `GET /v2/core/accounts`.
pub(crate) async fn list_v2(
    State(shared): State<Arc<Shared>>,
    Extension(RequestScope(scope)): Extension<RequestScope>,
    RawQuery(query): RawQuery,
) -> Result<Json<stripe::V2List<stripe::V2CoreAccount>>, ApiError> {
    let q = parse_query(decode(query))?;
    let mut sim = shared.lock();
    // A write during pagination runs before the view is taken, so this page sees it.
    if q.cursor.is_some() && sim.api.pagination_write() {
        // Journalled first, so a replay runs the same write at the same time.
        sim.record(ControlOp::PaginationWrite {
            account: scope.clone(),
            object_type: ObjectType::Account,
        });
        let Sim {
            engine, generators, ..
        } = &mut *sim;
        generators.pagination_write(&scope, ObjectType::Account, engine);
    }
    let at = stale_at(&mut sim);
    let view = View {
        engine: &sim.engine,
        at,
        scope,
        page_size: sim.generators.nested_list_page_size(),
    };
    // Every account in list order; `item` is set for those this view shows and the
    // filters keep. The cursor is located among all accounts, so it survives the
    // account closing or the view predating it.
    type Item<'a> = (&'a StateUpdate, &'a AccountMeta, bool);
    let mut entries: Vec<(&str, Option<Item>)> = Vec::new();
    for o in view.store().list_order(ObjectType::Account) {
        let id = o.latest.object_id.as_str();
        let item = match (live_version(&view, o), view.engine.account_meta(id)) {
            // Calibration J.1, G.3: an account made through the v1 API is not in the v2
            // list, and under an account's context the list is empty.
            (Some(_), Some(meta)) if meta.api == AccountApi::V1 || view.scope.is_some() => None,
            (Some((u, closed)), Some(meta)) => {
                let configured = q.applied_configurations.is_empty()
                    || meta
                        .configurations
                        .iter()
                        .any(|c| q.applied_configurations.iter().any(|w| w == c.as_str()));
                (closed == q.closed && configured).then_some((u, meta, closed))
            }
            _ => None,
        };
        entries.push((id, item));
    }
    let pos = match q.cursor.as_deref() {
        None => None,
        Some(c) => Some(entries.iter().position(|(id, _)| *id == c).ok_or_else(|| {
            bad(
                format!("No such account: '{c}'"),
                "resource_missing",
                "page",
            )
        })?),
    };
    let kept = |range: std::ops::Range<usize>| -> Vec<usize> {
        range.filter(|i| entries[*i].1.is_some()).collect()
    };
    let n = entries.len();
    let picked: Vec<usize> = match (q.dir.as_deref(), pos) {
        (Some("before"), Some(p)) => {
            let before = kept(0..p);
            before[before.len().saturating_sub(q.limit)..].to_vec()
        }
        (Some(_), Some(p)) => kept(p + 1..n).into_iter().take(q.limit).collect(),
        _ => kept(0..n).into_iter().take(q.limit).collect(),
    };
    let page: Vec<(&StateUpdate, &AccountMeta, bool)> =
        picked.iter().filter_map(|i| entries[*i].1).collect();
    let next = picked
        .last()
        .filter(|last| !kept(**last + 1..n).is_empty())
        .map(|last| page_url(&q, "after", entries[*last].0));
    let previous = picked
        .first()
        .filter(|first| !kept(0..**first).is_empty())
        .map(|first| page_url(&q, "before", entries[*first].0));
    let data: Vec<stripe::V2CoreAccount> = page
        .iter()
        .map(|(u, meta, closed)| account::v2_view(&account::from_state(&u.state), meta, *closed))
        .collect();
    Ok(Json(stripe::V2List {
        data,
        next_page_url: next,
        previous_page_url: previous,
    }))
}

/// `GET /v2/core/accounts/{id}`. A closed account is still served, with `closed: true`.
pub(crate) async fn retrieve_v2(
    State(shared): State<Arc<Shared>>,
    Extension(RequestScope(scope)): Extension<RequestScope>,
    Path(id): Path<String>,
) -> Result<Json<stripe::V2CoreAccount>, ApiError> {
    let mut sim = shared.lock();
    let at = stale_at(&mut sim);
    let view = View {
        engine: &sim.engine,
        at,
        scope,
        page_size: sim.generators.nested_list_page_size(),
    };
    if view.scope.is_some() {
        return Err(no_such(&id));
    }
    let (u, closed) = view
        .store()
        .get(ObjectType::Account, &id)
        .and_then(|o| live_version(&view, o))
        .ok_or_else(|| no_such(&id))?;
    let meta = view.engine.account_meta(&id).ok_or_else(|| no_such(&id))?;
    // Calibration J.1, I.5: an account made through the v1 API is not readable through
    // v2: while connected it is "not yet compatible", once removed permission is denied.
    if meta.api == AccountApi::V1 {
        return Err(if closed {
            ApiError {
                status: axum::http::StatusCode::FORBIDDEN,
                ..ApiError::bad_request("Permission denied.", Some("permission_denied"), None)
            }
        } else {
            ApiError::bad_request(
                format!(
                    "We are in progress of making account '{id}' available in the v2 API. Please try again shortly."
                ),
                Some("account_not_yet_compatible_with_v2"),
                None,
            )
        });
    }
    Ok(Json(account::v2_view(
        &account::from_state(&u.state),
        meta,
        closed,
    )))
}

/// The platform account's creation time: a fixed instant, so the object is deterministic.
const PLATFORM_CREATED: i64 = 1_767_225_600;

/// `GET /v1/account`: the calling account. Without a scope header that is the platform,
/// rendered as a Standard-like account with fixed content under the configured ID; with
/// one it is that connected account, as `GET /v1/accounts/{id}` shows it. Draws no RNG and
/// writes nothing, so a connected read is always current (no stale reads).
pub(crate) async fn retrieve_self(
    State(shared): State<Arc<Shared>>,
    Extension(RequestScope(scope)): Extension<RequestScope>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sim = shared.lock();
    let Some(id) = scope else {
        let content = account::AccountContent {
            name: "Platform Mock".to_string(),
            email: "platform@example.com".to_string(),
            metadata: Default::default(),
        };
        let platform = account::v1_account(
            &sim.api.config().platform_account,
            account::AccountKind::Standard,
            PLATFORM_CREATED,
            &content,
        );
        return Ok(Json(
            serde_json::to_value(platform).expect("account renders"),
        ));
    };
    crate::api::ensure_connected(&sim.engine, &Some(id.clone()))?;
    let view = View {
        engine: &sim.engine,
        at: None,
        scope: None,
        page_size: sim.generators.nested_list_page_size(),
    };
    view.visible(ObjectType::Account, &id)
        .map(Json)
        .ok_or_else(|| ApiError::account_invalid(&id))
}

/// `GET /v1/balance`: the balance of the request's scope (the platform's without a scope
/// header), per currency. Always current: it is computed, not a stored object.
pub(crate) async fn balance(
    State(shared): State<Arc<Shared>>,
    Extension(RequestScope(scope)): Extension<RequestScope>,
) -> Result<Json<stripe::Balance>, ApiError> {
    let sim = shared.lock();
    crate::api::ensure_connected(&sim.engine, &scope)?;
    Ok(Json(sim.engine.balance(&scope)))
}

/// The capabilities of the connected account `id`, from its `capabilities` map, in name
/// order. `requested_at` is the account's creation.
fn capabilities_of(sim: &Sim, id: &str) -> Result<Vec<stripe::Capability>, ApiError> {
    let state = sim
        .engine
        .scope_store(&None)
        .get(ObjectType::Account, id)
        .filter(|o| !o.deleted)
        .map(|o| &o.latest.state)
        .ok_or_else(|| ApiError::account_invalid(id))?;
    let created = state["created"].as_i64().unwrap_or_default();
    Ok(state["capabilities"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, _)| account::capability(id, name, created))
        .collect())
}

fn capability_list(account: &str, url: String, data: Vec<stripe::Capability>) -> Json<Value> {
    let _ = account;
    Json(crate::api::resources::v1_list(
        url,
        false,
        data.into_iter()
            .map(|c| serde_json::to_value(c).expect("a capability serializes"))
            .collect(),
    ))
}

fn one_capability(
    data: Vec<stripe::Capability>,
    cid: &str,
) -> Result<Json<stripe::Capability>, ApiError> {
    data.into_iter()
        .find(|c| c.id == cid)
        .map(Json)
        .ok_or_else(|| ApiError {
            param: Some("capability".to_string()),
            code: Some("resource_missing"),
            ..ApiError::not_found(format!("No such capability: '{cid}'"))
        })
}

/// `GET /v1/accounts/{id}/capabilities`.
pub(crate) async fn capabilities(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let sim = shared.lock();
    let data = capabilities_of(&sim, &id)?;
    Ok(capability_list(
        &id,
        format!("/v1/accounts/{id}/capabilities"),
        data,
    ))
}

/// `GET /v1/accounts/{id}/capabilities/{capability}`.
pub(crate) async fn capability(
    State(shared): State<Arc<Shared>>,
    Path((id, cid)): Path<(String, String)>,
) -> Result<Json<stripe::Capability>, ApiError> {
    let sim = shared.lock();
    one_capability(capabilities_of(&sim, &id)?, &cid)
}

/// The capabilities of the calling account: the connected account of the scope header,
/// or the platform itself, which has the same two as every mock account.
fn own(sim: &Sim, scope: &Option<String>) -> Result<(String, Vec<stripe::Capability>), ApiError> {
    match scope {
        Some(id) => Ok((id.clone(), capabilities_of(sim, id)?)),
        None => {
            let id = sim.api.config().platform_account.clone();
            let data = account::CAPABILITIES
                .iter()
                .map(|c| account::capability(&id, c, PLATFORM_CREATED))
                .collect();
            Ok((id, data))
        }
    }
}

/// `GET /v1/account/capabilities`, the URL a `v1.capability.updated` thin event names.
pub(crate) async fn own_capabilities(
    State(shared): State<Arc<Shared>>,
    Extension(RequestScope(scope)): Extension<RequestScope>,
) -> Result<Json<Value>, ApiError> {
    let sim = shared.lock();
    let (id, data) = own(&sim, &scope)?;
    Ok(capability_list(
        &id,
        "/v1/account/capabilities".to_string(),
        data,
    ))
}

/// `GET /v1/account/capabilities/{capability}`.
pub(crate) async fn own_capability(
    State(shared): State<Arc<Shared>>,
    Extension(RequestScope(scope)): Extension<RequestScope>,
    Path(cid): Path<String>,
) -> Result<Json<stripe::Capability>, ApiError> {
    let sim = shared.lock();
    one_capability(own(&sim, &scope)?.1, &cid)
}
