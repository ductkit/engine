//! Event projection (spec section 8): each truth-log entry becomes one snapshot
//! event and one thin event, with a hidden `visible_at`.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::engine::{ChangeKind, Scope, StateUpdate};
use crate::rng::{RngStreams, SimRng};
use crate::stripe;
use crate::{Config, EventsConfig, ObjectType, PINNED_API_VERSION, SimTime};

/// Snapshot (v1) or thin (v2) event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EventFormat {
    Snapshot,
    Thin,
}

/// One stored event.
#[derive(Debug, Clone)]
pub(crate) struct EventRecord {
    pub id: String,
    pub format: EventFormat,
    pub event_type: String,
    pub created: SimTime,
    pub visible_at: SimTime,
    pub tiebreak: u64,
    /// Where the event's object lives (`None` is the platform).
    pub scope: Scope,
    /// The Connect label the event carries (`account` / `context`); `None` for the platform.
    pub account: Option<String>,
    pub object_type: ObjectType,
    pub object_id: String,
    pub object_version: u64,
    pub truth_seq: u64,
    /// The full event as served by the API.
    pub payload: Value,
    /// The other format's event ID; empty for a thin-only (`v2.`) event.
    pub pair_id: String,
}

/// Public view of an event for the visibility timeline.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EventInfo {
    pub id: String,
    pub format: EventFormat,
    pub event_type: String,
    pub created: SimTime,
    pub visible_at: SimTime,
    pub object_id: String,
    pub object_version: u64,
    /// The truth-log entry this event was projected from.
    pub truth_seq: u64,
    /// The other format's event ID; empty for a thin-only (`v2.`) event.
    pub pair_id: String,
    /// The Connect label: the account the event is about, `None` for the platform's own.
    /// An Account object's v1 events carry the account here even though its truth-log
    /// entries (`StateUpdate::account`) are platform scope (spec 10.3).
    pub account: Option<String>,
}

impl From<&EventRecord> for EventInfo {
    fn from(r: &EventRecord) -> Self {
        EventInfo {
            id: r.id.clone(),
            format: r.format,
            event_type: r.event_type.clone(),
            created: r.created,
            visible_at: r.visible_at,
            object_id: r.object_id.clone(),
            object_version: r.object_version,
            truth_seq: r.truth_seq,
            pair_id: r.pair_id.clone(),
            account: r.account.clone(),
        }
    }
}

/// All events, in creation order.
#[derive(Debug, Default)]
pub(crate) struct EventStore {
    records: Vec<EventRecord>,
    index: HashMap<String, usize>,
}

impl EventStore {
    pub(crate) fn push(&mut self, r: EventRecord) {
        self.index.insert(r.id.clone(), self.records.len());
        self.records.push(r);
    }

    pub(crate) fn get(&self, id: &str) -> Option<&EventRecord> {
        self.index.get(id).map(|i| &self.records[*i])
    }

    /// Events of `f` that satisfy `keep`, newest `created` first, then tiebreak, then
    /// later insertion first. `keep` runs before the sort, so only the events a request
    /// can see are ordered.
    pub(crate) fn list_order(
        &self,
        f: EventFormat,
        keep: impl Fn(&EventRecord) -> bool,
    ) -> Vec<&EventRecord> {
        let mut v: Vec<(usize, &EventRecord)> = self
            .records
            .iter()
            .enumerate()
            .filter(|(_, r)| r.format == f && keep(r))
            .collect();
        v.sort_by(|(ia, a), (ib, b)| {
            b.created
                .unix_seconds()
                .cmp(&a.created.unix_seconds())
                .then(b.tiebreak.cmp(&a.tiebreak))
                .then(ib.cmp(ia))
        });
        v.into_iter().map(|(_, r)| r).collect()
    }

    /// Whether `r` is visible and still retained at `now`.
    pub(crate) fn is_listed(&self, r: &EventRecord, now: SimTime, retention_ms: i64) -> bool {
        r.visible_at <= now && r.created.0 > now.0.saturating_sub(retention_ms)
    }

    /// Makes every event visible by `now` at the latest.
    pub(crate) fn flush_visibility(&mut self, now: SimTime) {
        for r in &mut self.records {
            r.visible_at = r.visible_at.min(now);
        }
    }

    /// Replaces the `data.object` of the snapshot event `id`: an event announced earlier
    /// in the same instant whose object is the state at the end of it.
    pub(crate) fn set_object(&mut self, id: &str, object: Value) {
        if let Some(i) = self.index.get(id) {
            let mut e: stripe::Event = typed(&self.records[*i].payload);
            e.data.object = to_map(object);
            self.records[*i].payload = to_json(&e);
        }
    }

    pub(crate) fn all(&self) -> &[EventRecord] {
        &self.records
    }
}

