use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::generated::endive;
use ductkit_stripe_schema::spec::{event_types, has_path, newest_with};
use ductkit_stripe_schema::validator::{validate_response, validate_schema};
use serde_json::{Value, json};

/// A customer with only its required fields, built through the generated endive type.
fn customer() -> Value {
    let c: endive::Customer = serde_json::from_value(json!({
        "id": "cus_1", "object": "customer", "created": 1700000000, "livemode": false
    }))
    .unwrap();
    serde_json::to_value(c).unwrap()
}

fn one_violation(body: &Value, path: &str) {
    let errs = validate_schema(ApiVersion::Endive, "customer", body).unwrap_err();
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].path, path, "{errs:?}");
}

#[test]
fn accepts_a_minimal_customer() {
    validate_schema(ApiVersion::Endive, "customer", &customer()).unwrap();
}

#[test]
fn rejects_unknown_field() {
    let mut c = customer();
    c["bogus"] = json!(1);
    one_violation(&c, "bogus");
}

#[test]
fn rejects_missing_required() {
    let mut c = customer();
    c.as_object_mut().unwrap().remove("id");
    one_violation(&c, "id");
}

#[test]
fn rejects_null_where_not_nullable() {
    let mut c = customer();
    c["id"] = Value::Null;
    one_violation(&c, "id");
}

#[test]
fn rejects_unknown_enum_value() {
    let mut c = customer();
    c["object"] = json!("widget");
    one_violation(&c, "object");
}

#[test]
fn invoice_payment_path_absent_at_acacia() {
    assert!(!has_path(ApiVersion::Acacia, "/v1/invoice_payments"));
    assert!(has_path(ApiVersion::Dahlia, "/v1/invoice_payments"));
    assert!(has_path(ApiVersion::Endive, "/v1/invoice_payments"));
}

#[test]
fn event_enum_has_core_types() {
    for v in ApiVersion::ALL {
        let types = event_types(v);
        assert!(types.iter().any(|t| t == "customer.created"), "{v:?}");
        assert!(types.iter().any(|t| t == "invoice.paid"), "{v:?}");
        assert!(!types.iter().any(|t| t == "*"), "{v:?}");
        let has = types.iter().any(|t| t == "invoice_payment.paid");
        assert_eq!(has, has_path(v, "/v1/invoice_payments"), "{v:?}");
    }
}

#[test]
fn v2_event_schema_found() {
    assert_eq!(newest_with("v2.core.event"), Some(ApiVersion::Endive));
    assert_eq!(newest_with("no.such.schema"), None);
}

#[test]
fn validate_response_resolves_templates() {
    let list =
        json!({"object": "list", "data": [customer()], "has_more": false, "url": "/v1/customers"});
    validate_response(ApiVersion::Endive, "/v1/customers", &list).unwrap();
    validate_response(ApiVersion::Endive, "/v1/customers/cus_x", &customer()).unwrap();
}

#[test]
fn upcoming_invoice_allowance_is_explicit() {
    use ductkit_stripe_schema::validator::{Allowance, validate_schema_allowing};
    let body = json!({"object": "invoice", "created": 1, "livemode": false});
    let plain = validate_schema(ApiVersion::Endive, "invoice", &body).unwrap_err();
    assert!(plain.iter().any(|e| e.path == "id"), "{plain:?}");
    let allowed = validate_schema_allowing(
        ApiVersion::Endive,
        "invoice",
        &body,
        Allowance::UpcomingInvoice,
    );
    if let Err(errs) = allowed {
        assert!(errs.iter().all(|e| e.path != "id"), "{errs:?}");
    }
}

#[test]
fn schema_fields_and_query_params() {
    use ductkit_stripe_schema::spec::{query_params, schema_fields};
    let fields = schema_fields(ApiVersion::Endive, "customer");
    let id = fields.iter().find(|f| f.name == "id").unwrap();
    assert!(id.required && !id.nullable && !id.expandable);
    let clock = fields.iter().find(|f| f.name == "test_clock").unwrap();
    assert!(clock.nullable && clock.expandable);
    assert!(query_params(ApiVersion::Endive, "/v1/customers").contains(&"limit".to_string()));
}
