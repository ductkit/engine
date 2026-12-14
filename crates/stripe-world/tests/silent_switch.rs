//! The guarantee the silent switch exists for (spec 8.2): with `silent_changes` off, a
//! consumer syncing only from events can reproduce every object, because every truth entry
//! is named by an event of its object, or of its declared parent, in the same step and at
//! or after it. The payload check exempts spec 8.6's two hazards: an invoice payment created
//! open, and a child past the page of its parent's cut embedded list.
//!
//! Two worlds with the switch off are checked: one driven by the generator at every rate
//! for 45 simulated days, past the first renewals, so that renewals, collections, retries,
//! the end of dunning, ends at the period end and expiries all run; and one driven by hand
//! through the endings the generator reaches only by chance (a customer deleted, or a
//! subscription ending, while a renewal is a draft), and through an account's connect and
//! disconnect. The generated world has one connected account, connected at the start, which
//! runs every lane of its own generator. Together they take a step of every declared flow.
//! A third world, driven by hand with a page of 2, runs embedded lists past the page.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::testing::{
    CheckoutSession, CsStatus, InpayStatus, Invoice, InvoiceItem, InvoicePayment, PaymentMethod,
    draft_invoice, state, with_step,
};
use ductkit_stripe_world::{
    AccountId, AccountsConfig, Announced, ChangeKind, Entry, ExpandTree, Flow, Found, Interval,
    InvoiceOutcome, ObjectKey, ObjectType, Rates, Recurring, SimTime, Subject, View, World,
    WorldConfig, descriptor, flow_decls, render,
};
use serde_json::Value;

const START: SimTime = SimTime(1_767_225_600_000);
const DAY: Duration = Duration::from_secs(24 * 3600);

/// Every rate of the flows built so far (Tasks 7-20): enough that every generated flow and
/// every subscription ending runs within the window, few enough objects that the run stays
/// quick.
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
        // Dunning runs to its end inside the window: three declines in a row are common
        // enough among the renewals.
        payment_failure_probability: 0.3,
        retry_schedule: vec![DAY, 2 * DAY],
    }
}

fn config(silent_changes: bool, rates: Rates) -> WorldConfig {
    WorldConfig {
        seed: 7,
        start: START,
        silent_changes,
        accounts: AccountsConfig {
            platform_account: AccountId::parse("acct_1234567890abcdef").unwrap(),
            ..AccountsConfig::default()
        },
        nested_list_page_size: 10,
        rates,
        history: None,
    }
}

/// The generated world at every rate: the platform and, with the switch off only, one
/// connected account, connected at the start; each scope has its own generator.
fn busy_world(silent_changes: bool, days: u32) -> World {
    let mut c = config(silent_changes, every_rate());
    // The switch-off run names every entry, a connected account's included; the mirror
    // run checks the declared silent writes only, and needs no account.
    if !silent_changes {
        c.accounts.initial = 1;
    }
    let mut w = World::new(c);
    w.advance_to(START.plus(days * DAY)).unwrap();
    w
}

fn run(w: &mut World, flow: Flow) -> String {
    let scope = w.platform().clone();
    let r = w.run(&scope, flow).expect("the flow runs");
    r.created.first().map(|k| k.id.clone()).unwrap_or_default()
}

fn created(w: &mut World, flow: Flow, ty: ObjectType) -> String {
    let scope = w.platform().clone();
    let r = w.run(&scope, flow).expect("the flow runs");
    r.created.iter().find(|k| k.ty == ty).unwrap().id.clone()
}

