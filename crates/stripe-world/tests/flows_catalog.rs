#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::BTreeSet;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::schema_fields;
use ductkit_stripe_schema::validator::validate_schema;
use ductkit_stripe_world::{
    AccountId, AccountsConfig, CustomerChange, ExpandTree, Flow, FlowError, Found, Interval,
    ObjectKey, ObjectType, Presence, Rates, Recurring, SimTime, View, World, WorldConfig,
    field_presence, render, render_deleted,
};
use serde_json::Value;

const START: SimTime = SimTime(1_767_225_600_000);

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

fn run(w: &mut World, flow: Flow) -> Result<Vec<ObjectKey>, FlowError> {
    let scope = w.platform().clone();
    w.run(&scope, flow).map(|r| r.created)
}

fn create(w: &mut World, flow: Flow) -> String {
    let created = run(w, flow).expect("the flow runs");
    assert_eq!(created.len(), 1, "one object created");
    created[0].id.clone()
}

fn product(w: &mut World) -> String {
    create(
        w,
        Flow::CreateProduct {
            name: "Basic plan".into(),
        },
    )
}

fn price(w: &mut World, product: &str, recurring: bool) -> String {
    create(
        w,
        Flow::CreatePrice {
            product: product.to_owned(),
            unit_amount: 1999,
            currency: "usd".into(),
            recurring: recurring.then_some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
    )
}

fn view(w: &World, v: ApiVersion) -> View<'_> {
    w.view(w.platform().clone(), v, w.truth_len())
}

fn render_live(view: &View, ty: ObjectType, id: &str, expand: &ExpandTree) -> Value {
    match view.find(ty, id) {
        Some(Found::Live(obj)) => render(view, &obj, expand),
        _ => panic!("{id} is not live in the view"),
    }
}

fn event_names(w: &World, from: usize) -> Vec<&'static str> {
    w.events()[from..].iter().map(|e| e.ty).collect()
}

#[test]
fn create_customer_draws_ids_and_an_invoice_prefix() {
    let mut w = world();
    let id = create(
        &mut w,
        Flow::CreateCustomer {
            email: Some("jo@example.com".into()),
            name: Some("Jo".into()),
        },
    );
    assert!(id.starts_with("cus_") && id.len() == 4 + 14, "{id}");
    let body = render_live(
        &view(&w, ApiVersion::Endive),
        ObjectType::Customer,
        &id,
        &ExpandTree::default(),
    );
    assert_eq!(body["email"], "jo@example.com");
    assert_eq!(body["name"], "Jo");
    let prefix = body["invoice_prefix"].as_str().unwrap();
    assert_eq!(prefix.len(), 8);
    assert!(
        prefix
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    );
    assert_eq!(event_names(&w, 0), ["customer.created"]);

    // The same seed draws the same IDs.
    let mut again = world();
    let same = create(
        &mut again,
        Flow::CreateCustomer {
            email: None,
            name: None,
        },
    );
    assert_eq!(same, id);
}

#[test]
fn update_customer_changes_only_what_it_names() {
    let mut w = world();
    let id = create(
        &mut w,
        Flow::CreateCustomer {
            email: Some("jo@example.com".into()),
            name: Some("Jo".into()),
        },
    );
    let change = CustomerChange {
        email: Some(None),
        description: Some(Some("vip".into())),
        ..CustomerChange::default()
    };
    run(
        &mut w,
        Flow::UpdateCustomer {
            id: id.clone(),
            change,
        },
    )
    .unwrap();
    let body = render_live(
        &view(&w, ApiVersion::Acacia),
        ObjectType::Customer,
        &id,
        &ExpandTree::default(),
    );
    assert_eq!(body["email"], Value::Null);
    assert_eq!(body["description"], "vip");
    assert_eq!(body["name"], "Jo");
    assert_eq!(event_names(&w, 0), ["customer.created", "customer.updated"]);
}

#[test]
fn an_update_that_changes_nothing_emits_nothing() {
    let mut w = world();
    let p = product(&mut w);
    let (len, events) = (w.truth_len(), w.events().len());
    run(
        &mut w,
        Flow::UpdateProduct {
            id: p.clone(),
            name: "Basic plan".into(),
        },
    )
    .unwrap();
    run(&mut w, Flow::ArchiveProduct { id: p.clone() }).unwrap();
    run(&mut w, Flow::ArchiveProduct { id: p }).unwrap();
    assert_eq!(w.truth_len(), len + 1);
    assert_eq!(event_names(&w, events), ["product.updated"]);
}

