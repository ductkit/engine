//! One small scripted run per sync hazard (spec 14). Each test shows that the hazard is
//! observable through the public surface, and that the naive handling gets it wrong; a
//! comment says what a correct consumer does instead.

use std::collections::BTreeSet;
use std::time::Duration;

use ductkit_stripe_mock::{
    ApiVersion, AttemptOutcome, Config, CustomerChange, DestinationConfig, Distribution, FaultKind,
    Flow, LateTail, MockStripe, ObjectKey, ObjectType, PayloadFormat, StaleRead, TruthState,
    thin_event_types,
};
use serde_json::Value;

use crate::client::Client;
use crate::compare::{Target, diff};
use crate::hooks::{Hooks, SECRET, fails_first};
use crate::scenario::SEED;

const V: ApiVersion = ApiVersion::Endive;
const SEC: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

fn destination(url: String, payload: PayloadFormat) -> DestinationConfig {
    let thin = payload == PayloadFormat::Thin;
    DestinationConfig {
        name: "hooks".to_string(),
        url,
        payload,
        enabled_events: if thin {
            thin_event_types()
        } else {
            vec!["*".to_string()]
        },
        secret: SECRET.to_string(),
        api_version: None,
        connect: false,
        events_from: Vec::new(),
    }
}

/// A mock with no generated activity, `edit`ed, sending to `hooks` in `payload` form.
async fn quiet(
    hooks: &Hooks,
    payload: PayloadFormat,
    edit: impl FnOnce(&mut Config),
) -> MockStripe {
    let mut c = Config::new(SEED, V);
    edit(&mut c);
    c.destinations.push(destination(hooks.url(), payload));
    MockStripe::start(c).await.expect("the mock starts")
}

fn created(m: &MockStripe, flow: Flow, ty: ObjectType) -> ObjectKey {
    m.run(&m.platform(), flow)
        .expect("the flow runs")
        .created
        .into_iter()
        .find(|k| k.ty == ty)
        .unwrap_or_else(|| panic!("no {ty:?} created"))
}

fn customer(m: &MockStripe) -> ObjectKey {
    created(
        m,
        Flow::CreateCustomer {
            email: None,
            name: Some("Ada".to_string()),
        },
        ObjectType::Customer,
    )
}

fn rename(m: &MockStripe, id: &str, name: String) {
    let change = CustomerChange {
        name: Some(Some(name)),
        ..CustomerChange::default()
    };
    m.run(
        &m.platform(),
        Flow::UpdateCustomer {
            id: id.to_string(),
            change,
        },
    )
    .expect("the update runs");
}

/// The newest snapshot event of type `ty` about `id`.
fn last_event(m: &MockStripe, id: &str, ty: &str) -> String {
    m.event_timeline()
        .into_iter()
        .rev()
        .find(|e| e.ty == ty && e.object.as_ref().is_some_and(|k| k.id == id))
        .unwrap_or_else(|| panic!("no {ty} for {id}"))
        .id
}

/// The object's latest state, which must be live.
fn latest(m: &MockStripe, key: &ObjectKey) -> Value {
    match m.object(V, key).expect("the object exists") {
        TruthState::Live(v) => v,
        TruthState::Deleted => panic!("{key:?} is deleted"),
    }
}

/// Renames the customer `{prefix}{i}`, two seconds apart (so each update has a `created`
/// second of its own), until its newest `customer.updated` satisfies `want`; that event's
/// ID.
async fn rename_until(
    m: &MockStripe,
    id: &str,
    prefix: &str,
    want: impl Fn(&str) -> bool,
) -> String {
    for i in 0..40 {
        rename(m, id, format!("{prefix}{i}"));
        let event = last_event(m, id, "customer.updated");
        if want(&event) {
            return event;
        }
        m.step(2 * SEC).await.unwrap();
    }
    panic!("no matching customer.updated in 40 tries");
}

