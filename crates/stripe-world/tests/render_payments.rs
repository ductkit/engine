//! The payment types: payment intent, charge, refund, payment method and invoice payment,
//! rendered at every API version that has them (spec 5.1, 6.1, 7.3, 13.2).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::{BTreeMap, BTreeSet};

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::schema_fields;
use ductkit_stripe_schema::validator::validate_schema;
use ductkit_stripe_world::testing::{
    Announce, BillingReason, CancellationReason, Charge, ChargeStatus, CollectionMethod, Evidence,
    InpayStatus, InvStatus, Invoice, InvoicePayment, PaymentError, PaymentIntent, PaymentMethod,
    PiStatus, Refund, RefundStatus, WhenOff, with_step,
};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, ExpandError, ExpandTree, Flow, Found, Obj, ObjectType, Presence,
    REGISTRY, Rates, SimTime, View, World, WorldConfig, descriptor, field_presence, render,
};
use serde_json::Value;

const START: SimTime = SimTime(1_767_225_600_000);
const DAY: i64 = 86_400_000;
const INV_CREATED: Announce = Announce::Events(&["invoice.created"]);
const PM_ATTACHED: Announce = Announce::Events(&["payment_method.attached"]);
const PM_DETACHED: Announce = Announce::Events(&["payment_method.detached"]);
const PI_CREATED: Announce = Announce::Events(&["payment_intent.created"]);
const CH_SUCCEEDED: Announce = Announce::Events(&["charge.succeeded"]);
const CH_FAILED: Announce = Announce::Events(&["charge.failed"]);
const RE_CREATED: Announce = Announce::Events(&["refund.created"]);
const INPAY_PAID: Announce = Announce::Events(&["invoice_payment.paid"]);
/// An unattached card for a one-off payment: no `payment_method.created` exists (spec 8.6).
const PM_SILENT: Announce = Announce::Silent {
    evidence: Evidence::NoEventType,
    when_off: WhenOff::ByHand,
};

fn world() -> World {
    World::new(WorldConfig {
        seed: 7,
        start: START,
        silent_changes: true,
        accounts: AccountsConfig {
            platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
            ..AccountsConfig::default()
        },
        nested_list_page_size: 10,
        rates: Rates::default(),
        history: None,
    })
}

fn at(days: i64) -> SimTime {
    SimTime(START.0 + days * DAY)
}

fn create_customer(w: &mut World) -> String {
    let scope = w.platform().clone();
    let flow = Flow::CreateCustomer {
        email: Some("jo@example.com".into()),
        name: Some("Jo Example".into()),
    };
    w.run(&scope, flow).unwrap().created[0].id.clone()
}

fn card(id: &str, customer: Option<&str>) -> PaymentMethod {
    PaymentMethod {
        id: id.into(),
        created: START,
        customer: customer.map(str::to_owned),
        brand: "visa".into(),
        last4: "4242".into(),
        exp_month: 12,
        exp_year: 2034,
    }
}

/// An invoice of `customer` in `status`, with no lines.
fn invoice(id: &str, customer: &str, status: InvStatus) -> Invoice {
    let finalized = status != InvStatus::Draft;
    Invoice {
        id: id.into(),
        created: START,
        customer: customer.into(),
        subscription: None,
        status,
        number: finalized.then(|| format!("A1B2C3D4-{id}")),
        currency: "usd".into(),
        collection_method: CollectionMethod::ChargeAutomatically,
        auto_advance: true,
        automatically_finalizes_at: None,
        finalized_at: finalized.then_some(START),
        paid_at: (status == InvStatus::Paid).then_some(START),
        voided_at: (status == InvStatus::Void).then_some(at(2)),
        marked_uncollectible_at: None,
        webhooks_delivered_at: None,
        attempt_count: 1,
        next_payment_attempt: None,
        period_start: START,
        period_end: START,
        billing_reason: BillingReason::Manual,
        metadata: BTreeMap::new(),
        customer_email: None,
        customer_name: None,
    }
}