#[test]
fn flows_on_missing_or_deleted_objects_fail() {
    let mut w = world();
    let scope = w.platform().clone();
    let key = |ty, id: &str| ObjectKey {
        scope: scope.clone(),
        ty,
        id: id.to_owned(),
    };
    assert_eq!(
        run(&mut w, Flow::DeleteCustomer { id: "cus_x".into() }),
        Err(FlowError::NoSuchObject(key(ObjectType::Customer, "cus_x")))
    );
    let c = create(
        &mut w,
        Flow::CreateCustomer {
            email: None,
            name: None,
        },
    );
    run(&mut w, Flow::DeleteCustomer { id: c.clone() }).unwrap();
    assert_eq!(
        run(
            &mut w,
            Flow::UpdateCustomer {
                id: c.clone(),
                change: CustomerChange::default(),
            }
        ),
        Err(FlowError::Deleted(key(ObjectType::Customer, &c)))
    );
    assert_eq!(
        run(
            &mut w,
            Flow::CreatePrice {
                product: "prod_x".into(),
                unit_amount: 1,
                currency: "usd".into(),
                recurring: None,
            }
        ),
        Err(FlowError::NoSuchObject(key(ObjectType::Product, "prod_x")))
    );
}

#[test]
fn delete_product_refused_while_it_has_prices() {
    let mut w = world();
    let p = product(&mut w);
    let pr = price(&mut w, &p, false);
    run(&mut w, Flow::ArchivePrice { id: pr }).unwrap();
    let (len, events) = (w.truth_len(), w.events().len());
    assert_eq!(
        run(&mut w, Flow::DeleteProduct { id: p.clone() }),
        Err(FlowError::Refused("product has prices"))
    );
    assert_eq!(w.truth_len(), len);
    assert_eq!(w.events().len(), events);

    // A product with no prices deletes.
    let other = product(&mut w);
    run(&mut w, Flow::DeleteProduct { id: other }).unwrap();
    assert_eq!(w.events().last().unwrap().ty, "product.deleted");
}

#[test]
fn deleted_product_is_not_found_in_a_view() {
    let mut w = world();
    let p = product(&mut w);
    run(&mut w, Flow::DeleteProduct { id: p.clone() }).unwrap();
    for v in ApiVersion::ALL {
        let view = view(&w, v);
        assert!(view.all(ObjectType::Product).is_empty());
        let Some(Found::Deleted(obj)) = view.find(ObjectType::Product, &p) else {
            panic!("{p} is not deleted in the view");
        };
        // A retrieve answers 404, not a stub (calibration T.2).
        assert_eq!(render_deleted(&view, &obj), None);
    }
}

#[test]
fn archived_price_stays_listed() {
    let mut w = world();
    let p = product(&mut w);
    let pr = price(&mut w, &p, true);
    let events = w.events().len();
    run(&mut w, Flow::ArchivePrice { id: pr.clone() }).unwrap();
    assert_eq!(event_names(&w, events), ["price.updated"]);
    let view = view(&w, ApiVersion::Endive);
    let all = view.all(ObjectType::Price);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].key().id, pr);
    assert!(all[0].default_visible());
    assert_eq!(all[0].passes(&view, "active", "false"), Some(true));
    assert_eq!(all[0].passes(&view, "active", "true"), Some(false));
    assert_eq!(all[0].passes(&view, "active", "maybe"), None);
    assert_eq!(all[0].passes(&view, "product", &p), Some(true));
    assert_eq!(all[0].passes(&view, "type", "recurring"), Some(true));
    assert_eq!(all[0].passes(&view, "type", "one_time"), Some(false));
    assert_eq!(all[0].passes(&view, "currency", "usd"), Some(true));
    let body = render_live(&view, ObjectType::Price, &pr, &ExpandTree::default());
    assert_eq!(body["active"], false);
    assert_eq!(body["unit_amount"], 1999);
}

#[test]
fn price_expands_its_product() {
    let mut w = world();
    let p = product(&mut w);
    let pr = price(&mut w, &p, false);
    let expand = ExpandTree::parse(ObjectType::Price, &["product".into()], false).unwrap();
    for v in ApiVersion::ALL {
        let view = view(&w, v);
        let plain = render_live(&view, ObjectType::Price, &pr, &ExpandTree::default());
        assert_eq!(plain["product"], Value::String(p.clone()));
        let expanded = render_live(&view, ObjectType::Price, &pr, &expand);
        assert_eq!(expanded["product"]["id"], Value::String(p.clone()));
        assert_eq!(expanded["product"]["object"], "product");
        if let Err(violations) = validate_schema(v, "price", &expanded) {
            panic!("expanded price at {}: {violations:#?}", v.as_str());
        }
    }
}