/// Whether events of `event_type` carry `previous_attributes` (and thin `changes`), as
/// calibrated against Stripe (calibration D.4): every `*.updated` type, plus the few named
/// state events Stripe sends a diff on. Every other event has none; the diff of the change
/// they announce is on the `*.updated` event sent with them.
pub(crate) fn carries_previous_attributes(event_type: &str) -> bool {
    event_type.ends_with(".updated")
        || matches!(
            event_type,
            "credit_note.voided"
                | "subscription_schedule.canceled"
                | "subscription_schedule.aborted"
                | "transfer.reversed"
                | "charge.refunded"
                | "payment_method.detached"
        )
}

/// Snapshot event types Stripe sends with no thin twin (calibration D.7).
pub(crate) fn snapshot_only(event_type: &str) -> bool {
    matches!(
        event_type,
        "account.application.authorized"
            | "account.application.deauthorized"
            | "payment.created"
            | "invoice.upcoming"
    )
}

/// Whether `event_type` names a thin event with no snapshot twin: it is written with its
/// thin name (`v1.…` or `v2.…`).
pub(crate) fn thin_only(event_type: &str) -> bool {
    event_type.starts_with("v1.") || event_type.starts_with("v2.")
}

/// The thin `related_object` of an event that has no mutation of its own.
#[derive(Debug, Clone)]
pub(crate) struct Related {
    pub id: Option<String>,
    pub type_: String,
    pub url: String,
}

/// An event with no mutation of its own (`invoice.upcoming`, `balance.available`,
/// `capability.updated`, `subscription_schedule.expiring`): `object` is its `data.object`,
/// and it is anchored to the stored object it is about.
#[derive(Debug, Clone)]
pub(crate) struct AdhocEvent {
    pub event_type: String,
    pub object: Value,
    /// The thin twin's `related_object`; `None` for a snapshot-only event.
    pub related: Option<Related>,
    pub anchor_type: ObjectType,
    pub anchor_id: String,
    pub anchor_version: u64,
    pub anchor_seq: u64,
    /// Where the anchor lives.
    pub scope: Scope,
    /// The Connect label the event carries.
    pub label: Option<String>,
}

/// The API request an event is attributed to (calibration D.5, D.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestRef {
    pub id: String,
    pub idempotency_key: String,
}

/// Everything one event pair is built from.
struct Parts {
    at: SimTime,
    scope: Scope,
    label: Option<String>,
    object_type: ObjectType,
    object_id: String,
    object_version: u64,
    truth_seq: u64,
    /// The snapshot type; `None` for a thin-only event.
    snapshot_type: Option<String>,
    /// The thin type and its `related_object`; `None` for a snapshot-only event.
    thin: Option<(String, stripe::V2CoreEventRelatedObject)>,
    object: BTreeMap<String, Value>,
    previous_attributes: Option<BTreeMap<String, Value>>,
    changes: Option<Value>,
    request: Option<RequestRef>,
}

/// Turns truth-log entries into events.
#[derive(Debug)]
pub(crate) struct Projector {
    pub config: EventsConfig,
    pub retention_ms: i64,
    ids: SimRng,
    visibility: SimRng,
    shuffle: SimRng,
    requests: SimRng,
    /// The request of the action instant events were last projected for.
    last_request: Option<((String, SimTime), RequestRef)>,
    /// The platform's own account ID (`api.platform_account`): the root of every `context`.
    pub platform_account: String,
    /// The platform's application, the `data.object` of `account.application.*` events.
    pub application: Option<stripe::Application>,
}

impl Projector {
    pub(crate) fn new(config: &Config, streams: &RngStreams) -> Self {
        Projector {
            config: config.events.clone(),
            retention_ms: config.event_retention.window.ms(),
            ids: streams.stream("events.ids"),
            visibility: streams.stream("events.visibility"),
            shuffle: streams.stream("events.shuffle"),
            requests: streams.stream("events.requests"),
            last_request: None,
            platform_account: config.api.platform_account.clone(),
            application: None,
        }
    }

    /// The request the events of action `action_id` at `at` are attributed to: one request
    /// per action and instant. Draws only when the instant or the action changes.
    pub(crate) fn request_for(&mut self, action_id: &str, at: SimTime) -> RequestRef {
        if let Some((key, r)) = &self.last_request
            && key.0 == action_id
            && key.1 == at
        {
            return r.clone();
        }
        let id = self.requests.id_len("req", 14);
        let hex = |rng: &mut SimRng, n: usize| -> String {
            (0..n)
                .map(|_| char::from_digit(rng.below(16) as u32, 16).expect("a hex digit"))
                .collect()
        };
        let r = &mut self.requests;
        let idempotency_key = format!(
            "{}-{}-{}-{}-{}",
            hex(r, 8),
            hex(r, 4),
            hex(r, 4),
            hex(r, 4),
            hex(r, 12)
        );
        let request = RequestRef {
            id,
            idempotency_key,
        };
        self.last_request = Some(((action_id.to_string(), at), request.clone()));
        request
    }