/// A succeeded intent and its charge of `amount`.
fn paid(
    pi: &str,
    ch: &str,
    customer: Option<&str>,
    pm: &str,
    invoice: Option<&str>,
    amount: i64,
) -> (PaymentIntent, Charge) {
    let intent = PaymentIntent {
        id: pi.into(),
        created: START,
        customer: customer.map(str::to_owned),
        amount,
        currency: "usd".into(),
        status: PiStatus::Succeeded,
        payment_method: Some(pm.into()),
        latest_charge: Some(ch.into()),
        invoice: invoice.map(str::to_owned),
        last_payment_error: None,
        canceled_at: None,
        cancellation_reason: None,
        metadata: BTreeMap::new(),
    };
    let charge = Charge {
        id: ch.into(),
        created: START,
        customer: customer.map(str::to_owned),
        payment_intent: pi.into(),
        payment_method: pm.into(),
        amount,
        currency: "usd".into(),
        status: ChargeStatus::Succeeded,
        failure_code: None,
        failure_message: None,
        balance_transaction: None,
        invoice: invoice.map(str::to_owned),
        metadata: BTreeMap::new(),
    };
    (intent, charge)
}

fn refund(id: &str, charge: &str, pi: &str, amount: i64, reference: Option<&str>) -> Refund {
    Refund {
        id: id.into(),
        created: START,
        charge: charge.into(),
        payment_intent: pi.into(),
        amount,
        currency: "usd".into(),
        status: RefundStatus::Succeeded,
        reference: reference.map(str::to_owned),
        metadata: BTreeMap::new(),
    }
}

/// A world with the payment objects of a paid invoice, a failed one that was voided, a
/// one-off payment without a customer, an intent that never paid, and refunds.
///
/// - `in_paid`: paid through `inpay_paid` by `pi_paid` and its charge `ch_paid` (1000, card
///   `pm_saved`), refunded by `re_300` and `re_700`.
/// - `in_void`: `pi_canceled`'s charge `ch_failed` declined; the invoice was voided, the
///   intent canceled, and `inpay_open` stays open.
/// - `pi_guest` and `ch_guest` (1000): a one-off payment with the unattached card
///   `pm_loose`, partly refunded by `re_guest`.
/// - `pi_new`: created, never confirmed.
struct Payments {
    w: World,
    customer: String,
}

