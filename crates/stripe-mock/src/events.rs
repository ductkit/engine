//! Snapshot events (spec 8.2, 9.3). The world stores an event as a reference into the truth;
//! it is rendered here when it is served, at the version it is served at.
//!
//! - `data.object`: the subject as of the end of the emitting step (D.2); a deleted subject
//!   renders its last live state, with no `deleted` flag (D.1).
//! - `data.previous_attributes`: only on `*.updated` and `charge.refunded` (D.4), the subject
//!   before the emitting step (a subject the step created: before the emitting write),
//!   diffed one level deep against `data.object` (D.3).
//! - `request`: the step's request ID for a request-caused event, both `null` for a
//!   time-caused one (D.5). `context`, at the versions whose event schema has it: the
//!   platform's account ID for the platform's events, with no `account` (T.4); for a
//!   connected account's, `{platform}/{account}`, with `account` its ID (D.6).
//! - `account.application.*`: `data.object` is the platform's application (A.35).
//!
//! Thin events (spec 9.4): the twin of each snapshot event whose type has one
//! (`EventRecord::thin`), built from `generated::v2` with no object data:
//!
//! - `id`: the record's `thin_id` (`evt_test_`, 55 characters, E.8); `type`: `v1.` and the
//!   snapshot type (D.7); `created`: the snapshot's time in RFC 3339 with milliseconds (D.8);
//! - `context`: as the snapshot event's (D.6, D.9); in a delivered notification, the bare
//!   ID of the event's account (F.1);
//! - `related_object {id, type, url}`: the subject, its descriptor's `object` and its
//!   retrieve path (D.8);
//! - `reason`: for a request-caused event, `{request: {id, idempotency_key: ""}, type:
//!   request}` (D.8, T.7: the mock's requests send no idempotency key).
//!
//! As the API serves it (both endpoints, T.7), the shape depends on the request's version,
//! in this key order: `id`, `object`, `changes: null` (from dahlia), `context`, `created`,
//! `data: null`, `reason` (`null` for a time-caused event), `related_object`,
//! `snapshot_event` (from endive), `type`, `livemode`. The nulls are a reviewed allowance of
//! the validator. A delivered notification carries what D.8 read: `id`, `object`, `type`,
//! `created`, `livemode`, `context`, `related_object`, and `reason` for a request-caused one.

use std::collections::BTreeSet;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::v2::{
    V2CoreEvent, V2CoreEventObject, V2CoreEventReason, V2CoreEventReasonRequest,
    V2CoreEventReasonType, V2CoreEventRelatedObject,
};
use ductkit_stripe_schema::spec::{event_types, schema_fields};
use ductkit_stripe_world::{
    AccountId, EventRecord, ExpandTree, Found, ObjectKey, ObjectType, Origin, REGISTRY, SimTime,
    Subject, World, descriptor, has_thin_twin, render, render_application, render_upcoming,
};
use serde_json::{Map, Value, json};

use crate::faults::event_visibility::EventIndex;

/// One event of the timeline, for tests that check what a consumer could see when.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct EventInfo {
    /// The snapshot event's ID.
    pub id: String,
    /// The thin twin's ID; `None` for a snapshot-only event.
    pub thin_id: Option<String>,
    pub ty: String,
    pub scope: AccountId,
    pub created: SimTime,
    /// When the event is first listed: `created` plus its visibility lag and late tail, as
    /// stored under the event settings in force when it was created.
    pub visible_at: SimTime,
    /// The subject, for an event about an object.
    pub object: Option<ObjectKey>,
    /// The truth `seq` the payload shows the subject as of.
    pub seq: u64,
}

impl EventInfo {
    pub(crate) fn of(rec: &EventRecord, visible_at: SimTime) -> EventInfo {
        EventInfo {
            id: rec.id.clone(),
            thin_id: rec.thin_id.clone(),
            ty: rec.ty.to_string(),
            scope: rec.scope.clone(),
            created: rec.created,
            visible_at,
            object: match &rec.subject {
                Subject::Object(key) => Some(key.clone()),
                Subject::UpcomingInvoice { .. } | Subject::Application => None,
            },
            seq: rec.seq,
        }
    }
}

