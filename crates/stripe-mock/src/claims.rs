//! The behavioural claims of the HTTP layer, each with its tag (spec 13.4).

use ductkit_stripe_world::{Claim, Tag};

/// The snapshot event types with no thin twin (spec 5.4), each with its evidence. Must name
/// the same types as the world's `SNAPSHOT_ONLY`, which decides `EventRecord::thin`.
const SNAPSHOT_ONLY: &[(&str, &str, Tag)] = &[
    (
        "account.application.authorized",
        "account.application.authorized has no thin twin",
        Tag::Calibrated("D.7"),
    ),
    (
        "account.application.deauthorized",
        "account.application.deauthorized has no thin twin",
        Tag::Assumed("as its authorized pair (D.7); not observed"),
    ),
    (
        "invoice.upcoming",
        "invoice.upcoming has no thin twin",
        Tag::Assumed("it announces no object that exists; not observed"),
    ),
];

/// Every tagged claim the mock's REST layer makes.
pub fn claims() -> Vec<Claim> {
    let claim = |area, what, tag| Claim { area, what, tag };
    let snapshot_only = SNAPSHOT_ONLY
        .iter()
        .map(|&(_, what, tag)| claim("events.thin", what, tag));
    vec![
        claim(
            "rest.request",
            "an unknown or missing bearer key is 401",
            Tag::Documented("https://docs.stripe.com/api/authentication"),
        ),
        claim(
            "rest.request",
            "a method other than GET is 400: the mock is read-only",
            Tag::Assumed("the mock's own rule; Stripe serves writes"),
        ),
        claim(
            "rest.request",
            "an unsupported Stripe-Version is 400 and lists the supported versions",
            Tag::Assumed("Stripe answers 400 for an unknown version; the message is ours"),
        ),
        claim(
            "rest.request",
            "every response carries Request-Id: req_ and 14 alphanumerics",
            Tag::Documented("https://docs.stripe.com/api/request_ids"),
        ),
        claim(
            "rest.request",
            "errors use the envelope {error: {type, code, message, param}}",
            Tag::Documented("https://docs.stripe.com/api/errors"),
        ),
        claim(
            "rest.request",
            "an unknown query parameter is 400 parameter_unknown",
            Tag::Assumed("seen on Stripe for POST bodies; not calibrated for list queries"),
        ),
        claim(
            "rest.expand",
            "expanding a field the mock never sets is accepted as a no-op; nested paths under it are not checked",
            Tag::Assumed(
                "expanding a field the mock never sets is accepted as a no-op; nested paths under it are not checked",
            ),
        ),
        claim(
            "rest.list",
            "newest first by creation; ties in creation order",
            Tag::Calibrated("H.1"),
        ),
        claim(
            "rest.list",
            "limit defaults to 10 and ranges over 1 to 100",
            Tag::Calibrated("H.1"),
        ),
        claim(
            "rest.list",
            "a limit outside 1 to 100 is clamped into the range",
            Tag::Assumed("H.1 saw Stripe accept such limits but did not record the page size"),
        ),
        claim(
            "rest.list",
            "a cursor naming no object is 404 resource_missing",
            Tag::Calibrated("E.3"),
        ),
        claim(
            "rest.list",
            "a cursor naming a deleted object still pages",
            Tag::Calibrated("H.4"),
        ),
        claim(
            "rest.list",
            "deleted objects leave lists; archived ones stay",
            Tag::Calibrated("H.2"),
        ),
        claim(
            "rest.list",
            "created[gt|gte|lt|lte] filters lists of types with created",
            Tag::Calibrated("H.7"),
        ),
        claim(
            "rest.list",
            "a list's url is its bare path",
            Tag::Calibrated("H.16"),
        ),
        claim(
            "rest.list",
            "a cursor longer than 255 bytes is 400",
            Tag::Assumed("Stripe IDs are at most 255 characters"),
        ),
        claim(
            "rest.retrieve",
            "a deleted product is 404 resource_missing, not a stub",
            Tag::Calibrated("T.2"),
        ),
        claim(
            "rest.retrieve",
            "a deleted customer retrieves as {id, object, deleted: true}",
            Tag::Assumed("the deleted_customer schema; not calibrated"),
        ),
        claim(
            "events.snapshot",
            "data.object is the subject at the end of the emitting step, not at the event",
            Tag::Calibrated("D.2"),
        ),
        claim(
            "events.snapshot",
            "data.object of a *.deleted event is the last live object, with no deleted flag",
            Tag::Calibrated("D.1"),
        ),
        claim(
            "events.snapshot",
            "previous_attributes holds the changed fields, object fields diffed one level deep, \
             anything else given whole, a key the previous version lacked as null",
            Tag::Calibrated("D.3"),
        ),
        claim(
            "events.snapshot",
            "previous_attributes is on *.updated and charge.refunded only; named state events \
             carry none",
            Tag::Calibrated("D.4"),
        ),
        claim(
            "events.snapshot",
            "request.id is the run's request ID for request-caused events and null for \
             time-caused ones; livemode false",
            Tag::Calibrated("D.5"),
        ),
        claim(
            "events.snapshot",
            "/v1/events renders at the account's default API version, whatever Stripe-Version \
             the request names",
            Tag::Calibrated("D.5"),
        ),
        claim(
            "events.snapshot",
            "request.idempotency_key is always null: the mock takes no idempotency keys",
            Tag::Assumed("the mock serves no writes, so no request carries a key"),
        ),
        claim(
            "events.snapshot",
            "the platform's own events carry context, its account ID, and no account, at the \
             versions whose event schema has context",
            Tag::Calibrated("T.4"),
        ),
        claim(
            "events.snapshot",
            "at 2025-02-24.acacia events carry no context: its event schema has no such field",
            Tag::Assumed("read from the acacia spec; not observed on Stripe"),
        ),
        claim(
            "events.list",
            "a cursor naming no listed event is 404 resource_missing",
            Tag::Calibrated("E.3"),
        ),
        claim(
            "events.list",
            "an unknown event cursor says No such notification, with the cursor's name as param",
            Tag::Calibrated("T.6"),
        ),
        claim(
            "events.list",
            "an empty type or types[] value, a * anywhere but the end of a pattern, and a \
             repeated type are each 400 with param type or types",
            Tag::Assumed("Stripe's answer to malformed type patterns is unchecked"),
        ),
        claim(
            "events.list",
            "filters type, types[] (wildcards allowed), created and delivery_success; type \
             with types is 400",
            Tag::Calibrated("E.4"),
        ),
        claim(
            "events.list",
            "at most 20 types[]",
            Tag::Documented("https://docs.stripe.com/api/events/list"),
        ),
        claim(
            "events.list",
            "delivery_success=true lists nothing and false lists everything until webhook \
             deliveries exist: no event has been delivered",
            Tag::Assumed("the mock delivers no webhooks yet"),
        ),
        claim(
            "events.list",
            "events are scoped: a scope lists and retrieves only its own",
            Tag::Calibrated("E.5"),
        ),
        claim(
            "events.retrieve",
            "an unknown event ID is 404 resource_missing, No such notification, param id",
            Tag::Calibrated("T.6"),
        ),
        claim(
            "rest.retrieve",
            "an unknown ID is 404 resource_missing, No such <object>, param id",
            Tag::Calibrated("T.6"),
        ),
        claim(
            "rest.list",
            "an unknown cursor says No such <object>, with the cursor's name as param",
            Tag::Calibrated("T.6"),
        ),
        claim(
            "rest.request",
            "on /v2/ errors are {error: {code, message}} with no type",
            Tag::Calibrated("G.5"),
        ),
        claim(
            "rest.request",
            "/v2/ errors: an unknown ID is 404 not_found, No such event: '<id>'; limit=0 is 400 invalid_fields with message Some fields in the request were invalid: 'limit: Value must be greater than 0' and invalid_fields [{field: limit, message: Value must be greater than 0}]; a bad page token is the same shape with field page and message Invalid value for page token parameter.",
            Tag::Calibrated("T.7"),
        ),
        claim(
            "rest.request",
            "/v2/ errors carry no request_log_url",
            Tag::Assumed("Stripe's carry one (T.7); the mock has no request log"),
        ),
        claim(
            "rest.request",
            "on /v2/ a negative limit says Value must be greater than 0, as limit=0 does; a limit above 100, a non-integer limit, a bad created time, an empty types value and more than 20 types are each 400 invalid_fields naming the field, with messages of the mock's own",
            Tag::Assumed("T.7 read only limit=0 and a bad page token"),
        ),
        claim(
            "rest.request",
            "a /v2/ error without a code of its own takes one by status (bad_request, unauthorized, not_found); a v1 code (parameter_unknown, ...) is kept",
            Tag::Assumed("the v2.error schema requires a code; Stripe's v2 codes are unchecked"),
        ),
        claim(
            "events.thin",
            "GET /v2/core/events and GET /v2/core/events/{id} are served at every Stripe-Version, 2025-02-24.acacia included, though the acacia spec has no /v2/ paths",
            Tag::Calibrated("T.7"),
        ),
        claim(
            "events.thin",
            "every snapshot event type has a thin twin v1.<type> with the same created, but the snapshot-only ones",
            Tag::Calibrated("D.7"),
        ),
        claim(
            "events.thin",
            "thin-only event types such as v1.product.deactivated are not modelled",
            Tag::Assumed(
                "the mock has no model of thin-only types; real Stripe sends them (T.7, C.12)",
            ),
        ),
        claim(
            "events.thin",
            "a delivered thin notification has id, object v2.core.event, type, created, livemode, context, related_object {id, type, url} with url the object's retrieve path, reason for a request-caused event, and no object data",
            Tag::Calibrated("D.8"),
        ),
        claim(
            "events.thin",
            "a delivered notification of a time-caused event has no reason",
            Tag::Assumed("D.8 read reason on request-caused events only"),
        ),
        claim(
            "events.thin",
            "as the API serves it, a thin event's shape follows the request's version, the same for list items and the retrieve: at every version id, object, context, created (RFC 3339 with milliseconds), data: null, reason, related_object, type, livemode; changes: null from dahlia; snapshot_event from endive; in that key order",
            Tag::Calibrated("T.7"),
        ),
        claim(
            "events.thin",
            "reason is null for a time-caused event and {request: {id, idempotency_key}, type: request} for a request-caused one; idempotency_key is \"\" as the mock's requests send none",
            Tag::Calibrated("T.7"),
        ),
        claim(
            "events.thin",
            "snapshot_event is the snapshot twin's ID; changes and data are null",
            Tag::Calibrated("D.9"),
        ),
        claim(
            "events.thin",
            "the platform's thin events carry context, its account ID",
            Tag::Calibrated("D.9"),
        ),
        claim(
            "events.thin",
            "thin event IDs are evt_test_ and 55 characters, apart from the snapshot twin's evt_",
            Tag::Calibrated("E.8"),
        ),
        claim(
            "events.thin_list",
            "the same thin events are listed whatever Stripe-Version names",
            Tag::Assumed("T.7 read the shape per version, not which events are listed"),
        ),
        claim(
            "events.thin_list",
            "GET /v2/core/events lists every thin event with no filter needed; types and object_id filter; it pages by next_page_url",
            Tag::Calibrated("E.6"),
        ),
        claim(
            "events.thin_list",
            "newest first by created in milliseconds, ties in timeline order",
            Tag::Assumed("E.6 did not record the order"),
        ),
        claim(
            "rest.request",
            "on /v2/ a repeated parameter other than types (limit, page, object_id, a created bound) is 400 invalid_fields naming it, message Value must be given only once",
            Tag::Assumed("Stripe's answer to a repeated v2 parameter is unchecked"),
        ),
        claim(
            "events.thin_list",
            "a types value naming no thin event type, unknown or snapshot-only (v1.invoice.upcoming), matches nothing and is not refused",
            Tag::Assumed("Stripe's answer to an unknown types value is unchecked"),
        ),
        claim(
            "events.thin_list",
            "at most 20 types",
            Tag::Documented("https://docs.stripe.com/api/v2/core/events/list"),
        ),
        claim(
            "events.thin_list",
            "types takes exact names, created takes RFC 3339 times, limit defaults to 10",
            Tag::Assumed("F.3 shows exact names for destinations only; the rest is unchecked"),
        ),
        claim(
            "events.thin_list",
            "next_page_url is a path /v2/core/events?page=page_<token>&limit=<n>; previous_page_url is null on the first page",
            Tag::Calibrated("T.7"),
        ),
        claim(
            "events.thin_list",
            "the page URLs carry the request's filters after the limit; the token names the cursor event, and one that does not decode or names no listed event is 400",
            Tag::Assumed("T.7 read a page URL of an unfiltered list only"),
        ),
    ]
    .into_iter()
    .chain(snapshot_only)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_only_names_the_worlds_list() {
        let mut ours: Vec<&str> = SNAPSHOT_ONLY.iter().map(|(t, _, _)| *t).collect();
        let mut world = ductkit_stripe_world::SNAPSHOT_ONLY.to_vec();
        ours.sort();
        world.sort();
        assert_eq!(ours, world);
    }

    #[test]
    fn calibrated_claims_cite_rows_of_the_record() {
        let record = include_str!("../../../docs/stripe-mock-calibration.md");
        for c in claims() {
            if let Tag::Calibrated(row) = c.tag {
                assert!(
                    record.contains(&format!("| {row} |")),
                    "{} / {}: no calibration row {row}",
                    c.area,
                    c.what
                );
            }
        }
    }
}
