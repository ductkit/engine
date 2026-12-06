//! Snapshot events (spec 8.2, 9.3). The world stores an event as a reference into the truth;
//! it is rendered here when it is served, at the version it is served at.
//!
//! - `data.object`: the subject as of the end of the emitting step (D.2); a deleted subject
//!   renders its last live state, with no `deleted` flag (D.1).
//! - `data.previous_attributes`: only on `*.updated` and `charge.refunded` (D.4), the subject
//!   before the emitting write diffed one level deep against `data.object` (D.3).
//! - `request`: the run's request ID for a request-caused event, both `null` for a
//!   time-caused one (D.5). `context`: the platform's account ID, and no `account` (T.4),
//!   at the versions whose event schema has `context`.

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::{event_types, schema_fields};
use ductkit_stripe_world::{
    AccountId, EventRecord, ExpandTree, Found, ObjectKey, ObjectType, Origin, SimTime, Subject,
    World, descriptor, render,
};
use serde_json::{Map, Value, json};

/// One event of the timeline, for tests that check what a consumer could see when.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct EventInfo {
    /// The snapshot event's ID.
    pub id: String,
    /// The thin twin's ID; `None` until thin events exist.
    pub thin_id: Option<String>,
    pub ty: String,
    pub scope: AccountId,
    pub created: SimTime,
    /// When the event is first listed; `created` until late events exist.
    pub visible_at: SimTime,
    /// The subject, for an event about an object.
    pub object: Option<ObjectKey>,
    /// The truth `seq` the payload shows the subject as of.
    pub seq: u64,
}

impl EventInfo {
    pub(crate) fn of(rec: &EventRecord) -> EventInfo {
        EventInfo {
            id: rec.id.clone(),
            thin_id: None,
            ty: rec.ty.to_string(),
            scope: rec.scope.clone(),
            created: rec.created,
            visible_at: rec.created,
            object: match &rec.subject {
                Subject::Object(key) => Some(key.clone()),
                Subject::UpcomingInvoice { .. } | Subject::Application => None,
            },
            seq: rec.seq,
        }
    }
}

/// Whether the event is listed at `now`: always, until late and expired events exist.
pub(crate) fn is_listed(_rec: &EventRecord, _now: SimTime) -> bool {
    true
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

/// The snapshot event as served at `version`.
pub(crate) fn render_snapshot(
    world: &World,
    rec: &EventRecord,
    version: ApiVersion,
    pending_webhooks: u64,
) -> Value {
    let key = match &rec.subject {
        Subject::Object(key) => key,
        Subject::UpcomingInvoice { .. } => {
            unimplemented!("invoice.upcoming events are rendered from Task 19 (upcoming invoices)")
        }
        Subject::Application => unimplemented!(
            "account.application.* events are rendered from Task 21 (application events)"
        ),
    };
    assert_eq!(
        &rec.scope,
        world.platform(),
        "connected accounts' events are rendered once Connect arrives"
    );
    let object = render_object(world, key, version, rec.seq)
        .unwrap_or_else(|| panic!("{key:?} does not exist as of its event's seq {}", rec.seq));
    let mut data = Map::new();
    if carries_previous_attributes(rec.ty) {
        let write_seq = rec
            .write_seq
            .unwrap_or_else(|| panic!("a {} event has an emitting write", rec.ty));
        let before = render_object(world, key, version, write_seq - 1)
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
    if has_context(version) {
        event["context"] = json!(rec.scope.as_str());
    }
    event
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

/// The timeline as tests see it.
pub(crate) fn timeline(world: &World) -> Vec<EventInfo> {
    world.events().iter().map(EventInfo::of).collect()
}

#[cfg(test)]
mod tests {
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