fn payments() -> Payments {
    let mut w = world();
    let customer = create_customer(&mut w);
    let cus = customer.as_str();
    with_step(&mut w, |s| {
        s.create("pm_saved".into(), card("pm_saved", Some(cus)), PM_ATTACHED);
    });
    // A paid invoice: one step, as `start_subscription` makes it.
    with_step(&mut w, |s| {
        s.create(
            "in_paid".into(),
            invoice("in_paid", cus, InvStatus::Paid),
            INV_CREATED,
        );
        let (pi, ch) = paid(
            "pi_paid",
            "ch_paid",
            Some(cus),
            "pm_saved",
            Some("in_paid"),
            1000,
        );
        s.create(pi.id.clone(), pi, PI_CREATED);
        let ch = Charge {
            balance_transaction: Some("txn_1Paid".into()),
            metadata: BTreeMap::from([("order".to_owned(), "42".to_owned())]),
            ..ch
        };
        s.create(ch.id.clone(), ch, CH_SUCCEEDED);
        let ip = InvoicePayment {
            id: "inpay_paid".into(),
            created: START,
            invoice: "in_paid".into(),
            payment_intent: "pi_paid".into(),
            amount_requested: 1000,
            amount_paid: Some(1000),
            currency: "usd".into(),
            status: InpayStatus::Paid,
            paid_at: Some(START),
        };
        s.create(ip.id.clone(), ip, INPAY_PAID);
    });
    // A declined payment on an invoice that was then voided.
    with_step(&mut w, |s| {
        s.create(
            "in_void".into(),
            invoice("in_void", cus, InvStatus::Void),
            INV_CREATED,
        );
        let failed = Charge {
            id: "ch_failed".into(),
            created: START,
            customer: Some(cus.into()),
            payment_intent: "pi_canceled".into(),
            payment_method: "pm_saved".into(),
            amount: 2500,
            currency: "usd".into(),
            status: ChargeStatus::Failed,
            failure_code: Some("card_declined".into()),
            failure_message: Some("Your card was declined.".into()),
            balance_transaction: None,
            invoice: Some("in_void".into()),
            metadata: BTreeMap::new(),
        };
        s.create(failed.id.clone(), failed, CH_FAILED);
        let canceled = PaymentIntent {
            id: "pi_canceled".into(),
            created: START,
            customer: Some(cus.into()),
            amount: 2500,
            currency: "usd".into(),
            status: PiStatus::Canceled,
            payment_method: Some("pm_saved".into()),
            latest_charge: Some("ch_failed".into()),
            invoice: Some("in_void".into()),
            last_payment_error: Some(PaymentError {
                charge: "ch_failed".into(),
                payment_method: "pm_saved".into(),
                code: "card_declined".into(),
                decline_code: Some("generic_decline".into()),
                message: "Your card was declined.".into(),
            }),
            canceled_at: Some(at(2)),
            cancellation_reason: Some(CancellationReason::VoidInvoice),
            metadata: BTreeMap::from([("attempt".to_owned(), "1".to_owned())]),
        };
        s.create(canceled.id.clone(), canceled, PI_CREATED);
        let open = InvoicePayment {
            id: "inpay_open".into(),
            created: START,
            invoice: "in_void".into(),
            payment_intent: "pi_canceled".into(),
            amount_requested: 2500,
            amount_paid: None,
            currency: "usd".into(),
            status: InpayStatus::Open,
            paid_at: None,
        };
        s.create(open.id.clone(), open, Announce::ByParent);
    });
    // A one-off payment without a customer, with an unattached card.
    with_step(&mut w, |s| {
        s.create("pm_loose".into(), card("pm_loose", None), PM_SILENT);
        let (pi, ch) = paid("pi_guest", "ch_guest", None, "pm_loose", None, 1000);
        s.create(pi.id.clone(), pi, PI_CREATED);
        s.create(ch.id.clone(), ch, CH_SUCCEEDED);
    });
    with_step(&mut w, |s| {
        let new = PaymentIntent {
            id: "pi_new".into(),
            created: START,
            customer: None,
            amount: 700,
            currency: "usd".into(),
            status: PiStatus::RequiresPaymentMethod,
            payment_method: None,
            latest_charge: None,
            invoice: None,
            last_payment_error: None,
            canceled_at: None,
            cancellation_reason: None,
            metadata: BTreeMap::new(),
        };
        s.create(new.id.clone(), new, PI_CREATED);
    });
    with_step(&mut w, |s| {
        for r in [
            refund("re_300", "ch_paid", "pi_paid", 300, None),
            Refund {
                metadata: BTreeMap::from([("reason".to_owned(), "late".to_owned())]),
                ..refund(
                    "re_700",
                    "ch_paid",
                    "pi_paid",
                    700,
                    Some("1234567890123456"),
                )
            },
            refund("re_guest", "ch_guest", "pi_guest", 100, None),
        ] {
            s.create(r.id.clone(), r, RE_CREATED);
        }
    });
    Payments { w, customer }
}

fn view(w: &World, v: ApiVersion) -> View<'_> {
    w.view(w.platform().clone(), v, w.truth_len())
}

fn live<'w>(view: &View<'w>, ty: ObjectType, id: &str) -> Obj<'w> {
    match view.find(ty, id) {
        Some(Found::Live(obj)) => obj,
        _ => panic!("{id} is not live in the view"),
    }
}

fn render_live(view: &View, ty: ObjectType, id: &str) -> Value {
    render(view, &live(view, ty, id), &ExpandTree::default())
}

fn render_expanded(view: &View, ty: ObjectType, id: &str, paths: &[&str]) -> Value {
    let paths: Vec<String> = paths.iter().map(|&p| p.to_owned()).collect();
    let tree = ExpandTree::parse(ty, &paths, false).unwrap();
    render(view, &live(view, ty, id), &tree)
}

fn ids(list: &Value) -> Vec<&str> {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect()
}

fn valid(v: ApiVersion, schema: &str, body: &Value) {
    if let Err(violations) = validate_schema(v, schema, body) {
        panic!("{schema} at {}: {violations:#?}\n{body:#}", v.as_str());
    }
}