/// A retry sends the body of the first attempt: delivered after a newer event, it carries an
/// older version of the object.
#[tokio::test]
async fn stale_retry_carries_an_older_version() {
    let hooks = Hooks::start(true).await;
    let m = quiet(&hooks, PayloadFormat::Snapshot, |c| {
        c.webhooks.retry_schedule = vec![30 * MINUTE];
    })
    .await;
    let key = customer(&m);
    m.step(SEC).await.unwrap();
    let old = rename_until(&m, &key.id, "old", fails_first).await;
    m.step(2 * SEC).await.unwrap();
    let new = rename_until(&m, &key.id, "new", |e| !fails_first(e)).await;
    m.step(MINUTE * 60).await.unwrap();

    let arrived: Vec<Value> = hooks
        .take()
        .into_iter()
        .filter(|e| e["data"]["object"]["id"] == key.id.as_str())
        .collect();
    let at = |id: &str| arrived.iter().position(|e| e["id"] == id).unwrap();
    assert!(at(&old) > at(&new), "the retry came after the newer event");
    let log = m.delivery_log();
    let delivery = |id: &str| {
        log.iter()
            .find(|r| r.event_id == id && matches!(r.outcome, AttemptOutcome::Delivered { .. }))
            .unwrap()
    };
    assert_eq!(delivery(&old).attempt, 2);
    assert!(delivery(&old).body_seq < delivery(&new).body_seq);
    let latest = latest(&m, &key);
    assert_ne!(arrived[at(&old)]["data"]["object"], latest);
    // Naive: the last body to arrive wins, and it is a retry's outdated one.
    assert_ne!(arrived.last().unwrap()["data"]["object"], latest);
    // Correct: an event is a hint; fetching the object returns the latest version.
    let fetched = Client::new(&m)
        .get(&format!("/v1/customers/{}", key.id), None)
        .await;
    assert_eq!(fetched.body, latest);
}

/// The reorder window can deliver an object's delete before its create.
#[tokio::test]
async fn delete_before_create_under_reorder() {
    let hooks = Hooks::start(false).await;
    let m = quiet(&hooks, PayloadFormat::Snapshot, |c| {
        c.webhooks.faults.reorder_window = 10 * SEC;
    })
    .await;
    for _ in 0..20 {
        let key = customer(&m);
        m.run(&m.platform(), Flow::DeleteCustomer { id: key.id })
            .unwrap();
        m.step(MINUTE).await.unwrap();
    }
    // Naive: upsert in arrival order, remove on `*.deleted`.
    let mut naive = Target::new();
    let mut inverted = BTreeSet::new();
    for e in hooks.take() {
        let obj = &e["data"]["object"];
        let key = ObjectKey {
            scope: m.platform(),
            ty: ObjectType::Customer,
            id: obj["id"].as_str().unwrap().to_string(),
        };
        if e["type"] == "customer.deleted" {
            if naive.remove(&key).is_none() {
                inverted.insert(key);
            }
        } else {
            naive.insert(key, obj.clone());
        }
    }
    assert!(!inverted.is_empty(), "no delete arrived before its create");
    assert!(
        m.fault_log().iter().any(|r| r.kind == FaultKind::Reorder),
        "the reorder window never fired"
    );
    // Every inversion leaves a ghost: a customer deleted in the truth.
    let d = diff(&naive, &m.state(V));
    assert_eq!(
        d.resurrected.iter().cloned().collect::<BTreeSet<_>>(),
        inverted
    );
    // Correct: the create is a hint; fetching its object answers the deleted stub.
    let client = Client::new(&m);
    for key in &inverted {
        let reply = client.get(&format!("/v1/customers/{}", key.id), None).await;
        assert!(reply.gone(), "{}", reply.body);
    }
}

