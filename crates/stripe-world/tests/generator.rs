#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::time::{Duration, Instant};

use std::collections::BTreeMap;

use ductkit_stripe_world::testing::{
    Account, Charge, CheckoutSession, Customer, Invoice, InvoiceItem, InvoiceLineItem,
    InvoicePayment, PaymentIntent, PaymentMethod, Price, Product, Refund, SubStatus, Subscription,
    SubscriptionItem, state,
};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, Announced, ChangeKind, Entry, HistoryConfig, ObjectKey, ObjectType,
    Rates, SimTime, World, WorldConfig,
};

const START: SimTime = SimTime(1_767_225_600_000);
const DAY: Duration = Duration::from_secs(24 * 3600);

fn config(seed: u64, rates: Rates) -> WorldConfig {
    WorldConfig {
        seed,
        start: START,
        silent_changes: true,
        accounts: AccountsConfig {
            platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
            ..AccountsConfig::default()
        },
        nested_list_page_size: 10,
        rates,
        history: None,
    }
}

/// Payments and the catalog they need: customers, products and prices.
fn payment_rates() -> Rates {
    Rates {
        create_product: 2.0,
        create_price: 4.0,
        one_off_payment: 20.0,
        refund: 6.0,
        detach_payment_method: 2.0,
        ..busy_rates()
    }
}

fn busy_rates() -> Rates {
    Rates {
        create_customer: 30.0,
        update_customer: 10.0,
        create_product: 5.0,
        ..Rates::default()
    }
}

type Signature = Vec<(u64, SimTime, ObjectKey, u64, ChangeKind)>;

fn signature(w: &World) -> Signature {
    w.entries(0..w.truth_len())
        .iter()
        .map(|e| (e.seq, e.at, e.key.clone(), e.version, e.kind))
        .collect()
}

/// The `Debug` of an entry's internal state, whatever its type.
fn entry_state(e: &Entry) -> String {
    macro_rules! first_of {
        ($($t:ty),*) => {
            None$(.or_else(|| state::<$t>(e).map(|x| format!("{x:?}"))))*
        };
    }
    first_of!(
        Account,
        Charge,
        CheckoutSession,
        Customer,
        Invoice,
        InvoiceItem,
        InvoiceLineItem,
        InvoicePayment,
        PaymentIntent,
        PaymentMethod,
        Price,
        Product,
        Refund,
        Subscription,
        SubscriptionItem
    )
    .unwrap_or_else(|| panic!("{:?}: no known type", e.key))
}

fn advanced(config: WorldConfig, by: Duration) -> World {
    let mut w = World::new(config);
    let target = w.now().plus(by);
    w.advance_to(target).unwrap();
    w
}

#[test]
fn same_config_and_seed_give_the_same_truth_log() {
    let a = advanced(config(7, busy_rates()), DAY);
    let b = advanced(config(7, busy_rates()), DAY);
    let sa = signature(&a);
    assert!(sa.len() > 500, "{} entries", sa.len());
    assert!(sa.iter().any(|(.., k)| *k == ChangeKind::Updated));
    assert!(
        sa.iter()
            .any(|(_, _, key, ..)| key.ty == ObjectType::Product)
    );
    assert_eq!(sa, signature(&b));
    let c = advanced(config(8, busy_rates()), DAY);
    assert_ne!(sa, signature(&c));
}

#[test]
fn same_config_and_seed_give_the_same_payments() {
    let a = advanced(config(7, payment_rates()), DAY);
    let b = advanced(config(7, payment_rates()), DAY);
    let sa = signature(&a);
    for ty in [
        ObjectType::PaymentIntent,
        ObjectType::Charge,
        ObjectType::Refund,
        ObjectType::PaymentMethod,
    ] {
        assert!(sa.iter().any(|(_, _, key, ..)| key.ty == ty), "no {ty:?}");
    }
    assert_eq!(sa, signature(&b));
    assert_eq!(a.events(), b.events());
    let c = advanced(config(8, payment_rates()), DAY);
    assert_ne!(sa, signature(&c));
}

/// Every customer, product and price entry, `seq` aside.
fn catalog_entries(w: &World) -> Vec<(SimTime, ObjectKey, u64, ChangeKind)> {
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| {
            matches!(
                e.key.ty,
                ObjectType::Customer | ObjectType::Product | ObjectType::Price
            )
        })
        .map(|e| (e.at, e.key.clone(), e.version, e.kind))
        .collect()
}

#[test]
fn payment_rates_leave_the_other_flows_draws_unchanged() {
    let with = advanced(config(7, payment_rates()), DAY);
    let without = advanced(
        config(
            7,
            Rates {
                one_off_payment: 0.0,
                refund: 0.0,
                detach_payment_method: 0.0,
                ..payment_rates()
            },
        ),
        DAY,
    );
    assert!(with.truth_len() > without.truth_len());
    assert_eq!(catalog_entries(&with), catalog_entries(&without));
    assert_eq!(customer_entries(&with), customer_entries(&without));
}

/// With nothing to pay with or for, payment draws do nothing, in both switch positions.
#[test]
fn payment_draws_in_an_empty_world_do_nothing() {
    for silent_changes in [true, false] {
        let rates = Rates {
            one_off_payment: 30.0,
            refund: 30.0,
            detach_payment_method: 30.0,
            ..Rates::default()
        };
        let w = advanced(
            WorldConfig {
                silent_changes,
                ..config(7, rates.clone())
            },
            DAY,
        );
        assert_eq!(w.truth_len(), 0);
        // Customers but no price: still nothing to pay for.
        let w = advanced(
            WorldConfig {
                silent_changes,
                ..config(
                    7,
                    Rates {
                        create_customer: 5.0,
                        ..rates
                    },
                )
            },
            DAY,
        );
        assert!(
            w.entries(0..w.truth_len())
                .iter()
                .all(|e| e.key.ty == ObjectType::Customer)
        );
    }
}

#[test]
fn every_entry_is_at_the_time_its_step_ran() {
    let w = advanced(config(7, busy_rates()), DAY);
    let entries = w.entries(0..w.truth_len());
    assert!(entries.windows(2).all(|p| p[0].at <= p[1].at));
    assert!(
        entries
            .iter()
            .all(|e| e.at > START && e.at <= START.plus(DAY))
    );
    assert!(entries.last().unwrap().at < START.plus(DAY));
    assert_eq!(w.last_change_at(), entries.last().unwrap().at);
    assert_eq!(w.now(), START.plus(DAY));
}