#[test]
fn product_and_price_validate_at_every_version() {
    let mut w = world();
    let p = product(&mut w);
    let archived = product(&mut w);
    run(
        &mut w,
        Flow::UpdateProduct {
            id: archived.clone(),
            name: "Renamed".into(),
        },
    )
    .unwrap();
    run(
        &mut w,
        Flow::ArchiveProduct {
            id: archived.clone(),
        },
    )
    .unwrap();
    let one_time = price(&mut w, &p, false);
    let recurring = price(&mut w, &p, true);
    run(
        &mut w,
        Flow::UpdatePrice {
            id: recurring.clone(),
            nickname: "Launch price".into(),
        },
    )
    .unwrap();
    let none = ExpandTree::default();
    for v in ApiVersion::ALL {
        let view = view(&w, v);
        for (ty, schema, id) in [
            (ObjectType::Product, "product", &p),
            (ObjectType::Product, "product", &archived),
            (ObjectType::Price, "price", &one_time),
            (ObjectType::Price, "price", &recurring),
        ] {
            let body = render_live(&view, ty, id, &none);
            assert_eq!(body["id"], Value::String(id.clone()));
            assert_eq!(body["object"], schema);
            if let Err(violations) = validate_schema(v, schema, &body) {
                panic!("{id} at {}: {violations:#?}", v.as_str());
            }
        }
        let body = render_live(&view, ObjectType::Product, &archived, &none);
        assert_eq!(body["name"], "Renamed");
        assert_eq!(body["active"], false);
        let body = render_live(&view, ObjectType::Price, &one_time, &none);
        assert_eq!(body["type"], "one_time");
        assert_eq!(body["recurring"], Value::Null);
        let body = render_live(&view, ObjectType::Price, &recurring, &none);
        assert_eq!(body["type"], "recurring");
        assert_eq!(body["recurring"]["interval"], "month");
        assert_eq!(body["nickname"], "Launch price");
    }
}

/// Checks a type's `field_presence` against the schema and against a rendering of `id`.
fn presence_covers_the_schema(w: &World, ty: ObjectType, schema: &str, id: &str) {
    for v in ApiVersion::ALL {
        let presence = field_presence(ty, v);
        let listed: BTreeSet<&str> = presence.iter().map(|&(name, _)| name).collect();
        assert_eq!(listed.len(), presence.len(), "duplicate at {}", v.as_str());
        let fields: Vec<_> = schema_fields(v, schema);
        let in_schema: BTreeSet<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(listed, in_schema, "{schema} at {}", v.as_str());

        let body = render_live(&view(w, v), ty, id, &ExpandTree::default());
        let body = body.as_object().unwrap();
        for &(name, p) in presence {
            match p {
                Presence::Present => assert!(
                    body.get(name).is_some_and(|x| !x.is_null()),
                    "{schema}.{name} should be present and set at {}",
                    v.as_str()
                ),
                Presence::Null => assert_eq!(
                    body.get(name),
                    Some(&Value::Null),
                    "{schema}.{name} should be null at {}",
                    v.as_str()
                ),
                Presence::Absent => assert!(
                    !body.contains_key(name),
                    "{schema}.{name} should be absent at {}",
                    v.as_str()
                ),
            }
        }
    }
}

#[test]
fn product_field_presence_covers_the_schema() {
    let mut w = world();
    let p = product(&mut w);
    presence_covers_the_schema(&w, ObjectType::Product, "product", &p);
}

#[test]
fn price_field_presence_covers_the_schema() {
    let mut w = world();
    let p = product(&mut w);
    // The presence convention's reference price: every model field set.
    let pr = price(&mut w, &p, true);
    run(
        &mut w,
        Flow::UpdatePrice {
            id: pr.clone(),
            nickname: "Launch price".into(),
        },
    )
    .unwrap();
    presence_covers_the_schema(&w, ObjectType::Price, "price", &pr);
}

/// A recurring price's `interval_count` is refused, before any write, at 0 or when the
/// interval would exceed three years (36 months, 156 weeks, 1,095 days).
#[test]
fn create_price_refuses_an_interval_over_three_years_or_zero() {
    let mut w = world();
    let p = product(&mut w);
    let (len, events) = (w.truth_len(), w.events().len());
    for (interval, count) in [
        (Interval::Month, 0),
        (Interval::Month, 37),
        (Interval::Year, 4),
        (Interval::Week, 157),
        (Interval::Day, 1_096),
        (Interval::Month, u32::MAX),
    ] {
        let got = run(
            &mut w,
            Flow::CreatePrice {
                product: p.clone(),
                unit_amount: 100,
                currency: "usd".into(),
                recurring: Some(Recurring {
                    interval,
                    interval_count: count,
                }),
            },
        );
        assert!(
            matches!(got, Err(FlowError::Refused(_))),
            "{interval:?} x {count}: {got:?}"
        );
    }
    assert_eq!(w.truth_len(), len);
    assert_eq!(w.events().len(), events);
    for (interval, count) in [
        (Interval::Month, 36),
        (Interval::Year, 3),
        (Interval::Week, 156),
        (Interval::Day, 1_095),
    ] {
        run(
            &mut w,
            Flow::CreatePrice {
                product: p.clone(),
                unit_amount: 100,
                currency: "usd".into(),
                recurring: Some(Recurring {
                    interval,
                    interval_count: count,
                }),
            },
        )
        .unwrap();
    }
}
