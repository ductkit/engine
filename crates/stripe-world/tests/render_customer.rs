#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::{BTreeMap, BTreeSet};

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::schema_fields;
use ductkit_stripe_schema::validator::validate_schema;
use ductkit_stripe_world::testing::{Address, Announce, Customer, with_step};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, ExpandTree, Found, ObjectType, Presence, Rates, SimTime, View,
    World, WorldConfig, field_presence, render, render_deleted,
};
use serde_json::{Value, json};

const START: SimTime = SimTime(1_767_225_600_000);
const CREATED: Announce = Announce::Events(&["customer.created"]);
const UPDATED: Announce = Announce::Events(&["customer.updated"]);
const DELETED: Announce = Announce::Events(&["customer.deleted"]);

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

fn plain(id: &str) -> Customer {
    Customer {
        id: id.to_owned(),
        created: START,
        email: None,
        name: None,
        description: None,
        metadata: BTreeMap::new(),
        address: None,
        currency: None,
        invoice_prefix: "A1B2C3D4".into(),
        delinquent: false,
        balance: 0,
    }
}

/// A customer with every model field set: the presence convention's reference customer.
fn full(id: &str) -> Customer {
    Customer {
        email: Some("jo@example.com".into()),
        name: Some("Jo Example".into()),
        description: Some("a full customer".into()),
        metadata: BTreeMap::from([("tier".to_owned(), "gold".to_owned())]),
        address: Some(Address {
            line1: Some("1 Main St".into()),
            line2: Some("Unit 2".into()),
            city: Some("Springfield".into()),
            state: Some("IL".into()),
            postal_code: Some("62701".into()),
            country: Some("US".into()),
        }),
        currency: Some("usd".into()),
        delinquent: true,
        balance: -250,
        ..plain(id)
    }
}

fn create(w: &mut World, c: Customer) {
    with_step(w, |s| s.create(c.id.clone(), c, CREATED));
}

fn view(w: &World, v: ApiVersion) -> View<'_> {
    w.view(w.platform().clone(), v, w.truth_len())
}

fn render_live(view: &View, id: &str) -> Value {
    match view.find(ObjectType::Customer, id) {
        Some(Found::Live(obj)) => render(view, &obj, &ExpandTree::default()),
        _ => panic!("{id} is not live in the view"),
    }
}

#[test]
fn view_as_of_returns_the_older_state() {
    let mut w = world();
    create(&mut w, plain("cus_a"));
    with_step(&mut w, |s| {
        s.update::<Customer>(
            "cus_a",
            |c| c.email = Some("one@example.com".into()),
            UPDATED,
        )
    });
    let first_update = w.truth_len();
    with_step(&mut w, |s| {
        s.update::<Customer>(
            "cus_a",
            |c| c.email = Some("two@example.com".into()),
            UPDATED,
        )
    });

    let old = w.view(w.platform().clone(), ApiVersion::Endive, first_update);
    assert_eq!(render_live(&old, "cus_a")["email"], "one@example.com");
    let Some(Found::Live(obj)) = old.find(ObjectType::Customer, "cus_a") else {
        panic!("not live");
    };
    assert_eq!(obj.version(), 2);
    assert_eq!(obj.created_ordinal(), 1);

    let new = view(&w, ApiVersion::Endive);
    assert_eq!(render_live(&new, "cus_a")["email"], "two@example.com");
}

#[test]
fn view_before_creation_finds_nothing() {
    let mut w = world();
    create(&mut w, plain("cus_a"));
    create(&mut w, plain("cus_b"));
    let before_b = w.view(w.platform().clone(), ApiVersion::Acacia, 1);
    assert!(before_b.find(ObjectType::Customer, "cus_b").is_none());
    assert!(before_b.find(ObjectType::Customer, "cus_a").is_some());
    let before_all = w.view(w.platform().clone(), ApiVersion::Acacia, 0);
    assert!(before_all.find(ObjectType::Customer, "cus_a").is_none());
    assert!(before_all.all(ObjectType::Customer).is_empty());
}