/// Polling with `ending_before` the newest event seen never lists an event that becomes
/// visible after a newer one: a late event is missed for good.
#[tokio::test]
async fn ending_before_poller_misses_a_late_event() {
    let hooks = Hooks::start(false).await;
    let m = quiet(&hooks, PayloadFormat::Snapshot, |c| {
        c.events.visibility_lag = Some(Distribution::Fixed { ms: 0 });
        c.events.late_tail = Some(LateTail {
            probability: 0.3,
            min: MINUTE,
            max: 10 * MINUTE,
        });
    })
    .await;
    let client = Client::new(&m);
    let mut seen = BTreeSet::new();
    let mut cursor: Option<String> = None;
    let poll = async |cursor: &mut Option<String>, seen: &mut BTreeSet<String>| loop {
        let path = match cursor {
            Some(id) => format!("/v1/events?limit=100&ending_before={id}"),
            None => "/v1/events?limit=100".to_string(),
        };
        let page = client.get(&path, None).await.body;
        let data = page["data"].as_array().unwrap();
        if let Some(first) = data.first() {
            *cursor = Some(first["id"].as_str().unwrap().to_string());
        }
        seen.extend(data.iter().map(|e| e["id"].as_str().unwrap().to_string()));
        if page["has_more"] != true {
            break;
        }
    };
    for _ in 0..30 {
        customer(&m);
        m.step(MINUTE).await.unwrap();
        poll(&mut cursor, &mut seen).await;
    }
    m.settle().await.unwrap();
    poll(&mut cursor, &mut seen).await;

    let all: BTreeSet<String> = m.event_timeline().into_iter().map(|e| e.id).collect();
    let missed: Vec<&String> = all.difference(&seen).collect();
    assert!(!missed.is_empty(), "the poller missed nothing");
    // Each event it missed was listed late, after a newer one.
    let late: BTreeSet<String> = m
        .fault_log()
        .into_iter()
        .filter(|r| r.kind == FaultKind::LateTail)
        .map(|r| r.subject)
        .collect();
    assert!(missed.iter().all(|id| late.contains(*id)), "{missed:?}");
    // Correct: every event is listed in the end (settled), so a full listing, or a poller
    // that re-reads a window as long as the largest lag and dedupes by ID, misses nothing;
    // so does a consumer that takes webhooks and reconciles.
    let listed: BTreeSet<String> = client
        .list_all("/v1/events", None)
        .await
        .into_iter()
        .map(|(e, _)| e["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(listed, all);
}

/// Events sharing a `created` second list in an order that need not be the truth's: replaying
/// a page oldest first can end on an older version.
#[tokio::test]
async fn same_second_events_list_out_of_truth_order() {
    let hooks = Hooks::start(false).await;
    let m = quiet(&hooks, PayloadFormat::Snapshot, |c| {
        c.events.same_second_shuffle = true;
    })
    .await;
    let client = Client::new(&m);
    let key = customer(&m);
    m.step(2 * SEC).await.unwrap();
    for burst in 0..20 {
        let second = m.now().unix_seconds();
        let before = m.event_timeline().len();
        for i in 0..4 {
            rename(&m, &key.id, format!("b{burst}-{i}"));
        }
        // The burst's events, in truth order.
        let burst_ids: Vec<String> = m.event_timeline()[before..]
            .iter()
            .map(|e| e.id.clone())
            .collect();
        let page = client
            .get(&format!("/v1/events?limit=100&created[gte]={second}"), None)
            .await
            .body;
        let mut replay: Vec<&Value> = page["data"].as_array().unwrap().iter().collect();
        replay.reverse();
        assert_eq!(replay.len(), 4);
        let last = replay.last().unwrap();
        if last["id"] != burst_ids.last().unwrap().as_str() {
            // Naive: the replay ends on an event the truth did not end on: an older version.
            assert_ne!(last["data"]["object"], latest(&m, &key));
            assert!(
                m.fault_log()
                    .iter()
                    .any(|r| r.kind == FaultKind::Shuffle && burst_ids.contains(&r.subject))
            );
            // Correct: the order within a second says nothing about the truth's order, and
            // `created` cannot break the tie: fetch the object.
            let fetched = client.get(&format!("/v1/customers/{}", key.id), None).await;
            assert_eq!(fetched.body, latest(&m, &key));
            return;
        }
        m.step(2 * SEC).await.unwrap();
    }
    panic!("no burst listed out of truth order in 20");
}

/// A thin event's object, fetched after the object was deleted, answers a `deleted: true`
/// stub (a customer) or 404 (a product), never the object.
#[tokio::test]
async fn thin_fetch_after_delete_returns_a_stub() {
    let hooks = Hooks::start(false).await;
    let m = quiet(&hooks, PayloadFormat::Thin, |_| {}).await;
    let client = Client::new(&m);
    let cus = customer(&m);
    let prod = created(
        &m,
        Flow::CreateProduct {
            name: "Plan".to_string(),
        },
        ObjectType::Product,
    );
    m.step(SEC).await.unwrap();
    let mut naive = Target::new();
    let mut careful = Target::new();
    // Each consumer fetches the object of every hint; they differ in what they make of a
    // stub or a 404.
    let fetch_all = async |naive: &mut Target, careful: &mut Target, statuses: &mut Vec<u16>| {
        for e in hooks.take() {
            let related = &e["related_object"];
            let key = if related["type"] == "customer" {
                &cus
            } else {
                &prod
            };
            let url = related["url"].as_str().unwrap();
            let reply = client.get(url, e["context"].as_str()).await;
            statuses.push(reply.status);
            // Naive: a 200 is the object; anything else is an error to skip.
            if reply.status == 200 {
                naive.insert(key.clone(), reply.body.clone());
            }
            // Correct: a stub or a 404 means gone.
            if reply.gone() {
                careful.remove(key);
            } else {
                careful.insert(key.clone(), reply.body);
            }
        }
    };
    let mut statuses = Vec::new();
    fetch_all(&mut naive, &mut careful, &mut statuses).await;
    assert_eq!(statuses, [200, 200]);
    rename(&m, &cus.id, "Before delete".to_string());
    m.run(
        &m.platform(),
        Flow::UpdateProduct {
            id: prod.id.clone(),
            name: "Before delete".to_string(),
        },
    )
    .unwrap();
    m.run(&m.platform(), Flow::DeleteCustomer { id: cus.id.clone() })
        .unwrap();
    m.run(
        &m.platform(),
        Flow::DeleteProduct {
            id: prod.id.clone(),
        },
    )
    .unwrap();
    m.step(SEC).await.unwrap();
    let mut statuses = Vec::new();
    fetch_all(&mut naive, &mut careful, &mut statuses).await;
    // The update hints and the delete hints, each fetched after the delete.
    assert_eq!(statuses, [200, 404, 200, 404]);
    assert_eq!(
        naive[&cus]["deleted"], true,
        "the stub is what the fetch returns"
    );
    let n = diff(&naive, &m.state(V));
    assert_eq!(n.resurrected, [cus.clone(), prod.clone()]);
    assert!(diff(&careful, &m.state(V)).is_empty());
}

/// A read after a webhook can be stale: it returns a version older than the one the webhook
/// carried.
#[tokio::test]
async fn stale_read_regresses_after_a_webhook() {
    let hooks = Hooks::start(false).await;
    let m = quiet(&hooks, PayloadFormat::Snapshot, |c| {
        c.api.faults.stale_read = StaleRead {
            probability: 1.0,
            max_lag: 10 * MINUTE,
        };
    })
    .await;
    let client = Client::new(&m);
    let key = customer(&m);
    let first = latest(&m, &key);
    // Older than the lag, so a stale read lands on the first version, never before it.
    m.step(20 * MINUTE).await.unwrap();
    rename(&m, &key.id, "Renamed".to_string());
    // Sends the update's webhook without moving the clock: any lag reads before the update.
    m.step(Duration::ZERO).await.unwrap();
    let webhook = hooks
        .take()
        .into_iter()
        .find(|e| e["type"] == "customer.updated")
        .expect("the update's webhook");
    let newest = latest(&m, &key);
    assert_eq!(webhook["data"]["object"], newest);
    // Naive: refetch after the webhook and store the result. It goes back in time.
    let path = format!("/v1/customers/{}", key.id);
    let fetched = client.get(&path, None).await;
    assert_eq!(fetched.body, first, "the fetch after the webhook is older");
    assert!(
        m.fault_log()
            .iter()
            .any(|r| r.kind == FaultKind::StaleRead && r.subject == fetched.request_id)
    );
    // Correct: the body carries no version to compare, so a consumer cannot tell a stale
    // read; it reconciles once reads are known current, as they are after `settle`.
    m.settle().await.unwrap();
    assert_eq!(client.get(&path, None).await.body, newest);
}

/// A rate-limit storm answers 429 with `Retry-After: 1` until it ends; the client waits
/// that long and tries again, and its request goes through once the storm is over. The
/// storm runs on real time, so how many requests it refuses depends on the machine: the
/// test asserts only that there was at least one (the storm outlasts the first request by
/// seconds) and that the client saw every one the mock logged.
#[tokio::test]
async fn the_client_waits_out_a_rate_limit() {
    let hooks = Hooks::start(false).await;
    let m = quiet(&hooks, PayloadFormat::Snapshot, |_| {}).await;
    let client = Client::new(&m);
    m.force_rate_limit(2 * SEC);
    // Naive: a 429 is an error. Correct: wait `Retry-After`, then try again.
    let reply = client.get("/v1/customers", None).await;
    assert_eq!(reply.status, 200);
    let refused = m
        .fault_log()
        .iter()
        .filter(|r| r.kind == FaultKind::RateLimit)
        .count() as u64;
    assert!(refused >= 1, "the storm refused nothing");
    assert_eq!(client.retries().get("429").copied(), Some(refused));
}
