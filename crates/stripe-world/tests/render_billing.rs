//! The billing types: subscription, subscription item, invoice, invoice line item and invoice
//! item, rendered at every API version (spec 6.1, 7.3, 13.2).

use std::collections::{BTreeMap, BTreeSet};

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::schema_fields;
use ductkit_stripe_schema::validator::validate_schema;
use ductkit_stripe_world::testing::{
    Announce, BillingReason, Charge, ChargeStatus, CollectionMethod, InpayStatus, InvStatus,
    Invoice, InvoiceItem, InvoiceLineItem, InvoicePayment, PaymentIntent, PaymentMethod, PiStatus,
    SubStatus, Subscription, SubscriptionItem, with_step,
};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, CustomerChange, ExpandError, ExpandTree, Flow, Found, Interval, Obj,
    ObjectKey, ObjectType, Presence, Rates, Recurring, SimTime, View, World, WorldConfig,
    descriptor, field_presence, render,
};
use serde_json::{Value, json};

const START: SimTime = SimTime(1_767_225_600_000);
const DAY: i64 = 86_400_000;
const SUB_CREATED: Announce = Announce::Events(&["customer.subscription.created"]);
const SUB_UPDATED: Announce = Announce::Events(&["customer.subscription.updated"]);
const SUB_DELETED: Announce = Announce::Events(&["customer.subscription.deleted"]);
const INV_CREATED: Announce = Announce::Events(&["invoice.created"]);
const INV_UPDATED: Announce = Announce::Events(&["invoice.updated"]);
const II_CREATED: Announce = Announce::Events(&["invoiceitem.created"]);

fn world(page_size: usize) -> World {
    World::new(WorldConfig {
        seed: 7,
        start: START,
        silent_changes: true,
        accounts: AccountsConfig {
            platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
            ..AccountsConfig::default()
        },
        nested_list_page_size: page_size,
        rates: Rates::default(),
        history: None,
    })
}

/// The catalog the billing objects link to, made by the flows.
struct Catalog {
    customer: String,
    /// A monthly price of 500.
    monthly: String,
    /// A one-time price of 300.
    one_time: String,
}

