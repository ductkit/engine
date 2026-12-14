#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use ductkit_stripe_schema::ApiVersion;
use sha2::{Digest, Sha256};

fn expected(v: ApiVersion) -> (usize, &'static str) {
    match v {
        ApiVersion::Endive => (
            5_190_895,
            "e1fd0c9ed163b6ec53594ac30d60b251d7cef5a0ee911760bc89cdceafbe227b",
        ),
        ApiVersion::Dahlia => (
            4_518_735,
            "2c31317cdff103e4495b5b3501004d9ddc0af61f43b0ab819e2db392eef008f6",
        ),
        ApiVersion::Acacia => (
            6_823_874,
            "1199cc3c55746cb73b7be5c67b6e41f9b30b6ac428ca6c6d5ac904fa0f7b6acd",
        ),
    }
}

#[test]
fn vendored_specs_are_pinned() {
    for v in ApiVersion::ALL {
        let text = v.spec_json();
        let json: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(json["info"]["version"], v.as_str());
        let (len, sha) = expected(v);
        assert_eq!(text.len(), len, "{} size", v.as_str());
        assert_eq!(
            hex::encode(Sha256::digest(text.as_bytes())),
            sha,
            "{} sha256",
            v.as_str()
        );
    }
}

#[test]
fn parse_round_trips() {
    for v in ApiVersion::ALL {
        assert_eq!(ApiVersion::parse(v.as_str()), Some(v));
    }
    assert_eq!(ApiVersion::parse("2020-01-01"), None);
}

/// An array of expandable references is expandable: its `anyOf [string, $ref]` and
/// `x-expansionResources` sit on `items`.
#[test]
fn arrays_of_expandable_references_are_expandable() {
    for v in ductkit_stripe_schema::ApiVersion::ALL {
        let fields = ductkit_stripe_schema::spec::schema_fields(v, "invoice");
        let field = |name: &str| {
            fields
                .iter()
                .find(|f| f.name == name)
                .unwrap_or_else(|| panic!("invoice.{name} at {v:?}"))
        };
        assert!(field("discounts").expandable, "{v:?}");
        assert!(field("account_tax_ids").expandable, "{v:?}");
        assert!(field("customer").expandable, "{v:?}");
        assert!(!field("lines").expandable, "{v:?}");
        assert!(!field("metadata").expandable, "{v:?}");
    }
}
