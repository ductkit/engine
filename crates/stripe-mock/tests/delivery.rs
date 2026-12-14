//! Webhook delivery (spec 9.5): signed POSTs sent when the simulated clock reaches them,
//! retried on a simulated schedule.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::{Duration, Instant};

use common::{Receiver, eventually, get, json, mock, real_now};
use ductkit_stripe_mock::{
    ApiVersion, AttemptOutcome, ClockMode, Config, DeliveryRecord, DestinationConfig, Distribution,
    Flow, MockStripe, PayloadFormat, SimTime, thin_event_types, verify_signature,
};
use ductkit_stripe_schema::validator::validate_schema;
use ductkit_stripe_world::CustomerChange;
use serde_json::Value;

const SECRET: &str = "whsec_test_one";
const TOLERANCE: Duration = Duration::from_secs(300);

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

fn snapshot(name: &str, url: String, events: &[&str]) -> DestinationConfig {
    DestinationConfig {
        name: name.to_string(),
        url,
        payload: PayloadFormat::Snapshot,
        enabled_events: events.iter().map(|e| e.to_string()).collect(),
        secret: SECRET.to_string(),
        api_version: None,
        connect: false,
        events_from: Vec::new(),
    }
}

fn thin(name: &str, url: String, events: &[&str]) -> DestinationConfig {
    DestinationConfig {
        payload: PayloadFormat::Thin,
        ..snapshot(name, url, events)
    }
}

fn create_customer(m: &MockStripe, name: &str) -> String {
    m.run(
        &m.platform(),
        Flow::CreateCustomer {
            email: None,
            name: Some(name.to_string()),
        },
    )
    .expect("customer created")
    .created[0]
        .id
        .clone()
}

fn rename_customer(m: &MockStripe, id: &str, name: &str) {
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

fn minutes(n: u64) -> Duration {
    Duration::from_secs(60 * n)
}

fn hours(n: u64) -> Duration {
    Duration::from_secs(3600 * n)
}

fn outcomes(log: &[DeliveryRecord]) -> Vec<(u32, AttemptOutcome)> {
    log.iter().map(|r| (r.attempt, r.outcome.clone())).collect()
}

fn delivered() -> AttemptOutcome {
    AttemptOutcome::Delivered { status: 200 }
}

fn failed(status: u16) -> AttemptOutcome {
    AttemptOutcome::Failed {
        status: Some(status),
        reason: format!("status {status}"),
    }
}

#[tokio::test]
async fn snapshot_and_thin_destinations_each_get_their_format() {
    let rx = Receiver::ok().await;
    let m = mock(config()).await;
    m.add_destination(snapshot("snap", rx.url("/snap"), &["customer.created"]))
        .unwrap();
    let mut t = thin("thin", rx.url("/thin"), &["v1.customer.created"]);
    t.secret = "whsec_test_two".to_string();
    m.add_destination(t).unwrap();
    let id = create_customer(&m, "Ada");
    assert!(
        rx.requests().is_empty(),
        "nothing is sent before the clock moves"
    );
    m.step(Duration::from_secs(1)).await.unwrap();
    let got = rx.requests();
    assert_eq!(got.len(), 2, "{got:?}");
    let (snap, thin) = (&got[0], &got[1]);
    assert_eq!(snap.path, "/snap");
    assert_eq!(thin.path, "/thin");
    for (r, secret, agent) in [
        (
            snap,
            SECRET,
            "Stripe/1.0 (+https://stripe.com/docs/webhooks)",
        ),
        (
            thin,
            "whsec_test_two",
            "Stripe/2.0 (+https://stripe.com/docs/webhooks)",
        ),
    ] {
        assert_eq!(r.header("user-agent"), agent);
        assert!(
            r.header("content-type").starts_with("application/json"),
            "{}",
            r.header("content-type")
        );
        let sig = r.header("stripe-signature");
        assert_eq!(sig.matches("v1=").count(), 1, "{sig}");
        assert!(verify_signature(
            secret,
            sig,
            &r.body,
            TOLERANCE,
            real_now()
        ));
        assert!(!verify_signature(
            "whsec_other",
            sig,
            &r.body,
            TOLERANCE,
            real_now()
        ));
        let mut tampered = r.body.clone();
        tampered.push(b' ');
        assert!(!verify_signature(
            secret,
            sig,
            &tampered,
            TOLERANCE,
            real_now()
        ));
    }
    let body = snap.json();
    assert_eq!(body["object"], "event");
    assert_eq!(body["type"], "customer.created");
    assert_eq!(body["api_version"], ApiVersion::Endive.as_str());
    assert_eq!(body["data"]["object"]["id"], id.as_str());
    assert_eq!(body["pending_webhooks"], 1);
    let body = thin.json();
    assert_eq!(body["object"], "v2.core.event");
    assert_eq!(body["type"], "v1.customer.created");
    assert_eq!(body["related_object"]["id"], id.as_str());
    assert!(body.get("data").is_none(), "{body}");
    let timeline = m.event_timeline();
    assert_eq!(
        body["id"].as_str(),
        timeline[0].thin_id.as_deref(),
        "the thin notification carries the thin ID"
    );
    let log = m.delivery_log();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].destination, "snap");
    assert_eq!(log[0].event_id, timeline[0].id);
    assert_eq!(log[1].destination, "thin");
    assert_eq!(log[1].event_id, timeline[0].thin_id.clone().unwrap());
    for r in &log {
        assert_eq!(r.attempt, 1);
        assert_eq!(r.outcome, delivered());
        assert_eq!(r.due, timeline[0].created);
        assert_eq!(r.sent_at, r.due);
        assert_eq!(r.body_seq, timeline[0].seq);
        assert!(!r.duplicate);
    }
    assert!(m.validation_failures().is_empty());
}

