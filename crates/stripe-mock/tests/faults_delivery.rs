//! Webhook faults (spec 10): duplicates, the reorder window, outages, automatic disabling,
//! signature skew and invalid signatures.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{Received, Receiver, get, json, mock, real_now};
use ductkit_stripe_mock::{
    AccountId, ApiVersion, AttemptOutcome, ClockSkew, Config, DeliveryRecord, DestinationConfig,
    DisableAfter, Distribution, FaultKind, FaultRecord, Flow, LateTail, MAX_CLOCK_SKEW,
    MAX_DISABLE_WITHIN, MAX_REORDER_WINDOW, MAX_SIGNATURE_TOLERANCE, MockError, MockStripe,
    PayloadFormat, WebhookFaults, verify_signature,
};

const SECRET: &str = "whsec_test_one";
const TOLERANCE: Duration = Duration::from_secs(300);
const SEC: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(86_400);

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

fn snapshot(name: &str, url: String) -> DestinationConfig {
    DestinationConfig {
        name: name.to_string(),
        url,
        payload: PayloadFormat::Snapshot,
        enabled_events: vec!["*".to_string()],
        secret: SECRET.to_string(),
        api_version: None,
        connect: false,
        events_from: Vec::new(),
    }
}

fn thin(name: &str, url: String) -> DestinationConfig {
    DestinationConfig {
        payload: PayloadFormat::Thin,
        enabled_events: vec![
            "v1.customer.created".to_string(),
            "v1.customer.deleted".to_string(),
        ],
        ..snapshot(name, url)
    }
}

