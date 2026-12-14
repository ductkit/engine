#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::{BTreeMap, HashSet};

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::testing::{
    Account, Announce, Customer, Evidence, WhenOff, state, with_step,
};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, Announced, ChangeKind, ExpandTree, Found, ObjectType, REGISTRY,
    Rates, SimTime, Subject, World, WorldConfig, descriptor, render,
};

const START: SimTime = SimTime(1_767_225_600_000);

fn world(silent_changes: bool) -> World {
    World::new(WorldConfig {
        seed: 7,
        start: START,
        silent_changes,
        accounts: AccountsConfig {
            platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
            ..AccountsConfig::default()
        },
        nested_list_page_size: 10,
        rates: Rates::default(),
        history: None,
    })
}

fn customer(id: &str) -> Customer {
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

const CREATED: Announce = Announce::Events(&["customer.created"]);
const UPDATED: Announce = Announce::Events(&["customer.updated"]);

fn silent(when_off: WhenOff) -> Announce {
    Announce::Silent {
        evidence: Evidence::NoEventType,
        when_off,
    }
}

#[test]
fn seq_is_gap_free_and_versions_start_at_one() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        for id in ["cus_a", "cus_b", "cus_c"] {
            s.create(id.to_owned(), customer(id), CREATED);
        }
    });
    with_step(&mut w, |s| {
        assert!(s.update::<Customer>("cus_b", |c| c.balance = 5, UPDATED));
        assert!(s.update::<Customer>("cus_b", |c| c.balance = 9, UPDATED));
    });
    assert_eq!(w.truth_len(), 5);
    let entries = w.entries(0..5);
    let seqs: Vec<u64> = entries.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5]);
    let b: Vec<u64> = entries
        .iter()
        .filter(|e| e.key.id == "cus_b")
        .map(|e| e.version)
        .collect();
    assert_eq!(b, [1, 2, 3]);
    assert!(entries.iter().all(|e| e.at == START));
    assert!(entries.iter().all(|e| e.key.ty == ObjectType::Customer));
    assert_eq!(entries[3].kind, ChangeKind::Updated);
    assert_eq!(state::<Customer>(&entries[4]).unwrap().balance, 9);
}

#[test]
fn noop_update_records_nothing() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), CREATED)
    });
    let changed = with_step(&mut w, |s| {
        s.update::<Customer>("cus_a", |c| c.balance = 0, UPDATED)
    });
    assert!(!changed);
    assert_eq!(w.truth_len(), 1);
    assert_eq!(w.events().len(), 1);
}

#[test]
fn events_point_at_the_end_of_their_step() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), CREATED);
        assert!(s.update::<Customer>("cus_a", |c| c.delinquent = true, UPDATED));
    });
    let events = w.events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].ty, "customer.created");
    assert_eq!(events[1].ty, "customer.updated");
    assert_eq!(events[0].seq, 2);
    assert_eq!(events[1].seq, 2);
    assert_eq!(events[0].write_seq, Some(1));
    assert_eq!(events[1].write_seq, Some(2));
    assert!(events.iter().all(|e| e.thin && e.created == START));
    let entries = w.entries(0..2);
    assert_eq!(
        entries[0].announced,
        Announced::Events(vec![events[0].ordinal])
    );
    assert_eq!(
        entries[1].announced,
        Announced::Events(vec![events[1].ordinal])
    );
}

#[test]
fn silent_on_records_without_an_event() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        assert!(s.silent_on());
        s.create("cus_a".into(), customer("cus_a"), silent(WhenOff::Skip));
    });
    assert_eq!(w.truth_len(), 1);
    assert_eq!(w.entries(0..1)[0].announced, Announced::Silent);
    assert!(w.events().is_empty());
}

#[test]
fn silent_off_announce_emits_the_event() {
    let mut w = world(false);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), CREATED)
    });
    with_step(&mut w, |s| {
        assert!(!s.silent_on());
        let how = silent(WhenOff::Announce("customer.updated"));
        assert!(s.update::<Customer>("cus_a", |c| c.balance = 3, how));
    });
    assert_eq!(w.truth_len(), 2);
    let events = w.events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].ty, "customer.updated");
    assert_eq!(events[1].write_seq, Some(2));
    assert_eq!(
        w.entries(1..2)[0].announced,
        Announced::Events(vec![events[1].ordinal])
    );
}