/// A world with the switch off and no generator, through the endings that need a renewal
/// draft: a customer deleted while its renewal is a draft (the draft becomes
/// uncollectible) with an incomplete subscription too (it expires); a cancel now while a
/// renewal is a draft; an end at the period end with a draft; and the end of dunning while
/// the next renewal is a draft. Every collection is declined.
fn ending_world() -> World {
    let mut w = World::new(config(
        false,
        Rates {
            payment_failure_probability: 1.0,
            // The one retry falls half an hour into the next renewal's draft hour.
            retry_schedule: vec![28 * DAY - Duration::from_secs(1800)],
            ..Rates::default()
        },
    ));
    let product = created(
        &mut w,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    let price = created(
        &mut w,
        Flow::CreatePrice {
            product,
            unit_amount: 1000,
            currency: "usd".into(),
            recurring: Some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
        ObjectType::Price,
    );
    let customer = |w: &mut World| {
        created(
            w,
            Flow::CreateCustomer {
                email: None,
                name: Some("Ends".into()),
            },
            ObjectType::Customer,
        )
    };
    let start = |w: &mut World, cus: &str, fail: bool| {
        created(
            w,
            Flow::StartSubscription {
                customer: cus.to_owned(),
                items: vec![(price.clone(), 1)],
                fail: Some(fail),
            },
            ObjectType::Subscription,
        )
    };
    let (deleted, canceled, at_end, dunned) = (
        customer(&mut w),
        customer(&mut w),
        customer(&mut w),
        customer(&mut w),
    );
    start(&mut w, &deleted, false);
    let now = start(&mut w, &canceled, false);
    let ends = start(&mut w, &at_end, false);
    start(&mut w, &dunned, false);
    run(
        &mut w,
        Flow::CancelSubscription {
            id: ends.clone(),
            at_period_end: true,
        },
    );
    // A draft of the subscription ending at its period end: no flow leaves one there.
    with_step(&mut w, |s| {
        draft_invoice(s, &at_end, Some(&ends), "usd", Vec::new(), false)
    });
    // The period ends; the renewals are drafts for an hour.
    w.advance_to(START.plus(31 * DAY)).unwrap();
    start(&mut w, &deleted, true);
    run(&mut w, Flow::DeleteCustomer { id: deleted });
    run(
        &mut w,
        Flow::CancelSubscription {
            id: now,
            at_period_end: false,
        },
    );
    // The dunned subscription's collection is declined an hour later; its one retry, at the
    // next renewal, ends dunning.
    w.advance_to(START.plus(60 * DAY)).unwrap();
    // An account connects, gets a customer, and disconnects.
    let acct = w.connect_account();
    w.run(
        &acct,
        Flow::CreateCustomer {
            email: None,
            name: Some("Connected".into()),
        },
    )
    .expect("the flow runs");
    w.disconnect_account(&acct)
        .expect("the account disconnects");
    w
}

/// A world with the switch off, no generator and a page of 2, in which embedded lists run
/// past the page: a subscription of three items, renewed; its first and renewal invoices of
/// three lines; a one-off invoice of three lines, each added in its own step; and a charge
/// with three refunds.
fn full_page_world() -> World {
    let mut c = config(
        false,
        Rates {
            payment_failure_probability: 0.0,
            ..Rates::default()
        },
    );
    c.nested_list_page_size = 2;
    let mut w = World::new(c);
    let product = created(
        &mut w,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    let price = |w: &mut World, unit_amount, recurring| {
        created(
            w,
            Flow::CreatePrice {
                product: product.clone(),
                unit_amount,
                currency: "usd".into(),
                recurring,
            },
            ObjectType::Price,
        )
    };
    let monthly = Some(Recurring {
        interval: Interval::Month,
        interval_count: 1,
    });
    let plans: Vec<String> = (1..=3).map(|n| price(&mut w, 100 * n, monthly)).collect();
    let once: Vec<String> = (1..=3).map(|n| price(&mut w, 1000 * n, None)).collect();
    let customer = created(
        &mut w,
        Flow::CreateCustomer {
            email: None,
            name: Some("Pages".into()),
        },
        ObjectType::Customer,
    );
    run(
        &mut w,
        Flow::StartSubscription {
            customer: customer.clone(),
            items: plans.into_iter().map(|p| (p, 1)).collect(),
            fail: Some(false),
        },
    );
    run(
        &mut w,
        Flow::OneOffInvoice {
            customer: customer.clone(),
            lines: once.into_iter().map(|p| (p, 1)).collect(),
            outcome: Some(InvoiceOutcome::Paid),
        },
    );
    let charge = created(
        &mut w,
        Flow::OneOffPayment {
            customer: Some(customer),
            amount: 3000,
            currency: "usd".into(),
            fail: Some(false),
        },
        ObjectType::Charge,
    );
    for _ in 0..3 {
        run(
            &mut w,
            Flow::Refund {
                charge: charge.clone(),
                amount: Some(500),
            },
        );
    }
    // Past the first renewal and its collection.
    w.advance_to(START.plus(33 * DAY)).unwrap();
    w
}

/// A world with the switch on and no generator in which a pending invoice item joins a
/// subscription's renewal draft.
fn joining_world() -> World {
    let mut w = World::new(config(true, Rates::default()));
    let product = created(
        &mut w,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    let price = |w: &mut World, recurring| {
        created(
            w,
            Flow::CreatePrice {
                product: product.clone(),
                unit_amount: 1000,
                currency: "usd".into(),
                recurring,
            },
            ObjectType::Price,
        )
    };
    let monthly = price(
        &mut w,
        Some(Recurring {
            interval: Interval::Month,
            interval_count: 1,
        }),
    );
    let once = price(&mut w, None);
    let customer = created(
        &mut w,
        Flow::CreateCustomer {
            email: None,
            name: Some("Joins".into()),
        },
        ObjectType::Customer,
    );
    run(
        &mut w,
        Flow::StartSubscription {
            customer: customer.clone(),
            items: vec![(monthly, 1)],
            fail: Some(false),
        },
    );
    run(
        &mut w,
        Flow::CreateInvoiceItem {
            customer,
            price: once,
            quantity: 1,
        },
    );
    w.advance_to(START.plus(31 * DAY)).unwrap();
    w
}

/// Every truth entry of `w` is named by an event of its object or of its declared parent,
/// in its own step and at or after it; an account (a scope object) by the
/// `account.application.*` event of its own scope in its step. None is silent.
///
/// And the naming event shows the change at the newest version: an event of the object
/// itself has it as `data.object`; an event of the parent only must show the child in the
/// parent's default (unexpanded) body as of the event, as it is then (a created or updated
/// child), or no longer show it (a deleted one).
///
/// Showing is checked at the newest version, for the entries a parent's event names (an
/// entry its own event names needs no check), per class of write (type, flow, step, step
/// outcome, kind): for its first `cap` such entries and its last one, and, whatever the cap,
/// for every child entry whose parent's embedded list of that child type holds at least a
/// page of children then. With `cap` `None`, every such entry is checked.
///
/// Two kinds of entry are exempted and counted: an invoice payment created open, and a child
/// whose position in its parent's cut embedded list is at or past the page size at each
/// naming event (spec 8.6's two hazards).
fn assert_every_entry_named(w: &World, cap: Option<usize>) -> Counts {
    // Per subject, the steps (as `(before_seq, seq]` ranges) whose events name it.
    let mut named: BTreeMap<&ObjectKey, Vec<(u64, u64)>> = BTreeMap::new();
    // Per connected account, the steps of its application events.
    let mut applications: BTreeMap<&str, Vec<(u64, u64)>> = BTreeMap::new();
    for e in w.events() {
        match &e.subject {
            Subject::Object(key) => named.entry(key).or_default().push((e.before_seq, e.seq)),
            Subject::Application => applications
                .entry(e.scope.as_str())
                .or_default()
                .push((e.before_seq, e.seq)),
            Subject::UpcomingInvoice { .. } => {}
        }
    }
    let in_step = |steps: Option<&Vec<(u64, u64)>>, seq: u64| {
        steps.is_some_and(|steps| {
            steps
                .iter()
                .any(|&(before, last)| before < seq && seq <= last)
        })
    };
    let covers = |key: &ObjectKey, seq: u64| in_step(named.get(key), seq);
    let mut unnamed = Vec::new();
    let mut unseen = Vec::new();
    let mut counts = Counts::default();
    let entries = w.entries(0..w.truth_len());
    // Per entry: its class of write, its parent, whether its own event names it, and whether
    // it is named through its parent's event only.
    let facts: Vec<(Class, Option<ObjectKey>, bool, bool)> = entries
        .iter()
        .map(|e| {
            let parent = w.parent_of(&e.key);
            let own = covers(&e.key, e.seq);
            let via_parent = e.key.ty != ObjectType::Account
                && !own
                && parent.as_ref().is_some_and(|p| covers(p, e.seq));
            (class_of(w, e), parent, own, via_parent)
        })
        .collect();
    // The last entry of each class named through a parent only: own-covered entries use no
    // sample slot.
    let mut last_of: BTreeMap<&Class, u64> = BTreeMap::new();
    for (entry, (class, _, _, via_parent)) in entries.iter().zip(&facts) {
        if *via_parent && !open_payment_created(entry) {
            last_of.insert(class, entry.seq);
        }
    }
    // How many entries of each class have been checked for showing.
    let mut checked: BTreeMap<&Class, usize> = BTreeMap::new();
    // The live children per parent and child type, after the entries so far.
    let mut children: BTreeMap<(ObjectKey, ObjectType), usize> = BTreeMap::new();
    let page = w
        .view(w.platform().clone(), ApiVersion::Endive, 0)
        .page_size();
    // A parent's default body as of a step's end, rendered once.
    let mut bodies: BTreeMap<(ObjectKey, u64), Option<Value>> = BTreeMap::new();
    for (entry, (class, parent, own, via_parent)) in entries.iter().zip(&facts) {
        assert_ne!(
            entry.announced,
            Announced::Silent,
            "{:?} is silent",
            entry.key
        );
        // The parent's live children of this type, before and after the write.
        let full_page = parent.as_ref().is_some_and(|p| {
            let n = children.entry((p.clone(), entry.key.ty)).or_insert(0);
            let before = *n;
            match entry.kind {
                ChangeKind::Created => *n += 1,
                ChangeKind::Deleted => *n = n.saturating_sub(1),
                _ => {}
            }
            before.max(*n) >= page
        });
        let ok = if entry.key.ty == ObjectType::Account {
            assert_eq!(entry.announced, Announced::ScopeEvent, "{:?}", entry.key);
            in_step(applications.get(entry.key.id.as_str()), entry.seq)
        } else {
            *own || *via_parent
        };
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
        if !*via_parent {
            continue;
        }
        // The first known gap (spec 8.6's hazard): an invoice payment created open is
        // announced by its invoice's events only (no event of its own: A.9, B.11), and the
        // invoice's default body does not include `payments` (H.12). The calibration record
        // supports no event to add, so the gap is counted, not fixed, and not rendered.
        if open_payment_created(entry) {
            counts.open_payments += 1;
            continue;
        }
        // Rendering every parent for every child took most of the test's time, and the
        // entries of one class are written by the same code; see the doc for what is
        // checked.
        let seen = checked.entry(class).or_insert(0);
        *seen += 1;
        let check = cap.is_none_or(|cap| *seen <= cap)
            || last_of.get(class) == Some(&entry.seq)
            || full_page;
        if !check {
            continue;
        }
        if full_page {
            counts.full_page_checked += 1;
        }
        let p = parent.as_ref().expect("named through its parent");
        match parent_shows(w, &mut bodies, named.get(p), p, entry) {
            Shown::Yes => {}
            // The second known gap (spec 8.6's hazard): a child past the page of its
            // parent's cut embedded list is in no payload of its parent (T.17).
            Shown::PastPage => {
                counts.past_page += 1;
                counts.past_page_types.insert(entry.key.ty);
            }
            Shown::No => unseen.push(format!(
                "seq {} {:?} {} {:?} by {} step {} ({}): its parent's events do not show it",
                entry.seq,
                entry.kind,
                entry.key.id,
                entry.key.ty,
                entry.cause.flow,
                entry.cause.step,
                class.3
            )),
        }
    }
    assert!(unnamed.is_empty(), "entries no event names: {unnamed:#?}");
    assert!(unseen.is_empty(), "entries no event shows: {unseen:#?}");
    println!(
        "classes of write named through a parent: {}; invoice payments created open, shown \
         by no event: {}; children past the page, shown by no event: {}; child entries \
         checked at a full embedded page: {}",
        last_of.len(),
        counts.open_payments,
        counts.past_page,
        counts.full_page_checked
    );
    counts
}

/// What `assert_every_entry_named` counted in a world.
#[derive(Default, Debug)]
struct Counts {
    /// Invoice payments created open: exempted, shown by no event.
    open_payments: usize,
    /// Children past the page of their parent's cut embedded list: exempted, shown by no
    /// event.
    past_page: usize,
    /// The types of those children.
    past_page_types: BTreeSet<ObjectType>,
    /// Child entries checked while their parent's embedded list held a full page.
    full_page_checked: usize,
}

/// How many of the first entries of each class of write `assert_every_entry_named` checks
/// for showing in the generated world.
const PER_CLASS: usize = 3;

/// A class of write: the type, flow, step, the step's outcome and the kind (its `Debug`).
type Class = (ObjectType, &'static str, u32, &'static str, String);

/// The class of `entry`: its outcome is that of the step record whose range holds it.
fn class_of(w: &World, entry: &Entry) -> Class {
    let steps = w.steps();
    let i = steps.partition_point(|s| s.last_seq < entry.seq);
    let outcome = steps
        .get(i)
        .filter(|s| s.before_seq < entry.seq)
        .map_or("(no step)", |s| s.outcome);
    (
        entry.key.ty,
        entry.cause.flow,
        entry.cause.step,
        outcome,
        format!("{:?}", entry.kind),
    )
}

/// Whether `entry` creates an invoice payment in status `open`: the one exempted class.
fn open_payment_created(entry: &Entry) -> bool {
    entry.key.ty == ObjectType::InvoicePayment
        && entry.kind == ChangeKind::Created
        && state::<InvoicePayment>(entry).is_some_and(|p| p.status == InpayStatus::Open)
}

/// Whether a parent's events show a child's change.
#[derive(PartialEq, Eq, Debug)]
enum Shown {
    Yes,
    /// Not shown, and at each naming event the child is at or past the page of its parent's
    /// cut embedded list.
    PastPage,
    No,
}

/// Whether an event of `parent` in the step of the child's write shows the child's
/// change in the parent's default body at the newest version, as of the event: a created or
/// updated child as it is then, a deleted one gone. `steps` are the `(before_seq, seq]`
/// ranges of the parent's events; `bodies` caches the parent's rendered bodies.
fn parent_shows(
    w: &World,
    bodies: &mut BTreeMap<(ObjectKey, u64), Option<Value>>,
    steps: Option<&Vec<(u64, u64)>>,
    parent: &ObjectKey,
    child: &Entry,
) -> Shown {
    let seq = child.seq;
    let v = ApiVersion::Endive;
    let lasts: BTreeSet<u64> = steps
        .into_iter()
        .flatten()
        .filter(|&&(before, last)| before < seq && seq <= last)
        .map(|&(_, last)| last)
        .collect();
    let mut past_page = !lasts.is_empty();
    for last in lasts {
        let view = w.view(parent.scope.clone(), v, last);
        let body = bodies.entry((parent.clone(), last)).or_insert_with(|| {
            match view.find(parent.ty, &parent.id) {
                Some(Found::Live(p) | Found::Deleted(p)) => {
                    Some(render(&view, &p, &ExpandTree::default()))
                }
                None => None,
            }
        });
        let Some(body) = body else {
            past_page = false;
            continue;
        };
        let shown = find_by_id(body, &child.key.id);
        let ok = match child.kind {
            ChangeKind::Deleted => shown.is_none(),
            _ => match view.find(child.key.ty, &child.key.id) {
                Some(Found::Live(c)) => shown == Some(&render(&view, &c, &ExpandTree::default())),
                _ => false,
            },
        };
        if ok {
            return Shown::Yes;
        }
        past_page &= child.kind != ChangeKind::Deleted && is_past_page(&view, parent, &child.key);
    }
    if past_page {
        Shown::PastPage
    } else {
        Shown::No
    }
}

/// Whether `child` is at or past the page size in `parent`'s default (not includable)
/// embedded list that is cut at a page, in the list's order, as `view` sees it.
fn is_past_page(view: &View, parent: &ObjectKey, child: &ObjectKey) -> bool {
    descriptor(parent.ty)
        .embedded
        .iter()
        .filter(|e| e.child == child.ty && e.paged && !e.includable)
        .any(|e| {
            view.members_in(parent.ty, &parent.id, e.child, e.by, e.order)
                .iter()
                .position(|o| o.key() == *child)
                .is_some_and(|i| i >= view.page_size())
        })
}

/// The nested object with `id` in `body`, below its top level.
fn find_by_id<'a>(body: &'a Value, id: &str) -> Option<&'a Value> {
    fn walk<'a>(v: &'a Value, top: bool, id: &str) -> Option<&'a Value> {
        match v {
            Value::Object(map) => {
                if !top && map.get("id").and_then(Value::as_str) == Some(id) {
                    return Some(v);
                }
                map.values().find_map(|x| walk(x, false, id))
            }
            Value::Array(items) => items.iter().find_map(|x| walk(x, false, id)),
            _ => None,
        }
    }
    walk(body, true, id)
}

