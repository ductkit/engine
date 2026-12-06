//! The behavioural claims of the HTTP layer, each with its tag (spec 13.4).

use ductkit_stripe_world::{Claim, Tag};

/// Every tagged claim the mock's REST layer makes.
pub fn claims() -> Vec<Claim> {
    let claim = |area, what, tag| Claim { area, what, tag };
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
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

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
