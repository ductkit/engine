//! The webhook destinations as Stripe lists them (spec 9.5): snapshot destinations as
//! `webhook_endpoint` objects under `/v1/webhook_endpoints`, thin ones as
//! `v2.core.event_destination` objects under `/v2/core/event_destinations`. Read-only, as
//! the whole API is; the handle manages them.
//!
//! - Newest first, in the order added (assumed); v1 pages as every v1 list (`list.rs`), v2 by
//!   page URL as the thin events list (`events_v2.rs`).
//! - A secret is never shown: Stripe returns it only in the create response (the spec's
//!   field descriptions), and the mock has no create endpoint.
//! - v2: the webhook URL only with `include=webhook_endpoint.url`, as the spec describes;
//!   `events_from` in the API's names `self` and `other_accounts` (F.2).
//! - `status` is `disabled` once `disable_after` disabled the destination, until
//!   `enable_destination`; an outage shows nowhere. A disabled event destination's
//!   `status_details` stays null: the spec's disabled reasons (`no_aws_event_source_exists`,
//!   `no_azure_partner_topic_exists`, `user`) have none for repeated failures.

use std::collections::BTreeSet;

use axum::Json;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_schema::generated::acacia::{WebhookEndpoint, WebhookEndpointObject};
use ductkit_stripe_schema::generated::v2::{
    V2CoreEventDestination, V2CoreEventDestinationEventPayload, V2CoreEventDestinationObject,
    V2CoreEventDestinationStatus, V2CoreEventDestinationType,
    V2CoreEventDestinationWebhookEndpoint,
};
use serde_json::{Value, json};

use crate::api::error::ApiError;
use crate::api::events_v2::{
    PageCursor, given_once, page_links, page_url, parse_limit, respond_v2, window,
};
use crate::api::expand;
use crate::api::list::{Paging, cut, decode};
use crate::config::PayloadFormat;
use crate::delivery::Destination;
use crate::handle::Shared;

const V1_PATH: &str = "/v1/webhook_endpoints";
const V2_PATH: &str = "/v2/core/event_destinations";
/// The one `include` value: the URL is redacted otherwise.
const INCLUDE_URL: &str = "webhook_endpoint.url";
const V2_DEFAULT_LIMIT: usize = 10;

/// A snapshot destination as a `webhook_endpoint`: the shape is the same at every version.
fn webhook_endpoint(d: &Destination) -> Value {
    let endpoint = WebhookEndpoint {
        api_version: Some(d.config.api_version.map(|v| v.as_str().to_string())),
        application: Some(None),
        created: d.created.unix_seconds(),
        description: Some(None),
        enabled_events: d.config.enabled_events.clone(),
        id: d.id.clone(),
        livemode: false,
        metadata: Default::default(),
        object: WebhookEndpointObject::WebhookEndpoint,
        secret: None,
        status: if d.faults.disabled {
            "disabled"
        } else {
            "enabled"
        }
        .to_string(),
        url: d.config.url.clone(),
    };
    serde_json::to_value(endpoint).expect("a generated type serializes")
}

/// A thin destination as a `v2.core.event_destination`.
fn event_destination(d: &Destination, include_url: bool) -> Value {
    let events_from = d
        .config
        .events_from()
        .iter()
        .map(|f| match f.as_str() {
            "@self" => "self".to_string(),
            "@accounts" => "other_accounts".to_string(),
            other => unreachable!("a checked events_from holds no {other}"),
        })
        .collect();
    let destination = V2CoreEventDestination {
        amazon_eventbridge: None,
        azure_event_grid: None,
        created: d.created.rfc3339_millis(),
        description: String::new(),
        enabled_events: d.config.enabled_events.clone(),
        event_payload: V2CoreEventDestinationEventPayload::Thin,
        events_from: Some(events_from),
        id: d.id.clone(),
        livemode: false,
        metadata: None,
        name: d.config.name.clone(),
        object: V2CoreEventDestinationObject::V2CoreEventDestination,
        snapshot_api_version: None,
        status: if d.faults.disabled {
            V2CoreEventDestinationStatus::Disabled
        } else {
            V2CoreEventDestinationStatus::Enabled
        },
        status_details: None,
        type_: V2CoreEventDestinationType::WebhookEndpoint,
        updated: d.updated.rfc3339_millis(),
        webhook_endpoint: Some(V2CoreEventDestinationWebhookEndpoint {
            signing_secret: None,
            url: include_url.then(|| d.config.url.clone()),
        }),
    };
    serde_json::to_value(destination).expect("a generated type serializes")
}

/// Refuses `expand[]`: a webhook endpoint has no expandable field.
fn refuse_expand(query: Option<&str>) -> Result<Vec<(String, String)>, ApiError> {
    let (paths, rest) = expand::split(decode(query))?;
    match paths.first() {
        Some(path) => Err(ApiError::invalid_value(
            "expand",
            format!("Invalid expand path: {path}. It is not an expandable field here."),
        )),
        None => Ok(rest),
    }
}

fn missing_endpoint(id: &str, param: &str) -> ApiError {
    ApiError::resource_missing("webhook endpoint", id, param)
}