/// The `(flow, outcome)` of every step `w` took.
fn outcomes(w: &World) -> BTreeSet<(&'static str, &'static str)> {
    w.steps().iter().map(|s| (s.flow, s.outcome)).collect()
}

#[test]
fn silent_switch_off_names_every_truth_entry() {
    let busy = busy_world(false, 45);
    let ending = ending_world();
    // The first known gap is real in both worlds, and its exemption is used.
    for counts in [
        assert_every_entry_named(&busy, Some(PER_CLASS)),
        assert_every_entry_named(&ending, None),
    ] {
        assert!(
            counts.open_payments > 0,
            "no invoice payment was created open"
        );
    }

    // A step of every declared flow ran, continuations and fill-ins included.
    let mut taken = outcomes(&busy);
    let generated = taken.clone();
    taken.extend(outcomes(&ending));
    let flows: BTreeSet<&str> = taken.iter().map(|(f, _)| *f).collect();
    for decl in flow_decls() {
        assert!(flows.contains(decl.name), "no step of {}", decl.name);
    }
    // The subscription lifecycle ran in the generated world on its own: renewals (with
    // their items' new period), both collections, retries both ways, the end of dunning,
    // expiry, both cancels and the end at the period end.
    for wanted in [
        ("renew_subscription", "renew"),
        ("collect_invoice", "collect (paid)"),
        ("collect_invoice", "collect (declined)"),
        ("retry_payment", "retry (paid)"),
        ("retry_payment", "retry (declined)"),
        ("retry_payment", "retry (declined, end of dunning)"),
        ("expire_incomplete", "expire"),
        ("cancel_subscription", "cancel now"),
        ("cancel_subscription", "cancel at period end"),
        ("end_at_period_end", "end"),
        ("delete_customer", "cancel a subscription"),
        // Checkout, both modes and the expiry, each session first written by its end.
        ("checkout", "open"),
        ("complete_checkout", "pay (intent created)"),
        ("complete_checkout", "complete (payment)"),
        ("complete_checkout", "complete (subscription)"),
        ("expire_checkout", "expire"),
    ] {
        assert!(
            generated.contains(&wanted),
            "the generator never took {wanted:?}"
        );
    }
    // The connected account ran every lane of its own generator.
    let acct = busy.scopes()[1].0.clone();
    let its_flows: BTreeSet<&str> = busy
        .steps()
        .iter()
        .filter(|s| s.scope == acct)
        .map(|s| s.flow)
        .collect();
    for lane in [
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
        "start_subscription",
        "cancel_subscription",
        "update_subscription",
        "one_off_invoice",
        "update_invoice",
        "create_invoice_item",
        "delete_invoice_item",
        "one_off_payment",
        "refund",
        "detach_payment_method",
        "checkout",
        "renew_subscription",
        "collect_invoice",
    ] {
        assert!(its_flows.contains(lane), "{acct:?} never ran {lane}");
    }
    let moved = busy
        .entries(0..busy.truth_len())
        .iter()
        .any(|e| e.key.ty == ObjectType::SubscriptionItem && e.kind == ChangeKind::Updated);
    assert!(moved, "no item moved to a new period");

    // The endings with a draft ran in the other world, each once.
    let steps = |flow: &str, outcome: &str| {
        ending
            .steps()
            .iter()
            .filter(|s| s.flow == flow && s.outcome == outcome)
            .map(|s| (s.before_seq, s.last_seq))
            .collect::<Vec<_>>()
    };
    let invoice_writes = |(before, last): (u64, u64)| {
        ending
            .entries(before..last)
            .iter()
            .filter(|e| e.key.ty == ObjectType::Invoice)
            .count()
    };
    for (flow, outcome) in [
        ("delete_customer", "cancel a subscription"),
        ("cancel_subscription", "cancel now"),
        ("end_at_period_end", "end"),
    ] {
        let found = steps(flow, outcome);
        assert_eq!(found.len(), 1, "{flow} {outcome}");
        assert_eq!(invoice_writes(found[0]), 1, "{flow} {outcome}: its draft");
    }
    let dunned = steps("retry_payment", "retry (declined, end of dunning)");
    assert_eq!(dunned.len(), 1);
    // The declined attempt's write, the end of dunning's (auto_advance false, no next
    // attempt: A.7) and the draft's.
    assert_eq!(invoice_writes(dunned[0]), 3);
    assert_eq!(
        steps("delete_customer", "expire an incomplete subscription").len(),
        1
    );
}

