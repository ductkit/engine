//! The guarantee the silent switch exists for (spec 8.2): with `silent_changes` off, a
//! consumer syncing only from events can reproduce every object, because every truth entry
//! is named by an event of its object, or of its declared parent, in the same step and at
//! or after it.

use std::collections::BTreeSet;
use std::time::Duration;

use ductkit_stripe_world::testing::{Invoice, InvoiceItem, PaymentMethod, state};
use ductkit_stripe_world::{
    AccountId, Announced, ChangeKind, ObjectKey, ObjectType, Rates, SimTime, Subject, World,
    WorldConfig,
};

const START: SimTime = SimTime(1_767_225_600_000);
const DAY: Duration = Duration::from_secs(24 * 3600);

/// Every rate of the flows built so far (Tasks 7-19), busy enough that every flow runs.
fn every_rate() -> Rates {
    Rates {
        create_customer: 6.0,
        update_customer: 2.0,
        delete_customer: 0.5,
        create_product: 1.0,
        update_product: 0.5,
        archive_product: 0.2,
        delete_product: 0.2,
        create_price: 2.0,
        update_price: 0.5,
        archive_price: 0.2,
        start_subscription: 3.0,
        cancel_subscription: 0.3,
        update_subscription: 0.5,
        one_off_invoice: 2.0,
        update_invoice: 1.0,
        create_invoice_item: 2.0,
        delete_invoice_item: 0.5,
        one_off_payment: 3.0,
        refund: 1.0,
        detach_payment_method: 0.5,
        payment_failure_probability: 0.3,
        retry_schedule: vec![DAY, 2 * DAY],
        ..Rates::default()
    }
}

fn busy_world(silent_changes: bool) -> World {
    let mut w = World::new(WorldConfig {
        seed: 7,
        start: START,
        silent_changes,
        platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
        nested_list_page_size: 10,
        rates: every_rate(),
        history: None,
    });
    w.advance_to(START.plus(10 * DAY)).unwrap();
    w
}

#[test]
fn silent_switch_off_names_every_truth_entry() {
    let w = busy_world(false);
    let entries = w.entries(0..w.truth_len());
    assert!(entries.len() > 2_000, "{} entries", entries.len());
    // The run is busy enough to mean something: every billing type was written.
    let types: BTreeSet<ObjectType> = entries.iter().map(|e| e.key.ty).collect();
    for ty in [
        ObjectType::Subscription,
        ObjectType::SubscriptionItem,
        ObjectType::Invoice,
        ObjectType::InvoiceLineItem,
        ObjectType::InvoiceItem,
        ObjectType::InvoicePayment,
        ObjectType::PaymentMethod,
        ObjectType::Refund,
    ] {
        assert!(types.contains(&ty), "no {ty:?} written");
    }
    // Per subject, the steps (as `(before_seq, seq]` ranges) whose events name it.
    let mut named: std::collections::BTreeMap<&ObjectKey, Vec<(u64, u64)>> = Default::default();
    for e in w.events() {
        if let Subject::Object(key) = &e.subject {
            named.entry(key).or_default().push((e.before_seq, e.seq));
        }
    }
    let covers = |key: &ObjectKey, seq: u64| {
        named.get(key).is_some_and(|steps| {
            steps
                .iter()
                .any(|&(before, last)| before < seq && seq <= last)
        })
    };
    let mut unnamed = Vec::new();
    for entry in entries {
        assert_ne!(
            entry.announced,
            Announced::Silent,
            "{:?} is silent",
            entry.key
        );
        let parent = w.parent_of(&entry.key);
        let ok =
            covers(&entry.key, entry.seq) || parent.as_ref().is_some_and(|p| covers(p, entry.seq));
        if !ok {
            unnamed.push(format!(
                "seq {} {:?} {} {:?} by {} step {}",
                entry.seq,
                entry.kind,
                entry.key.id,
                entry.key.ty,
                entry.cause.flow,
                entry.cause.step
            ));
        }
    }
    assert!(unnamed.is_empty(), "entries no event names: {unnamed:#?}");
}

/// The mirror: with the switch on, the declared silent writes happen, without an event, so
/// the test above cannot pass because nothing was ever silent.
#[test]
fn silent_switch_on_keeps_the_declared_silent_writes_silent() {
    let w = busy_world(true);
    let entries = w.entries(0..w.truth_len());
    let silent: Vec<_> = entries
        .iter()
        .filter(|e| e.announced == Announced::Silent)
        .collect();
    // `webhooks_delivered_at` set (S.d).
    assert!(
        silent.iter().any(|e| state::<Invoice>(e).is_some()),
        "no silent invoice write"
    );
    // A pending item joining an invoice (no `invoiceitem.updated` exists).
    assert!(
        silent
            .iter()
            .any(|e| e.kind == ChangeKind::Updated && state::<InvoiceItem>(e).is_some()),
        "no item joined silently"
    );
    // An unattached card for a payment without a customer (no `payment_method.created`).
    assert!(
        silent.iter().any(|e| e.kind == ChangeKind::Created
            && state::<PaymentMethod>(e).is_some_and(|pm| pm.customer.is_none())),
        "no unattached card"
    );
    // Nothing else is silent.
    for e in &silent {
        assert!(
            matches!(
                e.key.ty,
                ObjectType::Invoice | ObjectType::InvoiceItem | ObjectType::PaymentMethod
            ),
            "{:?} written silently",
            e.key
        );
    }
}