/// `GET /v1/webhook_endpoints`.
pub(crate) fn list_v1(shared: &Shared, query: Option<&str>) -> Response {
    let parsed = refuse_expand(query).and_then(|rest| {
        let mut paging = Paging::default();
        for (key, value) in &rest {
            if !paging.take(key, value, false)? {
                return Err(ApiError::parameter_unknown(key));
            }
        }
        paging.finish()
    });
    let (limit, cursor, _) = match parsed {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let body = {
        let sim = shared.lock();
        let mut all: Vec<&Destination> = snapshot_destinations(&sim.delivery).collect();
        all.reverse();
        let bound = match &cursor {
            None => Ok(None),
            Some(c) => {
                let (param, id) = c.param_and_id();
                all.iter()
                    .find(|d| d.id == id)
                    .map(|d| Some((c, d.rank())))
                    // 400 on a list (calibration T.25).
                    .ok_or_else(|| ApiError::list_missing("webhook endpoint", id, param))
            }
        };
        bound.map(|bound| {
            let (page, has_more) = cut(all, |d| d.rank(), bound, limit);
            let data: Vec<Value> = page.into_iter().map(webhook_endpoint).collect();
            json!({ "object": "list", "data": data, "has_more": has_more, "url": V1_PATH })
        })
    };
    respond_v1(body)
}

/// `GET /v1/webhook_endpoints/{id}`.
pub(crate) fn retrieve_v1(shared: &Shared, id: &str, query: Option<&str>) -> Response {
    match refuse_expand(query) {
        Ok(rest) => {
            if let Some((key, _)) = rest.first() {
                return ApiError::parameter_unknown(key).into_response();
            }
        }
        Err(e) => return e.into_response(),
    }
    let body = {
        let sim = shared.lock();
        snapshot_destinations(&sim.delivery)
            .find(|d| d.id == id)
            .map(webhook_endpoint)
            // Stripe names the object here, not `id` (calibration T.25).
            .ok_or_else(|| missing_endpoint(id, "webhook_endpoint"))
    };
    respond_v1(body)
}

fn respond_v1(body: Result<Value, ApiError>) -> Response {
    match body {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

fn snapshot_destinations(
    delivery: &crate::delivery::Delivery,
) -> impl Iterator<Item = &Destination> {
    delivery
        .destinations()
        .filter(|d| d.config.payload == PayloadFormat::Snapshot)
}

fn thin_destinations(delivery: &crate::delivery::Delivery) -> impl Iterator<Item = &Destination> {
    delivery
        .destinations()
        .filter(|d| d.config.payload == PayloadFormat::Thin)
}

/// `include`, `include[]` or `include[<index>]`.
fn is_include_key(key: &str) -> bool {
    key == "include"
        || key
            .strip_prefix("include[")
            .and_then(|rest| rest.strip_suffix(']'))
            .is_some_and(|index| index.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `include` asks for the URL; any other value is 400.
fn include(key: &str, value: &str) -> Result<bool, ApiError> {
    if value == INCLUDE_URL {
        Ok(true)
    } else {
        Err(ApiError::invalid_field(
            key.split('[').next().unwrap_or(key),
            &format!("Value must be {INCLUDE_URL}"),
        ))
    }
}

/// `GET /v2/core/event_destinations`.
pub(crate) fn list_v2(shared: &Shared, query: Option<&str>) -> Response {
    let pairs = decode(query);
    let parsed = (|| {
        let mut seen = BTreeSet::new();
        let (mut limit, mut cursor, mut url) = (V2_DEFAULT_LIMIT, None, false);
        for (key, value) in &pairs {
            if !is_include_key(key) {
                given_once(&mut seen, key)?;
            }
            match key.as_str() {
                "limit" => limit = parse_limit(value)?,
                "page" => cursor = Some(PageCursor::from_token(value)?),
                k if is_include_key(k) => url |= include(k, value)?,
                _ => return Err(ApiError::parameter_unknown(key)),
            }
        }
        Ok((limit, cursor, url))
    })();
    let (limit, cursor, include_url) = match parsed {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let body = {
        let sim = shared.lock();
        let mut all: Vec<&Destination> = thin_destinations(&sim.delivery).collect();
        all.reverse();
        let bound = match &cursor {
            None => Ok(None),
            Some(PageCursor { dir, id, .. }) => all
                .iter()
                .find(|d| d.id == *id)
                .map(|d| Some((*dir, d.rank())))
                .ok_or_else(ApiError::invalid_page_token),
        };
        bound.map(|bound| {
            let (start, end) = window(&all, |d| d.rank(), bound, limit);
            let filters: Vec<(&str, String)> = if include_url {
                vec![("include", INCLUDE_URL.to_string())]
            } else {
                Vec::new()
            };
            let (next, previous) = page_links(&all, (start, end), |dir, d| {
                page_url(V2_PATH, dir, &d.id, None, limit, &filters)
            });
            let data: Vec<Value> = all[start..end]
                .iter()
                .map(|d| event_destination(d, include_url))
                .collect();
            json!({ "data": data, "next_page_url": next, "previous_page_url": previous })
        })
    };
    respond_v2(body, "v2.core.event_destination")
}

/// `GET /v2/core/event_destinations/{id}`.
pub(crate) fn retrieve_v2(shared: &Shared, id: &str, query: Option<&str>) -> Response {
    let pairs = decode(query);
    let mut include_url = false;
    for (key, value) in &pairs {
        let taken = if is_include_key(key) {
            include(key, value).map(|u| include_url |= u)
        } else {
            Err(ApiError::parameter_unknown(key))
        };
        if let Err(e) = taken {
            return e.into_response();
        }
    }
    let body = {
        let sim = shared.lock();
        thin_destinations(&sim.delivery)
            .find(|d| d.id == id)
            .map(|d| event_destination(d, include_url))
            .ok_or_else(|| ApiError::v2_not_found(format!("No such event destination: '{id}'")))
    };
    respond_v2(body, "v2.core.event_destination")
}