/// Every object of `payments()`, by type.
const OBJECTS: &[(ObjectType, &[&str])] = &[
    (ObjectType::PaymentMethod, &["pm_saved", "pm_loose"]),
    (
        ObjectType::PaymentIntent,
        &["pi_paid", "pi_canceled", "pi_guest", "pi_new"],
    ),
    (ObjectType::Charge, &["ch_paid", "ch_failed", "ch_guest"]),
    (ObjectType::Refund, &["re_300", "re_700", "re_guest"]),
    (ObjectType::InvoicePayment, &["inpay_paid", "inpay_open"]),
];

/// The versions that have the type.
fn versions(ty: ObjectType) -> impl Iterator<Item = ApiVersion> {
    let since = descriptor(ty).since;
    ApiVersion::ALL.into_iter().filter(move |v| *v >= since)
}

/// Fields whose value the model may leave unset (or derives from a link the model may leave
/// unset), per type: `Present` in the presence lists, set on some object and unset on
/// another. Every other field renders exactly as listed on every object.
const MODEL_OPTIONAL: &[(ObjectType, &[&str])] = &[
    (ObjectType::PaymentMethod, &["customer"]),
    (
        ObjectType::PaymentIntent,
        &[
            "customer",
            "payment_method",
            "latest_charge",
            "invoice",
            "last_payment_error",
            "canceled_at",
            "cancellation_reason",
        ],
    ),
    (
        ObjectType::Charge,
        &[
            "customer",
            "balance_transaction",
            "invoice",
            "failure_code",
            "failure_message",
        ],
    ),
    (ObjectType::Refund, &["customer"]),
    (ObjectType::InvoicePayment, &["amount_paid"]),
];

#[test]
fn each_payment_type_validates_at_every_version_it_exists_in() {
    let p = payments();
    for &(ty, objects) in OBJECTS {
        let d = descriptor(ty);
        for v in versions(ty) {
            let view = view(&p.w, v);
            for id in objects {
                let body = render_live(&view, ty, id);
                assert_eq!(body["id"], *id);
                assert_eq!(body["object"], d.object);
                valid(v, d.object, &body);
            }
        }
    }
}

#[test]
fn payment_field_presence_covers_the_schema() {
    let p = payments();
    for &(ty, objects) in OBJECTS {
        let d = descriptor(ty);
        let optional = MODEL_OPTIONAL.iter().find(|(t, _)| *t == ty).unwrap().1;
        for v in versions(ty) {
            let at = v.as_str();
            let presence = field_presence(ty, v);
            let listed: BTreeSet<&str> = presence.iter().map(|&(name, _)| name).collect();
            assert_eq!(
                listed.len(),
                presence.len(),
                "{} duplicate at {at}",
                d.object
            );
            let schema = schema_fields(v, d.object);
            let in_schema: BTreeSet<&str> = schema.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(listed, in_schema, "{} at {at}", d.object);

            let view = view(&p.w, v);
            let bodies: Vec<Value> = objects
                .iter()
                .map(|id| render_live(&view, ty, id))
                .collect();
            for &(name, p) in presence {
                let what = format!("{}.{name} at {at}", d.object);
                if optional.contains(&name) {
                    assert_eq!(p, Presence::Present, "{what} is model-optional");
                    let set = |b: &Value| b.get(name).is_some_and(|x| !x.is_null());
                    assert!(bodies.iter().any(set), "{what}: no object sets it");
                    assert!(
                        bodies.iter().any(|b| !set(b)),
                        "{what}: no object leaves it unset"
                    );
                } else {
                    for body in &bodies {
                        check(body, name, p, &format!("{what} on {}", body["id"]));
                    }
                }
            }
        }
        for name in optional {
            assert!(
                versions(ty).any(|v| field_presence(ty, v).iter().any(|(n, _)| n == name)),
                "{}.{name} is in no version's schema",
                d.object
            );
        }
    }
}

fn check(body: &Value, name: &str, p: Presence, what: &str) {
    let body = body.as_object().unwrap();
    match p {
        Presence::Present => assert!(
            body.get(name).is_some_and(|x| !x.is_null()),
            "{what} should be present and set"
        ),
        Presence::Null => assert_eq!(body.get(name), Some(&Value::Null), "{what} should be null"),
        Presence::Absent => assert!(!body.contains_key(name), "{what} should be absent"),
    }
}