fn customer_in(m: &MockStripe, scope: &AccountId, name: &str) -> String {
    m.run(
        scope,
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

fn customer(m: &MockStripe, name: &str) -> String {
    customer_in(m, &m.platform(), name)
}

fn delivered() -> AttemptOutcome {
    AttemptOutcome::Delivered { status: 200 }
}

fn outage() -> AttemptOutcome {
    AttemptOutcome::Failed {
        status: None,
        reason: "outage".to_string(),
    }
}

/// The destination a fault record names: its detail starts `destination <name>` followed by
/// `,` or `:`.
fn dest_of(r: &FaultRecord) -> &str {
    let rest = r
        .detail
        .strip_prefix("destination ")
        .unwrap_or_else(|| panic!("no destination in {r:?}"));
    let end = rest.find([',', ':']).expect("a destination name ends");
    &rest[..end]
}

fn of_kind(log: &[FaultRecord], kind: FaultKind) -> Vec<FaultRecord> {
    log.iter().filter(|r| r.kind == kind).cloned().collect()
}

/// The `t` of a `Stripe-Signature` header.
fn t_of(sig: &str) -> i64 {
    sig.split(',')
        .find_map(|p| p.strip_prefix("t="))
        .expect("a t")
        .parse()
        .expect("t is an integer")
}

fn verifies(r: &Received, tolerance: Duration) -> bool {
    verify_signature(
        SECRET,
        r.header("stripe-signature"),
        &r.body,
        tolerance,
        real_now(),
    )
}

#[tokio::test]
async fn duplicates_arrive_twice_with_the_same_event_id() {
    let rx = Receiver::ok().await;
    let mut c = config();
    c.webhooks.delivery_delay = Distribution::Fixed { ms: 2_000 };
    c.webhooks.faults.duplicate_probability = 1.0;
    c.destinations.push(snapshot("snap", rx.url("/snap")));
    c.destinations.push(thin("thin", rx.url("/thin")));
    let m = mock(c).await;
    customer(&m, "Ada");
    // Recorded by the call that created the event.
    let dups = of_kind(&m.fault_log(), FaultKind::Duplicate);
    assert_eq!(dups.len(), 2, "{dups:?}");
    m.step(10 * SEC).await.unwrap();
    let got = rx.requests();
    assert_eq!(got.len(), 4, "{got:?}");
    let event = &m.event_timeline()[0];
    for (path, id) in [
        ("/snap", event.id.clone()),
        ("/thin", event.thin_id.clone().unwrap()),
    ] {
        let mine: Vec<&Received> = got.iter().filter(|r| r.path == path).collect();
        assert_eq!(mine.len(), 2, "{path}");
        for r in &mine {
            assert_eq!(r.json()["id"], id.as_str());
            assert!(verifies(r, TOLERANCE));
        }
        assert_eq!(mine[0].body, mine[1].body, "a duplicate is the same body");
    }
    let log = m.delivery_log();
    for (dest, id) in [
        ("snap", event.id.clone()),
        ("thin", event.thin_id.clone().unwrap()),
    ] {
        let recs: Vec<&DeliveryRecord> = log.iter().filter(|r| r.destination == dest).collect();
        assert_eq!(recs.len(), 2, "{dest}");
        assert!(!recs[0].duplicate && recs[1].duplicate, "{recs:?}");
        for r in &recs {
            assert_eq!(r.event_id, id);
            assert_eq!((r.attempt, &r.outcome), (1, &delivered()));
        }
        assert_eq!(recs[0].due, event.created.plus(2 * SEC));
        assert_eq!(
            recs[1].due,
            recs[0].due.plus(2 * SEC),
            "delivery_delay after the first"
        );
        assert!(dups.iter().any(|d| d.subject == id && dest_of(d) == dest));
    }
    // A duplicate is not another destination: nothing is pending.
    let events = json(get(&m, "/v1/events").await).await;
    assert_eq!(events["data"][0]["pending_webhooks"], 0);
    // A change applies to deliveries scheduled from then on.
    m.update_faults(|f| f.webhooks.duplicate_probability = 0.0)
        .unwrap();
    customer(&m, "Bea");
    m.step(10 * SEC).await.unwrap();
    assert_eq!(rx.requests().len(), 6);
    assert_eq!(of_kind(&m.fault_log(), FaultKind::Duplicate).len(), 2);
    assert!(m.validation_failures().is_empty());
}

#[tokio::test]
async fn reorder_window_can_deliver_deleted_before_created() {
    let rx = Receiver::ok().await;
    let mut c = config();
    c.webhooks.faults.reorder_window = 5 * SEC;
    c.destinations.push(snapshot("snap", rx.url("/")));
    let m = mock(c).await;
    let mut inverted_at = None;
    for i in 0..50 {
        let id = customer(&m, &format!("c{i}"));
        m.run(&m.platform(), Flow::DeleteCustomer { id: id.clone() })
            .unwrap();
        m.step(10 * SEC).await.unwrap();
        let timeline = m.event_timeline();
        let event = |ty: &str| {
            timeline
                .iter()
                .find(|e| e.ty == ty && e.object.as_ref().is_some_and(|o| o.id == id))
                .unwrap_or_else(|| panic!("no {ty} for {id}"))
                .clone()
        };
        let (created, deleted) = (event("customer.created"), event("customer.deleted"));
        let log = m.delivery_log();
        let first_success = |event_id: &str| {
            log.iter()
                .position(|r| r.event_id == event_id && r.outcome == delivered())
                .unwrap()
        };
        // Each first attempt is due within the window after its event.
        for e in [&created, &deleted] {
            let r = &log[first_success(&e.id)];
            assert!(
                r.due >= e.created && r.due <= e.created.plus(5 * SEC),
                "{r:?}"
            );
        }
        if first_success(&deleted.id) < first_success(&created.id) {
            inverted_at = Some(i);
            break;
        }
    }
    let i = inverted_at.expect("the delete was delivered before the create within 50 tries");
    // The log's order is the receiver's.
    let names: Vec<String> = rx
        .requests()
        .iter()
        .map(|r| r.json()["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names.len(), 2 * (i + 1));
    assert_eq!(names[names.len() - 2], "customer.deleted");
    // Each delivery whose jitter is not zero is logged.
    let jittered = m
        .delivery_log()
        .iter()
        .filter(|r| {
            let e = m
                .event_timeline()
                .into_iter()
                .find(|e| e.id == r.event_id)
                .unwrap();
            r.due > e.created
        })
        .count();
    assert!(jittered > 0);
    assert_eq!(of_kind(&m.fault_log(), FaultKind::Reorder).len(), jittered);
    assert!(m.validation_failures().is_empty());
}

#[tokio::test]
async fn outage_builds_a_backlog_that_floods_after_it_ends() {
    let rx = Receiver::ok().await;
    let mut c = config();
    c.webhooks.retry_schedule = vec![MINUTE];
    c.destinations.push(snapshot("snap", rx.url("/")));
    let m = mock(c).await;
    assert!(!m.destination_status("snap").unwrap().outage);
    m.start_outage("snap").unwrap();
    assert!(m.destination_status("snap").unwrap().outage);
    let names = ["Ada", "Bea", "Cy"];
    for name in names {
        customer(&m, name);
    }
    m.step(5 * MINUTE).await.unwrap();
    assert!(rx.requests().is_empty(), "nothing is sent during an outage");
    let log = m.delivery_log();
    // Every event's attempts at 0, 1, ..., 5 minutes failed.
    assert_eq!(log.len(), 18, "{log:?}");
    for r in &log {
        assert_eq!(r.outcome, outage(), "{r:?}");
    }
    assert_eq!(log.iter().map(|r| r.attempt).max(), Some(6));
    let outages = of_kind(&m.fault_log(), FaultKind::Outage);
    assert_eq!(outages.len(), 18);
    for (rec, r) in outages.iter().zip(&log) {
        assert_eq!((&rec.subject, rec.at), (&r.event_id, r.sent_at));
        assert_eq!(dest_of(rec), "snap");
    }
    // An outage is not a disabled destination: the view still says enabled.
    let endpoints = json(get(&m, "/v1/webhook_endpoints").await).await;
    assert_eq!(endpoints["data"][0]["status"], "enabled");
    m.end_outage("snap").unwrap();
    assert!(!m.destination_status("snap").unwrap().outage);
    // The retries keep their schedule: due a minute after the last failure.
    m.step(Duration::ZERO).await.unwrap();
    assert!(rx.requests().is_empty());
    m.step(MINUTE).await.unwrap();
    let got: Vec<String> = rx
        .requests()
        .iter()
        .map(|r| {
            r.json()["data"]["object"]["name"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(got, names, "the backlog arrives at once, in due order");
    let log = m.delivery_log();
    let flood = &log[18..];
    assert_eq!(flood.len(), 3);
    for r in flood {
        assert_eq!((r.attempt, &r.outcome), (7, &delivered()));
        assert_eq!(r.due, flood[0].due);
    }
    // Unknown names are refused.
    for r in [
        m.start_outage("nope"),
        m.end_outage("nope"),
        m.enable_destination("nope"),
    ] {
        assert!(matches!(r, Err(MockError::Config { .. })), "{r:?}");
    }
    assert!(matches!(
        m.destination_status("nope"),
        Err(MockError::Config { .. })
    ));
    assert!(m.validation_failures().is_empty());
}

#[tokio::test]
async fn destination_is_disabled_after_repeated_failures_and_can_be_re_enabled() {
    // The first three requests are refused, then every one is accepted.
    let rx = Receiver::start(|n| (if n < 3 { 500 } else { 200 }, Duration::ZERO)).await;
    let refuses = Receiver::start(|_| (500, Duration::ZERO)).await;
    let mut c = config();
    c.webhooks.retry_schedule = vec![MINUTE];
    c.webhooks.faults.disable_after = Some(DisableAfter {
        failures: 3,
        within: HOUR,
    });
    c.destinations.push(snapshot("snap", rx.url("/")));
    c.destinations.push(thin("thin", refuses.url("/")));
    let m = mock(c).await;
    customer(&m, "Ada");
    m.step(5 * MINUTE).await.unwrap();
    // Failed at 0, 1 and 2 minutes, then disabled: nothing at 3, 4 or 5.
    assert_eq!(rx.requests().len(), 3);
    assert_eq!(refuses.requests().len(), 3);
    for name in ["snap", "thin"] {
        assert!(m.destination_status(name).unwrap().disabled, "{name}");
    }
    let disabled = of_kind(&m.fault_log(), FaultKind::Disabled);
    assert_eq!(disabled.len(), 2, "{disabled:?}");
    let log = m.delivery_log();
    let third = log
        .iter()
        .filter(|r| r.destination == "snap")
        .nth(2)
        .unwrap();
    let rec = disabled.iter().find(|r| dest_of(r) == "snap").unwrap();
    assert_eq!((&rec.subject, rec.at), (&third.event_id, third.sent_at));
    // Both views say so.
    let endpoints = json(get(&m, "/v1/webhook_endpoints").await).await;
    assert_eq!(endpoints["data"][0]["status"], "disabled");
    let id = endpoints["data"][0]["id"].as_str().unwrap().to_string();
    let one = json(get(&m, &format!("/v1/webhook_endpoints/{id}")).await).await;
    assert_eq!(one["status"], "disabled");
    let thin_view = json(get(&m, "/v2/core/event_destinations").await).await;
    assert_eq!(thin_view["data"][0]["status"], "disabled");
    // An event created while disabled is never delivered to it.
    customer(&m, "Bea");
    m.step(HOUR).await.unwrap();
    assert_eq!(rx.requests().len(), 3);
    m.enable_destination("snap").unwrap();
    assert!(!m.destination_status("snap").unwrap().disabled);
    let endpoints = json(get(&m, "/v1/webhook_endpoints").await).await;
    assert_eq!(endpoints["data"][0]["status"], "enabled");
    // The retry held while disabled is due again at once.
    m.step(Duration::ZERO).await.unwrap();
    customer(&m, "Cy");
    m.step(Duration::ZERO).await.unwrap();
    let got: Vec<String> = rx
        .requests()
        .iter()
        .map(|r| {
            r.json()["data"]["object"]["name"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(got, ["Ada", "Ada", "Ada", "Ada", "Cy"]);
    let snap: Vec<(u32, AttemptOutcome)> = m
        .delivery_log()
        .into_iter()
        .filter(|r| r.destination == "snap")
        .map(|r| (r.attempt, r.outcome))
        .collect();
    assert_eq!(snap[3], (4, delivered()));
    assert_eq!(snap[4], (1, delivered()));
    assert_eq!(of_kind(&m.fault_log(), FaultKind::Disabled).len(), 2);
    let thin_view = json(get(&m, "/v2/core/event_destinations").await).await;
    assert_eq!(thin_view["data"][0]["status"], "disabled");
    assert!(m.validation_failures().is_empty());

    // Without `disable_after`, a destination that keeps failing is never disabled.
    let refuses = Receiver::start(|_| (500, Duration::ZERO)).await;
    let mut c = config();
    c.webhooks.retry_schedule = vec![MINUTE];
    c.destinations.push(snapshot("snap", refuses.url("/")));
    let m = mock(c).await;
    customer(&m, "Ada");
    m.step(30 * MINUTE).await.unwrap();
    assert_eq!(refuses.requests().len(), 31);
    assert!(!m.destination_status("snap").unwrap().disabled);
    assert!(m.fault_log().is_empty());
}

/// Two mocks of one seed, one with `faults` on: each request each received, the clean one
/// first.
async fn clean_and_faulty(faults: WebhookFaults) -> (Vec<Received>, Vec<Received>, MockStripe) {
    let mut runs = Vec::new();
    for f in [WebhookFaults::default(), faults] {
        let rx = Receiver::ok().await;
        let mut c = config();
        c.webhooks.faults = f;
        c.destinations.push(snapshot("snap", rx.url("/snap")));
        c.destinations.push(thin("thin", rx.url("/thin")));
        let m = mock(c).await;
        customer(&m, "Ada");
        m.step(Duration::ZERO).await.unwrap();
        assert!(m.validation_failures().is_empty());
        runs.push((rx.requests(), m));
    }
    let (faulty, m) = runs.pop().unwrap();
    let (clean, _) = runs.pop().unwrap();
    assert_eq!(clean.len(), 2);
    assert_eq!(faulty.len(), 2);
    (clean, faulty, m)
}

#[tokio::test]
async fn skewed_timestamp_fails_verification_with_default_tolerance() {
    let (clean, faulty, m) = clean_and_faulty(WebhookFaults {
        clock_skew: ClockSkew {
            probability: 1.0,
            max: HOUR,
        },
        ..WebhookFaults::default()
    })
    .await;
    for (c, f) in clean.iter().zip(&faulty) {
        assert_eq!(c.path, f.path);
        assert_eq!(c.body, f.body, "the body is unchanged");
        assert!(verifies(c, TOLERANCE), "signed normally, it verifies");
        assert!(!verifies(f, TOLERANCE), "{}", f.path);
        // Only the time is wrong: with no age check it verifies.
        assert!(verifies(f, Duration::ZERO));
        let age = real_now() - t_of(f.header("stripe-signature"));
        assert!(age > 300 && age <= 3600 + 60, "t is {age} s old");
    }
    let skews = of_kind(&m.fault_log(), FaultKind::SignatureSkew);
    assert_eq!(skews.len(), 2);
    let dests: BTreeSet<&str> = skews.iter().map(dest_of).collect();
    assert_eq!(dests, BTreeSet::from(["snap", "thin"]));
}

#[tokio::test]
async fn invalid_signature_fails_verification() {
    let (clean, faulty, m) = clean_and_faulty(WebhookFaults {
        invalid_signature_probability: 1.0,
        ..WebhookFaults::default()
    })
    .await;
    for (c, f) in clean.iter().zip(&faulty) {
        assert_eq!(c.body, f.body, "the body is unchanged");
        assert!(verifies(c, TOLERANCE));
        assert!(!verifies(f, TOLERANCE), "{}", f.path);
        assert!(
            !verifies(f, Duration::ZERO),
            "the v1 is wrong, not the time"
        );
        let age = real_now() - t_of(f.header("stripe-signature"));
        assert!((0..60).contains(&age), "t is the true time: {age} s old");
        assert_eq!(f.header("stripe-signature").matches("v1=").count(), 1);
    }
    assert_eq!(
        of_kind(&m.fault_log(), FaultKind::InvalidSignature).len(),
        2
    );
}

/// Signature faults are drawn per attempt: a consumer that refuses a skewed attempt gets a
/// clean retry that verifies.
#[tokio::test]
async fn a_skewed_attempt_is_followed_by_a_retry_that_verifies() {
    let rx = Receiver::judging(|r| if verifies(r, TOLERANCE) { 200 } else { 400 }).await;
    let mut c = config();
    c.webhooks.retry_schedule = vec![MINUTE];
    c.webhooks.faults.clock_skew = ClockSkew {
        probability: 0.5,
        max: HOUR,
    };
    c.destinations.push(snapshot("snap", rx.url("/")));
    let m = mock(c).await;
    for i in 0..10 {
        customer(&m, &format!("c{i}"));
    }
    m.step(15 * MINUTE).await.unwrap();
    let log = m.delivery_log();
    let refused = |r: &DeliveryRecord| {
        r.outcome
            == AttemptOutcome::Failed {
                status: Some(400),
                reason: "status 400".to_string(),
            }
    };
    let timeline = m.event_timeline();
    for e in &timeline {
        let mine: Vec<&DeliveryRecord> = log.iter().filter(|r| r.event_id == e.id).collect();
        assert_eq!(mine.last().unwrap().outcome, delivered(), "{mine:?}");
        assert!(mine[..mine.len() - 1].iter().all(|r| refused(r)));
    }
    assert!(
        timeline.iter().any(|e| log
            .iter()
            .any(|r| r.event_id == e.id && r.attempt == 1 && refused(r))),
        "some first attempt was skewed and refused"
    );
    let skews = of_kind(&m.fault_log(), FaultKind::SignatureSkew);
    assert_eq!(skews.len(), log.iter().filter(|r| refused(r)).count());
    assert!(m.validation_failures().is_empty());
}

#[tokio::test]
async fn each_firing_is_in_the_fault_log() {
    async fn run() -> (Vec<FaultRecord>, Vec<DeliveryRecord>, MockStripe) {
        let rx = Receiver::ok().await;
        let mut c = config();
        c.webhooks.retry_schedule = vec![MINUTE];
        c.webhooks.faults = WebhookFaults {
            duplicate_probability: 1.0,
            reorder_window: 5 * SEC,
            disable_after: Some(DisableAfter {
                failures: 4,
                within: HOUR,
            }),
            clock_skew: ClockSkew {
                probability: 1.0,
                max: HOUR,
            },
            invalid_signature_probability: 1.0,
        };
        c.destinations.push(snapshot("snap", rx.url("/")));
        let m = mock(c).await;
        customer(&m, "Ada");
        // Present as soon as the creating call returns.
        let log = m.fault_log();
        assert_eq!(of_kind(&log, FaultKind::Duplicate).len(), 1, "{log:?}");
        m.step(MINUTE).await.unwrap();
        m.start_outage("snap").unwrap();
        customer(&m, "Bea");
        m.step(10 * MINUTE).await.unwrap();
        (m.fault_log(), m.delivery_log(), m)
    }
    let (faults, deliveries, m) = run().await;
    let timeline = m.event_timeline();
    assert_eq!(timeline.len(), 2);
    let sent: Vec<&DeliveryRecord> = deliveries
        .iter()
        .filter(|r| r.outcome == delivered())
        .collect();
    let outages: Vec<&DeliveryRecord> = deliveries
        .iter()
        .filter(|r| r.outcome == outage())
        .collect();
    // Ada's two deliveries were sent; Bea's two failed in the outage, two attempts each,
    // and the fourth failure disabled the destination.
    assert_eq!(sent.len(), 2);
    assert_eq!(outages.len(), 4, "{deliveries:?}");
    assert_eq!(of_kind(&faults, FaultKind::Duplicate).len(), 2);
    let jittered = deliveries
        .iter()
        .filter(|r| r.attempt == 1 && !r.duplicate)
        .filter(|r| {
            let e = timeline.iter().find(|e| e.id == r.event_id).unwrap();
            r.due > e.created
        })
        .count();
    assert!(jittered > 0);
    assert_eq!(of_kind(&faults, FaultKind::Reorder).len(), jittered);
    for kind in [FaultKind::SignatureSkew, FaultKind::InvalidSignature] {
        let recs = of_kind(&faults, kind);
        assert_eq!(recs.len(), sent.len(), "{kind:?}");
        for (rec, r) in recs.iter().zip(&sent) {
            assert_eq!((&rec.subject, rec.at), (&r.event_id, r.sent_at));
        }
    }
    let outage_recs = of_kind(&faults, FaultKind::Outage);
    assert_eq!(outage_recs.len(), outages.len());
    for (rec, r) in outage_recs.iter().zip(&outages) {
        assert_eq!((&rec.subject, rec.at), (&r.event_id, r.sent_at));
    }
    let disabled = of_kind(&faults, FaultKind::Disabled);
    assert_eq!(disabled.len(), 1);
    assert_eq!(disabled[0].at, outages[3].sent_at);
    for r in &faults {
        assert_eq!(dest_of(r), "snap", "{r:?}");
        assert!(timeline.iter().any(|e| e.id == r.subject), "{r:?}");
    }
    assert!(faults.windows(2).all(|w| w[0].at <= w[1].at));
    // The same run logs the same.
    let (again, again_deliveries, _) = run().await;
    assert_eq!(faults, again);
    assert_eq!(deliveries, again_deliveries);
    assert!(m.validation_failures().is_empty());
}

/// A record's identity for comparing runs.
type Firing = (String, String, String);

fn firings(log: &[FaultRecord], keep: impl Fn(&FaultRecord) -> bool) -> BTreeSet<Firing> {
    log.iter()
        .filter(|r| keep(r))
        .map(|r| (format!("{:?}", r.kind), r.subject.clone(), r.detail.clone()))
        .collect()
}

fn webhook_kinds(r: &FaultRecord) -> bool {
    matches!(
        r.kind,
        FaultKind::Duplicate
            | FaultKind::Reorder
            | FaultKind::SignatureSkew
            | FaultKind::InvalidSignature
            | FaultKind::Outage
            | FaultKind::Disabled
    )
}

fn all_on() -> WebhookFaults {
    WebhookFaults {
        duplicate_probability: 0.3,
        reorder_window: 5 * SEC,
        disable_after: None,
        clock_skew: ClockSkew {
            probability: 0.3,
            max: HOUR,
        },
        invalid_signature_probability: 0.3,
    }
}

struct Scenario {
    faults: WebhookFaults,
    with_thin: bool,
    accounts: u32,
    request_faults: bool,
}

impl Scenario {
    fn base() -> Scenario {
        Scenario {
            faults: all_on(),
            with_thin: true,
            accounts: 0,
            request_faults: false,
        }
    }

    /// Runs it: 20 platform customers and 3 in each connected account, delivered to a
    /// snapshot destination taking connected accounts' events and a thin one taking both
    /// scopes'. Returns the fault log and the platform's event and thin IDs.
    async fn run(self) -> (Vec<FaultRecord>, BTreeSet<String>) {
        let rx = Receiver::ok().await;
        let mut c = config();
        c.accounts.initial = self.accounts;
        c.webhooks.faults = self.faults;
        if self.request_faults {
            c.api.faults.errors.p500 = 0.5;
            c.events.late_tail = Some(LateTail {
                probability: 0.5,
                min: MINUTE,
                max: 2 * MINUTE,
            });
        }
        c.destinations.push(DestinationConfig {
            connect: true,
            ..snapshot("a", rx.url("/a"))
        });
        if self.with_thin {
            c.destinations.push(DestinationConfig {
                events_from: vec!["@self".to_string(), "@accounts".to_string()],
                ..thin("b", rx.url("/b"))
            });
        }
        let m = mock(c).await;
        let platform = m.platform();
        for i in 0..20 {
            customer(&m, &format!("c{i}"));
            get(&m, "/v1/customers").await;
        }
        for a in m.accounts().iter().filter(|a| a.id != platform) {
            for i in 0..3 {
                customer_in(&m, &a.id, &format!("a{i}"));
            }
        }
        m.step(MINUTE).await.unwrap();
        assert!(m.validation_failures().is_empty());
        let ids = m
            .event_timeline()
            .into_iter()
            .filter(|e| e.scope == platform)
            .flat_map(|e| [Some(e.id), e.thin_id].into_iter().flatten())
            .collect();
        (m.fault_log(), ids)
    }
}

/// Each webhook fault draws from its own streams, keyed by the event's place in its scope,
/// the destination and the fault: turning one fault off, removing a destination or adding
/// another scope's activity leaves every other firing as it was, and the request and event
/// faults draw as without webhook faults.
#[tokio::test]
async fn webhook_fault_draws_are_independent() {
    let (base, _) = Scenario::base().run().await;
    for kind in [
        FaultKind::Duplicate,
        FaultKind::Reorder,
        FaultKind::SignatureSkew,
        FaultKind::InvalidSignature,
    ] {
        assert!(!of_kind(&base, kind).is_empty(), "{kind:?} fired");
    }
    let originals = |r: &FaultRecord| !r.detail.contains("duplicate delivery");
    // One fault off at a time.
    type Off = fn(&mut WebhookFaults);
    let offs: [(Off, FaultKind); 4] = [
        (|f| f.duplicate_probability = 0.0, FaultKind::Duplicate),
        (|f| f.reorder_window = Duration::ZERO, FaultKind::Reorder),
        (|f| f.clock_skew.probability = 0.0, FaultKind::SignatureSkew),
        (
            |f| f.invalid_signature_probability = 0.0,
            FaultKind::InvalidSignature,
        ),
    ];
    for (off, kind) in offs {
        let mut s = Scenario::base();
        off(&mut s.faults);
        let (log, _) = s.run().await;
        assert!(of_kind(&log, kind).is_empty(), "{kind:?}");
        let others = |r: &FaultRecord| r.kind != kind && originals(r);
        assert_eq!(
            firings(&base, others),
            firings(&log, others),
            "{kind:?} off"
        );
    }
    // Duplicates off removes the duplicates' own attempts only.
    // Another destination removed.
    let (alone, _) = Scenario {
        with_thin: false,
        ..Scenario::base()
    }
    .run()
    .await;
    let of_a = |r: &FaultRecord| dest_of(r) == "a";
    assert!(!firings(&alone, of_a).is_empty());
    assert_eq!(firings(&base, of_a), firings(&alone, of_a));
    // Another scope's activity, its events delivered to both destinations.
    let (busy, platform_ids) = Scenario {
        accounts: 1,
        ..Scenario::base()
    }
    .run()
    .await;
    let of_platform = |r: &FaultRecord| platform_ids.contains(&r.subject);
    assert!(
        busy.iter()
            .any(|r| webhook_kinds(r) && !platform_ids.contains(&r.subject)),
        "the account's deliveries drew faults too"
    );
    assert_eq!(firings(&base, of_platform), firings(&busy, of_platform));
    // Request and event faults draw the same with and without webhook faults.
    let (with, _) = Scenario {
        request_faults: true,
        ..Scenario::base()
    }
    .run()
    .await;
    let (without, _) = Scenario {
        request_faults: true,
        faults: WebhookFaults::default(),
        ..Scenario::base()
    }
    .run()
    .await;
    let others = |r: &FaultRecord| !webhook_kinds(r);
    assert!(of_kind(&with, FaultKind::Error500).len() > 2);
    assert!(!of_kind(&with, FaultKind::LateTail).is_empty());
    assert_eq!(firings(&with, others), firings(&without, others));
    // With every webhook fault at its default, nothing webhook is logged.
    assert!(!without.iter().any(webhook_kinds));
}

#[tokio::test]
async fn webhook_fault_settings_are_validated() {
    type Edit = fn(&mut WebhookFaults);
    let key_of = |r: Result<(), MockError>| match r {
        Err(MockError::Config { key, .. }) => key,
        other => panic!("expected a config error, got {other:?}"),
    };
    let skew = |probability, max| ClockSkew { probability, max };
    let cases: [(Edit, &str); 11] = [
        (
            |f| f.duplicate_probability = 1.5,
            "webhooks.duplicate_probability",
        ),
        (
            |f| f.duplicate_probability = f64::NAN,
            "webhooks.duplicate_probability",
        ),
        (
            |f| f.reorder_window = HOUR + Duration::from_millis(1),
            "webhooks.reorder_window",
        ),
        (
            |f| {
                f.disable_after = Some(DisableAfter {
                    failures: 0,
                    within: HOUR,
                })
            },
            "webhooks.disable_after.failures",
        ),
        (
            |f| {
                f.disable_after = Some(DisableAfter {
                    failures: 1,
                    within: Duration::ZERO,
                })
            },
            "webhooks.disable_after.within",
        ),
        (
            |f| {
                f.disable_after = Some(DisableAfter {
                    failures: 1,
                    within: 30 * DAY + SEC,
                })
            },
            "webhooks.disable_after.within",
        ),
        (
            |f| f.clock_skew.probability = -0.1,
            "webhooks.clock_skew.probability",
        ),
        // Not outside the default tolerance of 300 s.
        (
            |f| {
                f.clock_skew = ClockSkew {
                    probability: 0.1,
                    max: Duration::from_secs(300),
                }
            },
            "webhooks.clock_skew.max",
        ),
        (
            |f| {
                f.clock_skew = ClockSkew {
                    probability: 0.0,
                    max: DAY + SEC,
                }
            },
            "webhooks.clock_skew.max",
        ),
        (
            |f| f.invalid_signature_probability = 2.0,
            "webhooks.invalid_signature_probability",
        ),
        (
            |f| f.invalid_signature_probability = -1.0,
            "webhooks.invalid_signature_probability",
        ),
    ];
    assert_eq!(MAX_REORDER_WINDOW, HOUR);
    assert_eq!(MAX_DISABLE_WITHIN, 30 * DAY);
    assert_eq!(MAX_CLOCK_SKEW, DAY);
    assert_eq!(MAX_SIGNATURE_TOLERANCE, HOUR);
    let m = mock(config()).await;
    for (edit, key) in cases {
        let mut c = config();
        edit(&mut c.webhooks.faults);
        assert_eq!(key_of(c.validate()), key);
        assert!(matches!(
            MockStripe::start(c).await,
            Err(MockError::Config { .. })
        ));
        assert_eq!(key_of(m.update_faults(|f| edit(&mut f.webhooks))), key);
    }
    m.update_faults(|f| assert_eq!(f.webhooks, WebhookFaults::default()))
        .unwrap();
    // The tolerance: at least 1 s, at most an hour.
    for bad in [Duration::ZERO, Duration::from_millis(999), HOUR + SEC] {
        let mut c = config();
        c.webhooks.signature_tolerance = bad;
        assert_eq!(key_of(c.validate()), "webhooks.signature_tolerance");
    }
    // A larger tolerance needs a larger skew, at start and in an update.
    let mut c = config();
    c.webhooks.signature_tolerance = Duration::from_secs(600);
    c.webhooks.faults.clock_skew = skew(0.1, Duration::from_secs(600));
    assert_eq!(key_of(c.validate()), "webhooks.clock_skew.max");
    c.webhooks.faults.clock_skew = skew(0.1, Duration::from_secs(601));
    c.validate().unwrap();
    let wide = mock(c).await;
    assert_eq!(
        key_of(wide.update_faults(|f| f.webhooks.clock_skew.max = Duration::from_secs(599))),
        "webhooks.clock_skew.max"
    );
    // Defaults: every fault off, a tolerance of 5 minutes.
    assert_eq!(
        WebhookFaults::default(),
        WebhookFaults {
            duplicate_probability: 0.0,
            reorder_window: Duration::ZERO,
            disable_after: None,
            clock_skew: skew(0.0, Duration::ZERO),
            invalid_signature_probability: 0.0,
        }
    );
    assert_eq!(config().webhooks.signature_tolerance, TOLERANCE);
    // The edges are valid.
    let mut c = config();
    c.webhooks.signature_tolerance = HOUR;
    c.webhooks.faults = WebhookFaults {
        duplicate_probability: 1.0,
        reorder_window: MAX_REORDER_WINDOW,
        disable_after: Some(DisableAfter {
            failures: 1,
            within: MAX_DISABLE_WITHIN,
        }),
        clock_skew: skew(1.0, MAX_CLOCK_SKEW),
        invalid_signature_probability: 1.0,
    };
    c.validate().unwrap();
    let mut c = config();
    c.webhooks.faults.clock_skew = skew(1.0, TOLERANCE + SEC);
    c.validate().unwrap();
    // TOML: the keys sit in [webhooks], next to the delivery settings.
    let c = Config::from_toml_str(
        r#"
api_version = "2026-11-18.endive"

[webhooks]
retry_schedule = ["1m"]
signature_tolerance = "10m"
duplicate_probability = 0.01
reorder_window = "5s"
invalid_signature_probability = 0.02
disable_after = { failures = 5, within = "1h" }

[webhooks.clock_skew]
probability = 0.03
max = "2h"
"#,
    )
    .unwrap();
    assert_eq!(c.webhooks.retry_schedule, [MINUTE]);
    assert_eq!(c.webhooks.signature_tolerance, 10 * MINUTE);
    assert_eq!(
        c.webhooks.faults,
        WebhookFaults {
            duplicate_probability: 0.01,
            reorder_window: 5 * SEC,
            disable_after: Some(DisableAfter {
                failures: 5,
                within: HOUR,
            }),
            clock_skew: skew(0.03, 2 * HOUR),
            invalid_signature_probability: 0.02,
        }
    );
    let defaults =
        Config::from_toml_str("api_version = \"2026-11-18.endive\"\n[webhooks]\n").unwrap();
    assert_eq!(defaults.webhooks, config().webhooks);
    let v = "api_version = \"2026-11-18.endive\"\n";
    for (toml, key) in [
        ("[webhooks]\nnope = 1\n", "webhooks.nope"),
        (
            "[webhooks]\nreorder_window = \"soon\"\n",
            "webhooks.reorder_window",
        ),
        (
            "[webhooks]\nduplicate_probability = 1.5\n",
            "webhooks.duplicate_probability",
        ),
        (
            "[webhooks.disable_after]\nfailures = 1\nwithin = \"1h\"\nx = 1\n",
            "webhooks.disable_after.x",
        ),
        (
            "[webhooks.disable_after]\nfailures = 1\n",
            "webhooks.disable_after.within",
        ),
        (
            "[webhooks.clock_skew]\nprobability = 0.1\n",
            "webhooks.clock_skew.max",
        ),
        (
            "[webhooks.clock_skew]\nprobability = 0.1\nmax = \"5m\"\n",
            "webhooks.clock_skew.max",
        ),
        (
            "[webhooks]\nsignature_tolerance = \"0s\"\n",
            "webhooks.signature_tolerance",
        ),
    ] {
        match Config::from_toml_str(&format!("{v}{toml}")) {
            Err(MockError::Config { key: k, .. }) => assert_eq!(k, key, "{toml}"),
            other => panic!("{toml}: {other:?}"),
        }
    }
}