#[tokio::test]
async fn snapshot_destination_version_shapes_the_body() {
    let rx = Receiver::ok().await;
    let m = mock(config()).await;
    let mut acacia = snapshot("acacia", rx.url("/acacia"), &["*"]);
    acacia.api_version = Some(ApiVersion::Acacia);
    m.add_destination(acacia).unwrap();
    m.add_destination(snapshot("default", rx.url("/default"), &["*"]))
        .unwrap();
    create_customer(&m, "Ada");
    m.step(Duration::from_secs(1)).await.unwrap();
    let got = rx.requests();
    assert_eq!(got.len(), 2);
    let old = got[0].json();
    assert_eq!(old["api_version"], ApiVersion::Acacia.as_str());
    assert!(
        old.get("context").is_none(),
        "acacia's event has no context: {old}"
    );
    validate_schema(ApiVersion::Acacia, "event", &old).unwrap();
    validate_schema(ApiVersion::Acacia, "customer", &old["data"]["object"]).unwrap();
    let new = got[1].json();
    assert_eq!(new["api_version"], ApiVersion::Endive.as_str());
    assert_eq!(new["context"], m.platform().as_str());
    validate_schema(ApiVersion::Endive, "event", &new).unwrap();
    assert!(m.validation_failures().is_empty());
}

#[tokio::test]
async fn events_before_the_destination_was_added_are_not_delivered() {
    let rx = Receiver::ok().await;
    // History: customers created over the day before the start.
    let mut c = config();
    c.history.duration = hours(24);
    c.rates.create_customer = 2.0;
    c.destinations
        .push(snapshot("from-config", rx.url("/config"), &["*"]));
    let m = mock(c).await;
    assert!(!m.event_timeline().is_empty(), "history made events");
    // An event at the same simulated instant as the add, but before it.
    let before = create_customer(&m, "Before");
    m.add_destination(snapshot("added", rx.url("/added"), &["*"]))
        .unwrap();
    let after = create_customer(&m, "After");
    m.step(minutes(1)).await.unwrap();
    let got: Vec<(String, Value)> = rx
        .requests()
        .iter()
        .map(|r| (r.path.clone(), r.json()["data"]["object"]["name"].clone()))
        .collect();
    assert_eq!(
        got,
        [
            ("/config".to_string(), Value::from("Before")),
            ("/config".to_string(), Value::from("After")),
            ("/added".to_string(), Value::from("After")),
        ],
        "history reaches no one; the event before the add reaches the older destination only"
    );
    let _ = (before, after);
}