fn catalog(w: &mut World) -> Catalog {
    let scope = w.platform().clone();
    let run = |w: &mut World, flow: Flow| w.run(&scope, flow).unwrap().created[0].id.clone();
    let customer = run(
        w,
        Flow::CreateCustomer {
            email: Some("jo@example.com".into()),
            name: Some("Jo Example".into()),
        },
    );
    let product = run(
        w,
        Flow::CreateProduct {
            name: "Widget".into(),
        },
    );
    let monthly = run(
        w,
        Flow::CreatePrice {
            product: product.clone(),
            unit_amount: 500,
            currency: "usd".into(),
            recurring: Some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
    );
    let one_time = run(
        w,
        Flow::CreatePrice {
            product,
            unit_amount: 300,
            currency: "usd".into(),
            recurring: None,
        },
    );
    Catalog {
        customer,
        monthly,
        one_time,
    }
}

fn at(days: i64) -> SimTime {
    SimTime(START.0 + days * DAY)
}

/// An active subscription with no optional field set.
fn subscription(id: &str, customer: &str) -> Subscription {
    Subscription {
        id: id.into(),
        created: START,
        customer: customer.into(),
        currency: "usd".into(),
        status: SubStatus::Active,
        cancel_at_period_end: false,
        cancel_at: None,
        canceled_at: None,
        cancellation_reason: None,
        billing_cycle_anchor: START,
        latest_invoice: None,
        default_payment_method: None,
        metadata: BTreeMap::new(),
        start_date: START,
        ended_at: None,
    }
}

/// A subscription with every model field set.
fn full_subscription(id: &str, customer: &str, latest_invoice: &str) -> Subscription {
    Subscription {
        status: SubStatus::Canceled,
        cancel_at_period_end: true,
        cancel_at: Some(at(30)),
        canceled_at: Some(at(20)),
        cancellation_reason: Some("cancellation_requested".into()),
        latest_invoice: Some(latest_invoice.into()),
        default_payment_method: Some("pm_1Full".into()),
        metadata: BTreeMap::from([("plan".to_owned(), "gold".to_owned())]),
        ended_at: Some(at(30)),
        ..subscription(id, customer)
    }
}

fn item(id: &str, sub: &str, price: &str, period: (i64, i64)) -> SubscriptionItem {
    SubscriptionItem {
        id: id.into(),
        created: START,
        subscription: sub.into(),
        price: price.into(),
        quantity: 1,
        period_start: at(period.0),
        period_end: at(period.1),
        metadata: BTreeMap::new(),
    }
}

/// A draft invoice with no optional field set.
fn invoice(id: &str, customer: &str) -> Invoice {
    Invoice {
        id: id.into(),
        created: START,
        customer: customer.into(),
        subscription: None,
        status: InvStatus::Draft,
        number: None,
        currency: "usd".into(),
        collection_method: CollectionMethod::ChargeAutomatically,
        auto_advance: true,
        automatically_finalizes_at: None,
        finalized_at: None,
        paid_at: None,
        voided_at: None,
        marked_uncollectible_at: None,
        webhooks_delivered_at: None,
        attempt_count: 0,
        next_payment_attempt: None,
        period_start: START,
        period_end: START,
        billing_reason: BillingReason::Manual,
        metadata: BTreeMap::new(),
        customer_email: None,
        customer_name: None,
    }
}

/// An invoice with every model field set.
fn full_invoice(id: &str, customer: &str, sub: &str) -> Invoice {
    Invoice {
        subscription: Some(sub.into()),
        status: InvStatus::Paid,
        number: Some("A1B2C3D4-0001".into()),
        automatically_finalizes_at: Some(at(1)),
        finalized_at: Some(at(1)),
        paid_at: Some(at(1)),
        voided_at: Some(at(2)),
        marked_uncollectible_at: Some(at(2)),
        webhooks_delivered_at: Some(at(1)),
        attempt_count: 1,
        next_payment_attempt: Some(at(3)),
        period_end: at(30),
        billing_reason: BillingReason::SubscriptionCycle,
        metadata: BTreeMap::from([("order".to_owned(), "42".to_owned())]),
        customer_email: Some("jo@example.com".into()),
        customer_name: Some("Jo Example".into()),
        ..invoice(id, customer)
    }
}

/// A line billing `quantity` of `price` at `unit_amount`, from a subscription item or an
/// invoice item.
fn line(
    id: &str,
    invoice: &str,
    price: &str,
    unit_amount: i64,
    quantity: u64,
    source: (Option<&str>, Option<&str>),
) -> InvoiceLineItem {
    InvoiceLineItem {
        id: id.into(),
        invoice: invoice.into(),
        amount: unit_amount * quantity as i64,
        currency: "usd".into(),
        description: Some(format!("{quantity} × Widget")),
        quantity,
        unit_amount,
        price: price.into(),
        subscription_item: source.0.map(str::to_owned),
        invoice_item: source.1.map(str::to_owned),
        period_start: START,
        period_end: at(30),
    }
}

fn invoice_item(id: &str, customer: &str, invoice: Option<&str>, price: &str) -> InvoiceItem {
    InvoiceItem {
        id: id.into(),
        date: START,
        customer: customer.into(),
        invoice: invoice.map(str::to_owned),
        amount: 600,
        currency: "usd".into(),
        description: Some("2 × Widget".into()),
        quantity: 2,
        price: price.into(),
        unit_amount: 300,
        period_start: START,
        period_end: START,
        metadata: BTreeMap::from([("ref".to_owned(), "x".to_owned())]),
    }
}

/// Creates a subscription and its items in one step, the items announced by the
/// subscription's event.
fn create_subscription(w: &mut World, sub: Subscription, items: Vec<SubscriptionItem>) {
    with_step(w, |s| {
        s.create(sub.id.clone(), sub, SUB_CREATED);
        for i in items {
            s.create(i.id.clone(), i, Announce::ByParent);
        }
    });
}

/// Creates an invoice and its lines in one step, the lines announced by the invoice's event.
fn create_invoice(w: &mut World, inv: Invoice, lines: Vec<InvoiceLineItem>) {
    with_step(w, |s| {
        s.create(inv.id.clone(), inv, INV_CREATED);
        for l in lines {
            s.create(l.id.clone(), l, Announce::ByParent);
        }
    });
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

/// A world with one of everything twice: a plain and a full object of each type, and the
/// lines of both sources.
struct Billing {
    w: World,
    c: Catalog,
}

fn billing() -> Billing {
    let mut w = world(10);
    let c = catalog(&mut w);
    create_subscription(
        &mut w,
        subscription("sub_plain", &c.customer),
        vec![item("si_plain", "sub_plain", &c.monthly, (0, 30))],
    );
    create_invoice(
        &mut w,
        full_invoice("in_full", &c.customer, "sub_plain"),
        vec![
            // Both sources: a pending item that joined a subscription's invoice.
            line(
                "il_both",
                "in_full",
                &c.monthly,
                500,
                1,
                (Some("si_plain"), Some("ii_joined")),
            ),
            line(
                "il_si",
                "in_full",
                &c.monthly,
                500,
                1,
                (Some("si_plain"), None),
            ),
        ],
    );
    // A draft renders its customer's current email and name (T.11): the plain invoice's
    // customer has neither.
    let scope = w.platform().clone();
    let plain_customer = w
        .run(
            &scope,
            Flow::CreateCustomer {
                email: None,
                name: None,
            },
        )
        .unwrap()
        .created[0]
        .id
        .clone();
    create_invoice(
        &mut w,
        invoice("in_plain", &plain_customer),
        vec![InvoiceLineItem {
            description: None,
            ..line(
                "il_ii",
                "in_plain",
                &c.one_time,
                300,
                2,
                (None, Some("ii_pending")),
            )
        }],
    );
    create_subscription(
        &mut w,
        full_subscription("sub_full", &c.customer, "in_full"),
        vec![SubscriptionItem {
            quantity: 3,
            metadata: BTreeMap::from([("seat".to_owned(), "a".to_owned())]),
            ..item("si_full", "sub_full", &c.monthly, (0, 30))
        }],
    );
    with_step(&mut w, |s| {
        let joined = invoice_item("ii_joined", &c.customer, Some("in_full"), &c.one_time);
        s.create(joined.id.clone(), joined, II_CREATED);
        let pending = InvoiceItem {
            description: None,
            metadata: BTreeMap::new(),
            ..invoice_item("ii_pending", &c.customer, None, &c.one_time)
        };
        s.create(pending.id.clone(), pending, II_CREATED);
    });
    pay_full_invoice(&mut w, &c.customer);
    Billing { w, c }
}

/// `in_full`'s payment (Task 16): the card `pm_1Full` (also `sub_full`'s default), an
/// intent and its charge, and the invoice payment that names them.
fn pay_full_invoice(w: &mut World, customer: &str) {
    with_step(w, |s| {
        let pm = PaymentMethod {
            id: "pm_1Full".into(),
            created: START,
            customer: Some(customer.into()),
            brand: "visa".into(),
            last4: "4242".into(),
            exp_month: 12,
            exp_year: 2034,
        };
        s.create(
            pm.id.clone(),
            pm,
            Announce::Events(&["payment_method.attached"]),
        );
        let pi = PaymentIntent {
            id: "pi_1Full".into(),
            created: START,
            customer: Some(customer.into()),
            amount: 1000,
            currency: "usd".into(),
            status: PiStatus::Succeeded,
            payment_method: Some("pm_1Full".into()),
            latest_charge: Some("ch_1Full".into()),
            invoice: Some("in_full".into()),
            last_payment_error: None,
            canceled_at: None,
            cancellation_reason: None,
            metadata: BTreeMap::new(),
        };
        s.create(
            pi.id.clone(),
            pi,
            Announce::Events(&["payment_intent.succeeded"]),
        );
        let ch = Charge {
            id: "ch_1Full".into(),
            created: START,
            customer: Some(customer.into()),
            payment_intent: "pi_1Full".into(),
            payment_method: "pm_1Full".into(),
            amount: 1000,
            currency: "usd".into(),
            status: ChargeStatus::Succeeded,
            failure_code: None,
            failure_message: None,
            balance_transaction: None,
            invoice: Some("in_full".into()),
            metadata: BTreeMap::new(),
        };
        s.create(ch.id.clone(), ch, Announce::Events(&["charge.succeeded"]));
        let ip = InvoicePayment {
            id: "inpay_1Full".into(),
            created: START,
            invoice: "in_full".into(),
            payment_intent: "pi_1Full".into(),
            amount_requested: 1000,
            amount_paid: Some(1000),
            currency: "usd".into(),
            status: InpayStatus::Paid,
            paid_at: Some(START),
        };
        s.create(
            ip.id.clone(),
            ip,
            Announce::Events(&["invoice_payment.paid"]),
        );
    });
}

/// Every object of `billing()`, by type: the full ones first.
const OBJECTS: &[(ObjectType, &[&str])] = &[
    (ObjectType::Subscription, &["sub_full", "sub_plain"]),
    (ObjectType::SubscriptionItem, &["si_full", "si_plain"]),
    (ObjectType::Invoice, &["in_full", "in_plain"]),
    (ObjectType::InvoiceLineItem, &["il_both", "il_si", "il_ii"]),
    (ObjectType::InvoiceItem, &["ii_joined", "ii_pending"]),
];

#[test]
fn each_billing_type_validates_at_every_version() {
    let b = billing();
    for v in ApiVersion::ALL {
        let view = view(&b.w, v);
        for &(ty, objects) in OBJECTS {
            let d = descriptor(ty);
            for id in objects {
                let body = render_live(&view, ty, id);
                assert_eq!(body["id"], *id);
                assert_eq!(body["object"], d.object);
                if let Err(violations) = validate_schema(v, d.object, &body) {
                    panic!("{id} at {}: {violations:#?}\n{body:#}", v.as_str());
                }
            }
        }
    }
}

#[test]
fn subscription_default_payment_method_expands() {
    let b = billing();
    for v in ApiVersion::ALL {
        let view = view(&b.w, v);
        let path = ["default_payment_method"];
        let full = render_expanded(&view, ObjectType::Subscription, "sub_full", &path);
        let pm = &full["default_payment_method"];
        assert_eq!(pm["id"], "pm_1Full", "{v:?}");
        assert_eq!(pm["object"], "payment_method", "{v:?}");
        assert_eq!(validate_schema(v, "subscription", &full), Ok(()), "{v:?}");
        // Unset, it stays null when expanded.
        let plain = render_expanded(&view, ObjectType::Subscription, "sub_plain", &path);
        assert_eq!(plain["default_payment_method"], Value::Null, "{v:?}");
    }
}

#[test]
fn invoice_default_payment_method_paths_are_a_payment_methods() {
    let parse = |p: &str| ExpandTree::parse(ObjectType::Invoice, &[p.to_owned()], false);
    assert!(parse("default_payment_method").is_ok());
    assert!(parse("default_payment_method.customer").is_ok());
    assert_eq!(
        parse("default_payment_method.bogus"),
        Err(ExpandError::Unknown("default_payment_method.bogus".into()))
    );
    // The field is never set: expanded, it stays null.
    let b = billing();
    let view = view(&b.w, ApiVersion::Endive);
    let inv = render_expanded(
        &view,
        ObjectType::Invoice,
        "in_full",
        &["default_payment_method"],
    );
    assert_eq!(inv["default_payment_method"], Value::Null);
}

#[test]
fn expanded_billing_objects_validate_at_every_version() {
    let b = billing();
    for v in ApiVersion::ALL {
        let view = view(&b.w, v);
        let sub = render_expanded(
            &view,
            ObjectType::Subscription,
            "sub_full",
            &["customer", "latest_invoice.customer"],
        );
        assert_eq!(sub["customer"]["id"], b.c.customer.as_str());
        assert_eq!(sub["latest_invoice"]["id"], "in_full");
        assert_eq!(sub["latest_invoice"]["customer"]["object"], "customer");
        let ii = render_expanded(
            &view,
            ObjectType::InvoiceItem,
            "ii_joined",
            &["customer", "invoice"],
        );
        assert_eq!(ii["invoice"]["id"], "in_full");
        let line = render_expanded(
            &view,
            ObjectType::InvoiceLineItem,
            "il_both",
            &["subscription"],
        );
        assert_eq!(line["subscription"]["id"], "sub_plain");
        let inv = render_expanded(&view, ObjectType::Invoice, "in_full", &["customer"]);
        assert_eq!(inv["customer"]["object"], "customer");
        for (schema, body) in [
            ("subscription", &sub),
            ("invoiceitem", &ii),
            ("line_item", &line),
            ("invoice", &inv),
        ] {
            if let Err(violations) = validate_schema(v, schema, body) {
                panic!("{schema} at {}: {violations:#?}", v.as_str());
            }
        }
    }
    // Only acacia's invoice has a top-level `subscription`.
    let acacia = view(&b.w, ApiVersion::Acacia);
    let inv = render_expanded(&acacia, ObjectType::Invoice, "in_full", &["subscription"]);
    assert_eq!(inv["subscription"]["id"], "sub_plain");
    assert_eq!(validate_schema(ApiVersion::Acacia, "invoice", &inv), Ok(()));
    let ii = render_expanded(
        &acacia,
        ObjectType::InvoiceLineItem,
        "il_both",
        &["invoice_item"],
    );
    assert_eq!(ii["invoice_item"]["id"], "ii_joined");
}

/// Fields whose value the model may leave unset, per type: `Present` in the presence lists
/// (the convention: as for an object with every model field set), and `null` or absent on
/// at least one of the plain objects.
const MODEL_OPTIONAL: &[(ObjectType, &[&str])] = &[
    (
        ObjectType::Subscription,
        &[
            "cancel_at",
            "canceled_at",
            "ended_at",
            "latest_invoice",
            "default_payment_method",
        ],
    ),
    (ObjectType::SubscriptionItem, &[]),
    (
        ObjectType::Invoice,
        &[
            "number",
            "subscription",
            "subscription_details",
            "parent",
            // Acacia's: set once an invoice payment exists.
            "payment_intent",
            "charge",
            "automatically_finalizes_at",
            "webhooks_delivered_at",
            "effective_at",
            "ending_balance",
            "customer_email",
            "customer_name",
            "next_payment_attempt",
        ],
    ),
    (
        ObjectType::InvoiceLineItem,
        &[
            "description",
            "subscription",
            "invoice_item",
            "subscription_item",
        ],
    ),
    (ObjectType::InvoiceItem, &["description", "invoice"]),
];

#[test]
fn billing_field_presence_covers_the_schema() {
    let b = billing();
    for &(ty, objects) in OBJECTS {
        let d = descriptor(ty);
        let optional = MODEL_OPTIONAL.iter().find(|(t, _)| *t == ty).unwrap().1;
        for v in ApiVersion::ALL {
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

            let view = view(&b.w, v);
            let full = render_live(&view, ty, objects[0]);
            let plains: Vec<Value> = objects[1..]
                .iter()
                .map(|id| render_live(&view, ty, id))
                .collect();
            for &(name, p) in presence {
                let is_optional = optional.contains(&name);
                assert!(
                    !is_optional || p == Presence::Present,
                    "{}.{name} is model-optional but listed {p:?} at {at}",
                    d.object
                );
                // The full object: exactly as listed.
                check(
                    &full,
                    name,
                    p,
                    &format!("{}.{name} (full) at {at}", d.object),
                );
                for body in &plains {
                    if !is_optional {
                        check(body, name, p, &format!("{}.{name} at {at}", d.object));
                    }
                }
                // A model-optional field also renders unset on some plain object.
                if is_optional {
                    assert!(
                        plains
                            .iter()
                            .any(|body| body.get(name).is_none_or(Value::is_null)),
                        "{}.{name}: no plain object leaves it unset at {at}",
                        d.object
                    );
                }
            }
        }
        // Every model-optional name is a field of some version.
        for name in optional {
            assert!(
                ApiVersion::ALL
                    .iter()
                    .any(|&v| field_presence(ty, v).iter().any(|(n, _)| n == name)),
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
fn embedded_items_are_the_first_page_of_children() {
    let mut w = world(2);
    let c = catalog(&mut w);
    let items: Vec<SubscriptionItem> = (1..=5)
        .map(|n| item(&format!("si_{n}"), "sub_1", &c.monthly, (0, 30)))
        .collect();
    create_subscription(&mut w, subscription("sub_1", &c.customer), items);
    for v in ApiVersion::ALL {
        let view = view(&w, v);
        let sub = render_live(&view, ObjectType::Subscription, "sub_1");
        let embedded = &sub["items"];
        assert_eq!(embedded["object"], "list");
        assert_eq!(ids(embedded), ["si_1", "si_2"], "creation order");
        assert_eq!(embedded["has_more"], true);
        assert_eq!(embedded["total_count"], 5);
        assert_eq!(embedded["url"], "/v1/subscription_items?subscription=sub_1");
        let alone: Vec<Value> = ["si_1", "si_2"]
            .iter()
            .map(|id| render_live(&view, ObjectType::SubscriptionItem, id))
            .collect();
        assert_eq!(embedded["data"], json!(alone), "at {}", v.as_str());
        assert_eq!(validate_schema(v, "subscription", &sub), Ok(()));
    }
    // A short list: no more, all of them.
    with_step(&mut w, |s| {
        for n in 3..=5 {
            s.delete(
                ObjectType::SubscriptionItem,
                &format!("si_{n}"),
                Announce::ByParent,
            );
        }
        s.touch(ObjectType::Subscription, "sub_1", SUB_UPDATED);
    });
    let sub = render_live(
        &view(&w, ApiVersion::Endive),
        ObjectType::Subscription,
        "sub_1",
    );
    assert_eq!(ids(&sub["items"]), ["si_1", "si_2"]);
    assert_eq!(sub["items"]["has_more"], false);
    assert_eq!(sub["items"]["total_count"], 2);
}

#[test]
fn invoice_lines_embed_newest_first() {
    let mut w = world(2);
    let c = catalog(&mut w);
    let lines = (1..=3)
        .map(|n| {
            line(
                &format!("il_{n}"),
                "in_1",
                &c.one_time,
                300,
                1,
                (None, Some("ii_x")),
            )
        })
        .collect();
    create_invoice(&mut w, invoice("in_1", &c.customer), lines);
    for v in ApiVersion::ALL {
        let view = view(&w, v);
        let inv = render_live(&view, ObjectType::Invoice, "in_1");
        assert_eq!(ids(&inv["lines"]), ["il_3", "il_2"], "at {}", v.as_str());
        assert_eq!(inv["lines"]["has_more"], true);
        assert_eq!(inv["lines"]["total_count"], 3);
        assert_eq!(inv["lines"]["url"], "/v1/invoices/in_1/lines");
        assert_eq!(
            inv["lines"]["data"][0],
            render_live(&view, ObjectType::InvoiceLineItem, "il_3")
        );
        assert_eq!(validate_schema(v, "invoice", &inv), Ok(()));
    }
}

#[test]
fn invoice_amounts_are_the_sum_of_live_lines() {
    let mut w = world(10);
    let c = catalog(&mut w);
    create_invoice(
        &mut w,
        invoice("in_1", &c.customer),
        vec![
            line("il_1", "in_1", &c.one_time, 300, 2, (None, Some("ii_1"))),
            line("il_2", "in_1", &c.monthly, 500, 1, (None, Some("ii_2"))),
        ],
    );
    let amounts = |w: &World, v: ApiVersion| {
        let inv = render_live(&view(w, v), ObjectType::Invoice, "in_1");
        [
            "subtotal",
            "total",
            "amount_due",
            "amount_paid",
            "amount_remaining",
        ]
        .map(|k| inv[k].as_i64().unwrap())
    };
    for v in ApiVersion::ALL {
        assert_eq!(amounts(&w, v), [1100, 1100, 1100, 0, 1100]);
    }
    // Deleting a line lowers the sums.
    with_step(&mut w, |s| {
        s.delete(ObjectType::InvoiceLineItem, "il_1", Announce::ByParent);
        s.touch(ObjectType::Invoice, "in_1", INV_UPDATED);
    });
    for v in ApiVersion::ALL {
        assert_eq!(amounts(&w, v), [500, 500, 500, 0, 500]);
    }
    // Paid: the total is paid and nothing remains.
    with_step(&mut w, |s| {
        s.update::<Invoice>(
            "in_1",
            |i| {
                i.status = InvStatus::Paid;
                i.paid_at = Some(START);
                i.finalized_at = Some(START);
            },
            INV_UPDATED,
        )
    });
    for v in ApiVersion::ALL {
        assert_eq!(amounts(&w, v), [500, 500, 500, 500, 0]);
    }
    let acacia = render_live(&view(&w, ApiVersion::Acacia), ObjectType::Invoice, "in_1");
    assert_eq!(acacia["paid"], true);
}

#[test]
fn line_unit_amount_and_invoice_customer_copies_are_frozen() {
    let mut w = world(10);
    let c = catalog(&mut w);
    // Finalized: its copies are frozen (a draft's follow the customer, T.11).
    let inv = Invoice {
        status: InvStatus::Open,
        finalized_at: Some(START),
        customer_email: Some("jo@example.com".into()),
        ..invoice("in_1", &c.customer)
    };
    // Billed at 250 although the price now asks 300.
    create_invoice(
        &mut w,
        inv,
        vec![line(
            "il_1",
            "in_1",
            &c.one_time,
            250,
            2,
            (None, Some("ii_1")),
        )],
    );
    let scope = w.platform().clone();
    w.run(
        &scope,
        Flow::UpdateCustomer {
            id: c.customer.clone(),
            change: CustomerChange {
                email: Some(Some("new@example.com".into())),
                ..CustomerChange::default()
            },
        },
    )
    .unwrap();
    for v in ApiVersion::ALL {
        let view = view(&w, v);
        let inv = render_live(&view, ObjectType::Invoice, "in_1");
        assert_eq!(inv["customer_email"], "jo@example.com");
        assert_eq!(inv["subtotal"], 500);
        let l = render_live(&view, ObjectType::InvoiceLineItem, "il_1");
        assert_eq!(l["amount"], 500);
        match v {
            ApiVersion::Acacia => {
                assert_eq!(l["unit_amount_excluding_tax"], "250");
                assert_eq!(l["price"]["id"], c.one_time.as_str());
            }
            ApiVersion::Dahlia | ApiVersion::Endive => {
                assert_eq!(l["pricing"]["unit_amount_decimal"], "250");
                assert_eq!(l["pricing"]["price_details"]["price"], c.one_time.as_str());
            }
        }
    }
}

#[test]
#[should_panic(expected = "ByParent")]
fn by_parent_child_write_requires_the_parent_event() {
    let mut w = world(10);
    let c = catalog(&mut w);
    create_subscription(
        &mut w,
        subscription("sub_1", &c.customer),
        vec![item("si_1", "sub_1", &c.monthly, (0, 30))],
    );
    with_step(&mut w, |s| {
        s.update::<SubscriptionItem>("si_1", |i| i.quantity = 2, Announce::ByParent)
    });
}

#[test]
fn by_parent_child_write_with_a_touch_gives_the_parent_a_new_version() {
    let mut w = world(10);
    let c = catalog(&mut w);
    create_subscription(
        &mut w,
        subscription("sub_1", &c.customer),
        vec![item("si_1", "sub_1", &c.monthly, (0, 30))],
    );
    let before = live(
        &view(&w, ApiVersion::Endive),
        ObjectType::Subscription,
        "sub_1",
    )
    .version();
    with_step(&mut w, |s| {
        s.update::<SubscriptionItem>("si_1", |i| i.quantity = 2, Announce::ByParent);
        s.touch(ObjectType::Subscription, "sub_1", SUB_UPDATED);
    });
    let view = view(&w, ApiVersion::Endive);
    assert_eq!(
        live(&view, ObjectType::Subscription, "sub_1").version(),
        before + 1
    );
    let sub = render_live(&view, ObjectType::Subscription, "sub_1");
    assert_eq!(sub["items"]["data"][0]["quantity"], 2);
    // The subscription's event shows the change as of the step's end.
    let last = w.events().last().unwrap();
    assert_eq!(last.ty, "customer.subscription.updated");
    assert_eq!(last.seq, w.truth_len());
}

#[test]
fn acacia_subscription_period_comes_from_its_items() {
    let mut w = world(1);
    let c = catalog(&mut w);
    create_subscription(
        &mut w,
        subscription("sub_1", &c.customer),
        vec![
            item("si_1", "sub_1", &c.monthly, (5, 30)),
            // Beyond the embedded page: the period reads every item.
            item("si_2", "sub_1", &c.monthly, (2, 40)),
        ],
    );
    let acacia = render_live(
        &view(&w, ApiVersion::Acacia),
        ObjectType::Subscription,
        "sub_1",
    );
    assert_eq!(acacia["current_period_start"], at(2).unix_seconds());
    assert_eq!(acacia["current_period_end"], at(40).unix_seconds());
    assert!(
        acacia["items"]["data"][0]
            .get("current_period_start")
            .is_none()
    );
    for v in [ApiVersion::Dahlia, ApiVersion::Endive] {
        let view = view(&w, v);
        let sub = render_live(&view, ObjectType::Subscription, "sub_1");
        assert!(sub.get("current_period_start").is_none());
        let si = render_live(&view, ObjectType::SubscriptionItem, "si_2");
        assert_eq!(si["current_period_start"], at(2).unix_seconds());
        assert_eq!(si["current_period_end"], at(40).unix_seconds());
    }
    // A subscription without live items (its items are written after it in its step)
    // renders its billing cycle anchor as both bounds.
    create_subscription(&mut w, subscription("sub_empty", &c.customer), Vec::new());
    let empty = render_live(
        &view(&w, ApiVersion::Acacia),
        ObjectType::Subscription,
        "sub_empty",
    );
    assert_eq!(empty["current_period_start"], START.unix_seconds());
    assert_eq!(empty["current_period_end"], START.unix_seconds());
}

#[test]
fn acacia_line_type_follows_its_source() {
    let b = billing();
    let acacia = view(&b.w, ApiVersion::Acacia);
    let si = render_live(&acacia, ObjectType::InvoiceLineItem, "il_si");
    assert_eq!(si["type"], "subscription");
    assert_eq!(si["subscription_item"], "si_plain");
    assert!(si.get("invoice_item").is_none());
    assert_eq!(si["subscription"], "sub_plain");
    assert_eq!(si["price"]["id"], b.c.monthly.as_str());
    let ii = render_live(&acacia, ObjectType::InvoiceLineItem, "il_ii");
    assert_eq!(ii["type"], "invoiceitem");
    assert_eq!(ii["invoice_item"], "ii_pending");
    assert!(ii.get("subscription_item").is_none());
    assert_eq!(ii["subscription"], Value::Null);
    for v in [ApiVersion::Dahlia, ApiVersion::Endive] {
        let view = view(&b.w, v);
        let si = render_live(&view, ObjectType::InvoiceLineItem, "il_si");
        assert_eq!(si["parent"]["type"], "subscription_item_details");
        assert_eq!(
            si["parent"]["subscription_item_details"]["subscription_item"],
            "si_plain"
        );
        assert_eq!(
            si["parent"]["subscription_item_details"]["subscription"],
            "sub_plain"
        );
        assert!(si.get("type").is_none() && si.get("price").is_none());
        let ii = render_live(&view, ObjectType::InvoiceLineItem, "il_ii");
        assert_eq!(ii["parent"]["type"], "invoice_item_details");
        assert_eq!(
            ii["parent"]["invoice_item_details"]["invoice_item"],
            "ii_pending"
        );
        assert_eq!(
            ii["pricing"]["price_details"]["price"],
            b.c.one_time.as_str()
        );
    }
    // The invoice: acacia's `subscription`, the newer `parent`.
    let inv = render_live(&acacia, ObjectType::Invoice, "in_full");
    assert_eq!(inv["subscription"], "sub_plain");
    let endive = render_live(
        &view(&b.w, ApiVersion::Endive),
        ObjectType::Invoice,
        "in_full",
    );
    assert_eq!(
        endive["parent"]["subscription_details"]["subscription"],
        "sub_plain"
    );
    assert!(endive.get("subscription").is_none() && endive.get("paid").is_none());
}

#[test]
fn illegal_status_transition_is_refused() {
    use SubStatus::*;
    assert!(!Canceled.can_become(Active));
    let legal = [
        (Incomplete, Active),
        (Incomplete, IncompleteExpired),
        (Active, PastDue),
        (PastDue, Active),
        (Active, Canceled),
        (PastDue, Canceled),
    ];
    let all = [Incomplete, IncompleteExpired, Active, PastDue, Canceled];
    for from in all {
        for to in all {
            assert_eq!(
                from.can_become(to),
                legal.contains(&(from, to)),
                "{from:?} -> {to:?}"
            );
        }
    }
}

/// The IDs a list with `filters` shows, newest first: the rule of the mock's list handler.
fn listed(view: &View, ty: ObjectType, filters: &[(&str, &str)]) -> Vec<String> {
    let d = descriptor(ty);
    let defaults = !filters.iter().any(|(k, _)| d.default_unless.contains(k));
    let mut out: Vec<String> = view
        .all(ty)
        .iter()
        .filter(|o| !defaults || o.default_visible())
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
fn subscriptions_list_hides_canceled_by_default_and_supports_all_and_ended() {
    let mut w = world(10);
    let c = catalog(&mut w);
    for (id, status) in [
        ("sub_active", SubStatus::Active),
        ("sub_canceled", SubStatus::Canceled),
        ("sub_expired", SubStatus::IncompleteExpired),
        ("sub_due", SubStatus::PastDue),
    ] {
        let sub = Subscription {
            status,
            ..subscription(id, &c.customer)
        };
        let si = item(&id.replace("sub_", "si_"), id, &c.monthly, (0, 30));
        create_subscription(&mut w, sub, vec![si]);
    }
    let view = view(&w, ApiVersion::Endive);
    let ty = ObjectType::Subscription;
    assert_eq!(
        listed(&view, ty, &[]),
        ["sub_due", "sub_expired", "sub_active"]
    );
    assert_eq!(
        listed(&view, ty, &[("status", "all")]),
        ["sub_due", "sub_expired", "sub_canceled", "sub_active"]
    );
    assert_eq!(
        listed(&view, ty, &[("status", "ended")]),
        ["sub_expired", "sub_canceled"]
    );
    assert_eq!(
        listed(&view, ty, &[("status", "canceled")]),
        ["sub_canceled"]
    );
    assert_eq!(listed(&view, ty, &[("status", "past_due")]), ["sub_due"]);
    assert!(listed(&view, ty, &[("status", "trialing")]).is_empty());
    assert_eq!(
        listed(&view, ty, &[("price", c.monthly.as_str())]),
        ["sub_due", "sub_expired", "sub_active"]
    );
    assert!(listed(&view, ty, &[("price", c.one_time.as_str())]).is_empty());
    assert_eq!(
        listed(
            &view,
            ty,
            &[("customer", c.customer.as_str()), ("status", "active")]
        ),
        ["sub_active"]
    );
    let d = descriptor(ty);
    assert!(!(d.filter_value)("status", "bogus"));
    assert!((d.filter_value)("status", "incomplete_expired"));
    // The items list is the embedded list's: creation order, by subscription.
    let items = descriptor(ObjectType::SubscriptionItem);
    assert_eq!(items.list.as_ref().unwrap().required, ["subscription"]);
    let si = view.all(ObjectType::SubscriptionItem);
    assert_eq!(
        si[0].passes(&view, "subscription", "sub_active"),
        Some(true)
    );
    assert_eq!(si[0].passes(&view, "subscription", "sub_due"), Some(false));
}

#[test]
fn invoices_list_by_status_customer_and_subscription() {
    let b = billing();
    let view = view(&b.w, ApiVersion::Dahlia);
    let ty = ObjectType::Invoice;
    assert_eq!(listed(&view, ty, &[]), ["in_plain", "in_full"]);
    assert_eq!(listed(&view, ty, &[("status", "paid")]), ["in_full"]);
    assert_eq!(listed(&view, ty, &[("status", "draft")]), ["in_plain"]);
    assert!(listed(&view, ty, &[("status", "void")]).is_empty());
    assert_eq!(
        listed(&view, ty, &[("subscription", "sub_plain")]),
        ["in_full"]
    );
    // The plain invoice belongs to another customer.
    assert_eq!(
        listed(&view, ty, &[("customer", b.c.customer.as_str())]),
        ["in_full"]
    );
    assert!(!(descriptor(ty).filter_value)("status", "deleted"));
}

#[test]
fn invoiceitems_created_filter_reads_date() {
    let mut w = world(10);
    let c = catalog(&mut w);
    with_step(&mut w, |s| {
        for (id, date) in [("ii_early", at(1)), ("ii_late", at(3))] {
            let ii = InvoiceItem {
                date,
                ..invoice_item(id, &c.customer, None, &c.one_time)
            };
            s.create(ii.id.clone(), ii, II_CREATED);
        }
    });
    let view = view(&w, ApiVersion::Endive);
    let ty = ObjectType::InvoiceItem;
    let day2 = at(2).unix_seconds().to_string();
    let day3 = at(3).unix_seconds().to_string();
    assert_eq!(listed(&view, ty, &[("created[gt]", &day2)]), ["ii_late"]);
    assert_eq!(listed(&view, ty, &[("created[lt]", &day2)]), ["ii_early"]);
    assert_eq!(listed(&view, ty, &[("created[gte]", &day3)]), ["ii_late"]);
    assert_eq!(listed(&view, ty, &[("created[lte]", &day3)]).len(), 2);
    assert_eq!(listed(&view, ty, &[("created", &day3)]), ["ii_late"]);
    // What the list filters on is what the item shows as `date`.
    let late = render_live(&view, ty, "ii_late");
    assert_eq!(late["date"].to_string(), day3);
    assert!(late.get("created").is_none());
    let d = descriptor(ty);
    assert!(!d.has_created);
    assert!(!d.list.as_ref().unwrap().created);
    assert!(d.filters.contains(&"created"));
    assert!((d.filter_value)("created[gt]", "1"));
    assert!(!(d.filter_value)("created[gt]", "soon"));
    assert!(!(d.filter_value)("created[eq]", "1"));
    assert!(!(d.filter_value)("pending", "maybe"));
}

#[test]
fn invoiceitems_list_by_pending_and_invoice() {
    let b = billing();
    let view = view(&b.w, ApiVersion::Acacia);
    let ty = ObjectType::InvoiceItem;
    assert_eq!(listed(&view, ty, &[("pending", "true")]), ["ii_pending"]);
    assert_eq!(listed(&view, ty, &[("pending", "false")]), ["ii_joined"]);
    assert_eq!(listed(&view, ty, &[("invoice", "in_full")]), ["ii_joined"]);
}

#[test]
fn a_child_names_its_parent() {
    let b = billing();
    let scope = b.w.platform().clone();
    let key = |ty, id: &str| ObjectKey {
        scope: scope.clone(),
        ty,
        id: id.to_owned(),
    };
    assert_eq!(
        b.w.parent_of(&key(ObjectType::InvoiceLineItem, "il_si")),
        Some(key(ObjectType::Invoice, "in_full"))
    );
    assert_eq!(
        b.w.parent_of(&key(ObjectType::SubscriptionItem, "si_full")),
        Some(key(ObjectType::Subscription, "sub_full"))
    );
    assert_eq!(b.w.parent_of(&key(ObjectType::Invoice, "in_full")), None);
    assert_eq!(
        b.w.parent_of(&key(ObjectType::InvoiceLineItem, "il_none")),
        None
    );
}

#[test]
fn canceled_subscription_renders_its_cancellation() {
    let b = billing();
    for v in ApiVersion::ALL {
        let sub = render_live(&view(&b.w, v), ObjectType::Subscription, "sub_full");
        assert_eq!(sub["status"], "canceled");
        assert_eq!(
            sub["cancellation_details"]["reason"],
            "cancellation_requested"
        );
        assert_eq!(sub["canceled_at"], at(20).unix_seconds());
        let plain = render_live(&view(&b.w, v), ObjectType::Subscription, "sub_plain");
        assert_eq!(plain["cancellation_details"]["reason"], Value::Null);
    }
    // A cancellation is a write like any other.
    let mut w = b.w;
    with_step(&mut w, |s| {
        s.update::<Subscription>(
            "sub_plain",
            |x| {
                x.status = SubStatus::Canceled;
                x.canceled_at = Some(at(5));
                x.ended_at = Some(at(5));
            },
            SUB_DELETED,
        )
    });
    let sub = render_live(
        &view(&w, ApiVersion::Dahlia),
        ObjectType::Subscription,
        "sub_plain",
    );
    assert_eq!(sub["ended_at"], at(5).unix_seconds());
}