#[test]
fn silent_off_skip_drops_the_write() {
    let mut w = world(false);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), CREATED)
    });
    let changed = with_step(&mut w, |s| {
        s.update::<Customer>("cus_a", |c| c.balance = 3, silent(WhenOff::Skip))
    });
    assert!(!changed);
    with_step(&mut w, |s| {
        s.create("cus_b".into(), customer("cus_b"), silent(WhenOff::Skip));
        assert!(s.get::<Customer>("cus_b").is_none());
        assert_eq!(s.get::<Customer>("cus_a").unwrap().balance, 0);
    });
    assert_eq!(w.truth_len(), 1);
    assert_eq!(w.events().len(), 1);
}

#[test]
#[should_panic(expected = "ByHand")]
fn silent_off_by_hand_panics() {
    let mut w = world(false);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), silent(WhenOff::ByHand))
    });
}

#[test]
fn delete_keeps_last_state_and_kind_deleted() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        let mut c = customer("cus_a");
        c.email = Some("a@example.com".into());
        s.create("cus_a".into(), c, CREATED);
    });
    with_step(&mut w, |s| {
        s.delete(
            ObjectType::Customer,
            "cus_a",
            Announce::Events(&["customer.deleted"]),
        );
        assert!(s.get::<Customer>("cus_a").is_none());
    });
    let last = &w.entries(1..2)[0];
    assert_eq!(last.kind, ChangeKind::Deleted);
    assert_eq!(last.version, 2);
    let c = state::<Customer>(last).unwrap();
    assert_eq!(c.email.as_deref(), Some("a@example.com"));
    assert_eq!(w.events()[1].ty, "customer.deleted");
}

#[test]
fn touch_records_a_new_version_with_unchanged_state() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), CREATED)
    });
    with_step(&mut w, |s| s.touch(ObjectType::Customer, "cus_a", UPDATED));
    let entries = w.entries(0..2);
    assert_eq!(entries[1].version, 2);
    assert_eq!(entries[1].kind, ChangeKind::Updated);
    assert_eq!(
        state::<Customer>(&entries[0]),
        state::<Customer>(&entries[1])
    );
}

#[test]
fn snapshot_only_events_have_no_thin_twin() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), CREATED);
        s.emit(
            "invoice.upcoming",
            Subject::UpcomingInvoice {
                subscription: "sub_a".into(),
            },
        );
    });
    let events = w.events();
    assert!(events[0].thin);
    assert!(!events[1].thin);
    assert_eq!(events[1].write_seq, None);
    assert_eq!(events[1].seq, 1);
}

#[test]
#[should_panic(expected = "ByParent")]
fn by_parent_on_a_type_without_parent_panics() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), Announce::ByParent)
    });
}

#[test]
#[should_panic(expected = "emitted no account.application")]
fn scope_event_without_application_event_panics() {
    let mut w = world(true);
    let id = w.platform().as_str().to_owned();
    let account = Account {
        id: id.clone(),
        created: START,
        email: None,
        country: "US".into(),
        business_name: None,
    };
    with_step(&mut w, |s| s.create(id, account, Announce::ScopeEvent));
}

#[test]
fn scope_event_with_application_event_passes() {
    let mut w = world(true);
    let id = w.platform().as_str().to_owned();
    let account = Account {
        id: id.clone(),
        created: START,
        email: None,
        country: "US".into(),
        business_name: None,
    };
    with_step(&mut w, |s| {
        s.create(id, account, Announce::ScopeEvent);
        s.emit("account.application.authorized", Subject::Application);
    });
    assert_eq!(w.entries(0..1)[0].announced, Announced::ScopeEvent);
    assert!(!w.events()[0].thin);
}

/// Only a type whose descriptor declares it a scope object may be announced by the scope
/// event, whatever the step emits.
#[test]
#[should_panic(
    expected = "but Customer is not a scope object (its descriptor's scope_object is false)"
)]
fn scope_event_on_another_type_panics() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), Announce::ScopeEvent);
        s.emit("account.application.authorized", Subject::Application);
    });
}

#[test]
#[should_panic(expected = "Announce::Events(&[])")]
fn empty_events_panics() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), Announce::Events(&[]))
    });
}

#[test]
#[should_panic(expected = "does not declare it")]
fn events_not_declared_by_the_type_panic() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create(
            "cus_a".into(),
            customer("cus_a"),
            Announce::Events(&["invoice.created"]),
        )
    });
}

