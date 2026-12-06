//! API versions (spec section 7.5): one simulation, served in the shape of each supported
//! Stripe API version.
//!
//! The truth log and every object in it are in the shape of the newest version
//! ([`PINNED_API_VERSION`](crate::PINNED_API_VERSION)). An older version is a rendering of
//! it, made where a payload leaves the mock, in two steps, the way Stripe does it:
//!
//! 1. [`changes`]: the breaking changes between the newest version and the wanted one are
//!    undone, newest first. Each is hand-written, and labelled with the version that
//!    introduced it.
//! 2. [`shape`]: what the wanted version's published schema does not have is dropped. This
//!    covers the additive changes (most of them), from a table derived from that schema.
//!
//! Adding a version: vendor its spec as `openapi/spec3.<version>.json`, add it to
//! [`SUPPORTED_API_VERSIONS`] and to `shape::TEXTS`, regenerate, and write a change for
//! every breaking difference the conformance tests (`tests/api_versions.rs`) then report.

pub(crate) mod changes;
mod lookup;
pub(crate) mod shape;

use serde_json::Value;

pub(crate) use lookup::Lookup;

use crate::engine::Engine;
use crate::engine::events::{EventRecord, previous_attributes};

/// Every API version the mock serves, newest first. The first is the pinned version, the
/// shape of the truth log.
pub const SUPPORTED_API_VERSIONS: &[&str] = &[
    "2026-11-18.endive",
    "2026-08-26.dahlia",
    "2025-02-24.acacia",
];

/// One supported API version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ApiVersion(usize);

impl ApiVersion {
    /// The pinned version: payloads at it are served as stored.
    pub(crate) const LATEST: ApiVersion = ApiVersion(0);

    pub(crate) fn parse(s: &str) -> Option<ApiVersion> {
        SUPPORTED_API_VERSIONS
            .iter()
            .position(|v| *v == s)
            .map(ApiVersion)
    }

    pub(crate) fn as_str(self) -> &'static str {
        SUPPORTED_API_VERSIONS[self.0]
    }

    pub(crate) fn is_latest(self) -> bool {
        self == ApiVersion::LATEST
    }

    /// The version's schema table; `None` for the pinned version, which needs none.
    pub(crate) fn shape(self) -> Option<&'static shape::Shape> {
        (!self.is_latest()).then(|| shape::of(self.as_str()))
    }

    /// Whether this version has the event type `t`. An event of a type the version does not
    /// have is neither listed nor delivered at it.
    pub(crate) fn has_event(self, t: &str) -> bool {
        self.shape().is_none_or(|s| s.has_event(t))
    }

    /// Whether this version has a `GET` on `path`: `false` for a path the pinned version's
    /// schema has and this one's lacks. Only `/v1/` paths are versioned: the older
    /// published schemas do not describe `/v2/` in full.
    pub(crate) fn has_path(self, path: &str) -> bool {
        !path.starts_with("/v1/") || self.shape().is_none_or(|s| s.has_path(path))
    }
}

/// One breaking change between API versions that the mock undoes when it serves a version
/// older than the change (spec section 7.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApiVersionChange {
    /// The first API version with the change.
    pub introduced: &'static str,
    /// The `object` value of the objects it changed.
    pub object: &'static str,
    /// What the newer version did.
    pub summary: &'static str,
}

/// Every breaking change the mock undoes for older API versions.
pub fn api_version_changes() -> Vec<ApiVersionChange> {
    changes::CHANGES
        .iter()
        .map(|c| ApiVersionChange {
            introduced: c.introduced,
            object: c.object,
            summary: c.summary,
        })
        .collect()
}

/// A list of the supported versions for an error message.
pub(crate) fn supported_list() -> String {
    SUPPORTED_API_VERSIONS.join(", ")
}

/// Renders `v`, a payload in the pinned version's shape (an object, a list of them, or an
/// error), at `version`. `lookup` reads the objects a change needs that the payload does
/// not hold. An event's `data` is left alone: [`event_at`] renders it.
pub(crate) fn render(v: &mut Value, version: ApiVersion, lookup: &Lookup) {
    let Some(shape) = version.shape() else {
        return;
    };
    changes::revert(v, version.as_str(), lookup);
    shape.fit(v);
}

/// `payload`, the stored payload of the snapshot event `r` (with whatever the caller set
/// on its envelope), with its `data` rendered at `version` and `api_version` naming it.
/// Related objects are read as they were at the end of the instant the event was created
/// in: an action writes its objects one after another at one instant, and an older shape
/// may show on one of them what the pinned shape keeps on a later one (an older invoice
/// names the payment intent that its invoice payment, written after it, holds).
/// `previous_attributes` is the difference between the object's previous state and this
/// one, both at `version` and each with the related objects of its own instant: it names
/// what changed at that version, a field derived from a related object included, and may
/// be empty.
pub(crate) fn event_at(
    engine: &Engine,
    r: &EventRecord,
    mut payload: Value,
    version: ApiVersion,
) -> Value {
    if version.is_latest() {
        return payload;
    }
    let now = engine.seq_at(r.created).max(r.truth_seq);
    let after = engine.lookup(r.scope.clone(), Some(now));
    if let Some(object) = payload.pointer_mut("/data/object") {
        render(object, version, &after);
    }
    let had_previous = payload
        .pointer("/data/previous_attributes")
        .is_some_and(Value::is_object);
    if had_previous && let Some(previous) = engine.state_before(r) {
        let mut before = previous.state.clone();
        let then = engine.seq_at(previous.at).max(previous.seq);
        let earlier = engine.lookup(r.scope.clone(), Some(then));
        render(&mut before, version, &earlier);
        let diff = previous_attributes(&before, &payload["data"]["object"]);
        payload["data"]["previous_attributes"] = diff;
    }
    payload["api_version"] = Value::from(version.as_str());
    if let Some(shape) = version.shape() {
        shape.fit(&mut payload);
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_and_order() {
        assert_eq!(
            ApiVersion::parse(crate::PINNED_API_VERSION),
            Some(ApiVersion::LATEST)
        );
        assert_eq!(SUPPORTED_API_VERSIONS[0], crate::PINNED_API_VERSION);
        assert!(ApiVersion::parse("2020-08-27").is_none());
        // Newest first: a version string sorts by its date.
        assert!(SUPPORTED_API_VERSIONS.windows(2).all(|w| w[0] > w[1]));
        for v in SUPPORTED_API_VERSIONS {
            let parsed = ApiVersion::parse(v).unwrap();
            assert_eq!(parsed.as_str(), *v);
            assert_eq!(parsed.shape().is_none(), parsed.is_latest());
        }
    }

    #[test]
    fn surface_follows_the_schema() {
        let acacia = ApiVersion::parse("2025-02-24.acacia").unwrap();
        let dahlia = ApiVersion::parse("2026-08-26.dahlia").unwrap();
        assert!(!acacia.has_event("invoice_payment.paid"));
        assert!(dahlia.has_event("invoice_payment.paid"));
        assert!(acacia.has_event("invoice.paid"));
        assert!(!acacia.has_path("/v1/invoice_payments"));
        assert!(!acacia.has_path("/v1/invoice_payments/inpay_1"));
        assert!(dahlia.has_path("/v1/invoice_payments/inpay_1"));
        assert!(acacia.has_path("/v1/invoices/in_1/lines"));
        assert!(acacia.has_path("/v2/core/events"));
        assert!(ApiVersion::LATEST.has_path("/v1/anything"));
    }
}
