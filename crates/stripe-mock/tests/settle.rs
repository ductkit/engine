//! `settle` and `resume` (spec 11.2): settle stops the world's new activity and moves
//! simulated time forward until every pending fill-in has run, every event is listed, every
//! read is current and every webhook delivery has been delivered or abandoned; resume turns
//! the activity back on.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use common::{Receiver, eventually, get_with, json, mock};
use ductkit_stripe_mock::{
    AccountId, ApiVersion, AttemptOutcome, ClockMode, ClockSkew, Config, DeliveryRecord,
    DestinationConfig, DisableAfter, Distribution, FaultKind, Flow, LateTail, MockError,
    MockStripe, ObjectKey, ObjectType, PayloadFormat, SimTime, StaleRead, TruthState,
    thin_event_types,
};
use ductkit_stripe_world::{Interval, Recurring};
use serde_json::Value;

const V: ApiVersion = ApiVersion::Endive;
const SEC: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(86_400);

fn snapshot(name: &str, url: String) -> DestinationConfig {
    DestinationConfig {
        name: name.to_string(),
        url,
        payload: PayloadFormat::Snapshot,
        enabled_events: vec!["*".to_string()],
        secret: "whsec_settle".to_string(),
        api_version: None,
        connect: true,
        events_from: Vec::new(),
    }
}

fn thin(name: &str, url: String) -> DestinationConfig {
    DestinationConfig {
        payload: PayloadFormat::Thin,
        enabled_events: thin_event_types(),
        events_from: vec!["@self".to_string(), "@accounts".to_string()],
        connect: false,
        ..snapshot(name, url)
    }
}

/// Every fault at once: stale reads on every read, 500s, a visibility lag, a late tail, the
/// same-second shuffle, spread and reordered deliveries, duplicates and signature faults; two
/// accounts connected at the start, and a generator at moderate rates in every scope.
fn faulty_config() -> Config {
    let mut c = Config::new(7, V);
    c.accounts.initial = 2;
    let r = &mut c.rates;
    r.create_customer = 4.0;
    r.update_customer = 2.0;
    r.delete_customer = 0.5;
    r.create_product = 1.0;
    r.update_product = 0.5;
    r.archive_product = 0.3;
    r.delete_product = 0.3;
    r.create_price = 1.5;
    r.update_price = 0.5;
    r.archive_price = 0.3;
    r.one_off_payment = 2.0;
    r.refund = 0.7;
    r.detach_payment_method = 0.3;
    r.one_off_invoice = 1.0;
    r.update_invoice = 0.5;
    r.create_invoice_item = 0.7;
    r.delete_invoice_item = 0.3;
    r.start_subscription = 1.0;
    r.cancel_subscription = 0.3;
    r.update_subscription = 0.5;
    r.checkout = 0.7;
    c.api.faults.stale_read = StaleRead {
        probability: 1.0,
        max_lag: 5 * SEC,
    };
    c.api.faults.errors.p500 = 0.05;
    c.events.visibility_lag = Some(Distribution::Lognormal {
        median_ms: 200,
        p99_ms: 5_000,
        max_ms: 10_000,
    });
    c.events.late_tail = Some(LateTail {
        probability: 0.05,
        min: 30 * SEC,
        max: 10 * MINUTE,
    });
    c.events.same_second_shuffle = true;
    c.webhooks.delivery_delay = Distribution::Lognormal {
        median_ms: 1_000,
        p99_ms: 5_000,
        max_ms: 10_000,
    };
    c.webhooks.faults.duplicate_probability = 0.05;
    c.webhooks.faults.reorder_window = 3 * SEC;
    c.webhooks.faults.invalid_signature_probability = 0.02;
    c.webhooks.faults.clock_skew = ClockSkew {
        probability: 0.02,
        max: 600 * SEC,
    };
    c
}

/// A mock after a busy 12 h run under every fault, with a snapshot destination (connect on)
/// and a thin one (`@self` and `@accounts`, every thin type) on a receiver that answers
/// every seventh request 500. A third account connects at 6 h and disconnects at the end,
/// its last deliveries still pending.
struct Busy {
    m: MockStripe,
    rx: Receiver,
    gone: AccountId,
}

async fn busy() -> Busy {
    let rx = Receiver::start(|n| (if n % 7 == 3 { 500 } else { 200 }, Duration::ZERO)).await;
    let mut c = faulty_config();
    c.destinations.push(snapshot("snap", rx.url("/snap")));
    c.destinations.push(thin("thin", rx.url("/thin")));
    let m = mock(c).await;
    m.step(6 * HOUR).await.unwrap();
    let gone = m.connect_account().unwrap();
    m.step(6 * HOUR).await.unwrap();
    m.disconnect_account(&gone).unwrap();
    Busy { m, rx, gone }
}

/// `GET url` in the scope `headers` select, retried while the drawn transport errors answer
/// 500 or 503; the 200 body.
async fn get_ok(m: &MockStripe, url: &str, headers: &[(&str, &str)]) -> Value {
    for _ in 0..50 {
        let r = get_with(m, url, headers).await;
        match r.status().as_u16() {
            200 => return json(r).await,
            500 | 503 => continue,
            other => panic!("GET {url} {headers:?}: {other} {}", json(r).await),
        }
    }
    panic!("GET {url} kept failing");
}

/// Every item of the `/v1/` list at `path`, following `starting_after`, each page retried.
async fn page_all(m: &MockStripe, path: &str, headers: &[(&str, &str)]) -> Vec<Value> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let mut all: Vec<Value> = Vec::new();
    let mut url = path.to_string();
    loop {
        let page = get_ok(m, &url, headers).await;
        all.extend(page["data"].as_array().expect("data").iter().cloned());
        if page["has_more"] != true {
            return all;
        }
        let last = all.last().expect("has_more with an empty page")["id"]
            .as_str()
            .unwrap()
            .to_string();
        url = format!("{path}{sep}starting_after={last}");
    }
}