/// Every customer entry, `seq` aside: when, which, which version, what change, and the
/// state written.
fn customer_entries(w: &World) -> Vec<(SimTime, ObjectKey, u64, ChangeKind, Customer)> {
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| e.key.ty == ObjectType::Customer)
        .map(|e| {
            let state = state::<Customer>(e).expect("a customer entry holds a customer");
            (e.at, e.key.clone(), e.version, e.kind, state.clone())
        })
        .collect()
}

#[test]
fn changing_one_rate_keeps_other_flows_draws() {
    let customers = |rates: Rates| customer_entries(&advanced(config(7, rates), DAY));
    let with = customers(busy_rates());
    let without = customers(Rates {
        create_product: 0.0,
        ..busy_rates()
    });
    assert!(with.len() > 500, "{} customer entries", with.len());
    assert!(
        with.iter()
            .any(|(.., kind, _)| *kind == ChangeKind::Updated)
    );
    assert_eq!(with, without);
}

#[test]
fn a_pagination_write_on_products_leaves_later_customers_unchanged() {
    let rates = busy_rates();
    let world = |paginate: bool| {
        let mut w = advanced(config(7, rates.clone()), DAY / 2);
        if paginate {
            let scope = w.platform().clone();
            let run = w.pagination_write(&scope, ObjectType::Product);
            assert_eq!(run.expect("a product exists").flow, "update_product");
        }
        w.advance_to(START.plus(DAY)).unwrap();
        w
    };
    let (plain, paginated) = (world(false), world(true));
    assert_eq!(paginated.truth_len(), plain.truth_len() + 1);
    let later = |w: &World| {
        customer_entries(w)
            .into_iter()
            .filter(|(at, ..)| *at > START.plus(DAY / 2))
            .collect::<Vec<_>>()
    };
    assert!(later(&plain).len() > 200);
    assert_eq!(later(&plain), later(&paginated));
}

#[test]
fn set_rates_takes_effect_from_now() {
    let mut w = World::new(config(7, Rates::default()));
    w.advance_to(START.plus(DAY)).unwrap();
    assert_eq!(w.truth_len(), 0);
    w.set_rates(Rates {
        create_customer: 10.0,
        ..Rates::default()
    });
    assert!(w.next_due().is_some_and(|t| t > START.plus(DAY)));
    w.advance_to(START.plus(2 * DAY)).unwrap();
    assert!(w.truth_len() > 100);
    w.set_rates(Rates::default());
    assert_eq!(w.next_due(), None);
}

#[test]
fn every_generated_flow_runs() {
    let rates = Rates {
        create_customer: 10.0,
        update_customer: 5.0,
        delete_customer: 2.0,
        create_product: 5.0,
        update_product: 3.0,
        archive_product: 1.0,
        delete_product: 2.0,
        create_price: 5.0,
        update_price: 3.0,
        archive_price: 1.0,
        // Flows not built yet are accepted and ignored.
        checkout: 4.0,
        ..Rates::default()
    };
    let w = advanced(config(7, rates), 2 * DAY);
    let entries = w.entries(0..w.truth_len());
    for flow in [
        "create_customer",
        "update_customer",
        "delete_customer",
        "create_product",
        "update_product",
        "archive_product",
        "delete_product",
        "create_price",
        "update_price",
        "archive_price",
    ] {
        assert!(
            entries.iter().any(|e| e.cause.flow == flow),
            "{flow} never wrote"
        );
    }
}

/// The payment flows run from the generator; with the switch off, cards are attached and
/// so can be detached.
#[test]
fn every_generated_payment_flow_runs() {
    let w = advanced(
        WorldConfig {
            silent_changes: false,
            ..config(7, payment_rates())
        },
        DAY,
    );
    let entries = w.entries(0..w.truth_len());
    for flow in ["one_off_payment", "refund", "detach_payment_method"] {
        assert!(
            entries.iter().any(|e| e.cause.flow == flow),
            "{flow} never wrote"
        );
    }
    let names: Vec<&str> = w.events().iter().map(|e| e.ty).collect();
    for ty in [
        "payment_method.attached",
        "payment_method.detached",
        "charge.succeeded",
        "charge.failed",
        "charge.updated",
        "refund.updated",
        "charge.refund.updated",
    ] {
        assert!(names.contains(&ty), "no {ty}");
    }
    // Every generated payment is in range.
    for e in entries {
        if let Some(c) = state::<Charge>(e) {
            assert!((1..=99_999_999).contains(&c.amount), "{}", c.amount);
        }
    }
}

#[test]
fn history_entries_precede_start() {
    let rates = Rates {
        create_customer: 5.0,
        update_customer: 2.0,
        ..Rates::default()
    };
    let w = World::new(WorldConfig {
        history: Some(HistoryConfig {
            duration: 2 * DAY,
            scale: 1.0,
        }),
        ..config(7, rates)
    });
    assert_eq!(w.now(), START);
    let entries = w.entries(0..w.truth_len());
    assert!(entries.len() > 100, "{} entries", entries.len());
    let earliest = SimTime(START.0 - (2 * DAY).as_millis() as i64);
    assert!(entries.iter().all(|e| e.at >= earliest && e.at < START));
}

#[test]
fn history_scale_multiplies_every_rate() {
    let rates = Rates {
        create_customer: 5.0,
        ..Rates::default()
    };
    let history = |scale| {
        World::new(WorldConfig {
            history: Some(HistoryConfig {
                duration: 4 * DAY,
                scale,
            }),
            ..config(7, rates.clone())
        })
        .truth_len()
    };
    let (normal, scaled) = (history(1.0), history(0.1));
    assert!(normal > 300 && scaled < normal / 4, "{normal} vs {scaled}");
}

#[test]
fn empty_world_stays_empty() {
    let mut w = World::new(config(7, Rates::default()));
    assert_eq!(w.next_due(), None);
    w.advance_to(START.plus(30 * DAY)).unwrap();
    assert_eq!(w.truth_len(), 0);
    assert_eq!(w.next_due(), None);
    assert_eq!(w.now(), START.plus(30 * DAY));
}

#[test]
fn a_400_day_step_completes() {
    let handle = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            let rates = Rates {
                create_customer: 20.0,
                update_customer: 20.0,
                ..Rates::default()
            };
            let mut w = World::new(config(7, rates));
            let began = Instant::now();
            w.advance_to(START.plus(400 * DAY)).unwrap();
            (w.truth_len(), began.elapsed())
        })
        .unwrap();
    let (len, took) = handle.join().expect("the 400-day step returns");
    println!("400 days: {len} entries in {took:?}");
    assert!(len > 300_000, "{len} entries");
}