    /// One event pair per type in `types`, in order: a snapshot type gets its snapshot event
    /// and its thin twin (none for a [`snapshot_only`] type); a [`thin_only`] type its thin
    /// event only. `previous` is the state before the mutation; `request` the API request
    /// that caused it (`None` for a time-driven change). Draws nothing for an empty `types`.
    pub(crate) fn project(
        &mut self,
        u: &StateUpdate,
        previous: Option<&Value>,
        types: &[&str],
        request: Option<&RequestRef>,
    ) -> Vec<(Option<EventRecord>, Option<EventRecord>)> {
        types
            .iter()
            .map(|t| self.project_one(u, previous, t, request))
            .collect()
    }

    fn project_one(
        &mut self,
        u: &StateUpdate,
        previous: Option<&Value>,
        event_type: &str,
        request: Option<&RequestRef>,
    ) -> (Option<EventRecord>, Option<EventRecord>) {
        let thin_only = thin_only(event_type);
        let name = u.object_type.as_str();
        // `data.object` and `previous_attributes` are free-form in the schema, so they stay
        // the stored JSON; the envelope around them is typed.
        let object = match (u.kind, previous) {
            _ if event_type.starts_with("account.application.") => {
                let app = self
                    .application
                    .as_ref()
                    .expect("account events need connect, which creates the application");
                to_map(to_json(app))
            }
            // The last live object, unchanged (no live schema has `deleted`).
            (ChangeKind::Deleted, Some(prev)) => to_map(prev.clone()),
            _ => to_map(u.state.clone()),
        };
        let diff_base = if thin_only {
            event_type.strip_prefix("v1.").unwrap_or(event_type)
        } else {
            event_type
        };
        let (previous_attributes, changes) = match previous {
            Some(prev)
                if !matches!(u.kind, ChangeKind::Created | ChangeKind::Deleted)
                    && carries_previous_attributes(diff_base) =>
            {
                (
                    Some(to_map(previous_attributes(prev, &u.state))),
                    Some(before_after(prev, &u.state)),
                )
            }
            _ => (None, None),
        };
        // The one place an event's Connect label is assigned. An account's own events
        // are labelled with the account, except thin-only `v2.` events, which are
        // platform events. Every other event carries the scope it was recorded in.
        let v2_type = event_type.starts_with("v2.");
        let label: Option<String> = if u.object_type == ObjectType::Account {
            (!v2_type).then(|| u.object_id.clone())
        } else {
            u.account.clone()
        };
        // Thin-only `v2.core.account…` events point at the v2 account resource, which
        // still serves the account after it closes; the v1 URL would not. A bracketed type
        // (`v2.core.account[identity].updated`) names the part to `include`.
        let related = if v2_type && u.object_type == ObjectType::Account {
            let include = event_type
                .split_once('[')
                .and_then(|(_, rest)| rest.split_once(']'))
                .map(|(part, _)| format!("?include={part}"))
                .unwrap_or_default();
            stripe::V2CoreEventRelatedObject {
                id: Some(u.object_id.clone()),
                type_: "v2.core.account".to_string(),
                url: format!("/v2/core/accounts/{}{include}", u.object_id),
            }
        } else if u.object_type == ObjectType::Discount {
            // Calibration D.10: a discount's events name no ID and point at its customer's
            // discount, also for a subscription's discount.
            let customer = match previous.filter(|_| u.kind == ChangeKind::Deleted) {
                Some(prev) => prev["customer"].as_str(),
                None => u.state["customer"].as_str(),
            }
            .unwrap_or_else(|| panic!("discount {} has no customer", u.object_id));
            stripe::V2CoreEventRelatedObject {
                id: None,
                type_: name.to_string(),
                url: format!("/v1/customers/{customer}/discount"),
            }
        } else {
            stripe::V2CoreEventRelatedObject {
                id: Some(u.object_id.clone()),
                type_: name.to_string(),
                // A child of an account lives in that account's scope, so its URL nests
                // under the scope's account.
                url: u
                    .object_type
                    .api_path(&u.object_id)
                    .or_else(|| {
                        u.account
                            .as_deref()
                            .and_then(|a| u.object_type.sub_path(a, &u.object_id))
                    })
                    .unwrap_or_else(|| {
                        panic!("{} has no API path, so it cannot announce events", name)
                    }),
            }
        };
        let thin_type = if thin_only {
            event_type.to_string()
        } else {
            format!("v1.{event_type}")
        };
        self.build(Parts {
            at: u.at,
            scope: u.account.clone(),
            label,
            object_type: u.object_type,
            object_id: u.object_id.clone(),
            object_version: u.version,
            truth_seq: u.seq,
            snapshot_type: (!thin_only).then(|| event_type.to_string()),
            thin: (!snapshot_only(event_type)).then_some((thin_type, related)),
            object,
            previous_attributes,
            changes,
            request: request.cloned(),
        })
    }