#[tokio::test]
async fn failed_attempt_is_retried_with_the_first_body() {
    let rx = Receiver::start(|n| (if n == 0 { 500 } else { 200 }, Duration::ZERO)).await;
    let m = mock(config()).await;
    m.add_destination(snapshot("snap", rx.url("/"), &["customer.created"]))
        .unwrap();
    let id = create_customer(&m, "First");
    m.step(Duration::from_secs(1)).await.unwrap();
    assert_eq!(rx.requests().len(), 1);
    rename_customer(&m, &id, "Second");
    // The default schedule retries a minute after the first attempt.
    m.step(minutes(1)).await.unwrap();
    let got = rx.requests();
    assert_eq!(got.len(), 2);
    assert_eq!(got[1].body, got[0].body, "a retry sends the first body");
    assert_eq!(got[1].json()["data"]["object"]["name"], "First");
    let log = m.delivery_log();
    assert_eq!(outcomes(&log), [(1, failed(500)), (2, delivered())]);
    assert_eq!(log[0].body_seq, log[1].body_seq);
    assert_eq!(log[1].due, log[0].sent_at.plus(minutes(1)));
}

#[tokio::test]
async fn retry_is_due_on_the_simulated_schedule() {
    let rx = Receiver::start(|_| (500, Duration::ZERO)).await;
    let mut c = config();
    c.webhooks.retry_schedule = vec![minutes(30)];
    let m = mock(c).await;
    m.add_destination(snapshot("snap", rx.url("/"), &["*"]))
        .unwrap();
    create_customer(&m, "Ada");
    m.step(Duration::ZERO).await.unwrap();
    assert_eq!(rx.requests().len(), 1);
    m.step(minutes(29)).await.unwrap();
    assert_eq!(rx.requests().len(), 1, "the retry is not due yet");
    m.step(minutes(1)).await.unwrap();
    assert_eq!(rx.requests().len(), 2);
    // The last entry of the schedule repeats.
    m.step(minutes(30)).await.unwrap();
    assert_eq!(rx.requests().len(), 3);
}

#[tokio::test]
async fn unreachable_receiver_fails_and_does_not_hang() {
    // A port nothing listens on.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    // On Windows a refused connection to localhost takes about 2 s to report (the connect
    // is retried); the connect timeout makes it a fast connection failure on every OS. The
    // response timeout stays at its default.
    let mut c = config();
    c.webhooks.connect_timeout = Duration::from_millis(250);
    let m = mock(c).await;
    m.add_destination(snapshot(
        "closed",
        format!("http://127.0.0.1:{port}/"),
        &["*"],
    ))
    .unwrap();
    create_customer(&m, "Ada");
    let start = Instant::now();
    m.step(hours(1)).await.unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "step took {:?}",
        start.elapsed()
    );
    let log = m.delivery_log();
    assert!(!log.is_empty());
    for r in &log {
        // Which of the two depends on how the OS reports a closed port; both are fixed.
        assert!(
            matches!(&r.outcome, AttemptOutcome::Failed { status: None, reason }
                if reason == "connection failed" || reason == "timeout"),
            "{r:?}"
        );
    }
}