#[test]
#[should_panic(expected = "does not declare it")]
fn when_off_event_not_declared_by_the_type_panics() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create(
            "cus_a".into(),
            customer("cus_a"),
            silent(WhenOff::Announce("invoice.updated")),
        )
    });
}

#[test]
fn registry_has_no_duplicate_prefixes_or_objects() {
    let mut prefixes = HashSet::new();
    let mut objects = HashSet::new();
    let mut types = HashSet::new();
    for d in REGISTRY {
        assert!(prefixes.insert(d.prefix), "duplicate prefix {}", d.prefix);
        assert!(objects.insert(d.object), "duplicate object {}", d.object);
        assert!(types.insert(d.ty), "duplicate type {:?}", d.ty);
        assert!(std::ptr::eq(descriptor(d.ty), *d));
    }
    let c = descriptor(ObjectType::Customer);
    assert_eq!((c.object, c.prefix), ("customer", "cus_"));
}

/// Every object type is registered: the account, the last, arrived with Connect.
#[test]
fn every_object_type_is_registered() {
    use ObjectType::*;
    let all = [
        Customer,
        Product,
        Price,
        Subscription,
        SubscriptionItem,
        Invoice,
        InvoiceLineItem,
        InvoiceItem,
        PaymentIntent,
        Charge,
        Refund,
        PaymentMethod,
        InvoicePayment,
        CheckoutSession,
        Account,
    ];
    for ty in all {
        assert_eq!(descriptor(ty).ty, ty);
    }
    assert_eq!(ductkit_stripe_world::REGISTRY.len(), all.len());
}

/// An object written twice in one step: each event points before the step, where
/// `previous_attributes` compare, not at the write before its own.
#[test]
fn events_point_at_the_state_before_their_step() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), CREATED)
    });
    let before = w.truth_len();
    with_step(&mut w, |s| {
        s.update::<Customer>("cus_a", |c| c.name = Some("Ada".into()), UPDATED);
        s.update::<Customer>("cus_a", |c| c.email = Some("a@example.com".into()), UPDATED);
    });
    let events = &w.events()[1..];
    assert_eq!(events.len(), 2);
    let name_at = |seq: u64| {
        let view = w.view(w.platform().clone(), ApiVersion::Endive, seq);
        let Some(Found::Live(obj)) = view.find(ObjectType::Customer, "cus_a") else {
            panic!("cus_a is live");
        };
        render(&view, &obj, &ExpandTree::default())["name"].clone()
    };
    for e in events {
        assert_eq!(e.before_seq, before);
        assert_eq!(e.seq, before + 2);
        assert_eq!(name_at(e.before_seq), serde_json::Value::Null);
    }
    // The second write's own previous version already has the first write's change.
    assert_eq!(name_at(events[1].write_seq.unwrap() - 1), "Ada");
}

#[test]
fn a_view_lists_an_objects_versions_up_to_its_seq() {
    let mut w = world(true);
    with_step(&mut w, |s| {
        s.create("cus_a".into(), customer("cus_a"), CREATED);
        s.create("cus_b".into(), customer("cus_b"), CREATED);
    });
    with_step(&mut w, |s| {
        assert!(s.update::<Customer>("cus_a", |c| c.balance = 5, UPDATED));
    });
    with_step(&mut w, |s| {
        s.delete(
            ObjectType::Customer,
            "cus_a",
            Announce::Events(&["customer.deleted"]),
        );
    });
    let scope = w.platform().clone();
    let versions = |as_of| -> Vec<u64> {
        w.view(scope.clone(), ApiVersion::Endive, as_of)
            .versions(ObjectType::Customer, "cus_a")
            .iter()
            .map(|o| o.version())
            .collect()
    };
    assert_eq!(versions(0), Vec::<u64>::new());
    assert_eq!(versions(1), [1]);
    assert_eq!(versions(3), [1, 2]);
    assert_eq!(versions(4), [1, 2, 3]);
    let view = w.view(scope.clone(), ApiVersion::Endive, 4);
    assert!(view.versions(ObjectType::Customer, "cus_x").is_empty());
    assert!(view.versions(ObjectType::Product, "cus_a").is_empty());
    // Each version knows the object's creation.
    assert!(
        view.versions(ObjectType::Customer, "cus_a")
            .iter()
            .all(|o| o.created_ordinal() == 1)
    );
}