/// Embedded lists past the page (spec 8.6): with a page of 2, a subscription's items are
/// all shown by its events (T.16), and an invoice's lines past the page are shown by none
/// (T.17), the second exemption, which this world uses; every other child is shown.
#[test]
fn silent_switch_off_names_children_past_a_full_page() {
    let w = full_page_world();
    let counts = assert_every_entry_named(&w, None);
    assert!(counts.full_page_checked > 0, "no child at a full page");
    assert!(counts.past_page > 0, "no child past the page");
    // Only invoice lines: the items are not cut (T.16).
    assert_eq!(
        counts.past_page_types,
        BTreeSet::from([ObjectType::InvoiceLineItem])
    );
    // The subscription's items fill more than a page, so their check is real.
    let items = w
        .entries(0..w.truth_len())
        .iter()
        .filter(|e| e.key.ty == ObjectType::SubscriptionItem && e.kind == ChangeKind::Created)
        .count();
    assert!(items > 2, "{items} items");
}

/// The mirror: with the switch on, each declared silent write happens, without an event, so
/// the test above cannot pass because nothing was ever silent. The declared silent writes
/// are `Announce::Silent` in `flows/invoices.rs` (`DELIVERED`, `ITEM_JOINED`),
/// `flows/payments.rs` (`PM_UNATTACHED`) and `flows/checkout.rs` (`OPENED`).
#[test]
fn silent_switch_on_keeps_the_declared_silent_writes_silent() {
    let w = busy_world(true, 10);
    let entries = w.entries(0..w.truth_len());
    let silent: Vec<_> = entries
        .iter()
        .filter(|e| e.announced == Announced::Silent)
        .collect();
    // `DELIVERED`: `webhooks_delivered_at` set (S.d).
    assert!(
        silent
            .iter()
            .any(|e| state::<Invoice>(e).is_some_and(|i| i.webhooks_delivered_at.is_some())),
        "no silent invoice write"
    );
    // `ITEM_JOINED`: a pending item joining a renewal's draft (no `invoiceitem.updated`
    // exists). The generated world may renew no subscription of a customer with a pending
    // item, so a hand-driven one does it.
    let joined = joining_world();
    assert!(
        joined
            .entries(0..joined.truth_len())
            .iter()
            .any(|e| e.announced == Announced::Silent
                && e.kind == ChangeKind::Updated
                && state::<InvoiceItem>(e).is_some_and(|i| i.invoice.is_some())),
        "no item joined silently"
    );
    // `PM_UNATTACHED`: an unattached card for a payment without a customer.
    assert!(
        silent.iter().any(|e| e.kind == ChangeKind::Created
            && state::<PaymentMethod>(e).is_some_and(|pm| pm.customer.is_none())),
        "no unattached card"
    );
    // `OPENED`: a Checkout session opened (no `checkout.session.created` exists).
    assert!(
        silent.iter().any(|e| e.kind == ChangeKind::Created
            && state::<CheckoutSession>(e).is_some_and(|s| s.status == CsStatus::Open)),
        "no session opened silently"
    );
    // Nothing else is silent.
    for e in &silent {
        assert!(
            matches!(
                e.key.ty,
                ObjectType::Invoice
                    | ObjectType::InvoiceItem
                    | ObjectType::PaymentMethod
                    | ObjectType::CheckoutSession
            ),
            "{:?} written silently",
            e.key
        );
    }
}