/// Whether the event can be served at `version`: the version's event enum has its type and
/// the version has its subject's object type. Otherwise it is neither listed nor
/// retrievable at that version (the truth reads guard types the same way).
pub(crate) fn served_at(rec: &EventRecord, version: ApiVersion) -> bool {
    event_types(version).iter().any(|t| t == rec.ty)
        && has_subject(&rec.subject, version, |ty| descriptor(ty).since)
}

/// Whether `version` has the subject's object type, the first version of each type read
/// from `since`.
fn has_subject(
    subject: &Subject,
    version: ApiVersion,
    since: impl Fn(ObjectType) -> ApiVersion,
) -> bool {
    match subject {
        Subject::Object(key) => since(key.ty) <= version,
        Subject::UpcomingInvoice { .. } => since(ObjectType::Invoice) <= version,
        // The application is no object type of the registry.
        Subject::Application => true,
    }
}

/// Whether events of `ty` carry `previous_attributes` (D.4): `*.updated`, and the named
/// state events Stripe sends a diff on that the mock emits.
fn carries_previous_attributes(ty: &str) -> bool {
    ty.ends_with(".updated") || ty == "charge.refunded"
}

/// The URL of the object a thin event relates to: its retrieve path, or for a child with
/// none (the invoice line item) its parent's, followed up the parents (Assumed: no type
/// without a retrieve path has events yet, so no thin event has shown one).
fn related_url(world: &World, key: &ObjectKey) -> String {
    let mut key = key.clone();
    loop {
        let d = descriptor(key.ty);
        if let Some(path) = d.retrieve {
            return path.replace("{id}", &key.id);
        }
        key = world.parent_of(&key).unwrap_or_else(|| {
            panic!("{} {} has no retrieve path and no parent", d.object, key.id)
        });
    }
}

/// The snapshot event as served at `version`.
pub(crate) fn render_snapshot(
    world: &World,
    rec: &EventRecord,
    version: ApiVersion,
    pending_webhooks: u64,
) -> Value {
    // The subject's key, if it is an object, and the rendered `data.object`.
    let (key, object) = match &rec.subject {
        Subject::Object(key) => {
            let object = render_object(world, key, version, rec.seq).unwrap_or_else(|| {
                panic!("{key:?} does not exist as of its event's seq {}", rec.seq)
            });
            (Some(key), object)
        }
        // A preview of the subscription's next invoice, as of the event: no ID, and no
        // previous attributes (its type is no `*.updated`).
        Subject::UpcomingInvoice { subscription } => {
            let view = world.view(rec.scope.clone(), version, rec.seq);
            let object = render_upcoming(&view, subscription).unwrap_or_else(|| {
                panic!(
                    "{subscription} has no invoice to preview as of seq {}",
                    rec.seq
                )
            });
            (None, object)
        }
        // The platform's application, the same at every version (A.35).
        Subject::Application => (None, render_application(version)),
    };
    let mut data = Map::new();
    if let Some(key) = key
        && carries_previous_attributes(rec.ty)
    {
        let write_seq = rec
            .write_seq
            .unwrap_or_else(|| panic!("a {} event has an emitting write", rec.ty));
        // The subject before the emitting step, so that an earlier write of the step (to the
        // subject, or to what it is derived from) shows as changed. A subject the step itself
        // created has no such state: then the version before the emitting write.
        let before = render_object(world, key, version, rec.before_seq)
            .or_else(|| render_object(world, key, version, write_seq - 1))
            .unwrap_or_else(|| panic!("{key:?} does not exist before its {} write", rec.ty));
        data.insert(
            "previous_attributes".into(),
            previous_attributes(&before, &object),
        );
    }
    data.insert("object".into(), object);
    let request = match rec.origin {
        Origin::Request => json!({"id": rec.request_id, "idempotency_key": null}),
        Origin::Time => json!({"id": null, "idempotency_key": null}),
    };
    let mut event = json!({
        "id": rec.id,
        "object": "event",
        "api_version": version.as_str(),
        "created": rec.created.unix_seconds(),
        "data": data,
        "livemode": false,
        "pending_webhooks": pending_webhooks,
        "request": request,
        "type": rec.ty,
    });
    // A connected account's event names it (D.6); the platform's has no `account` (T.4).
    if rec.scope != *world.platform() {
        event["account"] = json!(rec.scope.as_str());
    }
    if has_context(version) {
        event["context"] = json!(context_path(world, &rec.scope));
    }
    event
}

