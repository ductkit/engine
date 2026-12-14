//! Event faults (spec 10): visibility lag, late tail, same-second shuffle and retention, on
//! `/v1/events` and `/v2/core/events`.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{Receiver, get, get_with, json, mock};
use ductkit_stripe_mock::{
    AccountId, ApiVersion, Config, DestinationConfig, Distribution, EventInfo, EventsConfig,
    FaultKind, Flow, LateTail, MAX_EVENT_DELAY, MockError, MockStripe, PayloadFormat, SimTime,
};
use ductkit_stripe_world::CustomerChange;
use serde_json::Value;

const V: ApiVersion = ApiVersion::Endive;
const SEC: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(86_400);

fn config() -> Config {
    Config::new(7, V)
}

fn assert_valid(m: &MockStripe) {
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

fn tail(min: Duration, max: Duration) -> LateTail {
    LateTail {
        probability: 1.0,
        min,
        max,
    }
}

/// Creates a customer in `scope`; its ID.
fn customer_in(m: &MockStripe, scope: &AccountId) -> String {
    m.run(
        scope,
        Flow::CreateCustomer {
            email: None,
            name: None,
        },
    )
    .expect("customer created")
    .created[0]
        .id
        .clone()
}

fn customer(m: &MockStripe) -> String {
    customer_in(m, &m.platform())
}

fn rename(m: &MockStripe, id: &str, name: &str) {
    m.run(
        &m.platform(),
        Flow::UpdateCustomer {
            id: id.to_string(),
            change: CustomerChange {
                name: Some(Some(name.to_string())),
                ..CustomerChange::default()
            },
        },
    )
    .expect("customer updated");
}

/// The timeline's last event.
fn last_event(m: &MockStripe) -> EventInfo {
    m.event_timeline().last().cloned().expect("an event")
}

fn ids(page: &Value) -> Vec<String> {
    page["data"]
        .as_array()
        .expect("data")
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect()
}

/// The IDs `GET path` lists (one page), in the scope `headers` select.
async fn listed_with(m: &MockStripe, path: &str, headers: &[(&str, &str)]) -> Vec<String> {
    let r = get_with(m, path, headers).await;
    assert_eq!(r.status(), 200, "GET {path}");
    ids(&json(r).await)
}

async fn listed(m: &MockStripe, path: &str) -> Vec<String> {
    listed_with(m, path, &[]).await
}

async fn status(m: &MockStripe, path: &str) -> u16 {
    get(m, path).await.status().as_u16()
}

/// Every snapshot event of `/v1/events`, newest first, by `starting_after` pages of `limit`.
async fn v1_forward(m: &MockStripe, limit: usize, headers: &[(&str, &str)]) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    loop {
        let mut url = format!("/v1/events?limit={limit}");
        if let Some(last) = all.last() {
            url.push_str(&format!("&starting_after={last}"));
        }
        let r = get_with(m, &url, headers).await;
        assert_eq!(r.status(), 200, "GET {url}");
        let page = json(r).await;
        let more = page["has_more"] == true;
        all.extend(ids(&page));
        if !more {
            return all;
        }
    }
}

/// Every snapshot event of `/v1/events`, newest first, gathered backwards from the oldest by
/// `ending_before` pages of `limit`.
async fn v1_backward(m: &MockStripe, limit: usize) -> Vec<String> {
    let everything = v1_forward(m, 100, &[]).await;
    let Some(oldest) = everything.last() else {
        return Vec::new();
    };
    let mut all: Vec<String> = vec![oldest.clone()];
    loop {
        let url = format!("/v1/events?limit={limit}&ending_before={}", all[0]);
        let r = get(m, &url).await;
        assert_eq!(r.status(), 200, "GET {url}");
        let page = json(r).await;
        let more = page["has_more"] == true;
        let mut got = ids(&page);
        got.extend(all);
        all = got;
        if !more {
            return all;
        }
    }
}

/// Every thin event of `/v2/core/events`, newest first, by `next_page_url` pages of `limit`.
async fn v2_forward(m: &MockStripe, limit: usize, headers: &[(&str, &str)]) -> Vec<Value> {
    let mut all = Vec::new();
    let mut url = format!("/v2/core/events?limit={limit}");
    loop {
        let r = get_with(m, &url, headers).await;
        assert_eq!(r.status(), 200, "GET {url}");
        let page = json(r).await;
        all.extend(page["data"].as_array().expect("data").iter().cloned());
        match page["next_page_url"].as_str() {
            Some(next) => url = next.to_string(),
            None => return all,
        }
    }
}