#[test]
fn pagination_write_is_refused_while_activity_is_off() {
    let mut w = World::new(config(7, Rates::default()));
    let scope = w.platform().clone();
    w.set_activity(false);
    assert_eq!(w.pagination_write(&scope, ObjectType::Customer), None);
    assert_eq!(w.truth_len(), 0);

    w.set_activity(true);
    // No customer yet: one is created.
    let run = w
        .pagination_write(&scope, ObjectType::Customer)
        .expect("a write while active");
    assert_eq!(run.flow, "create_customer");
    // Now one exists: it is updated, and the update changes something.
    let run = w
        .pagination_write(&scope, ObjectType::Customer)
        .expect("a write while active");
    assert_eq!(run.flow, "update_customer");
    let last = w.entries(w.truth_len() - 1..w.truth_len())[0].clone();
    assert_eq!(last.kind, ChangeKind::Updated);
    assert_eq!(w.events().last().unwrap().ty, "customer.updated");
}

#[test]
fn pagination_write_on_a_payment_type_runs_a_payment_flow() {
    let mut w = World::new(WorldConfig {
        silent_changes: false,
        ..config(7, Rates::default())
    });
    let scope = w.platform().clone();
    // Nothing to pay for yet.
    for ty in [
        ObjectType::PaymentIntent,
        ObjectType::Charge,
        ObjectType::Refund,
        ObjectType::PaymentMethod,
    ] {
        assert_eq!(w.pagination_write(&scope, ty), None, "{ty:?}");
    }
    assert_eq!(w.truth_len(), 0);
    w.set_rates(payment_rates());
    w.advance_to(START.plus(DAY / 4)).unwrap();
    w.set_rates(Rates::default());
    let flow = |w: &mut World, ty| w.pagination_write(&scope, ty).map(|r| r.flow);
    assert_eq!(
        flow(&mut w, ObjectType::PaymentIntent),
        Some("one_off_payment")
    );
    assert_eq!(flow(&mut w, ObjectType::Charge), Some("one_off_payment"));
    // Some refunds can be refused (nothing left on the charge drawn): try a few.
    assert!((0..20).any(|_| flow(&mut w, ObjectType::Refund) == Some("refund")));
    assert_eq!(
        flow(&mut w, ObjectType::PaymentMethod),
        Some("detach_payment_method")
    );
    // Once no card is attached, a payment.
    let mut last = None;
    for _ in 0..1_000 {
        last = flow(&mut w, ObjectType::PaymentMethod);
        if last != Some("detach_payment_method") {
            break;
        }
    }
    assert_eq!(last, Some("one_off_payment"));
}

/// An invoice's lines and payments have no pagination write of their own: no list of theirs
/// a write could change.
#[test]
fn pagination_write_on_a_line_or_an_invoice_payment_runs_nothing() {
    let mut w = World::new(config(7, busy_rates()));
    let scope = w.platform().clone();
    w.advance_to(START.plus(DAY)).unwrap();
    let before = w.truth_len();
    assert!(before > 0);
    for ty in [ObjectType::InvoiceLineItem, ObjectType::InvoicePayment] {
        assert_eq!(w.pagination_write(&scope, ty), None, "{ty:?}");
    }
    assert_eq!(w.truth_len(), before);
}

/// Invoices, invoice items and the payments and catalog they need.
fn invoice_rates() -> Rates {
    Rates {
        one_off_invoice: 6.0,
        update_invoice: 2.0,
        create_invoice_item: 4.0,
        delete_invoice_item: 1.0,
        ..payment_rates()
    }
}

#[test]
fn same_config_and_seed_give_the_same_invoices() {
    let a = advanced(config(7, invoice_rates()), DAY);
    let b = advanced(config(7, invoice_rates()), DAY);
    let sa = signature(&a);
    for ty in [
        ObjectType::Invoice,
        ObjectType::InvoiceItem,
        ObjectType::InvoiceLineItem,
        ObjectType::InvoicePayment,
    ] {
        assert!(sa.iter().any(|(_, _, key, ..)| key.ty == ty), "no {ty:?}");
    }
    assert_eq!(sa, signature(&b));
    assert_eq!(a.events(), b.events());
    let c = advanced(config(8, invoice_rates()), DAY);
    assert_ne!(sa, signature(&c));
}

/// `s` with every object ID whose prefix is in `prefixes` replaced by its order of first
/// appearance (`#0`, `#1`, ...), counted over all of `seen`.
fn without_ids(s: &str, prefixes: &[&str], seen: &mut BTreeMap<String, usize>) -> String {
    let mut out = String::new();
    let mut token = String::new();
    let flush = |token: &mut String, out: &mut String, seen: &mut BTreeMap<String, usize>| {
        let is_id = prefixes
            .iter()
            .any(|p| token.starts_with(p) && token.len() > p.len() + 8);
        if is_id {
            let n = seen.len();
            let n = *seen.entry(token.clone()).or_insert(n);
            out.push_str(&format!("#{n}"));
        } else {
            out.push_str(token);
        }
        token.clear();
    };
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            token.push(c);
        } else {
            flush(&mut token, &mut out, seen);
            out.push(c);
        }
    }
    flush(&mut token, &mut out, seen);
    out
}

/// The entry's state, formatted, for the types these lanes write.
fn debug_state(e: &Entry) -> String {
    None.or_else(|| state::<PaymentIntent>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<Charge>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<PaymentMethod>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<Product>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<Price>(e).map(|x| format!("{x:?}")))
        .unwrap_or_else(|| panic!("an unexpected {:?}", e.key.ty))
}

/// One write, IDs of the lane's own objects aside: when, what type, what change, which
/// version, and the state.
type LaneWrite = (SimTime, ObjectType, ChangeKind, u64, String);

/// Every write of the one-off payment lane (its intents, charges and cards, and the
/// charges' fill-ins), in order, with the IDs of payment objects replaced by their order of
/// first appearance.
fn one_off_payment_writes(w: &World) -> Vec<LaneWrite> {
    let mut seen = BTreeMap::new();
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| e.cause.flow == "one_off_payment")
        .map(|e| {
            let state = without_ids(
                &debug_state(e),
                &["pi_", "ch_", "pm_", "txn_", "py_"],
                &mut seen,
            );
            let id = without_ids(&e.key.id, &["pi_", "ch_", "pm_"], &mut seen);
            (e.at, e.key.ty, e.kind, e.version, format!("{id} {state}"))
        })
        .collect()
}