/// An event's `context` as the API lists it: the platform's ID for the platform's events
/// (T.4, D.9), `{platform}/{account}` for a connected account's (D.6).
fn context_path(world: &World, scope: &AccountId) -> String {
    if scope == world.platform() {
        scope.as_str().to_string()
    } else {
        format!("{}/{}", world.platform().as_str(), scope.as_str())
    }
}

/// Whether the version's event schema has `context` (`2025-02-24.acacia` has not).
fn has_context(version: ApiVersion) -> bool {
    schema_fields(version, "event")
        .iter()
        .any(|f| f.name == "context")
}

/// The object rendered at `version` as of truth `seq` `as_of`, unexpanded; a deleted one as
/// its last state. `None` if it did not exist yet.
fn render_object(world: &World, key: &ObjectKey, version: ApiVersion, as_of: u64) -> Option<Value> {
    let view = world.view(key.scope.clone(), version, as_of);
    let (Found::Live(obj) | Found::Deleted(obj)) = view.find(key.ty, &key.id)?;
    Some(render(&view, &obj, &ExpandTree::default()))
}

/// What changed from `old` to `new` (D.3), for each top-level key of either: an equal value
/// is left out; where both are objects, the old object's differing keys, and `null` for a
/// key only the new one has; otherwise the old value, `null` where the old object lacked
/// the key.
pub(crate) fn previous_attributes(old: &Value, new: &Value) -> Value {
    let empty = Map::new();
    let o = old.as_object().unwrap_or(&empty);
    let n = new.as_object().unwrap_or(&empty);
    let mut out = Map::new();
    for k in n.keys().chain(o.keys()) {
        if out.contains_key(k) {
            continue;
        }
        let (ov, nv) = (o.get(k), n.get(k));
        if ov == nv {
            continue;
        }
        let prev = match (ov, nv) {
            (Some(Value::Object(oi)), Some(Value::Object(ni))) => {
                let mut inner = Map::new();
                for ik in ni.keys().chain(oi.keys()) {
                    if oi.get(ik) != ni.get(ik) && !inner.contains_key(ik) {
                        inner.insert(ik.clone(), oi.get(ik).cloned().unwrap_or(Value::Null));
                    }
                }
                Value::Object(inner)
            }
            (ov, _) => ov.cloned().unwrap_or(Value::Null),
        };
        out.insert(k.clone(), prev);
    }
    Value::Object(out)
}

/// The keys of a thin event as the API serves it, in Stripe's order, each with the first
/// version that has it (T.7).
const API_KEYS: &[(&str, ApiVersion)] = &[
    ("id", ApiVersion::Acacia),
    ("object", ApiVersion::Acacia),
    ("changes", ApiVersion::Dahlia),
    ("context", ApiVersion::Acacia),
    ("created", ApiVersion::Acacia),
    ("data", ApiVersion::Acacia),
    ("reason", ApiVersion::Acacia),
    ("related_object", ApiVersion::Acacia),
    ("snapshot_event", ApiVersion::Endive),
    ("type", ApiVersion::Acacia),
    ("livemode", ApiVersion::Acacia),
];

/// The keys of a delivered notification (D.8); `reason` only for a request-caused event.
const NOTIFICATION_KEYS: &[&str] = &[
    "id",
    "object",
    "type",
    "created",
    "livemode",
    "context",
    "related_object",
    "reason",
];