#[test]
fn invoice_payment_is_absent_at_acacia() {
    let p = payments();
    let d = descriptor(ObjectType::InvoicePayment);
    assert_eq!(d.since, ApiVersion::Dahlia);
    assert_eq!(d.parent.as_ref().map(|p| p.ty), Some(ObjectType::Invoice));
    assert!(schema_fields(ApiVersion::Acacia, "invoice_payment").is_empty());
    assert!(field_presence(ObjectType::InvoicePayment, ApiVersion::Acacia).is_empty());
    // The state at a version, as a truth read renders it: every live object of every type
    // the version has.
    let state = |v: ApiVersion| -> Vec<String> {
        let view = view(&p.w, v);
        REGISTRY
            .iter()
            .filter(|d| d.since <= v)
            .flat_map(|d| view.all(d.ty))
            .map(|o| render(&view, &o, &ExpandTree::default()))
            .map(|body| body["object"].as_str().unwrap().to_owned())
            .collect()
    };
    let acacia = state(ApiVersion::Acacia);
    assert!(!acacia.iter().any(|o| o == "invoice_payment"), "{acacia:?}");
    assert!(acacia.iter().any(|o| o == "charge"));
    for v in [ApiVersion::Dahlia, ApiVersion::Endive] {
        let objects = state(v);
        assert_eq!(
            objects.iter().filter(|o| *o == "invoice_payment").count(),
            2,
            "at {}",
            v.as_str()
        );
    }
    // No acacia expand path reaches it: the invoice's `payments` is not in acacia's shape.
    let acacia = view(&p.w, ApiVersion::Acacia);
    let inv = render_expanded(&acacia, ObjectType::Invoice, "in_paid", &["payments"]);
    assert!(inv.get("payments").is_none());
    valid(ApiVersion::Acacia, "invoice", &inv);
}

#[test]
fn charge_refund_totals_are_derived() {
    let p = payments();
    for v in ApiVersion::ALL {
        let view = view(&p.w, v);
        let ch = render_live(&view, ObjectType::Charge, "ch_paid");
        assert_eq!(ch["amount"], 1000);
        assert_eq!(ch["amount_refunded"], 1000, "300 + 700");
        assert_eq!(ch["refunded"], true);
        let guest = render_live(&view, ObjectType::Charge, "ch_guest");
        assert_eq!(guest["amount_refunded"], 100);
        assert_eq!(guest["refunded"], false);
        let failed = render_live(&view, ObjectType::Charge, "ch_failed");
        assert_eq!(failed["amount_refunded"], 0);
        assert_eq!(failed["refunded"], false);
        assert_eq!(failed["amount_captured"], 0);
        assert_eq!(failed["failure_code"], "card_declined");
    }
    // Before the refunds: nothing refunded.
    let before = p.w.truth_len() - 3;
    let view = p.w.view(p.w.platform().clone(), ApiVersion::Endive, before);
    let ch = render_live(&view, ObjectType::Charge, "ch_paid");
    assert_eq!(ch["amount_refunded"], 0);
    assert_eq!(ch["refunded"], false);
}