/// Every product and price entry, `seq` aside: their IDs too are the same with and
/// without invoices, which create neither.
fn product_and_price_entries(w: &World) -> Vec<(SimTime, ObjectKey, u64, ChangeKind, String)> {
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| matches!(e.key.ty, ObjectType::Product | ObjectType::Price))
        .map(|e| (e.at, e.key.clone(), e.version, e.kind, debug_state(e)))
        .collect()
}

/// A customer write: when, which, what change, and the state with `currency` cleared.
type CustomerWrite = (SimTime, ObjectKey, ChangeKind, Customer);

/// Every customer write but the invoice flows': `currency` cleared and versions left out,
/// because an invoice flow sets a customer's currency, which adds a version and changes
/// every later state's `currency`.
fn customer_writes(w: &World) -> Vec<CustomerWrite> {
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| e.key.ty == ObjectType::Customer && !is_invoice_flow(e.cause.flow))
        .map(|e| {
            let mut c = state::<Customer>(e).unwrap().clone();
            c.currency = None;
            (e.at, e.key.clone(), e.kind, c)
        })
        .collect()
}

fn is_invoice_flow(flow: &str) -> bool {
    matches!(
        flow,
        "one_off_invoice" | "create_invoice_item" | "delete_invoice_item" | "update_invoice"
    )
}

/// Each lane draws from a stream of its own, and an invoice's payment draws its outcome
/// from the invoice flow's stream, so turning the invoice lanes on changes no other lane's
/// draws. Compared with and without them, for one seed:
///
/// - the one-off payment lane's every write (intents, charges, cards, fill-ins): time, type,
///   change, version and state. Excluded: the IDs of the payment objects, because object
///   IDs come from per-type streams that every flow shares, and invoices make intents,
///   charges and cards too.
/// - every product and price entry, IDs, versions and states included.
/// - every customer write: the invoice flows' own writes are excluded (each only sets the
///   customer's `currency`, which is checked), and so are versions and `currency`, which
///   those writes change.
///
/// The refund and detach lanes are not run: a lane that picks among existing objects (a
/// refund picks a charge, a detach a card) depends on what the other lanes created.
#[test]
fn invoice_rates_leave_one_off_payments_and_the_other_lanes_unchanged() {
    let base = Rates {
        create_customer: 30.0,
        update_customer: 10.0,
        delete_customer: 2.0,
        create_product: 2.0,
        update_product: 1.0,
        create_price: 4.0,
        update_price: 1.0,
        archive_price: 0.5,
        one_off_payment: 20.0,
        payment_failure_probability: 0.5,
        ..Rates::default()
    };
    let without = advanced(config(7, base.clone()), DAY);
    let with = advanced(
        config(
            7,
            Rates {
                one_off_invoice: 6.0,
                update_invoice: 2.0,
                create_invoice_item: 4.0,
                delete_invoice_item: 1.0,
                ..base
            },
        ),
        DAY,
    );
    let entries = with.entries(0..with.truth_len());
    assert!(
        entries.iter().any(|e| e.cause.flow == "one_off_invoice"),
        "no invoice"
    );
    let payments = one_off_payment_writes(&without);
    let charges = payments
        .iter()
        .filter(|p| p.1 == ObjectType::Charge && p.2 == ChangeKind::Created)
        .count();
    assert!(charges > 100, "{charges} payments");
    assert!(payments.iter().any(|p| p.1 == ObjectType::PaymentMethod));
    assert_eq!(one_off_payment_writes(&with), payments);
    assert_eq!(
        product_and_price_entries(&with),
        product_and_price_entries(&without)
    );
    assert_eq!(customer_writes(&with), customer_writes(&without));
    // The invoice flows' customer writes set the currency and nothing else.
    let mut currency_sets = 0;
    for e in entries
        .iter()
        .filter(|e| e.key.ty == ObjectType::Customer && is_invoice_flow(e.cause.flow))
    {
        let after = state::<Customer>(e).unwrap();
        let before = entries
            .iter()
            .rev()
            .find(|p| p.key == e.key && p.seq < e.seq)
            .and_then(state::<Customer>)
            .unwrap();
        assert_eq!(before.currency, None);
        assert!(after.currency.is_some());
        assert_eq!(
            Customer {
                currency: None,
                ..after.clone()
            },
            *before
        );
        currency_sets += 1;
    }
    assert!(currency_sets > 0);
}

/// The invoice flows run from the generator, in both switch positions; every invoice they
/// make is within the maximum and in one currency.
#[test]
fn every_generated_invoice_flow_runs() {
    for silent_changes in [true, false] {
        let w = advanced(
            WorldConfig {
                silent_changes,
                ..config(7, invoice_rates())
            },
            2 * DAY,
        );
        let entries = w.entries(0..w.truth_len());
        for flow in [
            "one_off_invoice",
            "update_invoice",
            "create_invoice_item",
            "delete_invoice_item",
        ] {
            assert!(
                entries.iter().any(|e| e.cause.flow == flow),
                "{flow} never wrote (silent {silent_changes})"
            );
        }
        let names: Vec<&str> = w.events().iter().map(|e| e.ty).collect();
        for ty in [
            "invoice.paid",
            "invoice.voided",
            "invoice.marked_uncollectible",
            "invoice.deleted",
            "invoiceitem.deleted",
            "invoice_payment.paid",
            "payment_intent.canceled",
        ] {
            assert!(names.contains(&ty), "no {ty} (silent {silent_changes})");
        }
        // The delivery time is silent; with the switch off nothing is.
        let silent = entries.iter().any(|e| e.announced == Announced::Silent);
        assert_eq!(silent, silent_changes);
        // No subscription runs here, and a one-off invoice takes up no pending item (T.9).
        let joined = entries
            .iter()
            .any(|e| e.kind == ChangeKind::Updated && state::<InvoiceItem>(e).is_some());
        assert!(!joined, "a pending item joined a one-off invoice");
        // In range, and one currency per invoice.
        let invoices: BTreeMap<&str, &Invoice> = entries
            .iter()
            .filter_map(|e| state::<Invoice>(e).map(|i| (i.id.as_str(), i)))
            .collect();
        for e in entries {
            if let Some(pi) = state::<PaymentIntent>(e) {
                assert!((1..=99_999_999).contains(&pi.amount), "{}", pi.amount);
            }
            if let Some(line) = state::<InvoiceLineItem>(e) {
                assert_eq!(line.currency, invoices[line.invoice.as_str()].currency);
            }
        }
    }
}