/// Every thin event of `/v2/core/events`, newest first, gathered backwards from the last page
/// by `previous_page_url` pages of `limit`.
async fn v2_backward(m: &MockStripe, limit: usize) -> Vec<String> {
    let mut url = format!("/v2/core/events?limit={limit}");
    let mut last = loop {
        let page = json(get(m, &url).await).await;
        match page["next_page_url"].as_str() {
            Some(next) => url = next.to_string(),
            None => break page,
        }
    };
    let mut all: Vec<String> = Vec::new();
    loop {
        let mut got: Vec<String> = last["data"].as_array().unwrap().iter().map(id_of).collect();
        got.extend(all);
        all = got;
        match last["previous_page_url"].as_str() {
            Some(previous) => {
                let r = get(m, previous).await;
                assert_eq!(r.status(), 200, "GET {previous}");
                last = json(r).await;
            }
            None => return all,
        }
    }
}

fn id_of(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

/// An event created with a fixed lag is neither listed, nor a cursor, nor retrievable,
/// on either API, until the lag has passed; then it is all three.
#[tokio::test]
async fn event_is_not_listed_before_its_lag() {
    let mut c = config();
    c.events.visibility_lag = Some(Distribution::Fixed { ms: 5000 });
    let m = mock(c).await;
    customer(&m);
    let e = last_event(&m);
    let thin = e.thin_id.clone().unwrap();
    assert_eq!(e.visible_at, e.created.plus(5 * SEC));
    assert_eq!(listed(&m, "/v1/events").await, Vec::<String>::new());
    assert_eq!(listed(&m, "/v2/core/events").await, Vec::<String>::new());
    assert_eq!(status(&m, &format!("/v1/events/{}", e.id)).await, 404);
    assert_eq!(status(&m, &format!("/v2/core/events/{thin}")).await, 404);
    let r = get(&m, &format!("/v1/events?starting_after={}", e.id)).await;
    assert_eq!(r.status(), 400);
    assert_eq!(json(r).await["error"]["code"], "resource_missing");
    m.step(Duration::from_millis(4999)).await.unwrap();
    assert_eq!(listed(&m, "/v1/events").await, Vec::<String>::new());
    m.step(Duration::from_millis(1)).await.unwrap();
    assert_eq!(listed(&m, "/v1/events").await, std::slice::from_ref(&e.id));
    assert_eq!(
        listed(&m, "/v2/core/events").await,
        std::slice::from_ref(&thin)
    );
    assert_eq!(status(&m, &format!("/v1/events/{}", e.id)).await, 200);
    assert_eq!(status(&m, &format!("/v2/core/events/{thin}")).await, 200);
    // A plain lag is not logged: only late tails and shuffles that move an event are.
    assert_eq!(m.fault_log(), []);
    assert_valid(&m);
}

/// The late tail, turned on for one event only: the newer event is listed first, an
/// `ending_before` poll from it never sees the late one, and a `created` query does.
#[tokio::test]
async fn late_event_becomes_visible_after_a_newer_one() {
    let m = mock(config()).await;
    customer(&m);
    let base = last_event(&m);
    m.update_faults(|f| f.events.late_tail = Some(tail(MINUTE, MINUTE)))
        .unwrap();
    customer(&m);
    let a = last_event(&m);
    m.update_faults(|f| f.events.late_tail = None).unwrap();
    customer(&m);
    let b = last_event(&m);
    assert_eq!(a.visible_at, a.created.plus(MINUTE));
    assert_eq!(b.visible_at, b.created);
    m.step(SEC).await.unwrap();
    let poll = format!("/v1/events?ending_before={}", base.id);
    assert_eq!(listed(&m, &poll).await, std::slice::from_ref(&b.id));
    m.step(MINUTE).await.unwrap();
    // A shows up behind B: a consumer polling from B misses it.
    assert_eq!(
        listed(&m, &format!("/v1/events?ending_before={}", b.id)).await,
        Vec::<String>::new()
    );
    let since = format!("/v1/events?created[gte]={}", a.created.unix_seconds());
    assert!(listed(&m, &since).await.contains(&a.id));
    assert_eq!(
        listed(&m, "/v1/events").await,
        [b.id.clone(), a.id.clone(), base.id.clone()]
    );
    // Logged once, for A, however often it is read.
    let tails: Vec<_> = m
        .fault_log()
        .into_iter()
        .filter(|r| r.kind == FaultKind::LateTail)
        .collect();
    assert_eq!(tails.len(), 1, "{tails:?}");
    assert_eq!(tails[0].subject, a.id);
    assert_eq!(m.fault_log().len(), 1);
    assert_valid(&m);
}

/// The reverse: an event created with the tail off stays on time when the tail is turned
/// on afterwards, even if no request looked at it before the change.
#[tokio::test]
async fn turning_the_tail_on_later_leaves_older_events_on_time() {
    let m = mock(config()).await;
    customer(&m);
    let a = last_event(&m);
    m.update_faults(|f| f.events.late_tail = Some(tail(MINUTE, MINUTE)))
        .unwrap();
    customer(&m);
    let b = last_event(&m);
    assert_eq!(listed(&m, "/v1/events").await, std::slice::from_ref(&a.id));
    let timeline = m.event_timeline();
    assert_eq!(timeline[0].visible_at, a.created);
    assert_eq!(timeline[1].visible_at, b.created.plus(MINUTE));
    assert_eq!(m.fault_log().len(), 1);
    assert_valid(&m);
}

/// A snapshot event and its thin twin share their lag and tail: at every point each API
/// lists exactly the events whose `visible_at` has passed, the same events on both.
#[tokio::test]
async fn snapshot_and_thin_twins_become_visible_together() {
    let mut c = config();
    c.events.visibility_lag = Some(Distribution::Lognormal {
        median_ms: 2_000,
        p99_ms: 20_000,
        max_ms: 30_000,
    });
    c.events.late_tail = Some(LateTail {
        probability: 0.3,
        min: MINUTE,
        max: 3 * MINUTE,
    });
    let m = mock(c).await;
    for _ in 0..20 {
        customer(&m);
        m.step(Duration::from_millis(700)).await.unwrap();
    }
    let timeline = m.event_timeline();
    assert!(
        timeline
            .iter()
            .any(|e| e.visible_at > e.created.plus(MINUTE))
    );
    let mut seen_partial = false;
    for _ in 0..20 {
        let now = m.now();
        let due: BTreeSet<String> = timeline
            .iter()
            .filter(|e| e.visible_at <= now)
            .map(|e| e.id.clone())
            .collect();
        let snapshot: BTreeSet<String> = v1_forward(&m, 100, &[]).await.into_iter().collect();
        let thin: BTreeSet<String> = v2_forward(&m, 100, &[])
            .await
            .iter()
            .map(|t| t["snapshot_event"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(snapshot, due, "at {now:?}");
        assert_eq!(thin, due, "at {now:?}");
        seen_partial |= !due.is_empty() && due.len() < timeline.len();
        m.step(10 * SEC).await.unwrap();
    }
    assert!(seen_partial, "some point listed some but not all events");
    assert_eq!(v1_forward(&m, 100, &[]).await.len(), timeline.len());
    assert_valid(&m);
}

/// 200 customers each created and renamed in one instant: with the shuffle on, at least one
/// pair lists the update below the create; the order is the same on every read, every page
/// size and cursor style, and in a second mock of the same seed.
#[tokio::test]
async fn same_second_events_can_list_out_of_truth_order_and_the_order_is_stable() {
    let start = || async {
        let mut c = config();
        c.events.same_second_shuffle = true;
        let m = mock(c).await;
        for i in 0..200 {
            let id = customer(&m);
            rename(&m, &id, &format!("n{i}"));
        }
        m
    };
    let m = start().await;
    let timeline = m.event_timeline();
    assert_eq!(timeline.len(), 400);
    assert!(timeline.iter().all(|e| e.created == timeline[0].created));
    let order = v1_forward(&m, 100, &[]).await;
    assert_eq!(order.len(), 400);
    let pos = |id: &str| order.iter().position(|o| o == id).unwrap();
    // Newest first: a pair in truth order lists the update (later) first.
    let inverted = timeline
        .chunks(2)
        .filter(|pair| pos(&pair[1].id) > pos(&pair[0].id))
        .count();
    assert!(inverted > 0, "no pair listed out of truth order");
    assert!(inverted < 200, "every pair inverted");
    assert_eq!(
        v1_forward(&m, 100, &[]).await,
        order,
        "a second read agrees"
    );
    assert_eq!(v1_forward(&m, 7, &[]).await, order, "pages of 7 agree");
    assert_eq!(v1_backward(&m, 7).await, order, "ending_before pages agree");
    let thin = v2_forward(&m, 100, &[]).await;
    let thin_order: Vec<String> = thin.iter().map(id_of).collect();
    let thin_paged: Vec<String> = v2_forward(&m, 7, &[]).await.iter().map(id_of).collect();
    assert_eq!(thin_paged, thin_order);
    assert_eq!(
        v2_backward(&m, 7).await,
        thin_order,
        "previous_page_url pages agree"
    );
    assert_eq!(thin_order.iter().collect::<BTreeSet<_>>().len(), 400);
    // All 400 share one millisecond, so the thin list is shuffled by the same tiebreak.
    let twins: Vec<String> = thin
        .iter()
        .map(|t| t["snapshot_event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(twins, order);
    // Each event out of place is logged once, however often it is read.
    let shuffles = |m: &MockStripe| -> Vec<String> {
        m.fault_log()
            .into_iter()
            .filter(|r| r.kind == FaultKind::Shuffle)
            .map(|r| r.subject)
            .collect()
    };
    let logged = shuffles(&m);
    assert!(!logged.is_empty());
    assert_eq!(logged.iter().collect::<BTreeSet<_>>().len(), logged.len());
    // A logged event lists below an event created before it in its second.
    for id in &logged {
        let i = timeline.iter().position(|e| &e.id == id).unwrap();
        assert!(
            timeline[..i].iter().any(|e| pos(&e.id) < pos(id)),
            "{id} is logged but in place"
        );
    }
    // An unlogged one does not.
    for (i, e) in timeline.iter().enumerate() {
        if !logged.contains(&e.id) {
            assert!(timeline[..i].iter().all(|o| pos(&o.id) > pos(&e.id)));
        }
    }
    let other = start().await;
    assert_eq!(
        v1_forward(&other, 100, &[]).await,
        order,
        "same seed, same order"
    );
    assert_eq!(shuffles(&other), logged);
    assert_valid(&m);
    assert_valid(&other);
}

/// Review Focus 4: an expired event's ID as a cursor is 400 `resource_missing` (calibration
/// T.25), never an empty page or a crash;
/// its retrieve is 404 on both APIs, and a v2 page token naming it is refused.
#[tokio::test]
async fn expired_events_leave_the_list_and_their_cursor_is_refused() {
    let mut c = config();
    c.events.retention = DAY;
    let m = mock(c).await;
    customer(&m);
    customer(&m);
    let old = last_event(&m);
    let page = json(get(&m, "/v2/core/events?limit=1").await).await;
    let token = page["next_page_url"]
        .as_str()
        .expect("a second page")
        .to_string();
    m.step(2 * DAY).await.unwrap();
    customer(&m);
    let new = last_event(&m);
    assert_eq!(
        listed(&m, "/v1/events").await,
        std::slice::from_ref(&new.id)
    );
    assert_eq!(
        listed(&m, "/v2/core/events").await,
        [new.thin_id.clone().unwrap()]
    );
    for param in ["starting_after", "ending_before"] {
        let r = get(&m, &format!("/v1/events?{param}={}", old.id)).await;
        assert_eq!(r.status(), 400, "{param}");
        let body = json(r).await;
        assert_eq!(body["error"]["code"], "resource_missing", "{param}");
        assert_eq!(body["error"]["param"], param);
    }
    let r = get(&m, &format!("/v1/events/{}", old.id)).await;
    assert_eq!(r.status(), 404);
    assert_eq!(json(r).await["error"]["code"], "resource_missing");
    let r = get(&m, &format!("/v2/core/events/{}", old.thin_id.unwrap())).await;
    assert_eq!(r.status(), 404);
    assert_eq!(json(r).await["error"]["code"], "not_found");
    let r = get(&m, &token).await;
    assert_eq!(r.status(), 400);
    assert_eq!(json(r).await["error"]["code"], "invalid_fields");
    assert_valid(&m);
}

/// Generated history older than retention is absent from the first request on; the rest of
/// history is listed.
#[tokio::test]
async fn history_older_than_retention_is_never_listed() {
    let mut c = config();
    c.history.duration = 40 * DAY;
    c.rates.create_customer = 0.05;
    let m = mock(c).await;
    let now = m.now();
    let cutoff = now.minus(30 * DAY);
    let timeline = m.event_timeline();
    let (kept, expired): (Vec<&EventInfo>, Vec<&EventInfo>) =
        timeline.iter().partition(|e| e.created > cutoff);
    assert!(
        !kept.is_empty() && !expired.is_empty(),
        "{}",
        timeline.len()
    );
    let mut want: Vec<String> = kept.iter().rev().map(|e| e.id.clone()).collect();
    assert_eq!(v1_forward(&m, 100, &[]).await, want);
    let thin: Vec<String> = v2_forward(&m, 100, &[])
        .await
        .iter()
        .map(|t| t["snapshot_event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(thin, want);
    let old = expired.last().unwrap();
    assert_eq!(status(&m, &format!("/v1/events/{}", old.id)).await, 404);
    let r = get(&m, &format!("/v1/events?starting_after={}", old.id)).await;
    assert_eq!(r.status(), 400);
    // Five days on, more history has left the list (and the generator added some).
    m.step(5 * DAY).await.unwrap();
    let cutoff = m.now().minus(30 * DAY);
    let timeline = m.event_timeline();
    let left = want
        .iter()
        .filter(|id| timeline.iter().any(|e| &e.id == *id && e.created <= cutoff))
        .count();
    assert!(left > 0, "no event expired in five days");
    want = timeline
        .iter()
        .rev()
        .filter(|e| e.created > cutoff)
        .map(|e| e.id.clone())
        .collect();
    assert_eq!(v1_forward(&m, 100, &[]).await, want);
    assert_valid(&m);
}

/// The events config: TOML keys, validation through `validate`, `start` and
/// `update_faults`; a refused update changes nothing.
#[tokio::test]
async fn events_settings_are_validated() {
    type Edit = fn(&mut EventsConfig);
    let key_of = |r: Result<(), MockError>| match r {
        Err(MockError::Config { key, .. }) => key,
        other => panic!("expected a config error, got {other:?}"),
    };
    let cases: [(Edit, &str); 8] = [
        (
            |e| e.visibility_lag = Some(Distribution::Fixed { ms: 3_600_001 }),
            "events.visibility_lag",
        ),
        (
            |e| {
                e.visibility_lag = Some(Distribution::Lognormal {
                    median_ms: 1,
                    p99_ms: 2,
                    max_ms: 3_600_001,
                })
            },
            "events.visibility_lag",
        ),
        (
            |e| e.late_tail = Some(tail(Duration::ZERO, Duration::from_millis(3_600_001))),
            "events.late_tail.max",
        ),
        (
            |e| e.late_tail = Some(tail(MINUTE, SEC)),
            "events.late_tail.min",
        ),
        (
            |e| {
                e.late_tail = Some(LateTail {
                    probability: 1.5,
                    min: SEC,
                    max: MINUTE,
                })
            },
            "events.late_tail.probability",
        ),
        (
            |e| {
                e.late_tail = Some(LateTail {
                    probability: f64::NAN,
                    min: SEC,
                    max: MINUTE,
                })
            },
            "events.late_tail.probability",
        ),
        (|e| e.retention = Duration::ZERO, "events.retention"),
        (
            |e| e.retention = Duration::from_micros(999),
            "events.retention",
        ),
    ];
    assert_eq!(MAX_EVENT_DELAY, Duration::from_secs(3600));
    let m = mock(config()).await;
    for (edit, key) in cases {
        let mut c = config();
        edit(&mut c.events);
        assert_eq!(key_of(c.validate()), key);
        assert!(matches!(
            MockStripe::start(c).await,
            Err(MockError::Config { .. })
        ));
        assert_eq!(key_of(m.update_faults(|f| edit(&mut f.events))), key);
    }
    let unchanged = ductkit_stripe_mock::FaultsConfig::default();
    m.update_faults(|f| assert_eq!(*f, unchanged)).unwrap();
    // Defaults: every fault off, retention 30 days.
    assert_eq!(
        EventsConfig::default(),
        EventsConfig {
            visibility_lag: None,
            late_tail: None,
            same_second_shuffle: false,
            retention: 30 * DAY,
        }
    );
    assert_eq!(config().events, EventsConfig::default());
    // The edges are valid.
    let mut c = config();
    c.events = EventsConfig {
        visibility_lag: Some(Distribution::Fixed {
            ms: MAX_EVENT_DELAY.as_millis() as u64,
        }),
        late_tail: Some(LateTail {
            probability: 0.0,
            min: MAX_EVENT_DELAY,
            max: MAX_EVENT_DELAY,
        }),
        same_second_shuffle: true,
        retention: Duration::from_millis(1),
    };
    c.validate().unwrap();
    // TOML.
    let c = Config::from_toml_str(
        r#"
api_version = "2026-11-18.endive"

[events]
visibility_lag = { Lognormal = { median_ms = 200, p99_ms = 5000, max_ms = 60000 } }
same_second_shuffle = true
retention = "7d"

[events.late_tail]
probability = 0.001
min = "30s"
max = "10m"
"#,
    )
    .unwrap();
    assert_eq!(
        c.events,
        EventsConfig {
            visibility_lag: Some(Distribution::Lognormal {
                median_ms: 200,
                p99_ms: 5000,
                max_ms: 60_000
            }),
            late_tail: Some(LateTail {
                probability: 0.001,
                min: 30 * SEC,
                max: 10 * MINUTE,
            }),
            same_second_shuffle: true,
            retention: 7 * DAY,
        }
    );
    let defaults =
        Config::from_toml_str("api_version = \"2026-11-18.endive\"\n[events]\n").unwrap();
    assert_eq!(defaults.events, EventsConfig::default());
    let v = "api_version = \"2026-11-18.endive\"\n";
    for (toml, key) in [
        ("[events]\nnope = 1\n", "events.nope"),
        (
            "[events.late_tail]\nprobability = 0.1\nmin = \"1s\"\nmax = \"2s\"\nx = 1\n",
            "events.late_tail.x",
        ),
        ("[events]\nretention = \"soon\"\n", "events.retention"),
        ("[events]\nretention = \"0s\"\n", "events.retention"),
        (
            "[events.late_tail]\nprobability = 0.1\nmin = \"2s\"\nmax = \"1s\"\n",
            "events.late_tail.min",
        ),
    ] {
        match Config::from_toml_str(&format!("{v}{toml}")) {
            Err(MockError::Config { key: k, .. }) => assert_eq!(k, key, "{toml}"),
            other => panic!("{toml}: {other:?}"),
        }
    }
}

/// A webhook is delivered on its own schedule, whatever the event's visibility: a consumer
/// can receive an event that `/v1/events` does not list yet.
#[tokio::test]
async fn a_webhook_can_arrive_before_its_event_is_listed() {
    let rx = Receiver::ok().await;
    let mut c = config();
    c.events.visibility_lag = Some(Distribution::Fixed { ms: 60_000 });
    c.destinations.push(DestinationConfig {
        name: "snap".to_string(),
        url: rx.url("/snap"),
        payload: PayloadFormat::Snapshot,
        enabled_events: vec!["*".to_string()],
        secret: "whsec_test".to_string(),
        api_version: None,
        connect: false,
        events_from: Vec::new(),
    });
    let m = mock(c).await;
    customer(&m);
    let e = last_event(&m);
    m.step(SEC).await.unwrap();
    let got = rx.requests();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].json()["id"], e.id.as_str());
    assert_eq!(listed(&m, "/v1/events").await, Vec::<String>::new());
    assert_eq!(status(&m, &format!("/v1/events/{}", e.id)).await, 404);
    m.step(MINUTE).await.unwrap();
    assert_eq!(listed(&m, "/v1/events").await, [e.id]);
    assert_valid(&m);
}

/// With every event fault on, each scope lists only its own events, on both APIs and with
/// every cursor, and another scope's event is never a cursor, a retrieve or a page token
/// there: checked while some events are not visible yet, and again once all are.
#[tokio::test]
async fn event_faults_keep_events_in_their_scope() {
    let mut c = config();
    c.accounts.initial = 2;
    c.events = faulty();
    let m = mock(c).await;
    let scopes: Vec<AccountId> = m.accounts().into_iter().map(|a| a.id).collect();
    for _ in 0..10 {
        for s in &scopes {
            customer_in(&m, s);
            customer_in(&m, s);
        }
        m.step(SEC).await.unwrap();
    }
    let now = m.now();
    let timeline = m.event_timeline();
    assert!(
        timeline.iter().any(|e| e.visible_at > now) && timeline.iter().any(|e| e.visible_at <= now),
        "partly visible"
    );
    check_scopes(&m, &scopes).await;
    m.step(5 * MINUTE).await.unwrap();
    assert!(m.event_timeline().iter().all(|e| e.visible_at <= m.now()));
    check_scopes(&m, &scopes).await;
    assert_valid(&m);
}

/// Every event fault on: a lag, a late tail for a fifth of events, the shuffle.
fn faulty() -> EventsConfig {
    EventsConfig {
        visibility_lag: Some(Distribution::Lognormal {
            median_ms: 200,
            p99_ms: 5_000,
            max_ms: 10_000,
        }),
        late_tail: Some(LateTail {
            probability: 0.2,
            min: 30 * SEC,
            max: 2 * MINUTE,
        }),
        same_second_shuffle: true,
        retention: 30 * DAY,
    }
}

/// Request headers, owned.
type Headers = Vec<(&'static str, String)>;

/// The scope checks of `event_faults_keep_events_in_their_scope`, at the mock's time now.
async fn check_scopes(m: &MockStripe, scopes: &[AccountId]) {
    let now = m.now();
    let timeline = m.event_timeline();
    let platform = m.platform();
    let headers = |s: &AccountId| -> (Headers, Headers) {
        if s == &platform {
            (vec![], vec![])
        } else {
            (
                vec![("Stripe-Account", s.as_str().to_string())],
                vec![("Stripe-Context", s.as_str().to_string())],
            )
        }
    };
    // A page token of each scope, naming one of its listed events.
    let mut tokens = Vec::new();
    for s in scopes {
        let (_, context) = headers(s);
        let cs: Vec<(&str, &str)> = context.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let page = json(get_with(m, "/v2/core/events?limit=1", &cs).await).await;
        let next = page["next_page_url"].as_str().expect("a second page");
        tokens.push((s.clone(), next.to_string()));
    }
    for s in scopes {
        let (account, context) = headers(s);
        let hs: Vec<(&str, &str)> = account.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let cs: Vec<(&str, &str)> = context.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let mine = |e: &&EventInfo| &e.scope == s && e.visible_at <= now;
        let own: BTreeSet<String> = timeline.iter().filter(mine).map(|e| e.id.clone()).collect();
        let v1: BTreeSet<String> = v1_forward(m, 3, &hs).await.into_iter().collect();
        assert_eq!(v1, own, "{s:?}");
        let own_thin: BTreeSet<String> = timeline
            .iter()
            .filter(mine)
            .filter_map(|e| e.thin_id.clone())
            .collect();
        let v2: BTreeSet<String> = v2_forward(m, 3, &cs).await.iter().map(id_of).collect();
        assert_eq!(v2, own_thin, "{s:?}");
        for e in timeline.iter().filter(|e| &e.scope != s) {
            let url = format!("/v1/events?starting_after={}", e.id);
            let r = get_with(m, &url, &hs).await;
            assert_eq!(r.status(), 400, "{url} in {s:?}");
            let url = format!("/v1/events/{}", e.id);
            assert_eq!(get_with(m, &url, &hs).await.status(), 404);
            if let Some(thin) = &e.thin_id {
                let url = format!("/v2/core/events/{thin}");
                let r = get_with(m, &url, &cs).await;
                assert_eq!(r.status(), 404, "{url} in {s:?}");
                assert_eq!(json(r).await["error"]["code"], "not_found");
            }
        }
        for (owner, token) in &tokens {
            let r = get_with(m, token, &cs).await;
            if owner == s {
                assert_eq!(r.status(), 200, "{s:?}'s own token");
            } else {
                assert_eq!(r.status(), 400, "{owner:?}'s token in {s:?}");
                assert_eq!(json(r).await["error"]["code"], "invalid_fields");
            }
        }
    }
}

/// An event's draws depend on its own scope's history only: with connected accounts busy in
/// one mock and none in the other, the platform's events have the same `visible_at` and
/// list in the same order, with every event fault on.
#[tokio::test]
async fn other_scopes_never_change_a_scopes_event_faults() {
    let start = |initial: u32| async move {
        let mut c = config();
        c.accounts.initial = initial;
        c.rates.create_customer = 60.0;
        c.rates.update_customer = 60.0;
        c.events = faulty();
        let m = mock(c).await;
        let platform = m.platform();
        for i in 0..20 {
            let id = customer(&m);
            rename(&m, &id, &format!("n{i}"));
        }
        for s in m.accounts().iter().filter(|a| a.id != platform) {
            customer_in(&m, &s.id);
        }
        m.step(30 * MINUTE).await.unwrap();
        m
    };
    let alone = start(0).await;
    let busy = start(2).await;
    let platform_events = |m: &MockStripe| -> Vec<(String, SimTime, SimTime)> {
        let p = m.platform();
        m.event_timeline()
            .into_iter()
            .filter(|e| e.scope == p)
            .map(|e| (e.id, e.created, e.visible_at))
            .collect()
    };
    let (a, b) = (platform_events(&alone), platform_events(&busy));
    assert!(a.len() > 60, "{}", a.len());
    assert_eq!(a, b);
    assert!(a.iter().any(|(_, c, v)| v > c), "some lag drawn");
    assert!(
        busy.event_timeline()
            .iter()
            .any(|e| e.scope != busy.platform()),
        "the connected scopes made events"
    );
    // Listed in the same order, mid-way through some lags and after them.
    assert_eq!(
        v1_forward(&alone, 100, &[]).await,
        v1_forward(&busy, 100, &[]).await
    );
    let thin_a: Vec<String> = v2_forward(&alone, 100, &[])
        .await
        .iter()
        .map(id_of)
        .collect();
    let thin_b: Vec<String> = v2_forward(&busy, 100, &[])
        .await
        .iter()
        .map(id_of)
        .collect();
    assert_eq!(thin_a, thin_b);
    // The platform's event-fault records are the same.
    let records = |m: &MockStripe| -> Vec<(FaultKind, String, SimTime)> {
        let ids: BTreeSet<String> = platform_events(m)
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        m.fault_log()
            .into_iter()
            .filter(|r| ids.contains(&r.subject))
            .map(|r| (r.kind, r.subject, r.at))
            .collect()
    };
    assert!(!records(&alone).is_empty());
    assert_eq!(records(&alone), records(&busy));
    assert_valid(&alone);
    assert_valid(&busy);
}

/// Event faults are logged before the call that created the event returns, stamped with
/// the event's `created`, and interleave with request faults in the same order in two
/// identical runs.
#[tokio::test]
async fn event_faults_are_logged_by_the_creating_call_in_a_reproducible_order() {
    let start = || async {
        let mut c = config();
        c.api.faults.errors.p500 = 0.5;
        c.events.late_tail = Some(tail(MINUTE, 2 * MINUTE));
        c.rates.create_customer = 600.0;
        let m = mock(c).await;
        for _ in 0..4 {
            get(&m, "/v1/customers").await;
        }
        customer(&m);
        // Nothing between the run and the read (`event_timeline` would lock the world): the
        // record is already there.
        let log = m.fault_log();
        let e = last_event(&m);
        let tails: Vec<_> = log
            .iter()
            .filter(|r| r.kind == FaultKind::LateTail)
            .collect();
        assert_eq!(tails.len(), 1, "{log:?}");
        assert_eq!((&tails[0].subject, tails[0].at), (&e.id, e.created));
        for _ in 0..4 {
            get(&m, "/v1/customers").await;
        }
        // Events the generator creates inside a step are logged when the step returns.
        m.step(5 * MINUTE).await.unwrap();
        let tails = m
            .fault_log()
            .into_iter()
            .filter(|r| r.kind == FaultKind::LateTail)
            .count();
        let timeline = m.event_timeline();
        assert_eq!(tails, timeline.len());
        m
    };
    let a = start().await;
    let b = start().await;
    let log = a.fault_log();
    assert!(log.iter().any(|r| r.kind == FaultKind::Error500));
    assert_eq!(log, b.fault_log());
    // In virtual mode an event's record is stamped with its own `created`.
    let timeline = a.event_timeline();
    for r in log.iter().filter(|r| r.kind == FaultKind::LateTail) {
        let e = timeline.iter().find(|e| e.id == r.subject).unwrap();
        assert_eq!(r.at, e.created, "{r:?}");
    }
    assert!(timeline.iter().any(|e| e.created > timeline[0].created));
    assert_valid(&a);
}

/// A page token naming a listed event at a position it does not have is refused with the
/// v2 error, as a token naming no event.
#[tokio::test]
async fn a_page_token_at_the_wrong_position_is_refused() {
    let m = mock(config()).await;
    for _ in 0..3 {
        customer(&m);
    }
    let page = json(get(&m, "/v2/core/events?limit=1").await).await;
    let next = page["next_page_url"].as_str().unwrap().to_string();
    assert_eq!(get(&m, &next).await.status(), 200);
    let (path, rest) = next.split_once("page=page_").unwrap();
    let (hex, tail) = rest.split_once('&').unwrap();
    let cursor: Value = serde_json::from_slice(&unhex(hex)).unwrap();
    assert!(
        cursor["id"].is_string() && cursor["key"].is_object(),
        "{cursor}"
    );
    for (field, value) in [("tiebreak", 7u64), ("ordinal", 1)] {
        let mut wrong = cursor.clone();
        wrong["key"][field] = value.into();
        let url = format!(
            "{path}page=page_{}&{tail}",
            to_hex(&serde_json::to_vec(&wrong).unwrap())
        );
        let r = get(&m, &url).await;
        assert_eq!(r.status(), 400, "{wrong}");
        let body = json(r).await;
        assert_eq!(body["error"]["code"], "invalid_fields", "{body}");
        assert_eq!(
            body["error"]["invalid_fields"][0]["field"], "page",
            "{body}"
        );
        assert!(body["error"].get("type").is_none(), "{body}");
    }
    // Re-encoded unchanged, it still works.
    let url = format!(
        "{path}page=page_{}&{tail}",
        to_hex(&serde_json::to_vec(&cursor).unwrap())
    );
    assert_eq!(get(&m, &url).await.status(), 200);
    assert_valid(&m);
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The event faults' draws are a pure function of the seed and the event: two mocks agree
/// on every `visible_at` and on the fault log, and the defaults list every event at once.
#[tokio::test]
async fn event_fault_draws_are_reproducible_and_the_defaults_change_nothing() {
    let start = |events: EventsConfig| async move {
        let mut c = config();
        c.events = events;
        let m = mock(c).await;
        for _ in 0..30 {
            customer(&m);
            m.step(Duration::from_millis(300)).await.unwrap();
        }
        m
    };
    let faulty = EventsConfig {
        visibility_lag: Some(Distribution::Lognormal {
            median_ms: 200,
            p99_ms: 5_000,
            max_ms: 10_000,
        }),
        late_tail: Some(LateTail {
            probability: 0.2,
            min: 30 * SEC,
            max: 2 * MINUTE,
        }),
        same_second_shuffle: true,
        retention: 30 * DAY,
    };
    let a = start(faulty.clone()).await;
    let b = start(faulty).await;
    let visible = |m: &MockStripe| -> Vec<SimTime> {
        m.event_timeline().iter().map(|e| e.visible_at).collect()
    };
    assert_eq!(visible(&a), visible(&b));
    assert_eq!(a.fault_log(), b.fault_log());
    assert!(a.fault_log().iter().any(|r| r.kind == FaultKind::LateTail));
    let plain = start(EventsConfig::default()).await;
    assert!(
        plain
            .event_timeline()
            .iter()
            .all(|e| e.visible_at == e.created)
    );
    assert_eq!(v1_forward(&plain, 100, &[]).await.len(), 30);
    assert_eq!(plain.fault_log(), []);
    assert_valid(&a);
    assert_valid(&plain);
}
