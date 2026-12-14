//! Read-consistency faults (spec 10): stale reads, served from an older truth `seq`, and
//! pagination writes, a flow of the listed type run before a cursor page.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{Receiver, get_with, json, mock};
use ductkit_stripe_mock::{
    AccountId, ApiVersion, Config, FaultKind, FaultRecord, Flow, Interval, InvoiceOutcome,
    MAX_STALE_LAG, MockError, MockStripe, ObjectKey, ObjectType, Recurring, SimTime, StaleRead,
    TruthState,
};
use ductkit_stripe_world::CustomerChange;
use serde_json::Value;

const V: ApiVersion = ApiVersion::Endive;
const SEC: Duration = Duration::from_secs(1);
const LAG: Duration = Duration::from_secs(10);
/// Longer than `LAG`: a step past every stale read's window.
const PAST_LAG: Duration = Duration::from_secs(11);

fn config() -> Config {
    Config::new(7, V)
}

/// Stale reads at `p` with `max_lag` `LAG`; pagination writes at `writes`.
fn faulty(p: f64, writes: f64) -> Config {
    let mut c = config();
    c.api.faults.stale_read = StaleRead {
        probability: p,
        max_lag: LAG,
    };
    c.api.faults.pagination_writes = writes;
    c
}

fn assert_valid(m: &MockStripe) {
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

fn request_id(r: &reqwest::Response) -> String {
    r.headers()["Request-Id"].to_str().unwrap().to_string()
}

/// `GET path` in the scope `headers` select: the status, the body and the fault records
/// naming the response's `Request-Id`.
async fn read(
    m: &MockStripe,
    path: &str,
    headers: &[(&str, &str)],
) -> (u16, Value, Vec<FaultRecord>) {
    let r = get_with(m, path, headers).await;
    let status = r.status().as_u16();
    let rid = request_id(&r);
    let body = json(r).await;
    let records = m
        .fault_log()
        .into_iter()
        .filter(|f| f.subject == rid)
        .collect();
    (status, body, records)
}

/// The `as_of` a stale-read record names.
fn as_of(record: &FaultRecord) -> u64 {
    assert_eq!(record.kind, FaultKind::StaleRead, "{record:?}");
    record
        .detail
        .split("as_of ")
        .nth(1)
        .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no as_of in {record:?}"))
}

/// The one stale-read record among `records`, and its `as_of`.
fn stale(records: &[FaultRecord]) -> u64 {
    let stale: Vec<&FaultRecord> = records
        .iter()
        .filter(|r| r.kind == FaultKind::StaleRead)
        .collect();
    assert_eq!(stale.len(), 1, "{records:?}");
    as_of(stale[0])
}

/// The number of truth entries.
fn truth_len(m: &MockStripe) -> usize {
    m.truth_log(V, 0..u64::MAX).len()
}

/// The object's state as of truth `seq` `as_of`: its last entry up to it, rendered as the
/// truth log renders it (as of the entry's own `seq`).
fn state_as_of(m: &MockStripe, key: &ObjectKey, as_of: u64) -> TruthState {
    m.truth_log(V, 0..as_of)
        .into_iter()
        .rfind(|e| e.key == *key)
        .unwrap_or_else(|| panic!("{key:?} did not exist as of {as_of}"))
        .state
}

fn live(state: TruthState) -> Value {
    match state {
        TruthState::Live(v) => v,
        TruthState::Deleted => panic!("deleted"),
    }
}

fn key(scope: &AccountId, ty: ObjectType, id: &str) -> ObjectKey {
    ObjectKey {
        scope: scope.clone(),
        ty,
        id: id.to_string(),
    }
}

fn customer_in(m: &MockStripe, scope: &AccountId, email: &str) -> String {
    m.run(
        scope,
        Flow::CreateCustomer {
            email: Some(email.to_string()),
            name: None,
        },
    )
    .expect("customer created")
    .created[0]
        .id
        .clone()
}

fn set_email(m: &MockStripe, scope: &AccountId, id: &str, email: &str) {
    m.run(
        scope,
        Flow::UpdateCustomer {
            id: id.to_string(),
            change: CustomerChange {
                email: Some(Some(email.to_string())),
                ..CustomerChange::default()
            },
        },
    )
    .expect("customer updated");
}

fn delete_customer(m: &MockStripe, scope: &AccountId, id: &str) {
    m.run(scope, Flow::DeleteCustomer { id: id.to_string() })
        .expect("customer deleted");
}

fn created(m: &MockStripe, flow: Flow, ty: ObjectType) -> String {
    m.run(&m.platform(), flow)
        .expect("the flow runs")
        .created
        .into_iter()
        .find(|k| k.ty == ty)
        .expect("the flow created the object")
        .id
}

fn price(m: &MockStripe, recurring: bool) -> String {
    let product = created(
        m,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    created(
        m,
        Flow::CreatePrice {
            product,
            unit_amount: 1000,
            currency: "usd".into(),
            recurring: recurring.then_some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
        ObjectType::Price,
    )
}

fn ids(body: &Value) -> Vec<String> {
    body["data"]
        .as_array()
        .unwrap_or_else(|| panic!("no data: {body}"))
        .iter()
        .map(|o| o["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn stale_read_returns_an_older_version() {
    let m = mock(faulty(1.0, 0.0)).await;
    let p = m.platform();
    let id = customer_in(&m, &p, "old@example.com");
    m.step(PAST_LAG).await.unwrap();
    set_email(&m, &p, &id, "new@example.com");
    let (status, body, records) = read(&m, &format!("/v1/customers/{id}"), &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body["email"], "old@example.com");
    let at = stale(&records);
    assert!(records[0].detail.contains("lag "), "{records:?}");
    // The record's `as_of` precedes the update: the last entry is the update.
    assert_eq!(at as usize, truth_len(&m) - 1);
    // The list reads the same older state.
    let (_, list, _) = read(&m, "/v1/customers", &[]).await;
    assert_eq!(list["data"][0]["email"], "old@example.com");
    m.step(PAST_LAG).await.unwrap();
    let (_, body, records) = read(&m, &format!("/v1/customers/{id}"), &[]).await;
    assert_eq!(body["email"], "new@example.com");
    assert_eq!(stale(&records) as usize, truth_len(&m));
    assert_valid(&m);
}

/// A renewal changes a subscription's items, and its customer's email changes, at one
/// instant inside the lag window: the stale subscription, its embedded items and its
/// expanded customer are all as of the one logged `seq`.
#[tokio::test]
async fn stale_response_is_internally_consistent() {
    let m = mock(config()).await;
    let p = m.platform();
    let price = price(&m, true);
    let customer = customer_in(&m, &p, "before@example.com");
    let sub = created(
        &m,
        Flow::StartSubscription {
            customer: customer.clone(),
            items: vec![(price, 1)],
            fail: Some(false),
        },
        ObjectType::Subscription,
    );
    let path = format!("/v1/subscriptions/{sub}?expand[]=customer");
    let (_, fresh, _) = read(&m, &path, &[]).await;
    let end = fresh["items"]["data"][0]["current_period_end"]
        .as_i64()
        .unwrap();
    // The body just before the period end, with no fault on.
    m.advance_to(SimTime(end * 1000 - 1)).await.unwrap();
    let (_, before, _) = read(&m, &path, &[]).await;
    // The renewal runs at the period end.
    m.advance_to(SimTime(end * 1000)).await.unwrap();
    set_email(&m, &p, &customer, "after@example.com");
    m.update_faults(|f| {
        f.api.stale_read = StaleRead {
            probability: 1.0,
            max_lag: LAG,
        }
    })
    .unwrap();
    let (status, body, records) = read(&m, &path, &[]).await;
    assert_eq!(status, 200);
    let at = stale(&records);
    // Stale: the old period and the old email.
    assert_eq!(body["items"]["data"][0]["current_period_end"], end);
    assert_eq!(body["customer"]["email"], "before@example.com");
    // The whole response is the one read just before the window, expansion included.
    assert_eq!(body, before);
    // Each embedded item, and the expanded customer, equal their truth as of `at`; so do the
    // subscription's own fields. (The truth log renders an entry as of its own `seq`: the
    // subscription's entry precedes its items' in the step that created them, so its
    // `items` is compared item by item.)
    let mut own = live(state_as_of(
        &m,
        &key(&p, ObjectType::Subscription, &sub),
        at,
    ));
    let mut flat = body.clone();
    flat["customer"] = Value::String(customer.clone());
    for v in [&mut own, &mut flat] {
        v.as_object_mut().unwrap().remove("items");
    }
    assert_eq!(flat, own);
    for item in body["items"]["data"].as_array().unwrap() {
        let id = item["id"].as_str().unwrap();
        assert_eq!(
            *item,
            live(state_as_of(
                &m,
                &key(&p, ObjectType::SubscriptionItem, id),
                at
            ))
        );
    }
    assert_eq!(
        body["customer"],
        live(state_as_of(
            &m,
            &key(&p, ObjectType::Customer, &customer),
            at
        ))
    );
    // Past the lag, the renewal and the new email show.
    m.step(PAST_LAG).await.unwrap();
    let (_, body, _) = read(&m, &path, &[]).await;
    assert!(
        body["items"]["data"][0]["current_period_end"]
            .as_i64()
            .unwrap()
            > end
    );
    assert_eq!(body["customer"]["email"], "after@example.com");
    assert_valid(&m);
}

#[tokio::test]
async fn stale_read_can_hide_a_new_object_and_show_a_deleted_one() {
    let m = mock(faulty(1.0, 0.0)).await;
    let p = m.platform();
    let gone = customer_in(&m, &p, "gone@example.com");
    m.step(PAST_LAG).await.unwrap();
    let new = customer_in(&m, &p, "new@example.com");
    delete_customer(&m, &p, &gone);
    // The list, the retrieve and the email filter see the old world.
    let (_, list, _) = read(&m, "/v1/customers", &[]).await;
    assert_eq!(ids(&list), std::slice::from_ref(&gone));
    let (status, body, _) = read(&m, &format!("/v1/customers/{gone}"), &[]).await;
    assert_eq!(status, 200);
    assert_eq!(body.get("deleted"), None, "{body}");
    let (status, body, records) = read(&m, &format!("/v1/customers/{new}"), &[]).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "resource_missing");
    stale(&records);
    let (_, found, _) = read(&m, "/v1/customers?email=new@example.com", &[]).await;
    assert_eq!(ids(&found), Vec::<String>::new());
    // A cursor naming an object the stale view does not have is 400, as an unknown one
    // (calibration T.25).
    for param in ["starting_after", "ending_before"] {
        let (status, body, _) = read(&m, &format!("/v1/customers?{param}={new}"), &[]).await;
        assert_eq!(status, 400, "{param}");
        assert_eq!(body["error"]["code"], "resource_missing", "{param}");
        assert_eq!(body["error"]["param"], param);
    }
    m.step(PAST_LAG).await.unwrap();
    let (_, list, _) = read(&m, "/v1/customers", &[]).await;
    assert_eq!(ids(&list), std::slice::from_ref(&new));
    let (_, body, _) = read(&m, &format!("/v1/customers/{gone}"), &[]).await;
    assert_eq!(body["deleted"], true);
    assert_valid(&m);
}

/// The events APIs and the destination views never read stale and never write, cursors
/// included, with both faults always on.
#[tokio::test]
async fn event_lists_are_never_stale() {
    let mut c = faulty(1.0, 1.0);
    c.destinations.push(ductkit_stripe_mock::DestinationConfig {
        name: "hook".into(),
        url: "http://127.0.0.1:9/hook".into(),
        payload: ductkit_stripe_mock::PayloadFormat::Snapshot,
        enabled_events: vec!["*".into()],
        secret: "whsec_test".into(),
        api_version: None,
        connect: false,
        events_from: Vec::new(),
    });
    let m = mock(c).await;
    let p = m.platform();
    let a = customer_in(&m, &p, "a@example.com");
    let b = customer_in(&m, &p, "b@example.com");
    set_email(&m, &p, &a, "a2@example.com");
    let entries = truth_len(&m);
    let steps = m.steps_taken().len();
    // Listed at once: not stale.
    let (_, events, _) = read(&m, "/v1/events", &[]).await;
    let listed = ids(&events);
    assert_eq!(listed.len(), 3, "{events}");
    assert_eq!(
        events["data"][0]["data"]["object"]["email"],
        "a2@example.com"
    );
    let (status, _, _) = read(&m, &format!("/v1/events/{}", listed[0]), &[]).await;
    assert_eq!(status, 200);
    for q in [
        format!("starting_after={}", listed[0]),
        format!("ending_before={}", listed[2]),
    ] {
        let (status, _, _) = read(&m, &format!("/v1/events?limit=1&{q}"), &[]).await;
        assert_eq!(status, 200, "{q}");
    }
    let (_, thin, _) = read(&m, "/v2/core/events?limit=1", &[]).await;
    assert_eq!(thin["data"][0]["related_object"]["id"], a);
    let next = thin["next_page_url"].as_str().unwrap().to_string();
    let (_, thin, _) = read(&m, &next, &[]).await;
    assert_eq!(thin["data"][0]["related_object"]["id"], b);
    let (_, hooks, _) = read(&m, "/v1/webhook_endpoints", &[]).await;
    let hook = ids(&hooks)[0].clone();
    for path in [
        format!("/v1/webhook_endpoints?starting_after={hook}"),
        format!("/v1/webhook_endpoints/{hook}"),
        "/v2/core/event_destinations".to_string(),
    ] {
        let (status, _, _) = read(&m, &path, &[]).await;
        assert_eq!(status, 200, "{path}");
    }
    assert_eq!(truth_len(&m), entries);
    assert_eq!(m.steps_taken().len(), steps);
    assert_eq!(m.fault_log(), Vec::new());
    assert_valid(&m);
}

/// Accounts read the platform's stale view (no account update flow exists, so connects and
/// disconnects inside the lag window are what can be stale). In a scope connected inside the
/// window, `as_of` is raised to the connection: `GET /v1/account` answers with the account,
/// never `account_invalid`, while the scope's own objects written since are absent. The
/// platform retrieves an account connected inside the window as an unknown one
/// (`account_invalid`) and one disconnected inside it as still connected, and lists it.
#[tokio::test]
async fn v1_account_can_be_stale() {
    let mut c = faulty(1.0, 0.0);
    c.accounts.initial = 1;
    let m = mock(c).await;
    let leaving = m.accounts()[1].id.clone();
    m.step(PAST_LAG).await.unwrap();
    let joined = m.connect_account().unwrap();
    let connected_at = truth_len(&m) as u64;
    let mine = customer_in(&m, &joined, "mine@example.com");
    m.disconnect_account(&leaving).unwrap();
    let in_joined = [("Stripe-Account", joined.as_str())];
    let (status, body, records) = read(&m, "/v1/account", &in_joined).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["id"], joined.as_str());
    assert_eq!(stale(&records), connected_at);
    assert!(
        records[0]
            .detail
            .contains(&format!("to the scope's connection, seq {connected_at}")),
        "{records:?}"
    );
    let (status, list, _) = read(&m, "/v1/customers", &in_joined).await;
    assert_eq!(status, 200);
    assert_eq!(ids(&list), Vec::<String>::new());
    let (status, _, _) = read(&m, &format!("/v1/customers/{mine}"), &in_joined).await;
    assert_eq!(status, 404);
    // The platform: the joined account is not there yet, the leaving one still is.
    let (status, body, _) = read(&m, &format!("/v1/accounts/{}", joined.as_str()), &[]).await;
    assert_eq!(
        (status, &body["error"]["code"]),
        (403, &Value::from("account_invalid"))
    );
    let (status, body, _) = read(&m, &format!("/v1/accounts/{}", leaving.as_str()), &[]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["id"], leaving.as_str());
    let (_, list, _) = read(&m, "/v1/accounts", &[]).await;
    assert_eq!(ids(&list), [leaving.as_str().to_string()]);
    // A disconnected scope is refused whatever the view: authorization is never stale.
    let (status, _, records) =
        read(&m, "/v1/account", &[("Stripe-Account", leaving.as_str())]).await;
    assert_eq!(status, 403);
    assert_eq!(records, Vec::new());
    // The platform's own account is fixed: the same stale or not.
    let (status, own, _) = read(&m, "/v1/account", &[]).await;
    assert_eq!(status, 200);
    m.step(PAST_LAG).await.unwrap();
    let (status, body, _) = read(&m, "/v1/account", &in_joined).await;
    assert_eq!(status, 200);
    assert_eq!(body["id"], joined.as_str());
    let (_, list, _) = read(&m, "/v1/customers", &in_joined).await;
    assert_eq!(ids(&list), [mine]);
    let (status, _, _) = read(&m, &format!("/v1/accounts/{}", leaving.as_str()), &[]).await;
    assert_eq!(status, 403);
    let (_, list, _) = read(&m, "/v1/accounts", &[]).await;
    assert_eq!(ids(&list), [joined.as_str().to_string()]);
    assert_eq!(read(&m, "/v1/account", &[]).await.1, own);
    assert_valid(&m);
}

/// A lag reaching before the start of history reads the empty view of the start.
#[tokio::test]
async fn a_lag_before_the_start_reads_the_empty_start() {
    let m = mock(faulty(1.0, 0.0)).await;
    let id = customer_in(&m, &m.platform(), "a@example.com");
    let (_, list, records) = read(&m, "/v1/customers", &[]).await;
    assert_eq!(ids(&list), Vec::<String>::new());
    assert_eq!(stale(&records), 0);
    assert_eq!(read(&m, &format!("/v1/customers/{id}"), &[]).await.0, 404);
    assert_eq!(read(&m, "/v1/account", &[]).await.0, 200);
    assert_valid(&m);
}

/// The fault log explains every stale response: each body equals the truth as of the
/// `as_of` its record names.
#[tokio::test]
async fn a_stale_body_equals_the_truth_as_of_the_logged_as_of() {
    let m = mock(faulty(1.0, 0.0)).await;
    let p = m.platform();
    let id = customer_in(&m, &p, "v0@example.com");
    m.step(PAST_LAG).await.unwrap();
    let mut seen = BTreeSet::new();
    for i in 1..=12 {
        set_email(&m, &p, &id, &format!("v{i}@example.com"));
        m.step(SEC).await.unwrap();
        let (status, body, records) = read(&m, &format!("/v1/customers/{id}"), &[]).await;
        assert_eq!(status, 200);
        let at = stale(&records);
        assert_eq!(
            body,
            live(state_as_of(&m, &key(&p, ObjectType::Customer, &id), at))
        );
        seen.insert(body["email"].as_str().unwrap().to_string());
    }
    // The lags differ: more than one past version was served.
    assert!(seen.len() > 2, "{seen:?}");
    assert_valid(&m);
}

#[tokio::test]
async fn pagination_write_runs_one_flow_of_the_listed_type_before_a_cursor_page() {
    let receiver = Receiver::ok().await;
    let mut c = faulty(0.0, 1.0);
    c.destinations.push(ductkit_stripe_mock::DestinationConfig {
        name: "hook".into(),
        url: receiver.url("/hook"),
        payload: ductkit_stripe_mock::PayloadFormat::Snapshot,
        enabled_events: vec!["customer.updated".into()],
        secret: "whsec_test".into(),
        api_version: None,
        connect: false,
        events_from: Vec::new(),
    });
    let m = mock(c).await;
    let p = m.platform();
    customer_in(&m, &p, "a@example.com");
    customer_in(&m, &p, "b@example.com");
    let newest = customer_in(&m, &p, "c@example.com");
    let steps = m.steps_taken().len();
    let (status, page, records) =
        read(&m, &format!("/v1/customers?starting_after={newest}"), &[]).await;
    assert_eq!(status, 200);
    assert_eq!(page["data"].as_array().unwrap().len(), 2, "{page}");
    let taken = m.steps_taken();
    assert_eq!(taken.len(), steps + 1);
    assert_eq!(taken[steps].flow, "update_customer");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].kind, FaultKind::PaginationWrite);
    assert!(records[0].detail.contains("update_customer"), "{records:?}");
    assert!(
        records[0]
            .detail
            .contains(&format!("run {}", taken[steps].cause.run)),
        "{records:?}"
    );
    // The page was computed after the write: it shows the current state.
    let state = m.state(V);
    for c in page["data"].as_array().unwrap() {
        let k = key(&p, ObjectType::Customer, c["id"].as_str().unwrap());
        assert_eq!(*c, live(state[&k].clone()));
    }
    // An ordinary flow: its event is delivered.
    m.step(SEC).await.unwrap();
    let got = receiver.requests();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].json()["type"], "customer.updated");
    assert_valid(&m);
}