    /// The event pair of an event with no mutation of its own.
    pub(crate) fn project_adhoc(
        &mut self,
        at: SimTime,
        e: AdhocEvent,
        request: Option<&RequestRef>,
    ) -> (Option<EventRecord>, Option<EventRecord>) {
        let thin = e.related.map(|r| {
            (
                format!("v1.{}", e.event_type),
                stripe::V2CoreEventRelatedObject {
                    id: r.id,
                    type_: r.type_,
                    url: r.url,
                },
            )
        });
        self.build(Parts {
            at,
            scope: e.scope,
            label: e.label,
            object_type: e.anchor_type,
            object_id: e.anchor_id,
            object_version: e.anchor_version,
            truth_seq: e.anchor_seq,
            snapshot_type: Some(e.event_type),
            thin,
            object: to_map(e.object),
            previous_attributes: None,
            changes: None,
            request: request.cloned(),
        })
    }

    fn build(&mut self, p: Parts) -> (Option<EventRecord>, Option<EventRecord>) {
        let snapshot_id = p
            .snapshot_type
            .as_ref()
            .map(|_| self.ids.id_len("evt", 24))
            .unwrap_or_default();
        let thin_id = p
            .thin
            .as_ref()
            .map(|_| self.ids.id_len("evt_test", 46))
            .unwrap_or_default();
        let mut lag = self.visibility.sample_ms(&self.config.visibility_lag);
        let tail = &self.config.late_tail;
        if self.visibility.chance(tail.probability) {
            lag = lag.saturating_add(self.visibility.uniform_ms(tail.min.ms(), tail.max.ms()));
        }
        let visible_at = p.at.plus_ms(lag);
        let tiebreak = if self.config.same_second_shuffle {
            self.shuffle.next_u64()
        } else {
            0
        };
        // Calibration D.6: as the API serves it, a connected account's `context` is the path
        // `{platform}/{account}`; a delivery carries the bare account ID instead (see
        // `delivered_snapshot` and `thin_notification`). The platform's own snapshot events
        // have no `account` and no `context` (neither is nullable in the schema).
        let path = p
            .label
            .as_ref()
            .map(|a| format!("{}/{a}", self.platform_account));
        let record = |id: &str, pair: &str, format, event_type: String, payload| EventRecord {
            id: id.to_string(),
            format,
            event_type,
            created: p.at,
            visible_at,
            tiebreak,
            scope: p.scope.clone(),
            account: p.label.clone(),
            object_type: p.object_type,
            object_id: p.object_id.clone(),
            object_version: p.object_version,
            truth_seq: p.truth_seq,
            payload,
            pair_id: pair.to_string(),
        };
        let snapshot = p.snapshot_type.as_ref().map(|snapshot_type| {
            // `request`: the API request of an API-caused change; `id` and
            // `idempotency_key` are `null` for a time-driven one (calibration D.5).
            let request = stripe::NotificationEventRequest {
                id: Some(p.request.as_ref().map(|r| r.id.clone())),
                idempotency_key: Some(p.request.as_ref().map(|r| r.idempotency_key.clone())),
            };
            let payload = to_json(&stripe::Event {
                account: p.label.clone(),
                api_version: Some(Some(PINNED_API_VERSION.to_string())),
                context: path.clone(),
                created: p.at.unix_seconds(),
                data: stripe::NotificationEventData {
                    object: p.object.clone(),
                    previous_attributes: p.previous_attributes.clone(),
                },
                id: snapshot_id.clone(),
                livemode: false,
                object: stripe::EventObject::Event,
                pending_webhooks: 0,
                request: Some(Some(request)),
                type_: snapshot_type.clone(),
            });
            record(
                &snapshot_id,
                &thin_id,
                EventFormat::Snapshot,
                snapshot_type.clone(),
                payload,
            )
        });
        let thin = p.thin.as_ref().map(|(thin_type, related)| {
            // Calibration D.8, D.9: the full thin event has the platform's own account as
            // the `context` of a platform event, and a `reason` naming the request of an
            // API-caused change. Stripe sends `changes` and `data` as `null` when it has
            // none; the pinned schema does not allow `null` there, so they are absent.
            let payload = to_json(&stripe::V2CoreEvent {
                changes: p.changes.clone(),
                // A platform `v2.` event (an account's own events) has no context
                // (calibration D.11); a platform `v1.` one names the platform (D.9).
                context: path.clone().or_else(|| {
                    (!thin_type.starts_with("v2.")).then(|| self.platform_account.clone())
                }),
                created: p.at.to_string(),
                data: None,
                id: thin_id.clone(),
                livemode: false,
                object: stripe::V2CoreEventObject::V2CoreEvent,
                reason: p.request.as_ref().map(|r| stripe::V2CoreEventReason {
                    request: Some(stripe::V2CoreEventReasonRequest {
                        id: r.id.clone(),
                        idempotency_key: r.idempotency_key.clone(),
                    }),
                    type_: stripe::V2CoreEventReasonType::Request,
                }),
                related_object: Some(related.clone()),
                snapshot_event: p.snapshot_type.as_ref().map(|_| snapshot_id.clone()),
                type_: thin_type.clone(),
            });
            record(
                &thin_id,
                &snapshot_id,
                EventFormat::Thin,
                thin_type.clone(),
                payload,
            )
        });
        (snapshot, thin)
    }
}