/// With nothing to bill or nothing to change, invoice draws do nothing, in both switch
/// positions.
#[test]
fn invoice_draws_in_an_empty_world_do_nothing() {
    for silent_changes in [true, false] {
        let rates = Rates {
            one_off_invoice: 30.0,
            update_invoice: 30.0,
            create_invoice_item: 30.0,
            delete_invoice_item: 30.0,
            ..Rates::default()
        };
        let w = advanced(
            WorldConfig {
                silent_changes,
                ..config(7, rates.clone())
            },
            DAY,
        );
        assert_eq!(w.truth_len(), 0);
        // Customers and recurring prices only: still nothing to bill.
        let w = advanced(
            WorldConfig {
                silent_changes,
                ..config(
                    7,
                    Rates {
                        create_customer: 5.0,
                        ..rates
                    },
                )
            },
            DAY,
        );
        assert!(
            w.entries(0..w.truth_len())
                .iter()
                .all(|e| e.key.ty == ObjectType::Customer)
        );
    }
}

#[test]
fn pagination_write_on_an_invoice_type_runs_an_invoice_flow() {
    let mut w = World::new(config(7, Rates::default()));
    let scope = w.platform().clone();
    for ty in [ObjectType::Invoice, ObjectType::InvoiceItem] {
        assert_eq!(w.pagination_write(&scope, ty), None, "{ty:?}");
    }
    assert_eq!(w.truth_len(), 0);
    w.set_rates(invoice_rates());
    w.advance_to(START.plus(DAY / 2)).unwrap();
    w.set_rates(Rates::default());
    let flow = |w: &mut World, ty| w.pagination_write(&scope, ty).map(|r| r.flow);
    assert_eq!(flow(&mut w, ObjectType::Invoice), Some("update_invoice"));
    assert_eq!(w.events().last().unwrap().ty, "invoice.updated");
    assert_eq!(
        flow(&mut w, ObjectType::InvoiceItem),
        Some("create_invoice_item")
    );
    assert_eq!(w.events().last().unwrap().ty, "invoiceitem.created");
}

/// Subscriptions and the catalog and customers they need.
///
/// Lean: a world's cost grows with its size, and these run past the first renewals.
fn subscription_rates() -> Rates {
    Rates {
        create_customer: 1.0,
        update_customer: 0.3,
        create_product: 0.3,
        create_price: 0.5,
        start_subscription: 1.0,
        cancel_subscription: 0.15,
        update_subscription: 0.3,
        payment_failure_probability: 0.3,
        retry_schedule: vec![DAY, 2 * DAY],
        ..Rates::default()
    }
}

#[test]
/// Past the first renewals, so that the queued renewals, collections and retries replay
/// too. (That another seed gives another world is `same_config_and_seed_give_the_same_truth_log`'s.)
fn same_config_and_seed_give_the_same_subscriptions() {
    let a = advanced(config(7, subscription_rates()), 34 * DAY);
    let b = advanced(config(7, subscription_rates()), 34 * DAY);
    let sa = signature(&a);
    for ty in [ObjectType::Subscription, ObjectType::SubscriptionItem] {
        assert!(sa.iter().any(|(_, _, key, ..)| key.ty == ty), "no {ty:?}");
    }
    for flow in ["renew_subscription", "collect_invoice", "retry_payment"] {
        assert!(a.steps().iter().any(|s| s.flow == flow), "no {flow}");
    }
    assert_eq!(sa, signature(&b));
    assert_eq!(a.events(), b.events());
    assert_eq!(a.steps(), b.steps());
}

/// The subscription flows run from the generator, and every lifecycle event appears:
/// renewals, failures, retries, the end of dunning, expiry, both kinds of cancel, updates and
/// the cascade. With silent changes on; `silent_switch.rs` runs them with the switch off.
#[test]
fn every_generated_subscription_flow_runs() {
    {
        let silent_changes = true;
        let w = advanced(
            WorldConfig {
                silent_changes,
                ..config(
                    7,
                    Rates {
                        delete_customer: 0.2,
                        // Dunning ends within the window at these lean rates.
                        payment_failure_probability: 0.6,
                        ..subscription_rates()
                    },
                )
            },
            45 * DAY,
        );
        let entries = w.entries(0..w.truth_len());
        for flow in [
            "start_subscription",
            "cancel_subscription",
            "update_subscription",
        ] {
            assert!(
                entries.iter().any(|e| e.cause.flow == flow),
                "{flow} never wrote (silent {silent_changes})"
            );
        }
        let names: Vec<&str> = w.events().iter().map(|e| e.ty).collect();
        for ty in [
            "customer.subscription.created",
            "customer.subscription.updated",
            "customer.subscription.deleted",
            "invoice.upcoming",
            // `invoice.marked_uncollectible` needs a customer deleted within a renewal
            // draft's hour: `flows_subscriptions` runs that case by hand.
            "invoice.payment_failed",
            "invoice.voided",
        ] {
            assert!(names.contains(&ty), "no {ty} (silent {silent_changes})");
        }
        let statuses: std::collections::BTreeSet<String> = entries
            .iter()
            .filter_map(state::<Subscription>)
            .map(|s| format!("{:?}", s.status))
            .collect();
        for status in [
            SubStatus::Active,
            SubStatus::PastDue,
            SubStatus::Canceled,
            SubStatus::Incomplete,
            SubStatus::IncompleteExpired,
        ] {
            assert!(
                statuses.contains(&format!("{status:?}")),
                "no {status:?} subscription (silent {silent_changes})"
            );
        }
        let reasons: Vec<Option<String>> = entries
            .iter()
            .filter_map(state::<Subscription>)
            .map(|s| s.cancellation_reason.clone())
            .collect();
        assert!(reasons.contains(&Some("payment_failed".into())));
        assert!(reasons.contains(&Some("cancellation_requested".into())));
        // Every item of a subscription shares its currency, and is within the maximum.
        for e in entries {
            if let Some(item) = state::<SubscriptionItem>(e) {
                assert!((1..=5).contains(&item.quantity), "{}", item.quantity);
            }
            if let Some(pi) = state::<PaymentIntent>(e) {
                assert!((1..=99_999_999).contains(&pi.amount), "{}", pi.amount);
            }
        }
    }
}

#[test]
fn pagination_write_on_a_subscription_type_runs_update_subscription() {
    let mut w = World::new(config(7, Rates::default()));
    let scope = w.platform().clone();
    for ty in [ObjectType::Subscription, ObjectType::SubscriptionItem] {
        assert_eq!(w.pagination_write(&scope, ty), None, "{ty:?}");
    }
    assert_eq!(w.truth_len(), 0);
    w.set_rates(subscription_rates());
    w.advance_to(START.plus(DAY)).unwrap();
    w.set_rates(Rates::default());
    let flow = |w: &mut World, ty| w.pagination_write(&scope, ty).map(|r| r.flow);
    for ty in [ObjectType::Subscription, ObjectType::SubscriptionItem] {
        assert_eq!(flow(&mut w, ty), Some("update_subscription"), "{ty:?}");
        assert_eq!(
            w.events().last().unwrap().ty,
            "customer.subscription.updated"
        );
    }
}