/// A sub-list's write is of its listed type: an invoice's lines run an invoice flow, a
/// customer's payment methods a payment method flow, a charge's refunds a refund; the
/// accounts list and a type with no flow record nothing.
#[tokio::test]
async fn pagination_write_on_a_sub_list_runs_the_flow_of_its_listed_type() {
    let m = mock(config()).await;
    let p = m.platform();
    let customer = customer_in(&m, &p, "a@example.com");
    let one_time = price(&m, false);
    let recurring = price(&m, true);
    let run = m
        .run(
            &p,
            Flow::OneOffInvoice {
                customer: customer.clone(),
                lines: vec![(one_time.clone(), 1), (one_time, 2)],
                outcome: Some(InvoiceOutcome::Paid),
            },
        )
        .unwrap();
    let line = run
        .created
        .iter()
        .find(|k| k.ty == ObjectType::InvoiceLineItem)
        .unwrap()
        .id
        .clone();
    let invoice = run
        .created
        .iter()
        .find(|k| k.ty == ObjectType::Invoice)
        .unwrap()
        .id
        .clone();
    let sub = created(
        &m,
        Flow::StartSubscription {
            customer: customer.clone(),
            items: vec![(recurring, 1)],
            fail: Some(false),
        },
        ObjectType::Subscription,
    );
    let first_of = |ty: ObjectType| {
        m.state(V)
            .into_keys()
            .find(|k| k.ty == ty)
            .unwrap_or_else(|| panic!("no {ty:?}"))
            .id
    };
    let charge = first_of(ObjectType::Charge);
    let card = first_of(ObjectType::PaymentMethod);
    let item = first_of(ObjectType::SubscriptionItem);
    m.run(
        &p,
        Flow::Refund {
            charge: charge.clone(),
            amount: Some(1),
        },
    )
    .unwrap();
    let refund = first_of(ObjectType::Refund);
    let account = m.connect_account().unwrap();
    m.update_faults(|f| f.api.pagination_writes = 1.0).unwrap();
    for (path, flows) in [
        (
            format!("/v1/invoices/{invoice}/lines?ending_before={line}"),
            &["update_invoice"][..],
        ),
        (
            format!("/v1/customers/{customer}/payment_methods?starting_after={card}"),
            &["detach_payment_method", "one_off_payment"][..],
        ),
        (
            format!("/v1/charges/{charge}/refunds?starting_after={refund}"),
            &["refund"][..],
        ),
        (
            format!("/v1/subscription_items?subscription={sub}&starting_after={item}"),
            &["update_subscription"][..],
        ),
    ] {
        let steps = m.steps_taken().len();
        let (status, body, records) = read(&m, &path, &[]).await;
        let taken = m.steps_taken();
        assert!(taken.len() > steps, "{path}: nothing ran");
        assert!(
            flows.contains(&taken[steps].flow),
            "{path}: {:?}",
            taken[steps]
        );
        // A detach of the cursor's own card takes it out of the list; the cursor still
        // pages from where it sorts.
        assert_eq!(status, 200, "{path}: {body}");
        assert_eq!(records.len(), 1, "{path}: {records:?}");
        assert_eq!(records[0].kind, FaultKind::PaginationWrite);
        assert!(records[0].detail.contains(taken[steps].flow), "{records:?}");
    }
    // The accounts list has no flow: nothing runs, nothing is recorded.
    let steps = m.steps_taken().len();
    let (status, _, records) = read(
        &m,
        &format!("/v1/accounts?starting_after={}", account.as_str()),
        &[],
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(records, Vec::new());
    assert_eq!(m.steps_taken().len(), steps);
    assert_valid(&m);
}

#[tokio::test]
async fn first_page_never_writes() {
    let m = mock(faulty(0.0, 1.0)).await;
    let p = m.platform();
    let customer = customer_in(&m, &p, "a@example.com");
    customer_in(&m, &p, "b@example.com");
    let entries = truth_len(&m);
    for path in [
        "/v1/customers".to_string(),
        "/v1/customers?limit=1".to_string(),
        "/v1/customers?email=a@example.com".to_string(),
        "/v1/customers?created[gte]=0".to_string(),
        format!("/v1/customers/{customer}"),
        format!("/v1/customers/{customer}/payment_methods"),
        "/v1/products".to_string(),
    ] {
        assert_eq!(read(&m, &path, &[]).await.0, 200, "{path}");
    }
    assert_eq!(truth_len(&m), entries);
    assert_eq!(m.fault_log(), Vec::new());
    assert_valid(&m);
}

/// Both faults on one request: the write runs first, then the stale view is taken, which
/// (lag at least 1 ms) predates the write.
#[tokio::test]
async fn a_pagination_write_runs_before_the_stale_view_is_taken() {
    let m = mock(faulty(1.0, 1.0)).await;
    let p = m.platform();
    let a = customer_in(&m, &p, "a@example.com");
    customer_in(&m, &p, "b@example.com");
    m.step(PAST_LAG).await.unwrap();
    let before = truth_len(&m);
    let (status, page, records) = read(&m, &format!("/v1/customers?ending_before={a}"), &[]).await;
    assert_eq!(status, 200);
    let kinds: Vec<FaultKind> = records.iter().map(|r| r.kind).collect();
    assert_eq!(kinds, [FaultKind::PaginationWrite, FaultKind::StaleRead]);
    assert!(truth_len(&m) > before);
    assert_eq!(as_of(&records[1]) as usize, before);
    // The page shows the state before the write.
    for c in page["data"].as_array().unwrap() {
        let k = key(&p, ObjectType::Customer, c["id"].as_str().unwrap());
        assert_eq!(*c, live(state_as_of(&m, &k, before as u64)));
    }
    assert_valid(&m);
}

/// The same request sequence makes the same writes.
#[tokio::test]
async fn pagination_writes_replay_for_the_same_request_sequence() {
    async fn run() -> Vec<(u64, ObjectKey, u64)> {
        let m = mock(faulty(0.0, 0.5)).await;
        let p = m.platform();
        for i in 0..5 {
            customer_in(&m, &p, &format!("c{i}@example.com"));
        }
        for _ in 0..3 {
            let all = common::page_all(&m, "/v1/customers?limit=1").await;
            assert_eq!(all.len(), 5);
        }
        assert!(
            m.fault_log()
                .iter()
                .any(|r| r.kind == FaultKind::PaginationWrite)
        );
        m.truth_log(V, 0..u64::MAX)
            .into_iter()
            .map(|e| (e.seq, e.key, e.version))
            .collect()
    }
    assert_eq!(run().await, run().await);
}

/// One way of paging.
#[derive(Clone, Copy, Debug)]
enum Direction {
    /// From the newest, by `starting_after`.
    Forward,
    /// From the oldest, by `ending_before` from a sentinel older than every other.
    Backward,
}

/// Pages every customer of `scope` under pagination writes, while creating and deleting
/// customers between pages (the cursor's own object among them); checks that every customer
/// alive before the first page and not deleted while paging was seen, exactly once.
async fn page_under_writes(scope_connected: bool, limit: usize, direction: Direction) {
    let mut c = faulty(0.0, 1.0);
    c.accounts.initial = u32::from(scope_connected);
    let m = mock(c).await;
    let scope = m.accounts()[usize::from(scope_connected)].id.clone();
    let headers: Vec<(&str, &str)> = if scope_connected {
        vec![("Stripe-Account", scope.as_str())]
    } else {
        Vec::new()
    };
    let sentinel = customer_in(&m, &scope, "sentinel@example.com");
    let mut alive: Vec<String> = (0..20)
        .map(|i| customer_in(&m, &scope, &format!("c{i}@example.com")))
        .collect();
    let before: BTreeSet<String> = alive.iter().cloned().collect();
    let mut deleted = BTreeSet::new();
    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = match direction {
        Direction::Forward => None,
        Direction::Backward => Some(sentinel.clone()),
    };
    let mut requests_with_cursor = 0;
    for page_no in 0.. {
        let q = match (&cursor, direction) {
            (None, _) => String::new(),
            (Some(c), Direction::Forward) => format!("&starting_after={c}"),
            (Some(c), Direction::Backward) => format!("&ending_before={c}"),
        };
        requests_with_cursor += usize::from(cursor.is_some());
        let path = format!("/v1/customers?limit={limit}{q}");
        let (status, page, _) = read(&m, &path, &headers).await;
        assert_eq!(status, 200, "{path}: {page}");
        let got = ids(&page);
        seen.extend(got.iter().cloned());
        if page["has_more"] != true {
            break;
        }
        cursor = Some(match direction {
            Direction::Forward => got.last().unwrap().clone(),
            Direction::Backward => got[0].clone(),
        });
        // Changes between pages: a delete of a customer not yet seen, every other page; a
        // delete of the cursor's own object, every third; a new customer, every fourth.
        if page_no % 2 == 0
            && let Some(i) = alive.iter().position(|id| !seen.contains(id))
        {
            let id = alive.remove(i);
            delete_customer(&m, &scope, &id);
            deleted.insert(id);
        }
        if page_no % 3 == 1 {
            let c = cursor.clone().unwrap();
            if let Some(i) = alive.iter().position(|id| *id == c) {
                alive.remove(i);
                delete_customer(&m, &scope, &c);
                deleted.insert(c);
            }
        }
        if page_no % 4 == 3 {
            alive.push(customer_in(
                &m,
                &scope,
                &format!("new{page_no}@example.com"),
            ));
        }
    }
    let case = format!("connected {scope_connected}, limit {limit}, {direction:?}");
    let unique: BTreeSet<&String> = seen.iter().collect();
    assert_eq!(
        unique.len(),
        seen.len(),
        "{case}: a customer was seen twice"
    );
    for id in before.difference(&deleted) {
        assert!(seen.contains(id), "{case}: {id} was missed");
    }
    assert!(!seen.contains(&sentinel) || matches!(direction, Direction::Forward));
    let writes: Vec<FaultRecord> = m
        .fault_log()
        .into_iter()
        .filter(|r| r.kind == FaultKind::PaginationWrite)
        .collect();
    assert_eq!(writes.len(), requests_with_cursor, "{case}");
    assert!(
        writes.iter().all(|r| r.detail.contains("update_customer")),
        "{case}: {writes:?}"
    );
    assert!(requests_with_cursor > 0, "{case}");
    assert_valid(&m);
}

/// What a sync engine relies on: under pagination writes, and creates and deletes between
/// pages, a full pass sees every customer that existed throughout, once. Customers' writes
/// are updates, which never reorder a list ordered by creation, so nothing is seen twice.
#[tokio::test]
async fn full_pagination_under_writes_sees_every_object_that_existed_throughout() {
    for connected in [false, true] {
        for limit in [1, 3, 7] {
            for direction in [Direction::Forward, Direction::Backward] {
                page_under_writes(connected, limit, direction).await;
            }
        }
    }
}

#[tokio::test]
async fn stale_read_and_pagination_write_settings_are_validated() {
    type Edit = fn(&mut ductkit_stripe_mock::ApiFaults);
    let key_of = |r: Result<(), MockError>| match r {
        Err(MockError::Config { key, .. }) => key,
        other => panic!("expected a config error, got {other:?}"),
    };
    let cases: [(Edit, &str); 8] = [
        (
            |f| f.stale_read.probability = 1.5,
            "api.stale_read.probability",
        ),
        (
            |f| f.stale_read.probability = -0.1,
            "api.stale_read.probability",
        ),
        (
            |f| f.stale_read.probability = f64::NAN,
            "api.stale_read.probability",
        ),
        (
            |f| {
                f.stale_read.probability = 0.5;
                f.stale_read.max_lag = Duration::ZERO;
            },
            "api.stale_read.max_lag",
        ),
        (
            |f| {
                f.stale_read.probability = 0.5;
                f.stale_read.max_lag = Duration::from_micros(999);
            },
            "api.stale_read.max_lag",
        ),
        (
            |f| f.stale_read.max_lag = MAX_STALE_LAG + Duration::from_millis(1),
            "api.stale_read.max_lag",
        ),
        (
            |f| f.pagination_writes = 1.01,
            "api.pagination_writes.probability",
        ),
        (
            |f| f.pagination_writes = f64::NAN,
            "api.pagination_writes.probability",
        ),
    ];
    let m = mock(config()).await;
    for (edit, key) in cases {
        let mut c = config();
        edit(&mut c.api.faults);
        assert_eq!(key_of(c.validate()), key);
        assert!(matches!(
            MockStripe::start(c).await,
            Err(MockError::Config { .. })
        ));
        assert_eq!(key_of(m.update_faults(|f| edit(&mut f.api))), key);
    }
    // A refused update changed nothing.
    let unchanged = ductkit_stripe_mock::FaultsConfig::default();
    m.update_faults(|f| assert_eq!(*f, unchanged)).unwrap();
    // The edges are valid; so is a lag with probability 0.
    let mut c = config();
    c.api.faults.stale_read = StaleRead {
        probability: 1.0,
        max_lag: MAX_STALE_LAG,
    };
    c.api.faults.pagination_writes = 1.0;
    c.validate().unwrap();
    c.api.faults.stale_read = StaleRead {
        probability: 0.0,
        max_lag: Duration::from_millis(1),
    };
    c.validate().unwrap();
    m.update_faults(|f| {
        f.api.stale_read = StaleRead {
            probability: 0.25,
            max_lag: Duration::from_millis(1),
        };
        f.api.pagination_writes = 0.5;
    })
    .unwrap();
    // TOML.
    let c = Config::from_toml_str(
        r#"
api_version = "2026-11-18.endive"

[api.stale_read]
probability = 0.2
max_lag = "2s"

[api.pagination_writes]
probability = 0.1
"#,
    )
    .unwrap();
    assert_eq!(
        c.api.faults.stale_read,
        StaleRead {
            probability: 0.2,
            max_lag: Duration::from_secs(2)
        }
    );
    assert_eq!(c.api.faults.pagination_writes, 0.1);
    let v = "api_version = \"2026-11-18.endive\"\n";
    let key = |toml: &str| match Config::from_toml_str(&format!("{v}{toml}")) {
        Err(MockError::Config { key, .. }) => key,
        other => panic!("expected a config error, got {other:?}"),
    };
    assert_eq!(
        key("[api.stale_read]\nprobability = 0.5\n"),
        "api.stale_read.max_lag"
    );
    assert_eq!(
        key("[api.stale_read]\nprobability = 0.5\nmax_lag = \"2h\"\n"),
        "api.stale_read.max_lag"
    );
    assert_eq!(
        key("[api.stale_read]\nprobability = 0.5\nmax_lag = \"soon\"\n"),
        "api.stale_read.max_lag"
    );
    assert_eq!(
        key("[api.stale_read]\nmax_lag = \"1s\"\nnope = 1\n"),
        "api.stale_read.nope"
    );
    assert_eq!(
        key("[api.pagination_writes]\nprobability = 2.0\n"),
        "api.pagination_writes.probability"
    );
    assert_eq!(
        key("[api.pagination_writes]\nrate = 0.1\n"),
        "api.pagination_writes.rate"
    );
    assert_eq!(
        key("[api]\npagination_writes = 0.1\n"),
        "api.pagination_writes"
    );
}

/// The paying customer's attached card, after a paid one-off invoice attached it.
fn paid_card(m: &MockStripe, customer: &str, price: &str) -> String {
    m.run(
        &m.platform(),
        Flow::OneOffInvoice {
            customer: customer.to_string(),
            lines: vec![(price.to_string(), 1)],
            outcome: Some(InvoiceOutcome::Paid),
        },
    )
    .unwrap();
    m.state(V)
        .into_iter()
        .find_map(|(k, s)| match s {
            TruthState::Live(pm)
                if k.ty == ObjectType::PaymentMethod && pm["customer"] == customer =>
            {
                Some(k.id)
            }
            _ => None,
        })
        .expect("the customer has an attached card")
}

/// A cursor whose object left a filter-confined list (a card detached by the request's own
/// pagination write) is a position: the page continues from where it sorts. A card that was
/// never in the list (another customer's) is a position too (calibration T.19). The mock's flows never attach a
/// second card to a customer, so a customer's list holds at most one card: the card that
/// stayed attached throughout is the one checked.
#[tokio::test]
async fn a_cursor_that_left_its_list_is_a_position() {
    let m = mock(config()).await;
    let p = m.platform();
    let price = price(&m, false);
    let x = customer_in(&m, &p, "x@example.com");
    let y = customer_in(&m, &p, "y@example.com");
    let z = customer_in(&m, &p, "z@example.com");
    let cx = paid_card(&m, &x, &price);
    let cy = paid_card(&m, &y, &price);
    // Y's card leaves Y's list; X's card is then the only attached one, which a pagination
    // write on payment methods detaches.
    m.run(&p, Flow::DetachPaymentMethod { id: cy.clone() })
        .unwrap();
    m.update_faults(|f| f.api.pagination_writes = 1.0).unwrap();
    let path = format!("/v1/customers/{x}/payment_methods?starting_after={cx}");
    let (status, body, records) = read(&m, &path, &[]).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        records[0].detail.contains("detach_payment_method"),
        "{records:?}"
    );
    assert_eq!(body["data"], Value::Array(Vec::new()));
    assert_eq!(body["has_more"], false);
    // Now detached: still a position, either way.
    let path = format!("/v1/customers/{x}/payment_methods?ending_before={cx}");
    assert_eq!(read(&m, &path, &[]).await.0, 200, "{path}");
    // Y's card was never in X's list: a position too (calibration T.19).
    m.update_faults(|f| f.api.pagination_writes = 0.0).unwrap();
    for param in ["starting_after", "ending_before"] {
        let path = format!("/v1/customers/{x}/payment_methods?{param}={cy}");
        let (status, body, _) = read(&m, &path, &[]).await;
        assert_eq!(status, 200, "{path}: {body}");
    }
    m.update_faults(|f| f.api.pagination_writes = 1.0).unwrap();
    // A card that stayed attached throughout is paged exactly once, under writes.
    m.update_faults(|f| f.api.pagination_writes = 0.0).unwrap();
    let cz = paid_card(&m, &z, &price);
    m.update_faults(|f| f.api.pagination_writes = 1.0).unwrap();
    let mut seen = Vec::new();
    let mut url = format!("/v1/customers/{z}/payment_methods?limit=1");
    loop {
        let (status, page, _) = read(&m, &url, &[]).await;
        assert_eq!(status, 200, "{url}: {page}");
        let got = ids(&page);
        seen.extend(got.iter().cloned());
        if page["has_more"] != true {
            break;
        }
        url = format!(
            "/v1/customers/{z}/payment_methods?limit=1&starting_after={}",
            got[0]
        );
    }
    assert_eq!(seen, [cz]);
    assert_valid(&m);
}