#[test]
fn charge_refunds_list_is_absent_unless_expanded() {
    let p = payments();
    for v in ApiVersion::ALL {
        let view = view(&p.w, v);
        let plain = render_live(&view, ObjectType::Charge, "ch_paid");
        assert!(plain.get("refunds").is_none(), "at {}", v.as_str());
        let ch = render_expanded(&view, ObjectType::Charge, "ch_paid", &["refunds"]);
        let refunds = &ch["refunds"];
        assert_eq!(refunds["object"], "list");
        assert_eq!(ids(refunds), ["re_700", "re_300"], "newest first");
        assert_eq!(refunds["has_more"], false);
        assert_eq!(refunds["total_count"], 2);
        assert_eq!(refunds["url"], "/v1/charges/ch_paid/refunds");
        assert_eq!(
            refunds["data"][0],
            render_live(&view, ObjectType::Refund, "re_700")
        );
        valid(v, "charge", &ch);
        // Paths below the list go through its `data`.
        let ch = render_expanded(
            &view,
            ObjectType::Charge,
            "ch_paid",
            &["refunds.data.payment_intent"],
        );
        assert_eq!(ch["refunds"]["data"][0]["payment_intent"]["id"], "pi_paid");
        valid(v, "charge", &ch);
    }
    let unknown = |path: &str| ExpandTree::parse(ObjectType::Charge, &[path.to_owned()], false);
    assert_eq!(
        unknown("refunds.payment_intent"),
        Err(ExpandError::Unknown("refunds.payment_intent".into()))
    );
    // The invoice's payments, likewise, at the versions that have them.
    for v in [ApiVersion::Dahlia, ApiVersion::Endive] {
        let view = view(&p.w, v);
        let inv = render_live(&view, ObjectType::Invoice, "in_paid");
        assert!(inv.get("payments").is_none());
        let inv = render_expanded(&view, ObjectType::Invoice, "in_paid", &["payments"]);
        assert_eq!(ids(&inv["payments"]), ["inpay_paid"]);
        assert_eq!(
            inv["payments"]["url"],
            "/v1/invoice_payments?invoice=in_paid"
        );
        assert_eq!(inv["payments"]["data"][0]["is_default"], true);
        valid(v, "invoice", &inv);
        let inv = render_expanded(
            &view,
            ObjectType::Invoice,
            "in_paid",
            &["payments.data.payment.payment_intent"],
        );
        assert_eq!(
            inv["payments"]["data"][0]["payment"]["payment_intent"]["id"],
            "pi_paid"
        );
        valid(v, "invoice", &inv);
    }
}

#[test]
fn acacia_invoice_names_its_intent_and_charge() {
    let p = payments();
    let acacia = view(&p.w, ApiVersion::Acacia);
    let inv = render_live(&acacia, ObjectType::Invoice, "in_paid");
    assert_eq!(inv["payment_intent"], "pi_paid");
    assert_eq!(inv["charge"], "ch_paid");
    // A declined intent's latest charge is the failed one.
    let void = render_live(&acacia, ObjectType::Invoice, "in_void");
    assert_eq!(void["payment_intent"], "pi_canceled");
    assert_eq!(void["charge"], "ch_failed");
    let inv = render_expanded(
        &acacia,
        ObjectType::Invoice,
        "in_paid",
        &["payment_intent", "charge"],
    );
    assert_eq!(inv["payment_intent"]["object"], "payment_intent");
    assert_eq!(inv["charge"]["amount_refunded"], 1000);
    valid(ApiVersion::Acacia, "invoice", &inv);
    // The newer shapes name neither.
    for v in [ApiVersion::Dahlia, ApiVersion::Endive] {
        let inv = render_live(&view(&p.w, v), ObjectType::Invoice, "in_paid");
        assert!(inv.get("payment_intent").is_none() && inv.get("charge").is_none());
    }
}

#[test]
fn acacia_charge_names_its_invoice() {
    let p = payments();
    let acacia = view(&p.w, ApiVersion::Acacia);
    let ch = render_live(&acacia, ObjectType::Charge, "ch_paid");
    assert_eq!(ch["invoice"], "in_paid");
    let guest = render_live(&acacia, ObjectType::Charge, "ch_guest");
    assert_eq!(guest["invoice"], Value::Null);
    let pi = render_live(&acacia, ObjectType::PaymentIntent, "pi_paid");
    assert_eq!(pi["invoice"], "in_paid");
    let ch = render_expanded(&acacia, ObjectType::Charge, "ch_paid", &["invoice"]);
    assert_eq!(ch["invoice"]["id"], "in_paid");
    valid(ApiVersion::Acacia, "charge", &ch);
    for v in [ApiVersion::Dahlia, ApiVersion::Endive] {
        let view = view(&p.w, v);
        let ch = render_live(&view, ObjectType::Charge, "ch_paid");
        assert!(ch.get("invoice").is_none());
        let pi = render_live(&view, ObjectType::PaymentIntent, "pi_paid");
        assert!(pi.get("invoice").is_none());
    }
}

