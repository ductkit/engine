//! Event list pages, v1 and v2, read as hints.

use chrono::{SecondsFormat, TimeZone, Utc};
use ductkit_core::{AccountId, EventHint, EventPage, EventStream, EventsRequest};
use serde_json::Value;

/// The path and query of one events page.
pub(crate) fn query(req: &EventsRequest) -> (&'static str, Vec<(String, String)>) {
    match req.stream {
        EventStream::V1 => {
            let mut q = vec![("limit".to_string(), req.limit.to_string())];
            if let Some(t) = req.created_gte {
                q.push(("created[gte]".into(), t.timestamp().to_string()));
            }
            if let Some(c) = &req.cursor {
                q.push(("starting_after".into(), c.clone()));
            }
            ("/v1/events", q)
        }
        EventStream::V2 => {
            // A later page's token carries the filters; v2 takes it alone.
            let q = match &req.cursor {
                Some(token) => vec![("page".to_string(), token.clone())],
                None => {
                    let mut q = vec![("limit".to_string(), req.limit.to_string())];
                    if let Some(t) = req.created_gte {
                        q.push((
                            "created[gte]".into(),
                            t.to_rfc3339_opts(SecondsFormat::Millis, true),
                        ));
                    }
                    q
                }
            };
            ("/v2/core/events", q)
        }
    }
}

/// Reads an events page. `Err` names what is missing or malformed.
pub(crate) fn page(stream: EventStream, body: &Value) -> Result<EventPage, String> {
    let data = body["data"].as_array().ok_or("no `data` array")?;
    let mut events = Vec::with_capacity(data.len());
    for e in data {
        if let Some(hint) = hint(stream, e)? {
            events.push(hint);
        }
    }
    let next_cursor = match stream {
        EventStream::V1 => {
            if body["has_more"].as_bool().ok_or("no `has_more`")? {
                let last = data.last().ok_or("`has_more` on an empty page")?;
                Some(str_field(last, "id")?.to_string())
            } else {
                None
            }
        }
        EventStream::V2 => match &body["next_page_url"] {
            Value::Null => None,
            Value::String(url) => Some(page_token(url).ok_or("no `page` in `next_page_url`")?),
            _ => return Err("`next_page_url` is not a string".into()),
        },
    };
    Ok(EventPage {
        events,
        next_cursor,
    })
}

/// The hint of one event, or `None` for an event about no object.
fn hint(stream: EventStream, e: &Value) -> Result<Option<EventHint>, String> {
    let event_id = str_field(e, "id")?.to_string();
    let event_type = str_field(e, "type")?.to_string();
    let (object, account, created) = match stream {
        EventStream::V1 => {
            let secs = e["created"]
                .as_i64()
                .ok_or("event `created` is not an integer")?;
            let created = Utc
                .timestamp_opt(secs, 0)
                .single()
                .ok_or("event `created` is out of range")?;
            (&e["data"]["object"], &e["account"], created)
        }
        EventStream::V2 => {
            let created = e["created"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .ok_or("event `created` is not RFC 3339")?
                .with_timezone(&Utc);
            (&e["related_object"], &e["context"], created)
        }
    };
    let type_key = match stream {
        EventStream::V1 => "object",
        EventStream::V2 => "type",
    };
    let (Some(object), Some(object_id)) = (object[type_key].as_str(), object["id"].as_str()) else {
        return Ok(None);
    };
    let account = account
        .as_str()
        .filter(|a| !a.is_empty())
        .map(|a| AccountId(a.to_string()));
    Ok(Some(EventHint {
        event_id,
        created,
        event_type,
        object: object.to_string(),
        object_id: object_id.to_string(),
        account,
    }))
}

fn str_field<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v[key].as_str().ok_or_else(|| format!("no `{key}` string"))
}

/// The `page` query parameter of a v2 `next_page_url`.
fn page_token(url: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "page")
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn v1_hints_come_from_data_object() {
        let body = json!({"object": "list", "has_more": true, "data": [
            {"id": "evt_1", "type": "customer.updated", "created": 1767225600,
             "account": "acct_x", "data": {"object": {"id": "cus_1", "object": "customer"}}},
        ]});
        let p = page(EventStream::V1, &body).unwrap();
        assert_eq!(p.next_cursor.as_deref(), Some("evt_1"));
        let h = &p.events[0];
        assert_eq!(
            (h.object.as_str(), h.object_id.as_str()),
            ("customer", "cus_1")
        );
        assert_eq!(h.account, Some(AccountId("acct_x".into())));
        assert_eq!(h.created.timestamp(), 1767225600);
    }

    #[test]
    fn v2_hints_come_from_related_object_and_skip_events_without_one() {
        let body = json!({"data": [
            {"id": "evt_a", "type": "v1.customer.created", "created": "2026-01-01T00:00:00.250Z",
             "context": "acct_y", "related_object": {"id": "cus_2", "type": "customer", "url": "/v1/customers/cus_2"}},
            {"id": "evt_b", "type": "v2.core.account.updated", "created": "2026-01-01T00:00:01.000Z"},
        ], "next_page_url": "/v2/core/events?page=abc%3D", "previous_page_url": null});
        let p = page(EventStream::V2, &body).unwrap();
        assert_eq!(p.next_cursor.as_deref(), Some("abc="));
        assert_eq!(p.events.len(), 1);
        assert_eq!(p.events[0].object_id, "cus_2");
        assert_eq!(p.events[0].account, Some(AccountId("acct_y".into())));
        assert_eq!(p.events[0].created.timestamp_subsec_millis(), 250);
    }

    #[test]
    fn a_later_v2_page_sends_the_token_alone() {
        let req = EventsRequest {
            scope: ductkit_core::Scope::Platform,
            stream: EventStream::V2,
            created_gte: Some(Utc.timestamp_opt(1767225600, 0).unwrap()),
            cursor: Some("tok".into()),
            limit: 5,
        };
        assert_eq!(query(&req).1, vec![("page".to_string(), "tok".to_string())]);
        let first = EventsRequest {
            cursor: None,
            ..req
        };
        assert_eq!(
            query(&first).1,
            vec![
                ("limit".to_string(), "5".to_string()),
                (
                    "created[gte]".to_string(),
                    "2026-01-01T00:00:00.000Z".to_string()
                ),
            ]
        );
    }

    #[test]
    fn malformed_pages_are_errors_not_panics() {
        for body in [
            json!(null),
            json!({"data": "x"}),
            json!({"data": [{"id": 1}], "has_more": false}),
            json!({"data": [], "has_more": true}),
            json!({"data": [{"id": "e", "type": "t", "created": "nope"}], "has_more": false}),
            json!({"data": [{"id": "e", "type": "t", "created": i64::MAX}], "has_more": false}),
        ] {
            assert!(page(EventStream::V1, &body).is_err(), "{body}");
        }
        for body in [
            json!({"data": [], "next_page_url": "/v2/core/events"}),
            json!({"data": [], "next_page_url": 3}),
            json!({"data": [{"id": "e", "type": "t", "created": 5}]}),
        ] {
            assert!(page(EventStream::V2, &body).is_err(), "{body}");
        }
    }
}