/// A subscription canceled while it is the cursor leaves the default list but still pages,
/// with or without a status filter.
#[tokio::test]
async fn a_subscription_canceled_while_it_is_the_cursor_still_pages() {
    let m = mock(config()).await;
    let p = m.platform();
    let price = price(&m, true);
    let subs: Vec<String> = (0..3)
        .map(|i| {
            let customer = customer_in(&m, &p, &format!("s{i}@example.com"));
            created(
                &m,
                Flow::StartSubscription {
                    customer,
                    items: vec![(price.clone(), 1)],
                    fail: Some(false),
                },
                ObjectType::Subscription,
            )
        })
        .collect();
    let (_, first, _) = read(&m, "/v1/subscriptions?limit=1", &[]).await;
    assert_eq!(ids(&first), [subs[2].clone()]);
    m.run(
        &p,
        Flow::CancelSubscription {
            id: subs[2].clone(),
            at_period_end: false,
        },
    )
    .unwrap();
    for q in ["", "&status=active"] {
        let path = format!("/v1/subscriptions?starting_after={}{q}", subs[2]);
        let (status, page, _) = read(&m, &path, &[]).await;
        assert_eq!(status, 200, "{path}: {page}");
        assert_eq!(ids(&page), [subs[1].clone(), subs[0].clone()], "{path}");
    }
    // Backward from the oldest: the canceled one is no longer listed.
    let path = format!("/v1/subscriptions?ending_before={}", subs[0]);
    let (_, page, _) = read(&m, &path, &[]).await;
    assert_eq!(ids(&page), [subs[1].clone()]);
    assert_valid(&m);
}