/// Every thin event of the scope `headers` select, by `next_page_url`, each page retried.
async fn thin_all(m: &MockStripe, headers: &[(&str, &str)]) -> Vec<Value> {
    let mut all = Vec::new();
    let mut url = "/v2/core/events?limit=100".to_string();
    loop {
        let page = get_ok(m, &url, headers).await;
        all.extend(page["data"].as_array().unwrap().iter().cloned());
        match page["next_page_url"].as_str() {
            Some(next) => url = next.to_string(),
            None => return all,
        }
    }
}

fn by_id(items: Vec<Value>) -> BTreeMap<String, Value> {
    let n = items.len();
    let map: BTreeMap<String, Value> = items
        .into_iter()
        .map(|x| (x["id"].as_str().unwrap().to_string(), x))
        .collect();
    assert_eq!(map.len(), n, "an object listed twice");
    map
}

fn scope_headers<'a>(
    m: &MockStripe,
    scope: &'a AccountId,
    header: &'a str,
) -> Vec<(&'a str, &'a str)> {
    if *scope == m.platform() {
        Vec::new()
    } else {
        vec![(header, scope.as_str())]
    }
}

/// The connected scopes: the platform and the accounts still connected.
fn connected(m: &MockStripe) -> Vec<AccountId> {
    m.accounts()
        .into_iter()
        .filter(|a| a.connected)
        .map(|a| a.id)
        .collect()
}

fn abandoned_at_settle(log: &[DeliveryRecord]) -> Vec<DeliveryRecord> {
    log.iter()
        .filter(|r| r.outcome == AttemptOutcome::AbandonedAtSettle)
        .cloned()
        .collect()
}

/// Whether every delivery in the log ended: delivered, or given up (after its retries or at
/// settle). A delivery is a destination, an event and whether it is the duplicate.
fn every_delivery_ended(log: &[DeliveryRecord]) -> Result<usize, String> {
    let mut last: BTreeMap<(String, String, bool), &DeliveryRecord> = BTreeMap::new();
    for r in log {
        last.insert((r.destination.clone(), r.event_id.clone(), r.duplicate), r);
    }
    for r in last.values() {
        if matches!(r.outcome, AttemptOutcome::Failed { .. }) {
            return Err(format!("a delivery still pending: {r:?}"));
        }
    }
    Ok(last.len())
}