#[test]
fn view_of_another_scope_finds_nothing() {
    let mut w = world();
    create(&mut w, plain("cus_a"));
    let other = AccountId::parse("acct_0000000000000000").unwrap();
    let v = w.view(other, ApiVersion::Dahlia, w.truth_len());
    assert!(v.find(ObjectType::Customer, "cus_a").is_none());
    assert!(v.all(ObjectType::Customer).is_empty());
}

#[test]
fn all_lists_live_objects_in_creation_order() {
    let mut w = world();
    // IDs out of alphabetical order, so creation order is not key order.
    for id in ["cus_c", "cus_a", "cus_b"] {
        create(&mut w, plain(id));
    }
    with_step(&mut w, |s| {
        s.update::<Customer>("cus_c", |c| c.balance = 1, UPDATED);
        s.delete(ObjectType::Customer, "cus_a", DELETED);
    });
    let v = view(&w, ApiVersion::Endive);
    let ids: Vec<String> = v
        .all(ObjectType::Customer)
        .iter()
        .map(|o| o.key().id)
        .collect();
    assert_eq!(ids, ["cus_c", "cus_b"]);
    assert_eq!(v.page_size(), 10);
    assert!(
        v.children(ObjectType::Customer, "cus_c", ObjectType::Customer)
            .is_empty()
    );
    let all = v.all(ObjectType::Customer);
    assert_eq!(all[0].passes(&v, "email", "x@example.com"), Some(false));
    assert!(all[0].default_visible());
}

#[test]
fn customer_validates_at_every_version() {
    let mut w = world();
    create(&mut w, plain("cus_plain"));
    create(&mut w, full("cus_full"));
    for v in ApiVersion::ALL {
        let view = view(&w, v);
        for id in ["cus_plain", "cus_full"] {
            let body = render_live(&view, id);
            assert_eq!(body["id"], id);
            assert_eq!(body["object"], "customer");
            assert_eq!(body["invoice_prefix"], "A1B2C3D4");
            if let Err(violations) = validate_schema(v, "customer", &body) {
                panic!("{id} at {}: {violations:#?}", v.as_str());
            }
        }
    }
}

#[test]
fn deleted_customer_renders_the_stub() {
    let mut w = world();
    create(&mut w, full("cus_a"));
    with_step(&mut w, |s| s.delete(ObjectType::Customer, "cus_a", DELETED));
    for v in ApiVersion::ALL {
        let view = view(&w, v);
        let Some(Found::Deleted(obj)) = view.find(ObjectType::Customer, "cus_a") else {
            panic!("cus_a is not deleted in the view");
        };
        let stub = render_deleted(&view, &obj).expect("customers delete to a stub");
        assert_eq!(
            stub,
            json!({"id": "cus_a", "object": "customer", "deleted": true})
        );
        assert_eq!(validate_schema(v, "deleted_customer", &stub), Ok(()));
    }
}

#[test]
fn customer_field_presence_covers_the_schema() {
    let mut w = world();
    create(&mut w, full("cus_a"));
    for v in ApiVersion::ALL {
        let presence = field_presence(ObjectType::Customer, v);
        let listed: BTreeSet<&str> = presence.iter().map(|&(name, _)| name).collect();
        assert_eq!(listed.len(), presence.len(), "duplicate at {}", v.as_str());
        let schema: Vec<_> = schema_fields(v, "customer");
        let in_schema: BTreeSet<&str> = schema.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(listed, in_schema, "at {}", v.as_str());

        let body = render_live(&view(&w, v), "cus_a");
        let body = body.as_object().unwrap();
        for &(name, p) in presence {
            match p {
                Presence::Present => assert!(
                    body.get(name).is_some_and(|x| !x.is_null()),
                    "{name} should be present and set at {}",
                    v.as_str()
                ),
                Presence::Null => assert_eq!(
                    body.get(name),
                    Some(&Value::Null),
                    "{name} should be null at {}",
                    v.as_str()
                ),
                Presence::Absent => assert!(
                    !body.contains_key(name),
                    "{name} should be absent at {}",
                    v.as_str()
                ),
            }
        }
    }
}