#[tokio::test]
async fn a_redirect_is_a_failure_and_is_not_followed() {
    let target = Receiver::ok().await;
    let statuses = [301, 302, 303, 307, 308];
    let mut redirecting = Vec::new();
    for status in statuses {
        redirecting.push(Receiver::redirecting(status, target.url("/elsewhere")).await);
    }
    let m = mock(config()).await;
    for (status, rx) in statuses.iter().zip(&redirecting) {
        m.add_destination(snapshot(&format!("r{status}"), rx.url("/"), &["*"]))
            .unwrap();
    }
    create_customer(&m, "Ada");
    m.step(Duration::ZERO).await.unwrap();
    let got: Vec<AttemptOutcome> = m.delivery_log().into_iter().map(|r| r.outcome).collect();
    assert_eq!(got, statuses.map(failed));
    assert!(target.requests().is_empty(), "no redirect was followed");
    for rx in &redirecting {
        assert_eq!(rx.requests().len(), 1);
    }
}

#[tokio::test]
async fn a_step_dropped_mid_send_leaves_the_attempt_due() {
    // The first answer takes 2 s, within the default 30 s response timeout.
    let rx = Receiver::start(|n| {
        let delay = if n == 0 {
            Duration::from_secs(2)
        } else {
            Duration::ZERO
        };
        (200, delay)
    })
    .await;
    let m = mock(config()).await;
    m.add_destination(snapshot("snap", rx.url("/"), &["*"]))
        .unwrap();
    create_customer(&m, "Ada");
    let cut = tokio::time::timeout(Duration::from_millis(300), m.step(Duration::ZERO)).await;
    assert!(
        cut.is_err(),
        "the step was dropped while the attempt was out"
    );
    assert_eq!(rx.requests().len(), 1, "the attempt reached the receiver");
    assert!(
        m.delivery_log().is_empty(),
        "nothing is logged for the interrupted attempt"
    );
    let events = json(get(&m, "/v1/events").await).await;
    assert_eq!(events["data"][0]["pending_webhooks"], 1);
    // The next step sends it again, as attempt 1, at its own due time.
    m.step(Duration::ZERO).await.unwrap();
    let log = m.delivery_log();
    assert_eq!(outcomes(&log), [(1, delivered())]);
    assert_eq!(log[0].sent_at, log[0].due);
    let got = rx.requests();
    assert_eq!(got.len(), 2);
    assert_eq!(got[1].body, got[0].body, "the body rendered first is sent");
    let events = json(get(&m, "/v1/events").await).await;
    assert_eq!(events["data"][0]["pending_webhooks"], 0);
}

fn wall(speed: f64) -> Config {
    let mut c = config();
    c.clock.mode = ClockMode::Wall;
    c.clock.speed = speed;
    c
}

#[tokio::test]
async fn wall_mode_delivers_without_a_step() {
    let rx = Receiver::ok().await;
    // 5 simulated seconds after the event: 5 ms of real time at this speed.
    let mut c = wall(1000.0);
    c.webhooks.delivery_delay = Distribution::Fixed { ms: 5_000 };
    let m = mock(c).await;
    m.add_destination(snapshot("snap", rx.url("/"), &["*"]))
        .unwrap();
    create_customer(&m, "Ada");
    assert!(
        eventually(Duration::from_secs(5), || m.delivery_log().len() == 1).await,
        "delivered within 5 s of real time"
    );
    let log = m.delivery_log();
    assert_eq!(outcomes(&log), [(1, delivered())]);
    assert!(log[0].sent_at >= log[0].due);
    assert_eq!(rx.requests().len(), 1);
}

#[tokio::test]
async fn wall_mode_retries_until_the_mock_is_dropped() {
    let rx = Receiver::start(|_| (500, Duration::ZERO)).await;
    // A one-minute retry is 60 ms of real time at this speed.
    let mut c = wall(1000.0);
    c.webhooks.retry_schedule = vec![minutes(1)];
    let m = mock(c).await;
    m.add_destination(snapshot("snap", rx.url("/"), &["*"]))
        .unwrap();
    create_customer(&m, "Ada");
    assert!(eventually(Duration::from_secs(5), || rx.requests().len() >= 3).await);
    drop(m);
    // Let an attempt already out arrive, then nothing more may.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let after_drop = rx.requests().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        rx.requests().len(),
        after_drop,
        "the driver stopped with the mock"
    );
}

