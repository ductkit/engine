#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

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
fn schema_fields_and_query_params() {
    use ductkit_stripe_schema::spec::{query_params, schema_fields};
    let fields = schema_fields(ApiVersion::Endive, "customer");
    let id = fields.iter().find(|f| f.name == "id").unwrap();
    assert!(id.required && !id.nullable && !id.expandable);
    let clock = fields.iter().find(|f| f.name == "test_clock").unwrap();
    assert!(clock.nullable && clock.expandable);
    assert!(query_params(ApiVersion::Endive, "/v1/customers").contains(&"limit".to_string()));
}

#[test]
fn resolve_path_finds_the_template() {
    use ductkit_stripe_schema::spec::resolve_path;
    let v = ApiVersion::Endive;
    assert_eq!(resolve_path(v, "/v1/customers"), Some("/v1/customers"));
    assert_eq!(
        resolve_path(v, "/v1/customers/cus_1"),
        Some("/v1/customers/{customer}")
    );
    assert_eq!(
        resolve_path(v, "/v1/customers/search"),
        Some("/v1/customers/search")
    );
    assert_eq!(resolve_path(v, "/v1/nothing_here"), None);
    assert_eq!(
        resolve_path(ApiVersion::Acacia, "/v1/invoice_payments"),
        None
    );
}

/// An invoice with only its required fields, and no `id`.
fn invoice_without_id() -> Value {
    let mut body = json!({
        "object": "invoice", "livemode": false, "created": 1,
        "amount_due": 0, "amount_overpaid": 0, "amount_paid": 0, "amount_paid_off_stripe": 0,
        "amount_remaining": 0, "amount_shipping": 0, "attempt_count": 0, "attempted": false,
        "auto_advance": false, "automatic_tax": {"enabled": false},
        "collection_method": "charge_automatically", "currency": "usd", "customer": "cus_1",
        "default_tax_rates": [], "discounts": [], "issuer": {"type": "self"},
        "lines": {"object": "list", "data": [], "has_more": false, "url": "/v1/invoices/x/lines"},
        "payment_settings": {}, "period_end": 1, "period_start": 1,
        "post_payment_credit_notes_amount": 0, "pre_payment_credit_notes_amount": 0,
        "starting_balance": 0, "status_transitions": {}, "subtotal": 0, "total": 0
    });
    body["id"] = json!("in_1");
    body
}

#[test]
fn upcoming_invoice_allowance_is_scoped() {
    use ductkit_stripe_schema::validator::{Allowance, validate_schema_allowing};
    let mut inv = invoice_without_id();
    validate_schema(ApiVersion::Endive, "invoice", &inv).unwrap();
    inv.as_object_mut().unwrap().remove("id");
    let up = Allowance::UpcomingInvoice;
    // Allowed: the invoice without an id passes outright.
    validate_schema_allowing(ApiVersion::Endive, "invoice", &inv, up).unwrap();
    // Not allowed without the allowance.
    let errs = validate_schema(ApiVersion::Endive, "invoice", &inv).unwrap_err();
    assert_eq!((errs.len(), errs[0].path.as_str()), (1, "id"), "{errs:?}");
    // Inert for another schema: a customer without an id still fails.
    let mut c = customer();
    c.as_object_mut().unwrap().remove("id");
    let errs = validate_schema_allowing(ApiVersion::Endive, "customer", &c, up).unwrap_err();
    assert_eq!((errs.len(), errs[0].path.as_str()), (1, "id"), "{errs:?}");
    // Other violations of an invoice are still reported.
    inv["total"] = json!("x");
    let errs = validate_schema_allowing(ApiVersion::Endive, "invoice", &inv, up).unwrap_err();
    assert_eq!(
        (errs.len(), errs[0].path.as_str()),
        (1, "total"),
        "{errs:?}"
    );
}

#[test]
fn expandable_field_takes_id_or_object_only() {
    let mut c = customer();
    c["test_clock"] = json!("clock_1");
    validate_schema(ApiVersion::Endive, "customer", &c).unwrap();
    c["test_clock"] = json!({
        "id": "clock_1", "object": "test_helpers.test_clock", "created": 1, "livemode": false,
        "deletes_after": 2, "frozen_time": 1, "status": "ready", "status_details": {}
    });
    validate_schema(ApiVersion::Endive, "customer", &c).unwrap();
    c["test_clock"] = json!(5);
    let errs = validate_schema(ApiVersion::Endive, "customer", &c).unwrap_err();
    assert!(errs.iter().all(|e| e.path == "test_clock"), "{errs:?}");
    // An expanded object is still checked against the referenced schema.
    c["test_clock"] = json!({"id": "clock_1", "bogus": 1});
    let errs = validate_schema(ApiVersion::Endive, "customer", &c).unwrap_err();
    assert!(
        errs.iter().any(|e| e.path == "test_clock.bogus"),
        "{errs:?}"
    );
}

#[test]
fn list_total_count_is_allowed_on_lists_only() {
    let mut list = json!({"object": "list", "data": [], "has_more": false, "url": "/v1/customers"});
    validate_response(ApiVersion::Endive, "/v1/customers", &list).unwrap();
    list["total_count"] = json!(3);
    validate_response(ApiVersion::Endive, "/v1/customers", &list).unwrap();
    list["total_count"] = json!("3");
    let errs = validate_response(ApiVersion::Endive, "/v1/customers", &list).unwrap_err();
    assert_eq!(
        (errs.len(), errs[0].path.as_str()),
        (1, "total_count"),
        "{errs:?}"
    );
    let mut c = customer();
    c["total_count"] = json!(3);
    one_violation(&c, "total_count");
}

#[test]
fn v2_event_nulls_are_allowed_on_v2_events_only() {
    let mut ev = json!({
        "id": "evt_test_1", "object": "v2.core.event", "changes": null,
        "created": "2026-01-01T00:00:00.000Z", "data": null, "reason": null,
        "type": "v1.customer.created", "livemode": false,
    });
    validate_schema(ApiVersion::Endive, "v2.core.event", &ev).unwrap();
    // Only those three keys may be null.
    ev["context"] = Value::Null;
    let errs = validate_schema(ApiVersion::Endive, "v2.core.event", &ev).unwrap_err();
    assert_eq!(
        (errs.len(), errs[0].path.as_str()),
        (1, "context"),
        "{errs:?}"
    );
    // Not on other objects.
    let mut c = customer();
    c["data"] = Value::Null;
    one_violation(&c, "data");
}