/// The thin twin of `rec`. `full`: as the API serves it at `version` (list and retrieve
/// alike, T.7); otherwise the notification a webhook delivery carries (D.8), whatever
/// `version`. `delivery`: rendered for a webhook delivery, whose `context` differs for a
/// connected account (F.1); the platform's is the same.
pub(crate) fn render_thin(
    world: &World,
    rec: &EventRecord,
    full: bool,
    delivery: bool,
    version: ApiVersion,
) -> Value {
    let id = rec
        .thin_id
        .clone()
        .unwrap_or_else(|| panic!("a {} event has no thin twin", rec.ty));
    let key = match &rec.subject {
        Subject::Object(key) => key,
        // Their types are snapshot-only (spec 5.4), so they have no `thin_id`.
        Subject::UpcomingInvoice { .. } | Subject::Application => {
            unreachable!("a {} event has no thin twin", rec.ty)
        }
    };
    let d = descriptor(key.ty);
    let url = related_url(world, key);
    let reason = match rec.origin {
        Origin::Request => Some(V2CoreEventReason {
            request: Some(V2CoreEventReasonRequest {
                id: rec
                    .request_id
                    .clone()
                    .unwrap_or_else(|| panic!("a request-caused {} event has a request", rec.ty)),
                // A string, never null: `""` when the request sent none (T.7).
                idempotency_key: String::new(),
            }),
            type_: V2CoreEventReasonType::Request,
        }),
        Origin::Time => None,
    };
    // The newest shape; each rendering takes its keys from it.
    let event = V2CoreEvent {
        changes: None,
        context: thin_context(world, &rec.scope, delivery),
        created: rec.created.rfc3339_millis(),
        data: None,
        id,
        livemode: false,
        object: V2CoreEventObject::V2CoreEvent,
        reason,
        related_object: Some(V2CoreEventRelatedObject {
            id: Some(key.id.clone()),
            type_: d.object.to_string(),
            url,
        }),
        snapshot_event: Some(rec.id.clone()),
        type_: format!("v1.{}", rec.ty),
    };
    let Value::Object(mut newest) =
        serde_json::to_value(event).expect("a generated type serializes")
    else {
        unreachable!("a generated struct serializes to an object")
    };
    let out: Map<String, Value> = if full {
        // A key the generated type left out as `None` is `null` (T.7).
        API_KEYS
            .iter()
            .filter(|(_, since)| *since <= version)
            .map(|(k, _)| (k.to_string(), newest.remove(*k).unwrap_or(Value::Null)))
            .collect()
    } else {
        NOTIFICATION_KEYS
            .iter()
            .filter_map(|k| Some((k.to_string(), newest.remove(*k)?)))
            .collect()
    };
    Value::Object(out)
}

/// The thin twin of `rec` as `/v2/core/events` serves it at `version`, in an account whose
/// default version (the one `/v1/events` serves) is `account_version`: `snapshot_event` is
/// left out, as at the versions before endive (T.7; the specs do not let it be null), when
/// `/v1/events` does not serve the snapshot event (`served_at`), so that it never names an
/// event the account cannot retrieve.
pub(crate) fn render_thin_api(
    world: &World,
    rec: &EventRecord,
    version: ApiVersion,
    account_version: ApiVersion,
) -> Value {
    let mut thin = render_thin(world, rec, true, false, version);
    if !served_at(rec, account_version)
        && let Value::Object(map) = &mut thin
    {
        map.remove("snapshot_event");
    }
    thin
}

/// A thin event's `context`: as the snapshot event's when listed or retrieved (the
/// platform's ID, or `{platform}/{account}` for a connected account's, D.6, D.9, T.7); in a
/// delivery the bare ID of a connected account's event, and none on a platform event's
/// (D.8, F.2: the `self` destination's notification had no `context`).
fn thin_context(world: &World, scope: &AccountId, delivery: bool) -> Option<String> {
    if !delivery {
        Some(context_path(world, scope))
    } else if scope == world.platform() {
        None
    } else {
        Some(scope.as_str().to_string())
    }
}