#[tokio::test]
async fn slow_receiver_times_out_and_is_retried() {
    let rx = Receiver::start(|n| {
        let delay = if n == 0 {
            Duration::from_secs(2)
        } else {
            Duration::ZERO
        };
        (200, delay)
    })
    .await;
    let mut c = config();
    c.webhooks.response_timeout = Duration::from_millis(200);
    let m = mock(c).await;
    m.add_destination(snapshot("slow", rx.url("/"), &["*"]))
        .unwrap();
    create_customer(&m, "Ada");
    let start = Instant::now();
    m.step(Duration::ZERO).await.unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    m.step(minutes(1)).await.unwrap();
    let log = m.delivery_log();
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        matches!(&log[0].outcome, AttemptOutcome::Failed { status: None, reason } if reason == "timeout"),
        "{log:?}"
    );
    assert_eq!(log[1].outcome, delivered());
    assert_eq!(rx.requests().len(), 2);
}

#[tokio::test]
async fn pending_webhooks_counts_undelivered_matching_destinations() {
    let ok = Receiver::ok().await;
    let refuses = Receiver::start(|_| (500, Duration::ZERO)).await;
    let m = mock(config()).await;
    m.add_destination(snapshot("ok", ok.url("/"), &["customer.created"]))
        .unwrap();
    m.add_destination(snapshot("refuses", refuses.url("/"), &["*"]))
        .unwrap();
    // Neither matches customer.created as a snapshot.
    m.add_destination(snapshot("other", ok.url("/other"), &["product.created"]))
        .unwrap();
    m.add_destination(thin("thin", ok.url("/thin"), &["v1.customer.created"]))
        .unwrap();
    create_customer(&m, "Ada");
    let pending = |body: Value| body["data"][0]["pending_webhooks"].clone();
    assert_eq!(pending(json(get(&m, "/v1/events").await).await), 2);
    let listed = |q: &'static str| {
        let m = &m;
        async move {
            json(get(m, &format!("/v1/events?delivery_success={q}")).await).await["data"]
                .as_array()
                .unwrap()
                .len()
        }
    };
    assert_eq!(listed("false").await, 1);
    assert_eq!(listed("true").await, 0);
    m.step(Duration::from_secs(1)).await.unwrap();
    // `ok` delivered it; `refuses` has not.
    assert_eq!(pending(json(get(&m, "/v1/events").await).await), 1);
    assert_eq!(listed("false").await, 1);
    assert_eq!(listed("true").await, 0);
    // Each body counted the destinations still pending when it was rendered.
    assert_eq!(ok.requests()[0].json()["pending_webhooks"], 2);
    assert_eq!(refuses.requests()[0].json()["pending_webhooks"], 1);
    // Once the refusing destination is removed, nothing is pending.
    m.remove_destination("refuses").unwrap();
    assert_eq!(pending(json(get(&m, "/v1/events").await).await), 0);
    assert_eq!(listed("true").await, 1);
    assert_eq!(listed("false").await, 0);
}

#[tokio::test]
async fn rotated_secret_signs_with_both_for_24_simulated_hours() {
    let rx = Receiver::ok().await;
    let m = mock(config()).await;
    m.add_destination(snapshot("snap", rx.url("/"), &["*"]))
        .unwrap();
    m.rotate_secret("snap", "whsec_test_new".to_string())
        .unwrap();
    create_customer(&m, "Ada");
    m.step(Duration::ZERO).await.unwrap();
    let r = &rx.requests()[0];
    let sig = r.header("stripe-signature");
    assert_eq!(sig.matches("v1=").count(), 2, "{sig}");
    for secret in [SECRET, "whsec_test_new"] {
        assert!(
            verify_signature(secret, sig, &r.body, TOLERANCE, real_now()),
            "{secret}"
        );
    }
    m.step(hours(23)).await.unwrap();
    create_customer(&m, "Bea");
    m.step(Duration::ZERO).await.unwrap();
    let r = &rx.requests()[1];
    assert_eq!(r.header("stripe-signature").matches("v1=").count(), 2);
    m.step(hours(1)).await.unwrap();
    create_customer(&m, "Cy");
    m.step(Duration::ZERO).await.unwrap();
    let r = &rx.requests()[2];
    let sig = r.header("stripe-signature");
    assert_eq!(sig.matches("v1=").count(), 1, "{sig}");
    assert!(verify_signature(
        "whsec_test_new",
        sig,
        &r.body,
        TOLERANCE,
        real_now()
    ));
    assert!(!verify_signature(
        SECRET,
        sig,
        &r.body,
        TOLERANCE,
        real_now()
    ));
    // The signature's `t` is real time, outside any tolerance of a long-past one.
    assert!(!verify_signature(
        "whsec_test_new",
        sig,
        &r.body,
        TOLERANCE,
        real_now() + 3600
    ));
}

