//! A digest of a fixed busy scenario's truth log, event timeline and step records, pinned:
//! an index or other change meant to preserve behaviour must leave it equal (task 28 checked
//! its owner index this way). A deliberate behaviour change updates the pins, saying why.
//!
//! Pinned after task 28's fix round 1, which changed behaviour on purpose: a recovering
//! retry lists `customer.updated` first (A.7). The owner index before it was checked with a
//! longer form of this scenario (4 days of history, then 2): the digest was equal before and
//! after it. Cheap enough to run always (a few seconds in a debug build).
//!
//! Re-pinned after the audit fix wave (2026-12-07), whose fidelity fixes B1-B7 changed
//! behaviour on purpose: `cancel_at` set with `cancel_at_period_end` (T.14); invoice
//! `next_payment_attempt` modelled, with a second `invoice.updated` after a declined attempt
//! and `auto_advance` false at the end of dunning and once paid (A.6, A.7, T.15); one-off
//! invoices no longer take up pending items (T.9); a draft's customer copies taken at
//! finalization only (the name: T.11; the email: the API reference); renewal invoice periods (T.15); and the currency rule for
//! subscriptions with the generator's matching price pick (T.10). The bug fixes A1-A11 of
//! the same wave left it equal (checked at their commit, c79bd3d).
//!
//! Re-pinned when a Checkout session's line got its item ID and description (2026-12-12).
//! The `Debug` of each session holds the two new fields, so the hash changed. The counts of
//! entries, events and steps stayed equal: the item IDs come from a stream of their own and
//! move no other draw.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::time::Duration;

use ductkit_stripe_world::{
    AccountId, AccountsConfig, HistoryConfig, Rates, SimTime, World, WorldConfig,
};

const DAY: Duration = Duration::from_secs(86_400);

/// The acceptance scenario's busy hourly rates.
fn rates() -> Rates {
    Rates {
        create_customer: 6.0,
        update_customer: 4.0,
        delete_customer: 0.8,
        create_product: 1.5,
        update_product: 0.8,
        archive_product: 0.4,
        delete_product: 0.4,
        create_price: 2.0,
        update_price: 0.8,
        archive_price: 0.4,
        start_subscription: 2.0,
        cancel_subscription: 1.0,
        update_subscription: 0.8,
        one_off_invoice: 1.5,
        update_invoice: 0.8,
        create_invoice_item: 1.0,
        delete_invoice_item: 0.4,
        one_off_payment: 2.0,
        refund: 0.8,
        detach_payment_method: 0.4,
        checkout: 1.0,
        ..Rates::default()
    }
}

/// Two days of history, the platform and two connected accounts, then one more day.
fn world(silent_changes: bool) -> World {
    let mut w = World::new(WorldConfig {
        seed: 7,
        start: SimTime(1_767_225_600_000),
        silent_changes,
        accounts: AccountsConfig {
            platform_account: AccountId::parse("acct_1PlatformMock000").unwrap(),
            initial: 2,
            ..AccountsConfig::default()
        },
        nested_list_page_size: 10,
        rates: rates(),
        history: Some(HistoryConfig {
            duration: 2 * DAY,
            scale: 1.0,
        }),
    });
    w.advance_to(w.now().plus(DAY)).unwrap();
    w
}

/// FNV-1a over the `Debug` of every truth entry, event record and step record, in order,
/// with their counts. Stable across runs and platforms (a `Debug` format change in Rust or
/// in the types would change it too).
fn digest(w: &World) -> (u64, u64, usize, usize) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |s: String| {
        for b in s.bytes().chain([0]) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for e in w.entries(0..w.truth_len()) {
        feed(format!("{e:?}"));
    }
    for e in w.events() {
        feed(format!("{e:?}"));
    }
    for s in w.steps() {
        feed(format!("{s:?}"));
    }
    (h, w.truth_len(), w.events().len(), w.steps().len())
}

#[test]
fn a_fixed_scenario_s_digest_is_pinned() {
    let on = digest(&world(true));
    let off = digest(&world(false));
    eprintln!("silent changes on: {on:?}; off: {off:?}");
    assert_eq!(on, PINNED_ON, "silent changes on");
    assert_eq!(off, PINNED_OFF, "silent changes off");
}

const PINNED_ON: (u64, u64, usize, usize) = (12_738_066_541_631_583_501, 19_485, 16_865, 10_041);
const PINNED_OFF: (u64, u64, usize, usize) = (10_184_893_543_814_568_181, 18_927, 17_749, 10_041);
