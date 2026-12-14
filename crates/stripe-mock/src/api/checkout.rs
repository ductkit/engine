//! `GET /v1/checkout/sessions/{id}/line_items`: the line items of a Checkout session.
//!
//! The items are no objects of the registry, so this route is not a registry sub-list. It
//! pages the session's items in the order of the lines, oldest first. A cursor names an
//! item of the session; any other ID is 400 `resource_missing`, "No such lineitem". A
//! session that the view does not see is 404 `resource_missing` on `session`, but a cursor
//! is judged first: with a cursor, an unknown session is 400 on the cursor (calibration
//! T.28). The items never change after the session opens, so no pagination write applies.

use axum::Json;
use axum::response::{IntoResponse, Response};
use ductkit_stripe_world::checkout_line_items;
use serde_json::{Value, json};

use crate::api::error::ApiError;
use crate::api::expand;
use crate::api::gate::Served;
use crate::api::list::{Cursor, Paging, cut, decode};
use crate::faults::{RequestFaults, reading};
use crate::handle::Shared;

/// The route's path, as the specs name it.
pub(crate) const PATH: &str = "/v1/checkout/sessions/{id}/line_items";

/// The noun of an item in Stripe's "No such …" message (calibration T.28).
const ITEM_NOUN: &str = "lineitem";

/// One page of the line items of the session `session`: `limit`, `starting_after`,
/// `ending_before` and `expand[]` (`data.price` and the paths below it, `data.discounts`
/// and `data.taxes`).
pub(crate) fn line_items(
    shared: &Shared,
    served: Served,
    request: &RequestFaults,
    session: &str,
    path: &str,
    query: Option<&str>,
) -> Response {
    let body = (|| {
        let (paths, rest) = expand::split(decode(query))?;
        let each = expand::line_items_tree(&paths)?;
        let mut paging = Paging::default();
        for (key, value) in &rest {
            if !paging.take(key, value, false)? {
                return Err(ApiError::parameter_unknown(key));
            }
        }
        let (limit, cursor, _) = paging.finish()?;
        let mut sim = shared.lock();
        let read = reading(shared, &mut sim.world, &served, request, None)?;
        let view = read.view();
        let Some(items) = checkout_line_items(&view, session, &each) else {
            // The cursor is judged first (T.28): it names no item of a session that is not.
            return Err(match &cursor {
                Some(c) => {
                    let (param, id) = c.param_and_id();
                    ApiError::list_missing(ITEM_NOUN, id, param)
                }
                None => ApiError::resource_missing("checkout session", session, "session"),
            });
        };
        let (data, has_more) = page(items, cursor.as_ref(), limit)?;
        Ok(json!({ "object": "list", "data": data, "has_more": has_more, "url": path }))
    })();
    match body {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    }
}

/// One page of `items` (in the order of the lines) after or before the cursor's item, and
/// `has_more`. A cursor that names no item of `items` is 400 `resource_missing`.
fn page(
    items: Vec<Value>,
    cursor: Option<&Cursor>,
    limit: usize,
) -> Result<(Vec<Value>, bool), ApiError> {
    // `cut` takes the list in descending key order: oldest first is the position negated.
    let bound = match cursor {
        None => None,
        Some(c) => {
            let (param, id) = c.param_and_id();
            let at = items
                .iter()
                .position(|item| item["id"] == id)
                .ok_or_else(|| ApiError::list_missing(ITEM_NOUN, id, param))?;
            Some((c, -(at as i64)))
        }
    };
    let indexed: Vec<(i64, Value)> = items
        .into_iter()
        .enumerate()
        .map(|(i, item)| (-(i as i64), item))
        .collect();
    let (page, has_more) = cut(indexed, |(key, _)| *key, bound, limit);
    Ok((page.into_iter().map(|(_, item)| item).collect(), has_more))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    fn items(n: usize) -> Vec<Value> {
        (0..n).map(|i| json!({ "id": format!("li_{i}") })).collect()
    }

    fn ids(page: &[Value]) -> Vec<&str> {
        page.iter().map(|i| i["id"].as_str().unwrap()).collect()
    }

    #[test]
    fn pages_follow_the_order_of_the_lines() {
        let (p, more) = page(items(5), None, 2).unwrap();
        assert_eq!((ids(&p), more), (vec!["li_0", "li_1"], true));
        let after = Cursor::StartingAfter("li_1".into());
        let (p, more) = page(items(5), Some(&after), 2).unwrap();
        assert_eq!((ids(&p), more), (vec!["li_2", "li_3"], true));
        let after = Cursor::StartingAfter("li_3".into());
        let (p, more) = page(items(5), Some(&after), 2).unwrap();
        assert_eq!((ids(&p), more), (vec!["li_4"], false));
        let before = Cursor::EndingBefore("li_4".into());
        let (p, more) = page(items(5), Some(&before), 2).unwrap();
        assert_eq!((ids(&p), more), (vec!["li_2", "li_3"], true));
        let before = Cursor::EndingBefore("li_1".into());
        let (p, more) = page(items(5), Some(&before), 2).unwrap();
        assert_eq!((ids(&p), more), (vec!["li_0"], false));
    }

    #[test]
    fn a_cursor_naming_no_item_is_resource_missing() {
        let after = Cursor::StartingAfter("li_9".into());
        let e = page(items(2), Some(&after), 10).unwrap_err();
        assert_eq!(e.status, 400);
        assert_eq!(e.code, Some("resource_missing"));
        assert_eq!(e.param.as_deref(), Some("starting_after"));
    }
}
