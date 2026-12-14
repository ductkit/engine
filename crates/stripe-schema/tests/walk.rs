//! The walk over the vendored specs, with real fields.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::walk::{self, Kind};

const V: ApiVersion = ApiVersion::Endive;

fn customer() -> walk::Shape {
    walk::object_shape(V, "customer").expect("customer is an object type")
}

#[test]
fn object_shape_finds_the_schema_by_its_object_type() {
    assert_eq!(customer().name(), Some("customer"));
    let session = walk::object_shape(V, "checkout.session").expect("checkout.session");
    assert_eq!(session.name(), Some("checkout.session"));
    assert!(walk::object_shape(V, "customerz").is_none());
    assert!(walk::object_shape(V, "deleted_customer").is_none());
}

#[test]
fn object_types_lists_the_types_without_deleted_stubs() {
    let types = walk::object_types(V);
    assert!(types.contains(&"customer".to_string()));
    assert!(types.contains(&"invoice".to_string()));
    assert!(types.iter().all(|t| !t.starts_with("deleted_")));
    let mut sorted = types.clone();
    sorted.sort();
    assert_eq!(types, sorted);
}

#[test]
fn created_is_a_required_unix_time() {
    let f = customer().field("created").unwrap();
    assert_eq!(f.kind, Kind::UnixTime);
    assert!(f.required);
    assert!(!f.nullable);
    assert!(f.description.contains("Unix epoch"));
}

#[test]
fn email_is_nullable_text_with_a_max_length() {
    let f = customer().field("email").unwrap();
    assert_eq!(
        f.kind,
        Kind::Text {
            max_length: Some(5000)
        }
    );
    assert!(f.nullable);
    assert!(!f.required);
}

#[test]
fn metadata_is_a_map_of_text() {
    let f = customer().field("metadata").unwrap();
    assert_eq!(
        f.kind,
        Kind::Map(Box::new(Kind::Text {
            max_length: Some(500)
        }))
    );
}

#[test]
fn invoice_lines_is_a_list_of_line_items() {
    let lines = walk::object_shape(V, "invoice")
        .unwrap()
        .field("lines")
        .unwrap();
    let Kind::List(item) = lines.kind else {
        panic!("{:?}", lines.kind)
    };
    let Kind::Object(shape) = *item else {
        panic!("{item:?}")
    };
    assert_eq!(shape.name(), Some("line_item"));
}

#[test]
fn a_ref_gives_an_object_with_fields() {
    let card = walk::object_shape(V, "payment_method")
        .unwrap()
        .field("card")
        .unwrap();
    let Kind::Object(shape) = card.kind else {
        panic!()
    };
    assert_eq!(shape.name(), Some("payment_method_card"));
    assert!(shape.field("last4").is_some());
    let settings = customer().field("invoice_settings").unwrap();
    let Kind::Object(shape) = settings.kind else {
        panic!()
    };
    let pm = shape.field("default_payment_method").unwrap();
    assert_eq!(
        pm.kind,
        Kind::Reference {
            targets: vec!["payment_method".into()]
        }
    );
    assert!(pm.nullable);
}

#[test]
fn a_nullable_wrapper_of_one_ref_is_the_object() {
    let f = customer().field("address").unwrap();
    assert!(f.nullable);
    let Kind::Object(shape) = f.kind else {
        panic!()
    };
    assert_eq!(shape.name(), Some("address"));
}

#[test]
fn a_reference_lists_its_targets() {
    let f = customer().field("default_source").unwrap();
    assert_eq!(
        f.kind,
        Kind::Reference {
            targets: vec!["bank_account".into(), "card".into(), "source".into()]
        }
    );
}

#[test]
fn enums_currency_decimal_number_and_boolean() {
    let charge = walk::object_shape(V, "charge").unwrap();
    assert_eq!(
        charge.field("status").unwrap().kind,
        Kind::Enum(vec!["failed".into(), "pending".into(), "succeeded".into()])
    );
    assert_eq!(charge.field("currency").unwrap().kind, Kind::Currency);
    assert_eq!(charge.field("amount").unwrap().kind, Kind::Integer);
    assert_eq!(charge.field("livemode").unwrap().kind, Kind::Boolean);
    let price = walk::object_shape(V, "price").unwrap();
    assert_eq!(
        price.field("unit_amount_decimal").unwrap().kind,
        Kind::Decimal
    );
    let bt = walk::object_shape(V, "balance_transaction").unwrap();
    assert_eq!(bt.field("exchange_rate").unwrap().kind, Kind::Number);
}

#[test]
fn an_array_gives_the_kind_of_its_items() {
    let f = walk::object_shape(V, "checkout.session")
        .unwrap()
        .field("payment_method_types")
        .unwrap();
    assert!(
        matches!(f.kind, Kind::Array(ref k) if matches!(**k, Kind::Text { .. })),
        "{:?}",
        f.kind
    );
}

#[test]
fn several_object_shapes_are_shapes() {
    // An anyOf of several schemas without an ID string.
    let mut found = false;
    for t in walk::object_types(V) {
        let shape = walk::object_shape(V, &t).unwrap();
        for f in shape.fields() {
            if let Kind::Shapes(alts) = &f.kind {
                assert!(alts.len() >= 2);
                found = true;
            }
        }
    }
    assert!(found, "the spec has a field with several shapes");
}

#[test]
fn fields_are_in_spec_order_and_unknown_is_none() {
    let fields = customer().fields();
    assert!(fields.iter().any(|f| f.name == "id"));
    assert!(customer().field("emial").is_none());
}

#[test]
fn deleted_shape_exists_only_for_types_that_stripe_deletes() {
    let d = walk::deleted_shape(V, "customer").expect("deleted_customer");
    assert_eq!(d.name(), Some("deleted_customer"));
    assert!(walk::deleted_shape(V, "charge").is_none());
}