/// Every customer write of the lanes that write customers on their own (creation, update,
/// deletion), `currency` and `delinquent` cleared and versions left out: the subscription
/// flows set a customer's currency and `delinquent`, which adds versions and changes later
/// states' fields.
fn customer_writes_but_billing(w: &World) -> Vec<CustomerWrite> {
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| {
            e.key.ty == ObjectType::Customer
                && matches!(
                    e.cause.flow,
                    "create_customer" | "update_customer" | "delete_customer"
                )
        })
        .map(|e| {
            let mut c = state::<Customer>(e).unwrap().clone();
            c.currency = None;
            c.delinquent = false;
            (e.at, e.key.clone(), e.kind, c)
        })
        .collect()
}

/// As `invoice_rates_leave_one_off_payments_and_the_other_lanes_unchanged`, for the
/// subscription lanes: each lane draws from a stream of its own, a subscription's payments
/// draw their outcome from the subscription flows' streams, and its renewals and retries
/// are queued tasks, so turning them on changes no other lane's draws. The run goes past
/// the first renewals, with declined collections and retries, so the queued work is in it.
/// Compared with and without them, for one seed:
///
/// - the one-off payment lane's every write, IDs of payment objects aside (subscriptions make
///   intents, charges and cards too, from the same per-type ID streams);
/// - every product and price entry, IDs included;
/// - every customer write of the customer lanes, `currency`, `delinquent` and versions
///   aside, as the subscription flows set those. `delete_customer` now cascades to the
///   customer's subscriptions: its customer write (the delete) is compared, and the
///   subscriptions and invoices it writes exist only with the subscription lanes on, so
///   they are not.
///
/// The invoice lanes, the refund and the detach are not run: they pick among existing
/// invoices, items, charges and cards, which the subscription lanes add to, and a renewal
/// joins pending items.
#[test]
fn subscription_rates_leave_one_off_payments_and_the_other_lanes_unchanged() {
    let base = Rates {
        create_customer: 1.5,
        update_customer: 0.5,
        delete_customer: 0.1,
        create_product: 0.3,
        update_product: 0.1,
        create_price: 0.5,
        update_price: 0.1,
        archive_price: 0.05,
        one_off_payment: 1.0,
        payment_failure_probability: 0.5,
        retry_schedule: vec![DAY],
        ..Rates::default()
    };
    let without = advanced(config(7, base.clone()), 34 * DAY);
    let with = advanced(
        config(
            7,
            Rates {
                start_subscription: 1.0,
                cancel_subscription: 0.1,
                update_subscription: 0.3,
                ..base
            },
        ),
        34 * DAY,
    );
    let entries = with.entries(0..with.truth_len());
    for (flow, outcome) in [
        ("renew_subscription", "renew"),
        ("collect_invoice", "collect (declined)"),
        ("retry_payment", "retry (paid)"),
    ] {
        assert!(
            with.steps()
                .iter()
                .any(|s| s.flow == flow && s.outcome == outcome),
            "no {flow} {outcome}"
        );
    }
    assert!(
        entries.iter().any(|e| e.cause.flow == "start_subscription"),
        "no subscription"
    );
    assert!(
        entries
            .iter()
            .any(|e| e.cause.flow == "delete_customer" && e.key.ty == ObjectType::Subscription),
        "no cascade"
    );
    let payments = one_off_payment_writes(&without);
    assert!(payments.len() > 100, "{} payment writes", payments.len());
    assert_eq!(one_off_payment_writes(&with), payments);
    assert_eq!(
        product_and_price_entries(&with),
        product_and_price_entries(&without)
    );
    assert_eq!(
        customer_writes_but_billing(&with),
        customer_writes_but_billing(&without)
    );
    // The subscription flows' customer writes set the currency or `delinquent` and nothing
    // else.
    let mut billing_writes = 0;
    for e in entries.iter().filter(|e| {
        e.key.ty == ObjectType::Customer
            && !matches!(
                e.cause.flow,
                "create_customer" | "update_customer" | "delete_customer"
            )
    }) {
        let after = state::<Customer>(e).unwrap();
        let before = entries
            .iter()
            .rev()
            .find(|p| p.key == e.key && p.seq < e.seq)
            .and_then(state::<Customer>)
            .unwrap();
        assert_eq!(
            Customer {
                currency: None,
                delinquent: false,
                ..after.clone()
            },
            Customer {
                currency: None,
                delinquent: false,
                ..before.clone()
            }
        );
        billing_writes += 1;
    }
    assert!(billing_writes > 0);
}

fn checkout_rates() -> Rates {
    Rates {
        create_customer: 1.0,
        update_customer: 0.3,
        create_product: 0.3,
        create_price: 0.5,
        checkout: 2.0,
        ..Rates::default()
    }
}

/// Past the Checkout subscriptions' first renewals, so that the queued completions, expiries
/// and renewals replay too.
#[test]
fn same_config_and_seed_give_the_same_checkouts() {
    let a = advanced(config(7, checkout_rates()), 34 * DAY);
    let b = advanced(config(7, checkout_rates()), 34 * DAY);
    for flow in [
        "checkout",
        "complete_checkout",
        "expire_checkout",
        "renew_subscription",
    ] {
        assert!(a.steps().iter().any(|s| s.flow == flow), "no {flow}");
    }
    assert_eq!(signature(&a), signature(&b));
    assert_eq!(a.events(), b.events());
    assert_eq!(a.steps(), b.steps());
}

