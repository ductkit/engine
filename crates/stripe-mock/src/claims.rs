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