#[tokio::test]
async fn abandoned_after_max_retry_duration() {
    let rx = Receiver::start(|_| (503, Duration::ZERO)).await;
    let mut c = config();
    c.webhooks.retry_schedule = vec![hours(1)];
    c.webhooks.max_retry_duration = hours(3);
    let m = mock(c).await;
    m.add_destination(snapshot("snap", rx.url("/"), &["*"]))
        .unwrap();
    create_customer(&m, "Ada");
    m.step(hours(10)).await.unwrap();
    let log = m.delivery_log();
    assert_eq!(
        outcomes(&log),
        [
            (1, failed(503)),
            (2, failed(503)),
            (3, failed(503)),
            (4, failed(503)),
            (4, AttemptOutcome::AbandonedAfterRetries),
        ]
    );
    let first = log[0].due;
    for (i, r) in log.iter().take(4).enumerate() {
        assert_eq!(r.due, first.plus(hours(i as u64)));
    }
    assert_eq!(rx.requests().len(), 4);
    // Abandoned is still pending: it was never delivered.
    let events = json(get(&m, "/v1/events").await).await;
    assert_eq!(events["data"][0]["pending_webhooks"], 1);
}

#[tokio::test]
async fn removed_destination_gets_nothing_more() {
    let rx = Receiver::start(|_| (500, Duration::ZERO)).await;
    let m = mock(config()).await;
    m.add_destination(snapshot("snap", rx.url("/"), &["*"]))
        .unwrap();
    create_customer(&m, "Ada");
    m.step(Duration::ZERO).await.unwrap();
    assert_eq!(rx.requests().len(), 1);
    m.remove_destination("snap").unwrap();
    create_customer(&m, "Bea");
    m.step(hours(12)).await.unwrap();
    assert_eq!(rx.requests().len(), 1, "no retry and no new event");
    assert_eq!(m.delivery_log().len(), 1);
    assert!(matches!(
        m.remove_destination("snap"),
        Err(ductkit_stripe_mock::MockError::Config { .. })
    ));
}