/// Every thin event type: `v1.` and each snapshot type a registered type declares that has a
/// thin twin, sorted. What a thin webhook destination that wants everything must list, as
/// Stripe takes exact names only there (F.3).
pub fn thin_event_types() -> Vec<String> {
    REGISTRY
        .iter()
        .flat_map(|d| d.events.iter())
        .filter(|t| has_thin_twin(t))
        .map(|t| format!("v1.{t}"))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The timeline as tests see it. Every event must have been scanned into `index`.
pub(crate) fn timeline(world: &World, index: &EventIndex) -> Vec<EventInfo> {
    world
        .events()
        .iter()
        .map(|rec| EventInfo::of(rec, index.visible_at(rec)))
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    #[test]
    fn previous_attributes_diffs_one_level_deep() {
        let old = json!({
            "same": 1,
            "changed": "a",
            "gone": "g",
            "list": [1, 2],
            "nested": {"keep": 1, "change": 2, "drop": 3},
            "became_null": {"x": 1},
            "was_null": null,
        });
        let new = json!({
            "same": 1,
            "changed": "b",
            "added": true,
            "list": [1, 3],
            "nested": {"keep": 1, "change": 4, "add": 5},
            "became_null": null,
            "was_null": {"y": 1},
        });
        assert_eq!(
            previous_attributes(&old, &new),
            json!({
                "changed": "a",
                "added": null,
                "gone": "g",
                "list": [1, 2],
                "nested": {"change": 2, "add": null, "drop": 3},
                "became_null": {"x": 1},
                "was_null": null,
            })
        );
        assert_eq!(previous_attributes(&old, &old), json!({}));
    }

    /// A changed embedded list is an object like any other: its `previous_attributes` hold
    /// the list's differing keys only, the earlier `data` and, when the count changed, the
    /// earlier `total_count` (calibration T.16 recorded the earlier `data` only).
    #[test]
    fn previous_attributes_of_an_embedded_list_hold_its_differing_keys() {
        let list = |ids: &[&str]| {
            json!({
                "object": "list",
                "data": ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>(),
                "has_more": false,
                "total_count": ids.len(),
                "url": "/v1/subscription_items?subscription=sub_1",
            })
        };
        let old = json!({"id": "sub_1", "items": list(&["si_1", "si_2"])});
        let new = json!({"id": "sub_1", "items": list(&["si_1", "si_2", "si_3"])});
        assert_eq!(
            previous_attributes(&old, &new),
            json!({"items": {"data": [{"id": "si_1"}, {"id": "si_2"}], "total_count": 2}})
        );
    }

    #[test]
    fn a_subject_type_newer_than_the_version_is_not_served() {
        let key = ObjectKey {
            scope: AccountId::parse("acct_1234567890abcdef").unwrap(),
            ty: ObjectType::Customer,
            id: "cus_1".into(),
        };
        let subject = Subject::Object(key);
        let since_dahlia = |_| ApiVersion::Dahlia;
        assert!(!has_subject(&subject, ApiVersion::Acacia, since_dahlia));
        assert!(has_subject(&subject, ApiVersion::Dahlia, since_dahlia));
        assert!(has_subject(&subject, ApiVersion::Endive, since_dahlia));
        let upcoming = Subject::UpcomingInvoice {
            subscription: "sub_1".into(),
        };
        let since_endive = |_| ApiVersion::Endive;
        assert!(!has_subject(&upcoming, ApiVersion::Dahlia, since_endive));
        assert!(has_subject(&upcoming, ApiVersion::Endive, since_endive));
        assert!(has_subject(
            &Subject::Application,
            ApiVersion::Acacia,
            since_endive
        ));
    }

    /// `previous_attributes` compare with the subject before the emitting step
    /// (`before_seq`), not before the emitting write: when the step wrote the subject twice,
    /// both writes' changes show. No flow writes one object twice in a step yet, so the
    /// second update's record is given the first update's step start.
    #[test]
    fn previous_attributes_compare_with_the_state_before_the_step() {
        let shared = crate::handle::Shared::new(&crate::Config::new(7, ApiVersion::Endive));
        let mut sim = shared.lock();
        let scope = sim.world.platform().clone();
        let run = |sim: &mut crate::handle::Sim, flow| sim.world.run(&scope, flow).unwrap();
        let cus = run(
            &mut sim,
            ductkit_stripe_world::Flow::CreateCustomer {
                email: None,
                name: None,
            },
        )
        .created[0]
            .id
            .clone();
        let update = |change| ductkit_stripe_world::Flow::UpdateCustomer {
            id: cus.clone(),
            change,
        };
        run(
            &mut sim,
            update(ductkit_stripe_world::CustomerChange {
                name: Some(Some("Ada".into())),
                ..Default::default()
            }),
        );
        run(
            &mut sim,
            update(ductkit_stripe_world::CustomerChange {
                email: Some(Some("a@example.com".into())),
                ..Default::default()
            }),
        );
        let events = sim.world.events();
        let (first, second) = (&events[1], &events[2]);
        assert_eq!(second.before_seq, second.write_seq.unwrap() - 1);
        let alone = render_snapshot(&sim.world, second, ApiVersion::Endive, 0);
        assert_eq!(alone["data"]["previous_attributes"], json!({"email": null}));
        let twice = EventRecord {
            before_seq: first.before_seq,
            ..second.clone()
        };
        let both = render_snapshot(&sim.world, &twice, ApiVersion::Endive, 0);
        assert_eq!(
            both["data"]["previous_attributes"],
            json!({"email": null, "name": null})
        );
    }

    /// A world with one `customer.created` event, request-caused.
    fn one_event() -> (crate::handle::Shared, EventRecord) {
        let shared = crate::handle::Shared::new(&crate::Config::new(7, ApiVersion::Endive));
        let rec = {
            let mut sim = shared.lock();
            let scope = sim.world.platform().clone();
            sim.world
                .run(
                    &scope,
                    ductkit_stripe_world::Flow::CreateCustomer {
                        email: None,
                        name: None,
                    },
                )
                .unwrap();
            sim.world.events()[0].clone()
        };
        (shared, rec)
    }

    #[test]
    fn notification_keys_are_d8s() {
        let (shared, rec) = one_event();
        let sim = shared.lock();
        let thin = render_thin(&sim.world, &rec, false, false, ApiVersion::Acacia);
        let keys: Vec<&str> = thin
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, NOTIFICATION_KEYS);
    }

    #[test]
    fn time_caused_event_has_no_reason() {
        let (shared, rec) = one_event();
        let sim = shared.lock();
        let request = render_thin(&sim.world, &rec, false, false, ApiVersion::Endive);
        assert_eq!(request["reason"]["type"], "request");
        assert_eq!(
            request["reason"]["request"]["id"],
            rec.request_id.as_deref().unwrap()
        );
        // No flow is time caused yet, so the record is made one.
        let timed = EventRecord {
            origin: Origin::Time,
            request_id: None,
            ..rec
        };
        let newest = ductkit_stripe_schema::spec::newest_with("v2.core.event").unwrap();
        // The notification leaves `reason` out (D.8 read it on request-caused events only)...
        let thin = render_thin(&sim.world, &timed, false, false, ApiVersion::Endive);
        assert!(thin.get("reason").is_none(), "{thin}");
        assert!(thin.get("snapshot_event").is_none(), "{thin}");
        ductkit_stripe_schema::validator::validate_schema(newest, "v2.core.event", &thin).unwrap();
        // ...and the API serves it as `null` (T.7), at every version.
        for v in ApiVersion::ALL {
            let thin = render_thin(&sim.world, &timed, true, false, v);
            assert_eq!(thin["reason"], Value::Null, "{thin}");
            assert!(thin.as_object().unwrap().contains_key("reason"), "{thin}");
            ductkit_stripe_schema::validator::validate_schema(newest, "v2.core.event", &thin)
                .unwrap();
        }
        // A delivery renders the platform's event the same way, but with no `context` (D.8,
        // F.2), which the schema allows.
        let delivered = render_thin(&sim.world, &timed, false, true, ApiVersion::Endive);
        let mut listed = render_thin(&sim.world, &timed, false, false, ApiVersion::Endive);
        assert_eq!(listed["context"], sim.world.platform().as_str());
        listed.as_object_mut().unwrap().remove("context");
        assert_eq!(delivered, listed);
        ductkit_stripe_schema::validator::validate_schema(newest, "v2.core.event", &delivered)
            .unwrap();
    }

    #[test]
    #[should_panic(expected = "has no thin twin")]
    fn a_snapshot_only_event_has_no_thin_rendering() {
        let (shared, rec) = one_event();
        let sim = shared.lock();
        let upcoming = EventRecord {
            ty: "invoice.upcoming",
            subject: Subject::UpcomingInvoice {
                subscription: "sub_1".into(),
            },
            thin: false,
            thin_id: None,
            ..rec
        };
        render_thin(&sim.world, &upcoming, false, false, ApiVersion::Endive);
    }

    #[test]
    fn thin_event_types_skip_snapshot_only_types() {
        let types = thin_event_types();
        assert!(types.iter().any(|t| t == "v1.customer.created"));
        for t in ductkit_stripe_world::SNAPSHOT_ONLY {
            assert!(!types.contains(&format!("v1.{t}")), "{t}");
        }
    }

    #[test]
    fn only_updated_and_charge_refunded_carry_a_diff() {
        for ty in [
            "customer.updated",
            "charge.refunded",
            "charge.refund.updated",
        ] {
            assert!(carries_previous_attributes(ty), "{ty}");
        }
        for ty in [
            "customer.created",
            "customer.deleted",
            "invoice.paid",
            "invoice.finalized",
            "payment_intent.succeeded",
        ] {
            assert!(!carries_previous_attributes(ty), "{ty}");
        }
    }
}