/// After settle, every list of every connected scope, retried past the 500s, equals the
/// truth, though every read is stale: subscriptions with `status=all`, subscription items
/// per subscription, invoice lines per invoice, and the accounts in the platform's scope.
/// So do the retrieves of a sample of each type's live objects (the first three by ID), and
/// each scope's `/v1/account`.
#[tokio::test]
async fn after_settle_every_read_equals_truth() {
    let b = busy().await;
    let m = &b.m;
    m.settle().await.unwrap();
    assert!(m.is_settled());
    let state = m.state(V);
    let mut compared = 0;
    let mut retrieved = 0;
    for scope in connected(m) {
        let headers = scope_headers(m, &scope, "Stripe-Account");
        let live = |ty: ObjectType| -> BTreeMap<String, Value> {
            state
                .iter()
                .filter(|(k, _)| k.scope == scope && k.ty == ty)
                .filter_map(|(k, s)| match s {
                    TruthState::Live(x) => Some((k.id.clone(), x.clone())),
                    TruthState::Deleted => None,
                })
                .collect()
        };
        for d in ductkit_stripe_world::REGISTRY.iter() {
            let Some(list) = &d.list else { continue };
            if !list.required.is_empty() || (d.ty == ObjectType::Account && scope != m.platform()) {
                continue;
            }
            let path = if d.ty == ObjectType::Subscription {
                format!("{}?limit=100&status=all", list.path)
            } else {
                format!("{}?limit=100", list.path)
            };
            let listed = by_id(page_all(m, &path, &headers).await);
            assert_eq!(listed, live(d.ty), "{path} in {scope:?}");
            compared += listed.len();
        }
        let mut items = Vec::new();
        for sub in live(ObjectType::Subscription).keys() {
            let path = format!("/v1/subscription_items?subscription={sub}&limit=100");
            items.extend(page_all(m, &path, &headers).await);
        }
        assert_eq!(
            by_id(items),
            live(ObjectType::SubscriptionItem),
            "{scope:?}"
        );
        let mut lines = Vec::new();
        for invoice in live(ObjectType::Invoice).keys() {
            let path = format!("/v1/invoices/{invoice}/lines?limit=100");
            lines.extend(page_all(m, &path, &headers).await);
        }
        let lines = by_id(lines);
        compared += lines.len();
        assert_eq!(lines, live(ObjectType::InvoiceLineItem), "{scope:?}");
        for d in ductkit_stripe_world::REGISTRY.iter() {
            let Some(retrieve) = d.retrieve else { continue };
            if d.ty == ObjectType::Account && scope != m.platform() {
                continue;
            }
            for (id, x) in live(d.ty).into_iter().take(3) {
                let path = retrieve.replace("{id}", &id);
                assert_eq!(
                    get_ok(m, &path, &headers).await,
                    x,
                    "GET {path} in {scope:?}"
                );
                retrieved += 1;
            }
        }
        let own = get_ok(m, "/v1/account", &headers).await;
        assert_eq!(own["id"], scope.as_str());
        if scope == m.platform() {
            let path = format!("/v1/accounts/{}", scope.as_str());
            assert_eq!(own, get_ok(m, &path, &[]).await, "/v1/account is {path}");
        } else {
            let key = ObjectKey {
                scope: m.platform(),
                ty: ObjectType::Account,
                id: scope.as_str().to_owned(),
            };
            assert_eq!(state.get(&key), Some(&TruthState::Live(own)), "{scope:?}");
        }
    }
    assert!(retrieved > 30, "only {retrieved} objects retrieved");
    assert!(compared > 1_000, "only {compared} objects compared");
    let stale = m
        .fault_log()
        .iter()
        .filter(|r| r.kind == FaultKind::StaleRead)
        .count();
    assert!(stale > 100, "the reads were not stale: {stale}");
    assert_every_fault_fired(m);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// Every fault `faulty_config` turns on fired at least once in the run and its reads.
fn assert_every_fault_fired(m: &MockStripe) {
    let kinds: BTreeSet<String> = m
        .fault_log()
        .iter()
        .map(|r| format!("{:?}", r.kind))
        .collect();
    for kind in [
        FaultKind::StaleRead,
        FaultKind::Error500,
        FaultKind::LateTail,
        FaultKind::Shuffle,
        FaultKind::Duplicate,
        FaultKind::Reorder,
        FaultKind::SignatureSkew,
        FaultKind::InvalidSignature,
    ] {
        assert!(
            kinds.contains(&format!("{kind:?}")),
            "{kind:?} never fired: {kinds:?}"
        );
    }
}

/// After settle, both event APIs of every connected scope list every event of the timeline
/// in that scope (the run is far inside the 30-day retention).
#[tokio::test]
async fn after_settle_every_event_is_listed() {
    let b = busy().await;
    let m = &b.m;
    m.settle().await.unwrap();
    let timeline = m.event_timeline();
    let now = m.now();
    let late = timeline
        .iter()
        .filter(|e| e.visible_at.0 - e.created.0 > 30_000)
        .count();
    assert!(late > 0, "no late tail fired in the run");
    for scope in connected(m) {
        let mine: Vec<_> = timeline.iter().filter(|e| e.scope == scope).collect();
        assert!(mine.iter().all(|e| e.visible_at <= now));
        let want: BTreeSet<String> = mine.iter().map(|e| e.id.clone()).collect();
        let headers = scope_headers(m, &scope, "Stripe-Account");
        let v1 = by_id(page_all(m, "/v1/events?limit=100", &headers).await);
        assert_eq!(
            v1.keys().cloned().collect::<BTreeSet<_>>(),
            want,
            "{scope:?}"
        );
        let want: BTreeSet<String> = mine.iter().filter_map(|e| e.thin_id.clone()).collect();
        let headers = scope_headers(m, &scope, "Stripe-Context");
        let v2 = by_id(thin_all(m, &headers).await);
        assert_eq!(
            v2.keys().cloned().collect::<BTreeSet<_>>(),
            want,
            "{scope:?}"
        );
    }
}

/// After settle no delivery is pending or held: every delivery in the log ended, the
/// disconnected account's last events included, and moving the clock three days on (with
/// activity still off) sends nothing more.
#[tokio::test]
async fn after_settle_no_delivery_is_pending() {
    let b = busy().await;
    let m = &b.m;
    // A duplicate pending when the settle begins: whether the busy run leaves one pending
    // depends on its delay draws, so one is made here.
    m.update_faults(|f| f.webhooks.duplicate_probability = 1.0)
        .unwrap();
    m.run(
        &m.platform(),
        Flow::CreateCustomer {
            email: None,
            name: None,
        },
    )
    .unwrap();
    let before = m.delivery_log().len();
    m.settle().await.unwrap();
    let log = m.delivery_log();
    assert!(log.len() > before);
    let deliveries = every_delivery_ended(&log).unwrap();
    assert!(deliveries > 1_000, "{deliveries}");
    let report = m.last_settle().expect("a settle ran");
    assert_eq!(report.abandoned, abandoned_at_settle(&log).len() as u64);
    // A duplicate delivery went through the settle, in its loop or its final pass.
    assert!(
        log[before..].iter().any(|r| r.duplicate),
        "no duplicate delivery in the settle"
    );
    // Settle waited for every first attempt: none was sent before it was due.
    for r in &log {
        if r.attempt == 1
            && matches!(
                r.outcome,
                AttemptOutcome::Delivered { .. } | AttemptOutcome::Failed { .. }
            )
        {
            assert!(r.sent_at >= r.due, "{r:?}");
        }
    }
    // The disconnected account's deauthorization went out (or was given up) all the same.
    let deauthorized = m
        .event_timeline()
        .into_iter()
        .find(|e| e.scope == b.gone && e.ty == "account.application.deauthorized")
        .unwrap();
    assert!(log.iter().any(|r| r.event_id == deauthorized.id));
    let received = b.rx.requests().len();
    m.step(3 * DAY).await.unwrap();
    assert_eq!(
        m.delivery_log().len(),
        log.len(),
        "a delivery was still pending"
    );
    assert_eq!(b.rx.requests().len(), received);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// While settled, list requests with a cursor never write, though every one of them draws a
/// pagination write: the world refuses new activity.
#[tokio::test]
async fn nothing_changes_while_settled() {
    let b = busy().await;
    let m = &b.m;
    m.settle().await.unwrap();
    m.update_faults(|f| f.api.pagination_writes = 1.0).unwrap();
    let truth = m.truth_log(V, 0..u64::MAX).len();
    let events = m.event_timeline().len();
    let first = get_ok(m, "/v1/customers?limit=1", &[]).await;
    let cursor = first["data"][0]["id"].as_str().unwrap().to_string();
    for _ in 0..200 {
        let r = get_with(
            m,
            &format!("/v1/customers?limit=1&starting_after={cursor}"),
            &[],
        )
        .await;
        assert!([200, 500].contains(&r.status().as_u16()));
    }
    assert_eq!(m.truth_log(V, 0..u64::MAX).len(), truth);
    assert_eq!(m.event_timeline().len(), events);
    assert!(m.is_settled());
    assert!(
        !m.fault_log()
            .iter()
            .any(|r| r.kind == FaultKind::PaginationWrite)
    );
}

fn created(m: &MockStripe, flow: Flow, ty: ObjectType) -> String {
    created_in(m, &m.platform(), flow, ty)
}

fn created_in(m: &MockStripe, scope: &AccountId, flow: Flow, ty: ObjectType) -> String {
    m.run(scope, flow)
        .expect("the flow runs")
        .created
        .iter()
        .find(|k| k.ty == ty)
        .unwrap_or_else(|| panic!("no {ty:?} created"))
        .id
        .clone()
}

fn customer(m: &MockStripe) -> String {
    customer_in(m, &m.platform())
}

fn customer_in(m: &MockStripe, scope: &AccountId) -> String {
    created_in(
        m,
        scope,
        Flow::CreateCustomer {
            email: None,
            name: Some("Jo".into()),
        },
        ObjectType::Customer,
    )
}

fn price(m: &MockStripe, interval: Interval) -> String {
    price_in(m, &m.platform(), interval)
}

fn price_in(m: &MockStripe, scope: &AccountId, interval: Interval) -> String {
    let product = created_in(
        m,
        scope,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    created_in(
        m,
        scope,
        Flow::CreatePrice {
            product,
            unit_amount: 1000,
            currency: "usd".into(),
            recurring: Some(Recurring {
                interval,
                interval_count: 1,
            }),
        },
        ObjectType::Price,
    )
}

fn subscribe(m: &MockStripe, customer: &str, price: &str) -> String {
    subscribe_in(m, &m.platform(), customer, price)
}

fn subscribe_in(m: &MockStripe, scope: &AccountId, customer: &str, price: &str) -> String {
    created_in(
        m,
        scope,
        Flow::StartSubscription {
            customer: customer.to_owned(),
            items: vec![(price.to_owned(), 1)],
            fail: Some(false),
        },
        ObjectType::Subscription,
    )
}

fn steps_named(m: &MockStripe, flow: &str) -> usize {
    m.steps_taken().iter().filter(|s| s.flow == flow).count()
}

/// A renewal due 2 minutes into settle is frozen through it and runs on resume; a charge's
/// `balance_transaction` fill-in, due 3 s in, has run when settle returns.
#[tokio::test]
async fn scheduled_work_waits_for_resume_and_fill_ins_do_not() {
    let mut c = Config::new(7, V);
    // Settle waits out a 5-minute stale lag, past the renewal.
    c.api.faults.stale_read = StaleRead {
        probability: 1.0,
        max_lag: 5 * MINUTE,
    };
    let m = mock(c).await;
    let cus = customer(&m);
    let daily = price(&m, Interval::Day);
    let sub = subscribe(&m, &cus, &daily);
    let period_end = m
        .state(V)
        .into_iter()
        .find(|(k, _)| k.id == sub)
        .and_then(|(_, s)| match s {
            TruthState::Live(x) => x["items"]["data"][0]["current_period_end"].as_i64(),
            TruthState::Deleted => None,
        })
        .expect("the subscription's period end");
    let renewal = SimTime(period_end * 1000);
    m.advance_to(SimTime(renewal.0 - 2 * 60_000)).await.unwrap();
    let renewals = steps_named(&m, "renew_subscription");
    let charge = created(
        &m,
        Flow::OneOffPayment {
            customer: Some(cus.clone()),
            amount: 500,
            currency: "usd".into(),
            fail: Some(false),
        },
        ObjectType::Charge,
    );
    let charge_of = |m: &MockStripe| {
        let key = ductkit_stripe_mock::ObjectKey {
            scope: m.platform(),
            ty: ObjectType::Charge,
            id: charge.clone(),
        };
        match m.object(V, &key).unwrap() {
            TruthState::Live(x) => x,
            TruthState::Deleted => panic!("the charge is gone"),
        }
    };
    assert_eq!(charge_of(&m)["balance_transaction"], Value::Null);
    m.settle().await.unwrap();
    assert!(m.now() > renewal, "settle did not pass the renewal");
    assert!(charge_of(&m)["balance_transaction"].is_string());
    assert_eq!(steps_named(&m, "renew_subscription"), renewals);
    m.resume().await.unwrap();
    assert_eq!(steps_named(&m, "renew_subscription"), renewals + 1);
}

/// 3,000 daily subscriptions renewing across one day: settle in the middle of it returns,
/// having moved the clock less than the window and a minute.
#[tokio::test]
async fn settle_terminates_with_dense_renewals() {
    let mut c = Config::new(7, V);
    // Spread over 20 accounts: the world's reads of a scope cost its size.
    c.accounts.initial = 20;
    c.api.faults.stale_read = StaleRead {
        probability: 1.0,
        max_lag: 5 * SEC,
    };
    c.events.visibility_lag = Some(Distribution::Lognormal {
        median_ms: 200,
        p99_ms: 5_000,
        max_ms: 10_000,
    });
    let window = 10 * SEC;
    let m = mock(c).await;
    let plans: Vec<(AccountId, String, String)> = m
        .accounts()
        .into_iter()
        .filter(|a| !a.is_platform)
        .map(|a| {
            let cus = customer_in(&m, &a.id);
            let daily = price_in(&m, &a.id, Interval::Day);
            (a.id, cus, daily)
        })
        .collect();
    let gap = Duration::from_millis(DAY.as_millis() as u64 / 3_000);
    for i in 0..3_000 {
        let (scope, cus, daily) = &plans[i % plans.len()];
        subscribe_in(&m, scope, cus, daily);
        m.step(gap).await.unwrap();
    }
    // Half the renewals have run.
    m.step(DAY / 2).await.unwrap();
    let renewed = steps_named(&m, "renew_subscription");
    assert!((1_400..=1_600).contains(&renewed), "{renewed}");
    let before = m.now();
    m.settle().await.unwrap();
    let moved = Duration::from_millis((m.now().0 - before.0) as u64);
    assert!(moved < window + MINUTE, "settle moved the clock {moved:?}");
    // It did work: it moved the clock to a quiet time it computed, at least the stale lag
    // after the last change (the renewals' fill-ins included).
    let report = m.last_settle().expect("settle ran");
    let quiet = report.quiet_at.expect("settle waited for something");
    assert!(report.moves >= 1, "{report:?}");
    assert_eq!(report.began, before);
    assert!(m.now() >= quiet && quiet > before, "{report:?}");
    assert_eq!(steps_named(&m, "renew_subscription"), renewed);
}

/// Settle waits for a first attempt's due time, then sends a pending retry at once rather
/// than at its due time: here the retry succeeds, so nothing is given up.
#[tokio::test]
async fn settle_waits_for_first_attempts_and_sends_retries_at_once() {
    let rx = Receiver::start(|n| (if n == 0 { 500 } else { 200 }, Duration::ZERO)).await;
    let mut c = Config::new(7, V);
    c.webhooks.delivery_delay = Distribution::Fixed { ms: 30_000 };
    c.destinations.push(snapshot("once", rx.url("/")));
    let m = mock(c).await;
    customer(&m);
    let created = m.now();
    m.settle().await.unwrap();
    let log = m.delivery_log();
    assert_eq!(log.len(), 2, "{log:?}");
    let first_due = created.plus(30 * SEC);
    assert_eq!(
        (log[0].attempt, log[0].due, log[0].sent_at),
        (1, first_due, first_due)
    );
    assert!(matches!(
        log[0].outcome,
        AttemptOutcome::Failed {
            status: Some(500),
            ..
        }
    ));
    // The retry was due a minute after the failure; settle sent it when it ended.
    let report = m.last_settle().unwrap();
    assert_eq!(log[1].attempt, 2);
    assert_eq!(log[1].due, first_due.plus(MINUTE));
    assert_eq!(log[1].sent_at, report.ended);
    assert!(log[1].sent_at < log[1].due);
    assert_eq!(log[1].outcome, AttemptOutcome::Delivered { status: 200 });
    assert_eq!((report.sent, report.abandoned), (1, 0));
    assert_eq!(
        report.quiet_at,
        Some(first_due.plus(Duration::from_millis(1)))
    );
    assert_eq!(report.ended, first_due.plus(Duration::from_millis(1)));
}

/// A destination whose receiver is gone, its 20 first attempts and their retries all due
/// inside the settle's 5-minute window: settle sends one attempt to it, and when that gets no
/// answer marks it dead for the rest of the settle. Nothing more is sent to it, in the loop
/// or the final pass, and every delivery to it is given up, each named in the log. So the
/// whole settle costs one connection attempt per dead destination, not one per attempt.
#[tokio::test]
async fn settle_with_a_dead_receiver_returns_and_records_abandonment() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut c = Config::new(7, V);
    c.api.faults.stale_read = StaleRead {
        probability: 1.0,
        max_lag: 5 * MINUTE,
    };
    c.webhooks.retry_schedule = vec![MINUTE];
    c.destinations
        .push(snapshot("dead", format!("http://127.0.0.1:{port}/")));
    let m = mock(c).await;
    for _ in 0..20 {
        customer(&m);
    }
    assert!(m.delivery_log().is_empty());
    let start = Instant::now();
    m.settle().await.unwrap();
    let took = start.elapsed();
    // One refused connection is about 2 s on Windows; 120 of them would be minutes.
    assert!(took < Duration::from_secs(30), "settle took {took:?}");
    let log = m.delivery_log();
    let sent: Vec<_> = log
        .iter()
        .filter(|r| matches!(r.outcome, AttemptOutcome::Failed { .. }))
        .collect();
    assert_eq!(sent.len(), 1, "{log:?}");
    assert!(
        matches!(&sent[0].outcome, AttemptOutcome::Failed { status: None, reason }
            if reason == "connection failed" || reason == "timeout"),
        "{sent:?}"
    );
    let abandoned = abandoned_at_settle(&log);
    assert_eq!(abandoned.len(), 20);
    let events: BTreeSet<String> = m.event_timeline().into_iter().map(|e| e.id).collect();
    let named: BTreeSet<String> = abandoned.iter().map(|r| r.event_id.clone()).collect();
    assert_eq!(named, events);
    assert!(abandoned.iter().all(|r| r.destination == "dead"));
    assert_eq!(m.last_settle().unwrap().abandoned, 20);
    assert_eq!(m.last_settle().unwrap().sent, 0);
    every_delivery_ended(&log).unwrap();
    // The mark ends with the settle: a new delivery after resume is attempted.
    m.resume().await.unwrap();
    customer(&m);
    m.step(SEC).await.unwrap();
    assert_eq!(m.delivery_log().len(), log.len() + 1);
}

/// A dead destination ("dead", rank 0: refused) and a live one ("live", 300 ms an answer),
/// ten customers; started settling, it waits until "dead" was found dead and an attempt of it
/// set aside (the second request to "live" is prepared after it), then removes "dead".
struct DeadThenRemoved {
    m: MockStripe,
    rx: Receiver,
}

async fn dead_and_live() -> DeadThenRemoved {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let rx = Receiver::start(|_| (200, Duration::from_millis(300))).await;
    let mut c = Config::new(7, V);
    c.webhooks.delivery_delay = Distribution::Fixed { ms: 1_000 };
    c.destinations
        .push(snapshot("dead", format!("http://127.0.0.1:{port}/")));
    c.destinations.push(snapshot("live", rx.url("/")));
    let m = mock(c).await;
    for _ in 0..10 {
        customer(&m);
    }
    DeadThenRemoved { m, rx }
}

impl DeadThenRemoved {
    /// Waits for "dead" to be found dead with an attempt set aside, then removes it.
    async fn remove_dead_when_parked(&self) {
        let found = eventually(Duration::from_secs(30), || {
            self.rx.requests().len() >= 2
                && self.m.delivery_log().iter().any(|r| {
                    r.destination == "dead"
                        && matches!(r.outcome, AttemptOutcome::Failed { status: None, .. })
                })
        })
        .await;
        assert!(found, "{:?}", self.m.delivery_log());
        self.m.remove_destination("dead").unwrap();
    }
}

/// Removing a destination found dead during a settle, its attempts set aside: the settle
/// completes (no panic, the world usable), gives up nothing of it (its deliveries went with
/// it), and every delivery to the other destination is delivered. Nothing is pending after:
/// a day's step later sends nothing.
#[tokio::test]
async fn removing_a_dead_destination_during_settle() {
    let t = dead_and_live().await;
    let (settled, ()) = tokio::join!(t.m.settle(), t.remove_dead_when_parked());
    settled.unwrap();
    assert!(t.m.is_settled());
    let log = t.m.delivery_log();
    let dead: Vec<_> = log.iter().filter(|r| r.destination == "dead").collect();
    assert_eq!(
        dead.len(),
        1,
        "only the first attempt, before the removal: {dead:?}"
    );
    let live: Vec<_> = log
        .iter()
        .filter(|r| r.destination == "live")
        .cloned()
        .collect();
    assert_eq!(every_delivery_ended(&live), Ok(10));
    assert!(
        live.iter()
            .all(|r| r.outcome == AttemptOutcome::Delivered { status: 200 })
    );
    assert_eq!(t.rx.requests().len(), 10);
    t.m.resume().await.unwrap();
    t.m.step(DAY).await.unwrap();
    assert_eq!(t.m.delivery_log().len(), log.len());
    assert!(t.m.settle().await.is_ok());
}

/// The same removal, then the settle interrupted (its future dropped mid-send): what was set
/// aside goes back to the queue, and nothing of the removed destination is in it. Stepping on
/// sends the other destination's deliveries and nothing more.
#[tokio::test]
async fn removing_a_dead_destination_then_interrupting_the_settle() {
    let t = dead_and_live().await;
    tokio::select! {
        r = t.m.settle() => panic!("the settle ended before it was interrupted: {r:?}"),
        () = async {
            t.remove_dead_when_parked().await;
            // One more answer, so the settle is past the removal and still sending.
            let n = t.rx.requests().len();
            assert!(eventually(Duration::from_secs(10), || t.rx.requests().len() > n).await);
        } => {}
    }
    assert!(!t.m.is_settled());
    t.m.step(DAY).await.unwrap();
    let log = t.m.delivery_log();
    assert_eq!(log.iter().filter(|r| r.destination == "dead").count(), 1);
    let live: Vec<_> = log
        .iter()
        .filter(|r| r.destination == "live")
        .cloned()
        .collect();
    assert_eq!(every_delivery_ended(&live), Ok(10));
    t.m.step(DAY).await.unwrap();
    assert_eq!(t.m.delivery_log().len(), log.len());
    t.m.settle().await.unwrap();
    assert_eq!(t.m.last_settle().unwrap().abandoned, 0);
}

/// A receiver that answers 500 is alive: every attempt due inside the window is sent (the
/// first and five retries a minute apart), then one more in the final pass, after which the
/// delivery is given up by the pass's rule.
#[tokio::test]
async fn a_failing_but_answering_receiver_gets_every_attempt() {
    let rx = Receiver::start(|_| (500, Duration::ZERO)).await;
    let mut c = Config::new(7, V);
    c.api.faults.stale_read = StaleRead {
        probability: 1.0,
        max_lag: 5 * MINUTE,
    };
    c.webhooks.retry_schedule = vec![MINUTE];
    c.destinations.push(snapshot("failing", rx.url("/")));
    let m = mock(c).await;
    for _ in 0..3 {
        customer(&m);
    }
    m.settle().await.unwrap();
    assert_eq!(rx.requests().len(), 3 * 7);
    let log = m.delivery_log();
    let abandoned = abandoned_at_settle(&log);
    assert_eq!(abandoned.len(), 3);
    assert!(abandoned.iter().all(|r| r.attempt == 7), "{abandoned:?}");
    let report = m.last_settle().unwrap();
    assert_eq!((report.sent, report.abandoned), (3, 3));
    every_delivery_ended(&log).unwrap();
}

/// A delivery in the final pass ends the destination's run of failures for
/// `disable_after`, as any delivery does: one failure before the settle and one after it are
/// not two in a row.
#[tokio::test]
async fn a_delivery_at_settle_ends_the_run_of_failures() {
    let rx = Receiver::start(|n| (if n == 1 { 200 } else { 500 }, Duration::ZERO)).await;
    let mut c = Config::new(7, V);
    c.webhooks.faults.disable_after = Some(DisableAfter {
        failures: 2,
        within: DAY,
    });
    c.destinations.push(snapshot("flaky", rx.url("/")));
    let m = mock(c).await;
    customer(&m);
    m.step(SEC).await.unwrap();
    m.settle().await.unwrap();
    assert_eq!(m.last_settle().unwrap().sent, 1);
    assert_eq!(
        m.delivery_log().last().unwrap().outcome,
        AttemptOutcome::Delivered { status: 200 }
    );
    m.resume().await.unwrap();
    customer(&m);
    m.step(SEC).await.unwrap();
    assert_eq!(rx.requests().len(), 3);
    assert!(!m.destination_status("flaky").unwrap().disabled);
}

/// A destination in an outage and a disabled one: settle gives up their deliveries, held
/// ones included, without a request.
#[tokio::test]
async fn outage_and_disabled_destinations_are_abandoned_without_a_request() {
    let failing = Receiver::start(|_| (500, Duration::ZERO)).await;
    let down = Receiver::ok().await;
    let mut c = Config::new(7, V);
    c.webhooks.faults.disable_after = Some(DisableAfter {
        failures: 1,
        within: MINUTE,
    });
    c.webhooks.delivery_delay = Distribution::Fixed { ms: 1_000 };
    c.destinations.push(snapshot("failing", failing.url("/")));
    c.destinations.push(snapshot("down", down.url("/")));
    let m = mock(c).await;
    m.start_outage("down").unwrap();
    customer(&m);
    customer(&m);
    // The first attempt to each fails (a 500, an outage) and disables it: its retry and the
    // second event's first attempt are held.
    m.step(2 * SEC).await.unwrap();
    assert!(m.destination_status("failing").unwrap().disabled);
    assert!(m.destination_status("down").unwrap().disabled);
    m.settle().await.unwrap();
    assert_eq!(failing.requests().len(), 1);
    assert_eq!(down.requests().len(), 0);
    let log = m.delivery_log();
    let abandoned = abandoned_at_settle(&log);
    let per: BTreeMap<&str, usize> = abandoned.iter().fold(BTreeMap::new(), |mut acc, r| {
        *acc.entry(r.destination.as_str()).or_default() += 1;
        acc
    });
    assert_eq!(per, BTreeMap::from([("down", 2), ("failing", 2)]));
    every_delivery_ended(&log).unwrap();
}

/// A world with nothing in it settles without moving the clock, faults on or off.
#[tokio::test]
async fn empty_world_settles_at_once() {
    for c in [Config::new(7, V), faulty_config_without_accounts()] {
        let m = mock(c).await;
        let t = m.now();
        m.settle().await.unwrap();
        assert!(m.is_settled());
        assert_eq!(m.now(), t);
        let report = m.last_settle().unwrap();
        assert_eq!((report.began, report.ended), (t, t));
        assert_eq!(report.abandoned, 0);
    }
}

fn faulty_config_without_accounts() -> Config {
    let mut c = faulty_config();
    c.accounts.initial = 0;
    c.rates = Default::default();
    c
}

/// While settled, the calls that would start activity are refused, typed: `run`,
/// `connect_account`, `disconnect_account`, and a fault update that would make a read stale
/// again. `resume` turns activity on once; a second `resume`, or one on a mock never
/// settled, is `NotSettled`. A second `settle` changes nothing.
#[tokio::test]
async fn operations_while_settled_are_typed_errors() {
    let mut c = Config::new(7, V);
    c.accounts.initial = 1;
    c.api.faults.stale_read = StaleRead {
        probability: 1.0,
        max_lag: 5 * SEC,
    };
    let m = mock(c).await;
    assert!(matches!(m.resume().await, Err(MockError::NotSettled)));
    let acct = m.accounts()[1].id.clone();
    customer(&m);
    m.settle().await.unwrap();
    let settled_at = m.now();
    let report = m.last_settle().unwrap();
    m.settle().await.unwrap();
    assert_eq!(m.now(), settled_at);
    assert_eq!(m.last_settle().unwrap(), report);
    let flow = Flow::CreateCustomer {
        email: None,
        name: None,
    };
    assert!(matches!(
        m.run(&m.platform(), flow.clone()),
        Err(MockError::Settled)
    ));
    assert!(matches!(m.connect_account(), Err(MockError::Settled)));
    assert!(matches!(
        m.disconnect_account(&acct),
        Err(MockError::Settled)
    ));
    // Settle waited 5 s and a millisecond after the last change: a lag up to that is still
    // current; a longer one is refused, and changes nothing.
    m.update_faults(|f| f.api.stale_read.max_lag = 5 * SEC + Duration::from_millis(1))
        .unwrap();
    let wider = m.update_faults(|f| f.api.stale_read.max_lag = HOUR);
    assert!(matches!(wider, Err(MockError::Settled)), "{wider:?}");
    m.update_faults(|f| f.api.errors.p500 = 0.5).unwrap();
    m.update_rates(Default::default()).unwrap();
    assert!(m.is_settled());
    m.resume().await.unwrap();
    assert!(!m.is_settled());
    assert!(matches!(m.resume().await, Err(MockError::NotSettled)));
    m.run(&m.platform(), flow).unwrap();
    m.update_faults(|f| f.api.stale_read.max_lag = HOUR)
        .unwrap();
}

/// A step after settle ends the settled state and leaves activity off (paused): the clock
/// moves, nothing is generated and scheduled tasks stay frozen. `run` works while paused,
/// and the scheduled tasks it queues wait for `resume` too. Rates updated while settled
/// apply from `resume`, which turns activity on.
#[tokio::test]
async fn a_step_after_settle_pauses_and_resume_still_turns_activity_on() {
    let m = mock(Config::new(7, V)).await;
    let cus = customer(&m);
    let daily = price(&m, Interval::Day);
    subscribe(&m, &cus, &daily);
    m.settle().await.unwrap();
    m.update_rates(ductkit_stripe_mock::Rates {
        create_customer: 60.0,
        ..Default::default()
    })
    .unwrap();
    assert!(m.is_settled());
    let truth = m.truth_log(V, 0..u64::MAX).len();
    m.step(2 * DAY).await.unwrap();
    assert!(!m.is_settled());
    assert_eq!(m.truth_log(V, 0..u64::MAX).len(), truth, "the world moved");
    // Paused: a run works, and its subscription's renewal, due a day later, waits.
    subscribe(&m, &cus, &daily);
    assert!(m.truth_log(V, 0..u64::MAX).len() > truth);
    m.step(2 * DAY).await.unwrap();
    assert_eq!(steps_named(&m, "renew_subscription"), 0);
    assert_eq!(
        steps_named(&m, "create_customer"),
        1,
        "generated while paused"
    );
    m.resume().await.unwrap();
    // Both subscriptions renew at once, each catching up the periods that ended meanwhile.
    assert!(steps_named(&m, "renew_subscription") >= 2);
    assert!(matches!(m.resume().await, Err(MockError::NotSettled)));
    m.step(HOUR).await.unwrap();
    assert!(
        steps_named(&m, "create_customer") > 1,
        "the rates set while settled do not apply"
    );
}

/// Reads while settled go through the same code: the stale-read fault still fires for each
/// (its records name the requests) and the bodies are the latest truth.
#[tokio::test]
async fn reads_while_settled_use_the_same_code_path() {
    let mut c = Config::new(7, V);
    c.api.faults.stale_read = StaleRead {
        probability: 1.0,
        max_lag: 5 * SEC,
    };
    let m = mock(c).await;
    let cus = customer(&m);
    m.run(
        &m.platform(),
        Flow::UpdateCustomer {
            id: cus.clone(),
            change: ductkit_stripe_world::CustomerChange {
                name: Some(Some("Renamed".into())),
                ..Default::default()
            },
        },
    )
    .unwrap();
    m.settle().await.unwrap();
    let key = ductkit_stripe_mock::ObjectKey {
        scope: m.platform(),
        ty: ObjectType::Customer,
        id: cus.clone(),
    };
    let TruthState::Live(want) = m.object(V, &key).unwrap() else {
        panic!("the customer is gone")
    };
    let stale_before = m
        .fault_log()
        .iter()
        .filter(|r| r.kind == FaultKind::StaleRead)
        .count();
    for _ in 0..20 {
        let r = get_with(&m, &format!("/v1/customers/{cus}"), &[]).await;
        let id = r.headers()["request-id"].to_str().unwrap().to_string();
        assert_eq!(json(r).await, want);
        assert!(
            m.fault_log()
                .iter()
                .any(|f| f.kind == FaultKind::StaleRead && f.subject == id),
            "no stale read recorded for {id}"
        );
    }
    let stale_after = m
        .fault_log()
        .iter()
        .filter(|r| r.kind == FaultKind::StaleRead)
        .count();
    assert_eq!(stale_after - stale_before, 20);
}

/// Two settles at once: the second waits for the first and returns; meanwhile a `run` is
/// refused and a read is served.
#[tokio::test]
async fn concurrent_calls_during_settle() {
    // Each delivery takes 300 ms of real time, so the settle is still sending when the
    // other calls arrive.
    let rx = Receiver::start(|_| (200, Duration::from_millis(300))).await;
    let mut c = Config::new(7, V);
    c.webhooks.delivery_delay = Distribution::Fixed { ms: 1_000 };
    c.destinations.push(snapshot("slow", rx.url("/")));
    let m = mock(c).await;
    for _ in 0..3 {
        customer(&m);
    }
    let others = async {
        assert!(eventually(Duration::from_secs(10), || !rx.requests().is_empty()).await);
        let flow = Flow::CreateCustomer {
            email: None,
            name: None,
        };
        let run = m.run(&m.platform(), flow);
        assert!(matches!(run, Err(MockError::Settled)), "{run:?}");
        let r = get_with(&m, "/v1/customers", &[]).await;
        assert_eq!(r.status(), 200);
        m.settle().await
    };
    let (first, second) = tokio::join!(m.settle(), others);
    first.unwrap();
    second.unwrap();
    assert!(m.is_settled());
    assert_eq!(rx.requests().len(), 3);
}

/// In wall-clock mode settle jumps the clock: at speed 1, waiting out a 1-hour visibility
/// lag in real time would take an hour, yet settle returns at once with the clock moved past
/// it, everything listed and nothing pending. The clock is anchored where settle left it: it
/// follows real time from there while settled and after `resume` (not frozen at the jump,
/// not back before it).
#[tokio::test]
async fn wall_mode_settles_and_the_clock_continues_after_resume() {
    let rx = Receiver::ok().await;
    let mut c = Config::new(7, V);
    c.clock.mode = ClockMode::Wall;
    c.clock.speed = 1.0;
    c.events.visibility_lag = Some(Distribution::Fixed { ms: 3_600_000 });
    c.webhooks.delivery_delay = Distribution::Fixed { ms: 600_000 };
    c.destinations.push(snapshot("wall", rx.url("/")));
    let m = mock(c).await;
    for _ in 0..3 {
        customer(&m);
    }
    let created = m.event_timeline().iter().map(|e| e.created).max().unwrap();
    let real = Instant::now();
    m.settle().await.unwrap();
    let took = real.elapsed();
    // Far below the hour a real-time wait would take: the clock jumped.
    assert!(took < Duration::from_secs(600), "settle took {took:?}");
    let settled = m.last_settle().unwrap().ended;
    assert!(settled.0 - created.0 > 3_600_000, "{settled:?} {created:?}");
    assert!(m.is_settled());
    let listed = by_id(page_all(&m, "/v1/events?limit=100", &[]).await);
    assert_eq!(listed.len(), 3);
    assert_eq!(rx.requests().len(), 3);
    every_delivery_ended(&m.delivery_log()).unwrap();
    // Anchored at the jump: real time moves it on from there while settled...
    assert!(
        eventually(Duration::from_secs(10), || m.now().0 >= settled.0 + 200).await,
        "the clock is frozen at the jump"
    );
    m.resume().await.unwrap();
    let resumed = m.now();
    assert!(resumed >= settled);
    // ...and after resume, at speed 1: not frozen, nowhere near another hour.
    assert!(
        eventually(Duration::from_secs(10), || m.now().0 >= resumed.0 + 200).await,
        "the clock did not move after resume"
    );
    assert!(m.now().0 < resumed.0 + 600_000);
}

/// The same config and the same handle calls through a busy run, a settle, a paused step
/// that leaves a daily renewal overdue, a resume (which catches it up) and a further step
/// give the same truth, delivery log, fault log and renewals run at resume.
#[tokio::test]
async fn settle_is_deterministic() {
    async fn run() -> (
        Vec<ductkit_stripe_mock::TruthEntry>,
        Vec<DeliveryRecord>,
        Vec<String>,
        usize,
    ) {
        let rx = Receiver::start(|n| (if n % 5 == 2 { 500 } else { 200 }, Duration::ZERO)).await;
        let mut c = faulty_config();
        c.accounts.initial = 1;
        c.destinations.push(snapshot("snap", rx.url("/snap")));
        c.destinations.push(thin("thin", rx.url("/thin")));
        let m = mock(c).await;
        let cus = customer(&m);
        let daily = price(&m, Interval::Day);
        subscribe(&m, &cus, &daily);
        m.step(2 * HOUR).await.unwrap();
        m.settle().await.unwrap();
        // Paused for two days: the daily renewal falls due and waits.
        m.step(2 * DAY).await.unwrap();
        let before = steps_named(&m, "renew_subscription");
        m.resume().await.unwrap();
        let at_resume = steps_named(&m, "renew_subscription") - before;
        assert!(at_resume >= 1, "no renewal was overdue at resume");
        m.step(HOUR).await.unwrap();
        let faults = m
            .fault_log()
            .iter()
            .map(|r| format!("{:?} {:?} {} {}", r.at, r.kind, r.subject, r.detail))
            .collect();
        (
            m.truth_log(V, 0..u64::MAX),
            m.delivery_log(),
            faults,
            at_resume,
        )
    }
    let (truth, deliveries, faults, at_resume) = run().await;
    assert!(!truth.is_empty() && !deliveries.is_empty() && !faults.is_empty());
    let again = run().await;
    assert!(truth == again.0, "the truth differs");
    assert_eq!(deliveries, again.1);
    assert_eq!(faults, again.2);
    assert_eq!(at_resume, again.3);
}