#[tokio::test]
async fn attempts_are_sent_in_due_order_within_one_step() {
    let first = Receiver::start(|n| (if n == 0 { 500 } else { 200 }, Duration::ZERO)).await;
    let second = Receiver::ok().await;
    let mut c = config();
    c.rates.create_customer = 12.0;
    c.webhooks.retry_schedule = vec![minutes(10)];
    c.webhooks.delivery_delay = Distribution::Lognormal {
        median_ms: 60_000,
        p99_ms: 600_000,
        max_ms: 900_000,
    };
    c.destinations
        .push(snapshot("first", first.url("/"), &["*"]));
    c.destinations
        .push(thin("second", second.url("/"), &["v1.customer.created"]));
    let m = mock(c).await;
    let start = m.now();
    m.step(hours(2)).await.unwrap();
    let end = m.now();
    let log = m.delivery_log();
    let timeline = m.event_timeline();
    assert!(timeline.len() >= 5, "{} events", timeline.len());
    let rank = |r: &DeliveryRecord| if r.destination == "first" { 0 } else { 1 };
    let ordinal = |r: &DeliveryRecord| {
        timeline
            .iter()
            .position(|e| e.id == r.event_id || e.thin_id.as_deref() == Some(&r.event_id))
            .unwrap()
    };
    for r in &log {
        assert_eq!(r.sent_at, r.due, "sent when the clock reached it: {r:?}");
        assert!(r.due >= start && r.due <= end);
    }
    let keys: Vec<(SimTime, usize, usize)> =
        log.iter().map(|r| (r.due, rank(r), ordinal(r))).collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted, "the log is in due order");
    // The retry is sent at its own due time, between later first attempts.
    let retry = log.iter().position(|r| r.attempt == 2).expect("a retry");
    assert_eq!(log[retry].due, log[0].sent_at.plus(minutes(10)));
    assert!(
        log[retry + 1..].iter().any(|r| r.attempt == 1),
        "first attempts follow the retry: {log:?}"
    );
    // The receivers saw the attempts in log order.
    let firsts: Vec<Vec<u8>> = first.requests().into_iter().map(|r| r.body).collect();
    assert_eq!(firsts.len(), log.iter().filter(|r| rank(r) == 0).count());
    assert!(
        firsts[1..].contains(&firsts[0]),
        "the refused body was sent again"
    );
    assert!(m.validation_failures().is_empty());
}

#[tokio::test]
async fn delivery_is_reproducible() {
    async fn run() -> (Vec<DeliveryRecord>, Vec<Vec<u8>>) {
        let rx = Receiver::start(|n| (if n % 3 == 0 { 500 } else { 200 }, Duration::ZERO)).await;
        let mut c = config();
        c.rates.create_customer = 6.0;
        c.rates.update_customer = 6.0;
        c.webhooks.delivery_delay = Distribution::Lognormal {
            median_ms: 300,
            p99_ms: 10_000,
            max_ms: 60_000,
        };
        c.destinations.push(snapshot("snap", rx.url("/"), &["*"]));
        c.destinations.push(DestinationConfig {
            enabled_events: thin_event_types(),
            ..thin("thin", rx.url("/thin"), &[])
        });
        let m = mock(c).await;
        m.step(hours(3)).await.unwrap();
        let bodies = rx
            .requests()
            .into_iter()
            .filter(|r| r.path == "/thin")
            .map(|r| r.body)
            .collect();
        (m.delivery_log(), bodies)
    }
    let (a, a_bodies) = run().await;
    let (b, b_bodies) = run().await;
    assert!(a.len() > 5, "{a:?}");
    assert!(a.iter().any(|r| r.attempt > 1), "some attempt was retried");
    assert_eq!(a, b);
    assert_eq!(a_bodies, b_bodies);
}

/// Each destination draws its delivery delays from its own stream: adding a second
/// destination leaves the first's first-attempt times as they were (spec 6, independent
/// streams).
#[tokio::test]
async fn adding_a_destination_leaves_another_destinations_delays_unchanged() {
    async fn first_attempts(with_second: bool) -> Vec<(String, SimTime)> {
        let rx = Receiver::ok().await;
        let mut c = config();
        c.rates.create_customer = 12.0;
        c.rates.update_customer = 6.0;
        c.webhooks.delivery_delay = Distribution::Lognormal {
            median_ms: 300,
            p99_ms: 10_000,
            max_ms: 60_000,
        };
        c.destinations
            .push(snapshot("first", rx.url("/first"), &["*"]));
        if with_second {
            c.destinations
                .push(snapshot("second", rx.url("/second"), &["*"]));
        }
        let m = mock(c).await;
        m.step(hours(2)).await.unwrap();
        let log = m.delivery_log();
        if with_second {
            assert!(log.iter().any(|r| r.destination == "second"));
        }
        log.into_iter()
            .filter(|r| r.destination == "first" && r.attempt == 1)
            .map(|r| (r.event_id, r.due))
            .collect()
    }
    let alone = first_attempts(false).await;
    let beside = first_attempts(true).await;
    assert!(alone.len() > 5, "{alone:?}");
    assert_eq!(alone, beside);
}