/// Old values of changed top-level keys; object values are diffed one level deep,
/// with `null` for keys that did not exist before.
pub(crate) fn previous_attributes(old: &Value, new: &Value) -> Value {
    let (Some(o), Some(n)) = (old.as_object(), new.as_object()) else {
        return json!({});
    };
    let mut out = Map::new();
    for (k, nv) in n {
        let ov = o.get(k).unwrap_or(&Value::Null);
        if ov == nv {
            continue;
        }
        match (ov.as_object(), nv.as_object()) {
            (Some(oi), Some(ni)) => {
                let mut inner = Map::new();
                for key in ni.keys().chain(oi.keys()) {
                    if oi.get(key) != ni.get(key) && !inner.contains_key(key) {
                        inner.insert(key.clone(), oi.get(key).cloned().unwrap_or(Value::Null));
                    }
                }
                out.insert(k.clone(), Value::Object(inner));
            }
            _ => {
                out.insert(k.clone(), ov.clone());
            }
        }
    }
    Value::Object(out)
}

/// `{"before": {...}, "after": {...}}` over changed top-level keys.
fn before_after(old: &Value, new: &Value) -> Value {
    let (Some(o), Some(n)) = (old.as_object(), new.as_object()) else {
        return Value::Null;
    };
    let mut before = Map::new();
    let mut after = Map::new();
    for (k, nv) in n {
        let ov = o.get(k).unwrap_or(&Value::Null);
        if ov != nv {
            before.insert(k.clone(), ov.clone());
            after.insert(k.clone(), nv.clone());
        }
    }
    json!({"before": before, "after": after})
}

fn to_json(v: &impl Serialize) -> Value {
    serde_json::to_value(v).expect("an event serializes")
}

/// A JSON object as the map the generated free-form fields hold.
fn to_map(v: Value) -> BTreeMap<String, Value> {
    match v {
        Value::Object(m) => m.into_iter().collect(),
        other => panic!("an event's object is a JSON object, not {other}"),
    }
}

/// A stored event payload as its generated type; a payload that does not deserialize is a
/// bug in the mock.
fn typed<T: DeserializeOwned>(payload: &Value) -> T {
    serde_path_to_error::deserialize(payload).unwrap_or_else(|e| {
        panic!(
            "stored event is not a valid event at {}: {}",
            e.path(),
            e.inner()
        )
    })
}

/// A snapshot event as the API serves it: its stored payload with `pending_webhooks` now.
pub(crate) fn with_pending_webhooks(payload: &Value, pending: usize) -> Value {
    let mut e: stripe::Event = typed(payload);
    e.pending_webhooks = pending as i64;
    to_json(&e)
}

/// A snapshot event as delivered: like [`with_pending_webhooks`], with the bare account ID
/// as the `context` of a connected account's event (calibration F.1).
pub(crate) fn delivered_snapshot(payload: &Value, pending: usize) -> Value {
    let mut e: stripe::Event = typed(payload);
    e.pending_webhooks = pending as i64;
    e.context = e.account.clone();
    to_json(&e)
}