#[test]
fn payment_links_expand_to_their_objects() {
    let p = payments();
    for v in ApiVersion::ALL {
        let view = view(&p.w, v);
        let pi = render_expanded(
            &view,
            ObjectType::PaymentIntent,
            "pi_canceled",
            &["customer", "payment_method", "latest_charge.payment_intent"],
        );
        assert_eq!(pi["customer"]["object"], "customer");
        assert_eq!(pi["payment_method"]["card"]["last4"], "4242");
        assert_eq!(pi["latest_charge"]["id"], "ch_failed");
        assert_eq!(pi["latest_charge"]["payment_intent"]["id"], "pi_canceled");
        assert_eq!(pi["status"], "canceled");
        assert_eq!(pi["last_payment_error"]["charge"], "ch_failed");
        assert_eq!(pi["last_payment_error"]["payment_method"]["id"], "pm_saved");
        valid(v, "payment_intent", &pi);
        let ch = render_expanded(
            &view,
            ObjectType::Charge,
            "ch_paid",
            &["customer", "payment_intent"],
        );
        assert_eq!(ch["payment_intent"]["latest_charge"], "ch_paid");
        assert_eq!(ch["payment_method"], "pm_saved");
        assert_eq!(ch["payment_method_details"]["card"]["last4"], "4242");
        valid(v, "charge", &ch);
        let re = render_expanded(
            &view,
            ObjectType::Refund,
            "re_700",
            &["charge", "payment_intent"],
        );
        assert_eq!(re["charge"]["id"], "ch_paid");
        assert_eq!(re["payment_intent"]["id"], "pi_paid");
        assert_eq!(re["status"], "succeeded");
        assert_eq!(
            re["destination_details"]["card"]["reference"],
            "1234567890123456"
        );
        valid(v, "refund", &re);
        let pm = render_expanded(&view, ObjectType::PaymentMethod, "pm_saved", &["customer"]);
        assert_eq!(pm["customer"]["id"], p.customer.as_str());
        valid(v, "payment_method", &pm);
    }
    // From dahlia a refund names its charge's customer and payment method.
    for v in [ApiVersion::Dahlia, ApiVersion::Endive] {
        let view = view(&p.w, v);
        let re = render_expanded(&view, ObjectType::Refund, "re_300", &["customer"]);
        assert_eq!(re["customer"]["id"], p.customer.as_str());
        assert_eq!(re["payment_method"], "pm_saved");
        let guest = render_live(&view, ObjectType::Refund, "re_guest");
        assert_eq!(guest["customer"], Value::Null);
        let ip = render_expanded(
            &view,
            ObjectType::InvoicePayment,
            "inpay_paid",
            &["invoice", "payment.payment_intent"],
        );
        assert_eq!(ip["invoice"]["id"], "in_paid");
        assert_eq!(ip["payment"]["payment_intent"]["id"], "pi_paid");
        assert_eq!(ip["status"], "paid");
        assert_eq!(ip["status_transitions"]["paid_at"], START.unix_seconds());
        valid(v, "invoice_payment", &ip);
    }
}

#[test]
fn payment_method_customer_stays_an_id_once_the_customer_is_deleted() {
    let mut p = payments();
    let scope = p.w.platform().clone();
    p.w.run(
        &scope,
        Flow::DeleteCustomer {
            id: p.customer.clone(),
        },
    )
    .unwrap();
    for v in ApiVersion::ALL {
        let view = view(&p.w, v);
        let pm = render_expanded(&view, ObjectType::PaymentMethod, "pm_saved", &["customer"]);
        assert_eq!(pm["customer"], p.customer.as_str(), "at {}", v.as_str());
        valid(v, "payment_method", &pm);
        // The charge's customer expands to the deleted stub, which its schema allows.
        let ch = render_expanded(&view, ObjectType::Charge, "ch_paid", &["customer"]);
        assert_eq!(ch["customer"]["deleted"], true);
        valid(v, "charge", &ch);
    }
}

/// The IDs a list with `filters` shows, newest first: the rule of the mock's list handler.
fn listed(view: &View, ty: ObjectType, filters: &[(&str, &str)]) -> Vec<String> {
    let mut out: Vec<String> = view
        .all(ty)
        .iter()
        .filter(|o| o.default_visible())
        .filter(|o| {
            filters
                .iter()
                .all(|(k, v)| o.passes(view, k, v).expect("a good value"))
        })
        .map(|o| o.key().id)
        .collect();
    out.reverse();
    out
}

