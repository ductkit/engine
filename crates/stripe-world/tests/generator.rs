use std::time::{Duration, Instant};

use std::collections::BTreeMap;

use ductkit_stripe_world::testing::{
    Charge, ChargeStatus, Customer, Invoice, InvoiceItem, InvoiceLineItem, PaymentIntent, state,
};
use ductkit_stripe_world::{
    AccountId, Announced, ChangeKind, HistoryConfig, ObjectKey, ObjectType, Rates, SimTime, World,
    WorldConfig,
};

const START: SimTime = SimTime(1_767_225_600_000);
const DAY: Duration = Duration::from_secs(24 * 3600);

fn config(seed: u64, rates: Rates) -> WorldConfig {
    WorldConfig {
        seed,
        start: START,
        silent_changes: true,
        platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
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
        start_subscription: 4.0,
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

#[test]
fn pagination_write_on_a_subscription_type_runs_nothing_until_its_flows_exist() {
    let mut w = World::new(config(7, busy_rates()));
    let scope = w.platform().clone();
    w.advance_to(START.plus(DAY)).unwrap();
    let before = w.truth_len();
    assert!(before > 0);
    // `update_subscription` arrives with the subscription flows (Task 19); an invoice's
    // lines and payments have no pagination write of their own.
    for ty in [
        ObjectType::Subscription,
        ObjectType::SubscriptionItem,
        ObjectType::InvoiceLineItem,
        ObjectType::InvoicePayment,
    ] {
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

/// Each one-off payment's charge, by when it was made: its amount, currency, customer and
/// outcome. IDs aside: the invoices' payments draw intent and charge IDs from the same
/// streams.
fn one_off_payments(w: &World) -> Vec<(SimTime, i64, String, Option<String>, bool)> {
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| e.kind == ChangeKind::Created && e.cause.flow == "one_off_payment")
        .filter_map(|e| {
            let c = state::<Charge>(e)?;
            let failed = c.status == ChargeStatus::Failed;
            Some((
                e.at,
                c.amount,
                c.currency.clone(),
                c.customer.clone(),
                failed,
            ))
        })
        .collect()
}

/// Every product and price entry, `seq` aside.
fn product_and_price_entries(w: &World) -> Vec<(SimTime, ObjectKey, u64, ChangeKind)> {
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| matches!(e.key.ty, ObjectType::Product | ObjectType::Price))
        .map(|e| (e.at, e.key.clone(), e.version, e.kind))
        .collect()
}

/// A customer lane's write: when, which, what change, and the name and email.
type CustomerWrite = (
    SimTime,
    ObjectKey,
    ChangeKind,
    Option<String>,
    Option<String>,
);

/// Every write of the customer lanes, versions aside (an invoice sets a customer's
/// currency, which adds versions).
fn customer_lane_writes(w: &World) -> Vec<CustomerWrite> {
    w.entries(0..w.truth_len())
        .iter()
        .filter(|e| e.cause.flow.ends_with("_customer"))
        .map(|e| {
            let c = state::<Customer>(e).expect("a customer lane writes customers");
            (e.at, e.key.clone(), e.kind, c.name.clone(), c.email.clone())
        })
        .collect()
}

/// The invoice lanes draw from streams of their own, and an invoice's payment draws its
/// outcome from the invoice flow's stream: turning them on leaves the one-off payments, the
/// catalog and the customer lanes as they were. (Refunds and detaches are left out: they
/// pick among all charges and cards, which the invoices add to.)
#[test]
fn invoice_rates_leave_one_off_payments_and_the_other_lanes_unchanged() {
    let base = Rates {
        create_customer: 30.0,
        update_customer: 10.0,
        create_product: 2.0,
        create_price: 4.0,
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
    assert!(
        with.entries(0..with.truth_len())
            .iter()
            .any(|e| e.cause.flow == "one_off_invoice"),
        "no invoice"
    );
    let payments = one_off_payments(&without);
    assert!(payments.len() > 100, "{} payments", payments.len());
    assert!(payments.iter().any(|p| p.4) && payments.iter().any(|p| !p.4));
    assert_eq!(one_off_payments(&with), payments);
    assert_eq!(
        product_and_price_entries(&with),
        product_and_price_entries(&without)
    );
    assert_eq!(customer_lane_writes(&with), customer_lane_writes(&without));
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
        // Joined items and the delivery time are silent; with the switch off nothing is.
        let silent = entries.iter().any(|e| e.announced == Announced::Silent);
        assert_eq!(silent, silent_changes);
        let joined = entries
            .iter()
            .any(|e| e.kind == ChangeKind::Updated && state::<InvoiceItem>(e).is_some());
        assert_eq!(
            joined, silent_changes,
            "pending items join only while silent"
        );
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