/// The thin event as delivered: the full event without `snapshot_event`, `changes` and
/// `data`, and with the bare account ID as the `context` of a connected account's event
/// (`account`; none for the platform's own, calibration F.2).
pub(crate) fn thin_notification(full: &Value, account: Option<&str>) -> Value {
    let mut e: stripe::V2CoreEvent = typed(full);
    e.snapshot_event = None;
    e.changes = None;
    e.data = None;
    e.context = account.map(str::to_string);
    to_json(&e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::rng::RngStreams;
    use crate::{Config, ObjectType, SimTime};
    use serde_json::json;

    fn engine_with(toml: &str) -> Engine {
        let c = Config::from_toml_str(toml).unwrap();
        Engine::new(SimTime(1_767_225_600_000), &c, &RngStreams::new(c.seed))
    }

    fn cust(id: &str) -> Value {
        json!({"id": id, "object": "customer", "created": 1767225600, "email": "a@example.com", "metadata": {"tier": "gold"}})
    }

    #[test]
    fn every_mutation_yields_a_pair() {
        let mut e = engine_with("");
        let c = e.begin_action("t");
        let u = e.create_raw(
            ObjectType::Customer,
            "cus_1".into(),
            cust("cus_1"),
            c,
            &["customer.created"],
        );
        assert_eq!((u.events.snapshot.len(), u.events.thin.len()), (1, 1));
        let s = e.events().get(&u.events.snapshot[0]).unwrap();
        let t = e.events().get(&u.events.thin[0]).unwrap();
        assert_eq!(
            (s.event_type.as_str(), t.event_type.as_str()),
            ("customer.created", "v1.customer.created")
        );
        assert!(s.id.starts_with("evt_") && s.id.len() == 28 && t.id.starts_with("evt_test_"));
        assert_eq!(s.payload["api_version"], "2026-11-18.endive");
        assert_eq!(s.payload["created"], 1767225600);
        assert_eq!(s.payload["data"]["object"]["id"], "cus_1");
        assert!(s.payload["data"].get("previous_attributes").is_none());
        assert_eq!(t.payload["created"], "2026-01-01T00:00:00.000Z");
        assert_eq!(t.payload["snapshot_event"], s.id.as_str());
        assert_eq!(
            t.payload["related_object"],
            json!({"id": "cus_1", "type": "customer", "url": "/v1/customers/cus_1"})
        );
        assert_eq!((s.visible_at, s.tiebreak), (t.visible_at, t.tiebreak));
    }

    #[test]
    fn update_has_previous_attributes_and_changes() {
        let mut e = engine_with("");
        let c = e.begin_action("t");
        e.create_raw(
            ObjectType::Customer,
            "cus_1".into(),
            cust("cus_1"),
            c.clone(),
            &["customer.created"],
        );
        let u = e
            .update_raw(
                ObjectType::Customer,
                "cus_1",
                |v| {
                    v["email"] = json!("b@example.com");
                    v["metadata"]["plan"] = json!("pro");
                },
                c,
                ChangeKind::Updated,
                &["customer.updated"],
            )
            .unwrap()
            .unwrap();
        let s = e.events().get(&u.events.snapshot[0]).unwrap();
        assert_eq!(
            s.payload["data"]["previous_attributes"],
            json!({"email": "a@example.com", "metadata": {"plan": null}})
        );
        let t = e.events().get(&u.events.thin[0]).unwrap();
        assert_eq!(t.payload["changes"]["before"]["email"], "a@example.com");
        assert_eq!(t.payload["changes"]["after"]["email"], "b@example.com");
    }

    #[test]
    fn delete_event_carries_full_last_state() {
        let mut e = engine_with("");
        let c = e.begin_action("t");
        e.create_raw(
            ObjectType::Customer,
            "cus_1".into(),
            cust("cus_1"),
            c.clone(),
            &["customer.created"],
        );
        let u = e
            .delete(
                ObjectType::Customer,
                "cus_1",
                &json!({"id": "cus_1", "object": "customer", "deleted": true}),
                c,
                &["customer.deleted"],
            )
            .unwrap();
        let s = e.events().get(&u.events.snapshot[0]).unwrap();
        assert_eq!(s.event_type, "customer.deleted");
        assert_eq!(s.payload["data"]["object"]["email"], "a@example.com");
        assert!(s.payload["data"]["object"].get("deleted").is_none());
    }

    #[test]
    fn visibility_lag_and_listing_window() {
        let mut e = engine_with(
            "[events]\nvisibility_lag = { distribution = \"fixed\", ms = 5000 }\n[event_retention]\nwindow = \"1h\"",
        );
        let c = e.begin_action("t");
        let u = e.create_raw(
            ObjectType::Customer,
            "cus_1".into(),
            cust("cus_1"),
            c,
            &["customer.created"],
        );
        let r = e.events().get(&u.events.snapshot[0]).unwrap().clone();
        assert_eq!(r.visible_at, r.created.plus_ms(5000));
        let ret = e.retention_ms();
        assert!(!e.events().is_listed(&r, r.created.plus_ms(4999), ret));
        assert!(e.events().is_listed(&r, r.created.plus_ms(5000), ret));
        assert!(!e.events().is_listed(&r, r.created.plus_ms(3_600_000), ret));
    }

    #[test]
    fn thin_notification_strips_full_fields() {
        let full = json!({
            "id": "evt_test_1", "object": "v2.core.event", "type": "v1.customer.updated",
            "created": "2026-01-01T00:00:00.000Z", "livemode": false,
            "related_object": {"id": "cus_1", "type": "customer", "url": "/v1/customers/cus_1"},
            "snapshot_event": "evt_1", "changes": {"before": {}, "after": {}}, "data": {},
        });
        let mut want = full.clone();
        for k in ["snapshot_event", "changes", "data"] {
            want.as_object_mut().unwrap().remove(k);
        }
        assert_eq!(thin_notification(&full, None), want);
        // A connected account's delivery carries the bare account ID as its context.
        let mut connected = full.clone();
        connected["context"] = json!("acct_platform/acct_1");
        want["context"] = json!("acct_1");
        assert_eq!(thin_notification(&connected, Some("acct_1")), want);
    }

    #[test]
    fn platform_events_omit_what_they_lack() {
        let mut e = engine_with("");
        let c = e.begin_action("t");
        let u = e.create_raw(
            ObjectType::Customer,
            "cus_1".into(),
            cust("cus_1"),
            c,
            &["customer.created"],
        );
        // Calibration D.8, D.9: a full thin event has the platform's own account as its
        // context; an API-caused one names its request. `changes` and `data` are absent
        // when there are none (Stripe's `null` is not allowed by the pinned schema).
        let t = &e.events().get(&u.events.thin[0]).unwrap().payload;
        assert!(t.get("changes").is_none() && t.get("data").is_none());
        crate::stripe::check_payload(t).unwrap();
        assert_eq!(t["context"], e.projector.platform_account.as_str());
        assert_eq!(t["reason"]["type"], "request");
        let s = &e.events().get(&u.events.snapshot[0]).unwrap().payload;
        for absent in ["account", "context"] {
            assert!(s.get(absent).is_none(), "{absent}");
        }
        // Calibration D.5: `req_` plus 14 characters, shared by the snapshot and thin event.
        let request = s["request"]["id"].as_str().unwrap();
        assert!(
            request.starts_with("req_") && request.len() == 18,
            "{request}"
        );
        assert_eq!(t["reason"]["request"]["id"], request);
        assert_eq!(
            t["reason"]["request"]["idempotency_key"],
            s["request"]["idempotency_key"]
        );
        assert_eq!(with_pending_webhooks(s, 3)["pending_webhooks"], 3);
        // The delivered thin notification of a platform event has no context.
        assert!(thin_notification(t, None).get("context").is_none());
    }

    #[test]
    fn time_driven_events_name_no_request() {
        let mut e = engine_with("");
        let c = e.begin_action("t");
        let u = e.automatically(|e| {
            e.create_raw(
                ObjectType::Customer,
                "cus_1".into(),
                cust("cus_1"),
                c,
                &["customer.created"],
            )
        });
        let s = &e.events().get(&u.events.snapshot[0]).unwrap().payload;
        assert_eq!(s["request"], json!({"id": null, "idempotency_key": null}));
        let t = &e.events().get(&u.events.thin[0]).unwrap().payload;
        assert!(t.get("reason").is_none());
    }

    #[test]
    fn one_request_per_action_instant() {
        let mut e = engine_with("");
        let request = |e: &Engine, u: &crate::StateUpdate| {
            e.events().get(&u.events.snapshot[0]).unwrap().payload["request"]["id"].clone()
        };
        let c = e.begin_action("t");
        let a = e.create_raw(
            ObjectType::Customer,
            "cus_1".into(),
            cust("cus_1"),
            c.clone(),
            &["customer.created"],
        );
        let b = e.create_raw(
            ObjectType::Customer,
            "cus_2".into(),
            cust("cus_2"),
            c,
            &["customer.created"],
        );
        assert_eq!(request(&e, &a), request(&e, &b));
        let c = e.begin_action("t");
        let d = e.create_raw(
            ObjectType::Customer,
            "cus_3".into(),
            cust("cus_3"),
            c,
            &["customer.created"],
        );
        assert_ne!(request(&e, &a), request(&e, &d));
    }

    #[test]
    fn only_updated_types_carry_previous_attributes() {
        for (t, carries) in [
            ("customer.updated", true),
            ("invoice.updated", true),
            ("charge.dispute.updated", true),
            ("credit_note.voided", true),
            ("subscription_schedule.canceled", true),
            ("subscription_schedule.aborted", true),
            ("transfer.reversed", true),
            ("charge.refunded", true),
            ("payment_method.detached", true),
            ("invoice.paid", false),
            ("invoice.finalized", false),
            ("payment_intent.succeeded", false),
            ("charge.succeeded", false),
            ("payout.paid", false),
            ("customer.subscription.deleted", false),
            ("payment_method.attached", false),
        ] {
            assert_eq!(carries_previous_attributes(t), carries, "{t}");
        }
        assert!(snapshot_only("payment.created") && snapshot_only("invoice.upcoming"));
        assert!(!snapshot_only("invoice.created"));
        assert!(thin_only("v1.invoice.line_item_added") && thin_only("v2.core.account.created"));
        assert!(!thin_only("invoice.created"));
    }

    #[test]
    fn unannounced_mutation_has_no_events() {
        let mut e = engine_with("");
        let c = e.begin_action("t");
        let u = e.create_raw(
            ObjectType::SubscriptionItem,
            "si_1".into(),
            json!({"id": "si_1", "object": "subscription_item", "created": 1767225600}),
            c,
            &[],
        );
        assert_eq!(u.events, crate::engine::EventRefs::default());
        assert!(e.events().all().is_empty());
    }

    #[test]
    fn two_types_two_pairs() {
        let mut e = engine_with("");
        let c = e.begin_action("t");
        e.create_raw(
            ObjectType::Invoice,
            "in_x".into(),
            json!({"id": "in_x", "object": "invoice", "created": 1767225600, "status": "open"}),
            c.clone(),
            &["invoice.created"],
        );
        let u = e
            .update_raw(
                ObjectType::Invoice,
                "in_x",
                |v| v["status"] = json!("paid"),
                c,
                ChangeKind::StateChanged,
                &["invoice.updated", "invoice.paid"],
            )
            .unwrap()
            .unwrap();
        assert_eq!((u.events.snapshot.len(), u.events.thin.len()), (2, 2));
        assert_eq!(u.kind, ChangeKind::StateChanged);
        let types: Vec<String> = u
            .events
            .thin
            .iter()
            .map(|id| e.events().get(id).unwrap().event_type.clone())
            .collect();
        assert_eq!(types, ["v1.invoice.updated", "v1.invoice.paid"]);
        // Calibration D.4: the diff is on `invoice.updated`; the named event has none.
        let updated = e.events().get(&u.events.snapshot[0]).unwrap();
        assert_eq!(
            updated.payload["data"]["previous_attributes"],
            json!({"status": "open"})
        );
        let paid = e.events().get(&u.events.snapshot[1]).unwrap();
        assert!(paid.payload["data"].get("previous_attributes").is_none());
        assert_eq!(paid.payload["data"]["object"]["status"], "paid");
        let thin_paid = e.events().get(&u.events.thin[1]).unwrap();
        assert!(thin_paid.payload.get("changes").is_none());
        let t = e.events().get(&u.events.thin[0]).unwrap();
        assert_eq!(t.payload["changes"]["before"]["status"], "open");
        assert_eq!(t.payload["related_object"]["url"], "/v1/invoices/in_x");
        assert_eq!(t.payload["related_object"]["type"], "invoice");
    }

    #[test]
    fn discount_related_object_is_the_customers_discount() {
        let mut e = engine_with("");
        let c = e.begin_action("t");
        let on_sub = e.create_raw(
            ObjectType::Discount,
            "di_1".into(),
            json!({"id": "di_1", "object": "discount", "customer": "cus_1",
                   "subscription": "sub_1", "start": 1767225600}),
            c.clone(),
            &["customer.discount.created"],
        );
        let on_customer = e.create_raw(
            ObjectType::Discount,
            "di_2".into(),
            json!({"id": "di_2", "object": "discount", "customer": "cus_1",
                   "subscription": null, "start": 1767225600}),
            c,
            &["customer.discount.created"],
        );
        let t = e.events().get(&on_sub.events.thin[0]).unwrap();
        assert_eq!(t.event_type, "v1.customer.discount.created");
        // Calibration D.10: no ID (the pinned schema has no `null` for it, so it is
        // absent), and the customer's discount URL also for a subscription's discount.
        let want = json!({"type": "discount", "url": "/v1/customers/cus_1/discount"});
        assert_eq!(t.payload["related_object"], want);
        let t = e.events().get(&on_customer.events.thin[0]).unwrap();
        assert_eq!(t.payload["related_object"], want);
    }

    #[test]
    fn subscription_related_object() {
        let mut e = engine_with("");
        let c = e.begin_action("t");
        let u = e.create_raw(
            ObjectType::Subscription,
            "sub_1".into(),
            json!({"id": "sub_1", "object": "subscription", "created": 1767225600}),
            c,
            &["customer.subscription.created"],
        );
        let t = e.events().get(&u.events.thin[0]).unwrap();
        assert_eq!(t.event_type, "v1.customer.subscription.created");
        assert_eq!(
            t.payload["related_object"]["url"],
            "/v1/subscriptions/sub_1"
        );
    }
}