/// Which list `full_pass_under_creating_writes` pages.
#[derive(Clone, Copy, Debug)]
enum Created {
    Refunds,
    InvoiceItems,
}

/// Pages `/v1/refunds` or `/v1/invoiceitems` while every cursor request's pagination write
/// creates one more of them: every object that existed before the first page is seen once,
/// the list grew while paging, and paging backward (toward the newest) also sees every
/// object the writes created.
async fn full_pass_under_creating_writes(list: Created, limit: usize, direction: Direction) {
    let m = mock(config()).await;
    let p = m.platform();
    let (path, ty) = match list {
        Created::Refunds => ("/v1/refunds", ObjectType::Refund),
        Created::InvoiceItems => ("/v1/invoiceitems", ObjectType::InvoiceItem),
    };
    match list {
        Created::Refunds => {
            // Enough charges that a refund always finds one with an amount left.
            for i in 0..40 {
                let charge = m
                    .run(
                        &p,
                        Flow::OneOffPayment {
                            customer: None,
                            amount: 1000,
                            currency: "usd".into(),
                            fail: Some(false),
                        },
                    )
                    .unwrap()
                    .created
                    .into_iter()
                    .find(|k| k.ty == ObjectType::Charge)
                    .unwrap()
                    .id;
                if i < 8 {
                    m.run(
                        &p,
                        Flow::Refund {
                            charge,
                            amount: Some(1),
                        },
                    )
                    .unwrap();
                }
            }
        }
        Created::InvoiceItems => {
            let price = price(&m, false);
            let customer = customer_in(&m, &p, "items@example.com");
            for _ in 0..8 {
                m.run(
                    &p,
                    Flow::CreateInvoiceItem {
                        customer: customer.clone(),
                        price: price.clone(),
                        quantity: 1,
                    },
                )
                .unwrap();
            }
        }
    }
    let of_type = |m: &MockStripe| -> Vec<String> {
        m.state(V)
            .into_iter()
            .filter(|(k, s)| k.ty == ty && matches!(s, TruthState::Live(_)))
            .map(|(k, _)| k.id)
            .collect()
    };
    let before: BTreeSet<String> = of_type(&m).into_iter().collect();
    assert_eq!(before.len(), 8);
    // The oldest is the backward pass's starting cursor.
    let (_, all, _) = read(&m, &format!("{path}?limit=100"), &[]).await;
    let oldest = ids(&all).last().unwrap().clone();
    m.update_faults(|f| f.api.pagination_writes = 1.0).unwrap();
    let mut seen: Vec<String> = Vec::new();
    let mut cursor = match direction {
        Direction::Forward => None,
        Direction::Backward => Some(oldest.clone()),
    };
    let mut cursor_requests = 0;
    loop {
        let q = match (&cursor, direction) {
            (None, _) => String::new(),
            (Some(c), Direction::Forward) => format!("&starting_after={c}"),
            (Some(c), Direction::Backward) => format!("&ending_before={c}"),
        };
        cursor_requests += usize::from(cursor.is_some());
        let url = format!("{path}?limit={limit}{q}");
        let (status, page, _) = read(&m, &url, &[]).await;
        assert_eq!(status, 200, "{url}: {page}");
        let got = ids(&page);
        seen.extend(got.iter().cloned());
        if page["has_more"] != true {
            break;
        }
        cursor = Some(match direction {
            Direction::Forward => got.last().unwrap().clone(),
            Direction::Backward => got[0].clone(),
        });
    }
    let case = format!("{list:?}, limit {limit}, {direction:?}");
    let unique: BTreeSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), seen.len(), "{case}: seen twice");
    for id in &before {
        assert!(
            seen.contains(id) || (matches!(direction, Direction::Backward) && *id == oldest),
            "{case}: {id} missed"
        );
    }
    let after: BTreeSet<String> = of_type(&m).into_iter().collect();
    let new: Vec<&String> = after.difference(&before).collect();
    assert_eq!(
        new.len(),
        cursor_requests,
        "{case}: one creation per cursor page"
    );
    assert!(!new.is_empty(), "{case}: the writes changed nothing");
    if matches!(direction, Direction::Backward) {
        for id in &new {
            assert!(seen.contains(id), "{case}: created {id} missed going newer");
        }
    }
    let writes = m
        .fault_log()
        .into_iter()
        .filter(|r| r.kind == FaultKind::PaginationWrite)
        .count();
    assert_eq!(writes, cursor_requests, "{case}");
    assert_valid(&m);
}