#[test]
fn detached_payment_method_leaves_the_customers_list() {
    let mut p = payments();
    let cus = p.customer.clone();
    let ty = ObjectType::PaymentMethod;
    assert_eq!(
        listed(&view(&p.w, ApiVersion::Endive), ty, &[("customer", &cus)]),
        ["pm_saved"]
    );
    with_step(&mut p.w, |s| {
        s.update::<PaymentMethod>("pm_saved", |pm| pm.customer = None, PM_DETACHED)
    });
    let view = view(&p.w, ApiVersion::Endive);
    assert!(listed(&view, ty, &[("customer", &cus)]).is_empty());
    // Still retrievable, and still listed without a customer filter.
    let pm = render_live(&view, ty, "pm_saved");
    assert_eq!(pm["customer"], Value::Null);
    assert_eq!(
        listed(&view, ty, &[("type", "card")]),
        ["pm_loose", "pm_saved"]
    );
    assert!(listed(&view, ty, &[("type", "sepa_debit")]).is_empty());
    let d = descriptor(ty);
    assert!(!(d.filter_value)("type", "bogus"));
    // The customer's sub-list selects by the same filter.
    let sub = &d.sublists[0];
    assert_eq!(sub.path, "/v1/customers/{id}/payment_methods");
    assert_eq!(sub.by, Some("customer"));
    assert!(!sub.filters.contains(&"customer"));
}

#[test]
fn payment_lists_filter_by_their_links() {
    let p = payments();
    let view = view(&p.w, ApiVersion::Endive);
    let cus = p.customer.as_str();
    assert_eq!(
        listed(&view, ObjectType::PaymentIntent, &[("customer", cus)]),
        ["pi_canceled", "pi_paid"]
    );
    assert_eq!(
        listed(&view, ObjectType::Charge, &[("payment_intent", "pi_guest")]),
        ["ch_guest"]
    );
    assert_eq!(
        listed(&view, ObjectType::Charge, &[("customer", cus)]),
        ["ch_failed", "ch_paid"]
    );
    assert_eq!(
        listed(&view, ObjectType::Refund, &[("charge", "ch_paid")]),
        ["re_700", "re_300"]
    );
    assert_eq!(
        listed(&view, ObjectType::Refund, &[("payment_intent", "pi_guest")]),
        ["re_guest"]
    );
    let ip = ObjectType::InvoicePayment;
    assert_eq!(listed(&view, ip, &[("invoice", "in_void")]), ["inpay_open"]);
    assert_eq!(
        listed(&view, ip, &[("payment[payment_intent]", "pi_paid")]),
        ["inpay_paid"]
    );
    assert_eq!(
        listed(&view, ip, &[("payment[type]", "payment_intent")]),
        ["inpay_open", "inpay_paid"]
    );
    assert!(listed(&view, ip, &[("payment[type]", "payment_record")]).is_empty());
    let d = descriptor(ip);
    assert!(!(d.filter_value)("payment[type]", "charge"));
    assert!(!(d.filter_value)("payment", "pi_paid"));
    // A refund list's charge and payment intent must exist: the mock refuses one that does
    // not, 400 for a charge and 404 for an intent (calibration T.21, T.25).
    let refunds = descriptor(ObjectType::Refund).list.as_ref().unwrap();
    let lookups: Vec<_> = refunds
        .lookups
        .iter()
        .map(|l| (l.param, l.ty, l.not_found))
        .collect();
    assert_eq!(
        lookups,
        [
            ("charge", ObjectType::Charge, false),
            ("payment_intent", ObjectType::PaymentIntent, true)
        ]
    );
}

#[test]
fn illegal_payment_status_transitions_are_refused() {
    use PiStatus::*;
    let all = [RequiresPaymentMethod, Succeeded, Canceled];
    let legal = [
        (RequiresPaymentMethod, Succeeded),
        (RequiresPaymentMethod, Canceled),
    ];
    for from in all {
        for to in all {
            assert_eq!(
                from.can_become(to),
                legal.contains(&(from, to)),
                "{from:?} -> {to:?}"
            );
        }
    }
    assert!(InpayStatus::Open.can_become(InpayStatus::Paid));
    assert!(!InpayStatus::Paid.can_become(InpayStatus::Open));
}