/// The checkout flows run from the generator in both switch positions: sessions open,
/// complete in both modes and expire; every session ends exactly once, within the maximum.
#[test]
fn every_generated_checkout_flow_runs() {
    for silent_changes in [true, false] {
        let w = advanced(
            WorldConfig {
                silent_changes,
                ..config(
                    7,
                    Rates {
                        delete_customer: 0.1,
                        ..checkout_rates()
                    },
                )
            },
            3 * DAY,
        );
        let outcomes: std::collections::BTreeSet<(&str, &str)> =
            w.steps().iter().map(|s| (s.flow, s.outcome)).collect();
        for wanted in [
            ("checkout", "open"),
            ("complete_checkout", "pay (intent created)"),
            ("complete_checkout", "complete (payment)"),
            ("complete_checkout", "complete (subscription)"),
            ("expire_checkout", "expire"),
        ] {
            assert!(
                outcomes.contains(&wanted),
                "never {wanted:?} (silent {silent_changes})"
            );
        }
        let mut ended: BTreeMap<String, usize> = BTreeMap::new();
        for e in w.events() {
            if e.ty.starts_with("checkout.session.") {
                let ductkit_stripe_world::Subject::Object(key) = &e.subject else {
                    panic!("a session event names its session");
                };
                *ended.entry(key.id.clone()).or_default() += 1;
            }
        }
        assert!(ended.len() > 20, "{} sessions ended", ended.len());
        assert!(ended.values().all(|&n| n == 1), "a session ended twice");
        for e in w.entries(0..w.truth_len()) {
            if let Some(s) = state::<CheckoutSession>(e) {
                assert!((1..=99_999_999).contains(&s.amount_total));
            }
        }
    }
}

#[test]
fn pagination_write_on_a_checkout_session_runs_checkout() {
    let mut w = World::new(config(7, Rates::default()));
    let scope = w.platform().clone();
    // No customer yet.
    assert_eq!(
        w.pagination_write(&scope, ObjectType::CheckoutSession),
        None
    );
    w.set_rates(checkout_rates());
    w.advance_to(START.plus(DAY)).unwrap();
    w.set_rates(Rates::default());
    let r = w
        .pagination_write(&scope, ObjectType::CheckoutSession)
        .expect("a session opens");
    assert_eq!(r.flow, "checkout");
    assert_eq!(r.created.len(), 1);
    assert_eq!(r.created[0].ty, ObjectType::CheckoutSession);
}

/// As `subscription_rates_leave_one_off_payments_and_the_other_lanes_unchanged`, for the
/// checkout lane: it draws from a stream of its own, the open step draws its mode, line,
/// outcome and delay from the checkout flow's own streams, its payments draw no outcome at
/// all (a Checkout payment is never declined), and its completions, expiries and its
/// subscriptions' renewals are queued tasks, so turning it on changes no other lane's draws.
/// Compared with and without it, for one seed, past the Checkout subscriptions' first
/// renewals:
///
/// - the one-off payment lane's every write, IDs of payment objects aside (sessions make
///   intents, charges and cards too, from the same per-type ID streams);
/// - every product and price entry, IDs included;
/// - every customer write of the customer lanes, `currency`, `delinquent` and versions
///   aside, as a Checkout subscription's first invoice sets the customer's currency.
///
/// The refund, detach, invoice and subscription lanes are not run: they pick among existing
/// charges, cards, invoices and subscriptions, which the checkout lane adds to.
#[test]
fn checkout_rates_leave_one_off_payments_and_the_other_lanes_unchanged() {
    let base = Rates {
        create_customer: 1.5,
        update_customer: 0.5,
        delete_customer: 0.1,
        create_product: 0.3,
        update_product: 0.1,
        create_price: 0.5,
        update_price: 0.1,
        archive_price: 0.05,
        one_off_payment: 1.0,
        payment_failure_probability: 0.5,
        retry_schedule: vec![DAY],
        ..Rates::default()
    };
    let without = advanced(config(7, base.clone()), 34 * DAY);
    let with = advanced(
        config(
            7,
            Rates {
                checkout: 1.0,
                ..base
            },
        ),
        34 * DAY,
    );
    for (flow, outcome) in [
        ("complete_checkout", "complete (payment)"),
        ("complete_checkout", "complete (subscription)"),
        ("expire_checkout", "expire"),
        ("renew_subscription", "renew"),
    ] {
        assert!(
            with.steps()
                .iter()
                .any(|s| s.flow == flow && s.outcome == outcome),
            "no {flow} {outcome}"
        );
    }
    let payments = one_off_payment_writes(&without);
    assert!(payments.len() > 100, "{} payment writes", payments.len());
    assert_eq!(one_off_payment_writes(&with), payments);
    assert_eq!(
        product_and_price_entries(&with),
        product_and_price_entries(&without)
    );
    assert_eq!(
        customer_writes_but_billing(&with),
        customer_writes_but_billing(&without)
    );
}

/// Every rate on, Checkout's included, in both switch positions: one seed gives one world.
/// (Renewals replay in `same_config_and_seed_give_the_same_subscriptions`.)
#[test]
fn same_config_and_seed_give_the_same_world_with_every_rate() {
    let every = Rates {
        create_customer: 1.0,
        update_customer: 0.3,
        delete_customer: 0.2,
        create_product: 0.5,
        update_product: 0.3,
        archive_product: 0.05,
        delete_product: 0.1,
        create_price: 0.5,
        update_price: 0.3,
        archive_price: 0.05,
        start_subscription: 1.0,
        cancel_subscription: 0.2,
        update_subscription: 0.3,
        one_off_invoice: 0.3,
        update_invoice: 0.5,
        create_invoice_item: 0.3,
        delete_invoice_item: 0.3,
        one_off_payment: 0.4,
        refund: 0.5,
        detach_payment_method: 0.2,
        checkout: 0.5,
        payment_failure_probability: 0.3,
        retry_schedule: vec![DAY, 2 * DAY],
    };
    for silent_changes in [true, false] {
        let c = || WorldConfig {
            silent_changes,
            ..config(7, every.clone())
        };
        let a = advanced(c(), 8 * DAY);
        let b = advanced(c(), 8 * DAY);
        assert!(a.steps().iter().any(|s| s.flow == "complete_checkout"));
        assert_eq!(signature(&a), signature(&b));
        assert_eq!(a.events(), b.events());
        assert_eq!(a.steps(), b.steps());
    }
}

/// Every rate on, for the runs with connected accounts.
fn every_rate() -> Rates {
    Rates {
        create_customer: 1.0,
        update_customer: 0.3,
        delete_customer: 0.2,
        create_product: 0.5,
        update_product: 0.3,
        archive_product: 0.05,
        delete_product: 0.1,
        create_price: 0.5,
        update_price: 0.3,
        archive_price: 0.05,
        start_subscription: 1.0,
        cancel_subscription: 0.2,
        update_subscription: 0.3,
        one_off_invoice: 0.3,
        update_invoice: 0.5,
        create_invoice_item: 0.3,
        delete_invoice_item: 0.3,
        one_off_payment: 0.4,
        refund: 0.5,
        detach_payment_method: 0.2,
        checkout: 0.5,
        payment_failure_probability: 0.3,
        retry_schedule: vec![DAY, 2 * DAY],
    }
}