/// The pagination writes themselves change the list: refunds and invoice items, whose
/// writes create one. Limit 1 is left out on purpose: paging toward the newest one at a time
/// while every page creates a newer one never reaches the end (each page gains nothing), so
/// it would end only when the writes run out of charges to refund.
#[tokio::test]
async fn full_pagination_under_creating_writes_sees_every_object_that_existed_throughout() {
    for list in [Created::Refunds, Created::InvoiceItems] {
        for limit in [2, 5] {
            for direction in [Direction::Forward, Direction::Backward] {
                full_pass_under_creating_writes(list, limit, direction).await;
            }
        }
    }
}

/// A request a transport fault answers never reaches the handler: no pagination write.
#[tokio::test]
async fn a_request_that_draws_a_500_never_writes() {
    let mut c = faulty(0.0, 1.0);
    c.api.faults.errors.p500 = 1.0;
    let m = mock(c).await;
    let p = m.platform();
    customer_in(&m, &p, "a@example.com");
    let newest = customer_in(&m, &p, "b@example.com");
    let entries = truth_len(&m);
    let (status, _, records) =
        read(&m, &format!("/v1/customers?starting_after={newest}"), &[]).await;
    assert_eq!(status, 500);
    let kinds: Vec<FaultKind> = records.iter().map(|r| r.kind).collect();
    assert_eq!(kinds, [FaultKind::Error500]);
    assert_eq!(truth_len(&m), entries);
}

/// A stale view is of the request's own scope: objects of the platform and of another
/// account never show in it.
#[tokio::test]
async fn a_stale_view_never_shows_another_scopes_objects() {
    let mut c = faulty(1.0, 0.0);
    c.accounts.initial = 2;
    let m = mock(c).await;
    let (a, b) = (m.accounts()[1].id.clone(), m.accounts()[2].id.clone());
    let theirs = customer_in(&m, &b, "b@example.com");
    let platforms = customer_in(&m, &m.platform(), "p@example.com");
    m.step(PAST_LAG).await.unwrap();
    let in_a = [("Stripe-Account", a.as_str())];
    let (status, list, records) = read(&m, "/v1/customers", &in_a).await;
    assert_eq!(status, 200);
    assert_eq!(ids(&list), Vec::<String>::new());
    stale(&records);
    for id in [&theirs, &platforms] {
        let (status, _, records) = read(&m, &format!("/v1/customers/{id}"), &in_a).await;
        assert_eq!(status, 404, "{id}");
        stale(&records);
    }
    assert_valid(&m);
}
