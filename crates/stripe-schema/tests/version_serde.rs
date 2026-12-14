//! `ApiVersion` serializes as its version string (Stripe client design, section 9.1).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use ductkit_stripe_schema::ApiVersion;

#[test]
fn each_version_serializes_as_its_string_and_back() {
    for v in ApiVersion::ALL {
        let json = serde_json::to_string(&v).unwrap();
        assert_eq!(json, format!("\"{}\"", v.as_str()));
        let back: ApiVersion = serde_json::from_str(&json).unwrap();
        assert_eq!(back, v);
    }
}

#[test]
fn an_unknown_version_string_does_not_deserialize() {
    let err = serde_json::from_str::<ApiVersion>("\"2020-01-01.nope\"").unwrap_err();
    assert!(err.to_string().contains("2020-01-01.nope"), "{err}");
    assert!(serde_json::from_str::<ApiVersion>("3").is_err());
}