/// `config` with `initial` accounts connected at the start and the connect and disconnect
/// rates.
fn with_accounts(
    seed: u64,
    rates: Rates,
    initial: u32,
    connect: f64,
    disconnect: f64,
) -> WorldConfig {
    let mut c = config(seed, rates);
    c.accounts.initial = initial;
    c.accounts.connect_rate = connect;
    c.accounts.disconnect_rate = disconnect;
    c
}

/// The entry's state, formatted, whatever its type.
fn any_state(e: &Entry) -> String {
    None.or_else(|| state::<Customer>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<Product>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<Price>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<Subscription>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<SubscriptionItem>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<Invoice>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<InvoiceLineItem>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<InvoiceItem>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<PaymentIntent>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<Charge>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<Refund>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<PaymentMethod>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<InvoicePayment>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<CheckoutSession>(e).map(|x| format!("{x:?}")))
        .or_else(|| state::<Account>(e).map(|x| format!("{x:?}")))
        .unwrap_or_else(|| panic!("an unexpected {:?}", e.key.ty))
}

/// Every write of the platform's own objects (its accounts' objects aside), `seq` and the
/// cause's run number aside: when, which, which version, what change, the state.
fn platform_writes(w: &World) -> Vec<(SimTime, ObjectKey, u64, ChangeKind, String)> {
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| e.key.scope == *w.platform() && e.key.ty != ObjectType::Account)
        .map(|e| (e.at, e.key.clone(), e.version, e.kind, any_state(e)))
        .collect()
}

/// Three accounts at the start, more connecting and some disconnecting, every rate on: one
/// seed gives one world, accounts included.
#[test]
fn same_seed_same_truth_with_three_accounts() {
    let c = || with_accounts(7, every_rate(), 3, 0.05, 0.02);
    let a = advanced(c(), 5 * DAY);
    let b = advanced(c(), 5 * DAY);
    assert!(a.scopes().len() > 4, "{:?}", a.scopes());
    assert!(a.scopes().iter().any(|(_, connected)| !connected));
    for (scope, _) in a.scopes() {
        assert!(a.keys().any(|k| k.scope == scope), "{scope:?} has nothing");
    }
    assert_eq!(a.scopes(), b.scopes());
    assert_eq!(signature(&a), signature(&b));
    assert_eq!(a.events(), b.events());
    assert_eq!(a.steps(), b.steps());
    let c = advanced(with_accounts(8, every_rate(), 3, 0.05, 0.02), 5 * DAY);
    assert_ne!(a.scopes(), c.scopes());
}

/// Connected accounts, at the start or by rate, and disconnects change nothing the
/// platform's own lanes write: each account draws from streams of its own, and the connect
/// and disconnect lanes from theirs.
#[test]
fn connected_accounts_leave_the_platform_lanes_unchanged() {
    let alone = advanced(config(7, every_rate()), 5 * DAY);
    let with = advanced(with_accounts(7, every_rate(), 2, 0.05, 0.02), 5 * DAY);
    assert!(with.scopes().len() > 3);
    assert!(
        with.keys()
            .any(|k| k.scope != *with.platform() && k.ty == ObjectType::Subscription)
    );
    let writes = platform_writes(&alone);
    assert!(writes.len() > 200, "{} platform writes", writes.len());
    assert_eq!(platform_writes(&with), writes);
}

/// History is live stepping started earlier: a world with `history.duration = d` (scale 1)
/// has the same truth log as one started at `start - d` and advanced to `start`, past
/// renewals, collections and retries, with a connected account.
#[test]
fn history_equals_live_stepping() {
    let d = 40 * DAY;
    let rates = Rates {
        one_off_invoice: 0.5,
        create_invoice_item: 0.5,
        one_off_payment: 1.0,
        refund: 0.3,
        checkout: 0.3,
        ..subscription_rates()
    };
    let mut base = config(7, rates);
    base.accounts.initial = 1;
    let history = World::new(WorldConfig {
        history: Some(HistoryConfig {
            duration: d,
            scale: 1.0,
        }),
        ..base.clone()
    });
    let mut live = World::new(WorldConfig {
        start: START.minus(d),
        ..base
    });
    live.advance_to(START).unwrap();
    assert_eq!(history.now(), live.now());
    let (h, l) = (signature(&history), signature(&live));
    assert!(h.len() > 1_000, "{} entries", h.len());
    assert!(
        h.iter().any(|(_, _, k, _, _)| k.ty == ObjectType::Invoice),
        "no invoice"
    );
    let first_difference = h.iter().zip(&l).position(|(a, b)| a != b);
    assert_eq!(
        first_difference, None,
        "history and live stepping part at entry {first_difference:?}"
    );
    assert_eq!(h.len(), l.len());
    // Each entry's object as it was written (its internal state, cheaper to compare than
    // a rendering per entry, which took minutes).
    let bodies = |w: &World| -> Vec<String> {
        w.entries(0..w.truth_len())
            .iter()
            .map(entry_state)
            .collect()
    };
    let (hb, lb) = (bodies(&history), bodies(&live));
    let first_difference = hb.iter().zip(&lb).position(|(a, b)| a != b);
    assert_eq!(
        first_difference, None,
        "history and live stepping write different objects at entry {first_difference:?}"
    );
    // And how each entry was announced.
    let announced = |w: &World| -> Vec<Announced> {
        w.entries(0..w.truth_len())
            .iter()
            .map(|e| e.announced.clone())
            .collect()
    };
    assert_eq!(announced(&history), announced(&live));
    // The events: their names, times, subjects, the truth range they show, the request
    // that caused them and whether they have a thin twin.
    type EventSig = (
        &'static str,
        String,
        SimTime,
        String,
        Option<u64>,
        u64,
        u64,
        Option<String>,
        bool,
    );
    let events = |w: &World| -> Vec<EventSig> {
        w.events()
            .iter()
            .map(|e| {
                (
                    e.ty,
                    e.id.clone(),
                    e.created,
                    format!("{:?}", e.subject),
                    e.write_seq,
                    e.seq,
                    e.before_seq,
                    e.request_id.clone(),
                    e.thin,
                )
            })
            .collect()
    };
    let (he, le) = (events(&history), events(&live));
    let first_difference = he.iter().zip(&le).position(|(a, b)| a != b);
    assert_eq!(
        first_difference,
        None,
        "history and live stepping emit different events at {first_difference:?}: {:?} vs {:?}",
        first_difference.map(|i| &he[i]),
        first_difference.map(|i| &le[i])
    );
    assert_eq!(he.len(), le.len());
}
