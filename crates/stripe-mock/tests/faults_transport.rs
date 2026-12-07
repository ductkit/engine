//! The fault framework and the transport faults (spec 10): drawn errors by request ordinal,
//! rate limits, timeouts, resets, latency and the fault log.

mod common;

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use common::{KEY, eventually, get, get_with, json, mock};
use ductkit_stripe_mock::{
    ApiErrors, ApiFaults, ApiVersion, Config, Distribution, FaultKind, MAX_FAULT_WAIT, MockError,
    MockStripe, RateLimit,
};

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

/// A config with `p500` and every other fault off.
fn with_p500(p500: f64) -> Config {
    let mut c = config();
    c.api.faults.errors.p500 = p500;
    c
}

/// A client of this test binary's own: a client per request exhausts local ports on
/// Windows.
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new)
}

/// `GET /v1/customers` with the test key and `headers` (an `Authorization` among them
/// replaces the key); the client's error where no response came.
async fn try_get(m: &MockStripe, headers: &[(&str, &str)]) -> Result<reqwest::Response, String> {
    let mut req = client().get(format!("{}/v1/customers", m.api_url()));
    if !headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
    {
        req = req.bearer_auth(KEY);
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    req.send().await.map_err(|e| e.to_string())
}

/// The statuses of `n` requests in a row to `/v1/customers` with `headers`.
async fn statuses(m: &MockStripe, n: usize, headers: &[(&str, &str)]) -> Vec<u16> {
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(
            get_with(m, "/v1/customers", headers)
                .await
                .status()
                .as_u16(),
        );
    }
    out
}

/// The indices whose status is `status`.
fn indices(statuses: &[u16], status: u16) -> Vec<usize> {
    (0..statuses.len())
        .filter(|&i| statuses[i] == status)
        .collect()
}

fn header<'a>(r: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    r.headers().get(name).map(|v| v.to_str().unwrap())
}

/// A config with one connected account; returns it with the account's ID.
async fn connected_mock(c: Config) -> (MockStripe, String) {
    let mut c = c;
    c.accounts.initial = 1;
    let m = mock(c).await;
    let acct = m.accounts()[1].id.as_str().to_string();
    (m, acct)
}

#[tokio::test]
async fn same_request_sequence_gets_the_same_errors() {
    let a = mock(with_p500(0.2)).await;
    let b = mock(with_p500(0.2)).await;
    let sa = statuses(&a, 200, &[]).await;
    let sb = statuses(&b, 200, &[]).await;
    let failed = indices(&sa, 500);
    assert_eq!(failed, indices(&sb, 500));
    assert!(!failed.is_empty(), "no request failed");
    assert!(failed.len() < 200, "every request failed");
    // Every other request is answered.
    assert_eq!(indices(&sa, 200).len() + failed.len(), 200);
    // A different seed draws differently.
    let mut other = with_p500(0.2);
    other.seed = 8;
    let c = mock(other).await;
    assert_ne!(indices(&statuses(&c, 200, &[]).await, 500), failed);
}

#[tokio::test]
async fn turning_on_latency_does_not_change_which_requests_fail() {
    let a = mock(with_p500(0.2)).await;
    let mut slow = with_p500(0.2);
    slow.api.faults.latency = Some(Distribution::Lognormal {
        median_ms: 1,
        p99_ms: 3,
        max_ms: 3,
    });
    let b = mock(slow).await;
    let sa = statuses(&a, 200, &[]).await;
    let sb = statuses(&b, 200, &[]).await;
    assert_eq!(indices(&sa, 500), indices(&sb, 500));
    assert!(
        b.fault_log().iter().any(|r| r.kind == FaultKind::Latency),
        "latency fired"
    );
}

#[tokio::test]
async fn latency_delays_fault_errors_too_but_not_a_dropped_connection() {
    let mut c = with_p500(1.0);
    c.api.faults.latency = Some(Distribution::Fixed { ms: 300 });
    let m = mock(c).await;
    let start = Instant::now();
    let r = get(&m, "/v1/customers").await;
    assert_eq!(r.status(), 500);
    assert!(
        start.elapsed() >= Duration::from_millis(250),
        "{:?}",
        start.elapsed()
    );
    let kinds: Vec<FaultKind> = m.fault_log().iter().map(|r| r.kind).collect();
    assert_eq!(kinds, [FaultKind::Error500, FaultKind::Latency]);
    // A reset sends nothing, so no latency is drawn for it.
    m.update_faults(|f| {
        f.api.errors.p500 = 0.0;
        f.api.errors.reset = 1.0;
    })
    .unwrap();
    assert!(try_get(&m, &[]).await.is_err());
    let kinds: Vec<FaultKind> = m.fault_log().iter().map(|r| r.kind).collect();
    assert_eq!(kinds[2..], [FaultKind::Reset]);
}

#[tokio::test]
async fn a_disconnected_scope_is_account_invalid_and_draws_nothing() {
    let mut c = with_p500(1.0);
    c.api.faults.errors.reset = 0.0;
    let (m, acct) = connected_mock(c).await;
    m.disconnect_account(&m.accounts()[1].id).unwrap();
    m.force_rate_limit(Duration::from_secs(30));
    let r = get_with(&m, "/v1/customers", &[("Stripe-Account", acct.as_str())]).await;
    assert_eq!(r.status(), 403);
    assert_eq!(json(r).await["error"]["code"], "account_invalid");
    assert_eq!(m.fault_log(), Vec::new());
}

#[tokio::test]
async fn scopes_draw_independently() {
    let (a, _) = connected_mock(with_p500(0.2)).await;
    let (b, acct) = connected_mock(with_p500(0.2)).await;
    let alone = statuses(&a, 100, &[]).await;
    let mut platform = Vec::new();
    let mut connected = Vec::new();
    for _ in 0..100 {
        platform.push(get(&b, "/v1/customers").await.status().as_u16());
        connected.extend(statuses(&b, 2, &[("Stripe-Account", acct.as_str())]).await);
    }
    assert_eq!(indices(&platform, 500), indices(&alone, 500));
    // The connected scope has its own ordinals, so its own failures.
    assert!(!indices(&connected, 500).is_empty());
    assert_ne!(indices(&connected[..100], 500), indices(&alone, 500));
}

#[tokio::test]
async fn errors_carry_should_retry_and_request_id() {
    let m = mock(with_p500(1.0)).await;
    let r = get(&m, "/v1/customers").await;
    assert_eq!(r.status(), 500);
    assert_eq!(header(&r, "Stripe-Should-Retry"), Some("true"));
    assert_eq!(header(&r, "Retry-After"), None);
    let id = header(&r, "Request-Id").unwrap().to_string();
    assert!(id.starts_with("req_") && id.len() == 18, "{id}");
    let body = json(r).await;
    assert_eq!(body["error"]["type"], "api_error", "{body}");
    assert!(body["error"]["message"].is_string(), "{body}");
    // On /v2/ the error has the v2 shape: a code, no type.
    let r = get(&m, "/v2/core/events").await;
    assert_eq!(r.status(), 500);
    assert_eq!(header(&r, "Stripe-Should-Retry"), Some("true"));
    assert!(header(&r, "Request-Id").is_some());
    let body = json(r).await;
    assert_eq!(body["error"]["code"], "internal_server_error", "{body}");
    assert!(body["error"].get("type").is_none(), "{body}");

    m.update_faults(|f| {
        f.api.errors = ApiErrors {
            p503: 1.0,
            ..ApiErrors::default()
        }
    })
    .unwrap();
    let r = get(&m, "/v1/customers").await;
    assert_eq!(r.status(), 503);
    assert_eq!(header(&r, "Stripe-Should-Retry"), Some("true"));
    assert!(header(&r, "Request-Id").is_some());
    assert_eq!(json(r).await["error"]["type"], "api_error");
    let r = get(&m, "/v2/core/events").await;
    assert_eq!(r.status(), 503);
    assert_eq!(json(r).await["error"]["code"], "service_unavailable");
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn forced_storm_returns_429_with_retry_after() {
    let m = mock(config()).await;
    m.force_rate_limit(Duration::from_secs(30));
    let r = get(&m, "/v1/customers").await;
    assert_eq!(r.status(), 429);
    assert_eq!(header(&r, "Retry-After"), Some("1"));
    assert_eq!(header(&r, "Stripe-Should-Retry"), Some("true"));
    assert!(header(&r, "Request-Id").is_some());
    let body = json(r).await;
    assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
    assert_eq!(body["error"]["code"], "rate_limit", "{body}");
    let r = get(&m, "/v2/core/events").await;
    assert_eq!(r.status(), 429);
    assert_eq!(header(&r, "Retry-After"), Some("1"));
    assert_eq!(json(r).await["error"]["code"], "rate_limit");
}

#[tokio::test]
async fn a_storm_ends() {
    let m = mock(config()).await;
    m.force_rate_limit(Duration::from_millis(100));
    // Only a lower bound: well past the storm's end.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(get(&m, "/v1/customers").await.status(), 200);
}

#[tokio::test]
async fn a_storm_too_long_for_the_clock_storms_for_ever() {
    let m = mock(config()).await;
    m.force_rate_limit(Duration::MAX);
    assert_eq!(get(&m, "/v1/customers").await.status(), 429);
    // A shorter storm does not end it.
    m.force_rate_limit(Duration::from_millis(1));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(get(&m, "/v1/customers").await.status(), 429);
}

#[tokio::test]
async fn an_update_may_call_the_handle() {
    let m = mock(config()).await;
    m.update_faults(|f| {
        m.force_rate_limit(Duration::from_secs(30));
        f.api.errors.p500 = 1.0;
    })
    .unwrap();
    // The storm comes first.
    assert_eq!(get(&m, "/v1/customers").await.status(), 429);
}

#[tokio::test]
async fn bucket_is_per_scope_and_refuses_past_its_burst() {
    let mut c = config();
    c.api.faults.rate_limit = Some(RateLimit {
        requests_per_second: 1.0,
        burst: 3,
    });
    let (m, acct) = connected_mock(c).await;
    let s = statuses(&m, 10, &[]).await;
    // The bucket starts full; refilling 1 a second cannot keep up with 10 requests in a row.
    assert_eq!(s[..3], [200, 200, 200], "{s:?}");
    assert!(s.contains(&429), "{s:?}");
    let r = get(&m, "/v1/customers").await;
    if r.status() == 429 {
        assert_eq!(header(&r, "Retry-After"), Some("1"));
    }
    // Another scope has its own bucket.
    let r = get_with(&m, "/v1/customers", &[("Stripe-Account", acct.as_str())]).await;
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn reset_gives_no_response() {
    let m = mock(config()).await;
    assert_eq!(try_get(&m, &[]).await.unwrap().status(), 200);
    m.update_faults(|f| f.api.errors.reset = 1.0).unwrap();
    let start = Instant::now();
    let r = try_get(&m, &[]).await;
    assert!(r.is_err(), "a reset answered {:?}", r.map(|r| r.status()));
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "a reset is at once"
    );
    // The same client goes on working.
    m.update_faults(|f| f.api.errors.reset = 0.0).unwrap();
    assert_eq!(try_get(&m, &[]).await.unwrap().status(), 200);
    assert_eq!(try_get(&m, &[]).await.unwrap().status(), 200);
    let log = m.fault_log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].kind, FaultKind::Reset);
}

#[tokio::test]
async fn timeout_hangs_about_timeout_hold_then_drops() {
    let mut c = config();
    c.api.faults.errors.timeout = 1.0;
    c.api.faults.timeout_hold = Duration::from_millis(200);
    let m = mock(c).await;
    let start = Instant::now();
    let r = try_get(&m, &[]).await;
    let held = start.elapsed();
    assert!(r.is_err(), "a timeout answered {:?}", r.map(|r| r.status()));
    assert!(held >= Duration::from_millis(150), "dropped after {held:?}");
    let log = m.fault_log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].kind, FaultKind::Timeout);
}

#[tokio::test]
async fn every_firing_is_in_the_fault_log_with_its_request_id() {
    let mut c = config();
    c.api.faults.errors.p500 = 0.3;
    c.api.faults.errors.p503 = 0.2;
    let m = mock(c).await;
    m.step(Duration::from_secs(90)).await.unwrap();
    let mut fired = Vec::new();
    for _ in 0..60 {
        let r = get(&m, "/v1/customers").await;
        let kind = match r.status().as_u16() {
            500 => FaultKind::Error500,
            503 => FaultKind::Error503,
            200 => continue,
            s => panic!("status {s}"),
        };
        fired.push((kind, header(&r, "Request-Id").unwrap().to_string()));
    }
    m.force_rate_limit(Duration::from_secs(30));
    let r = get(&m, "/v1/customers").await;
    assert_eq!(r.status(), 429);
    fired.push((
        FaultKind::RateLimit,
        header(&r, "Request-Id").unwrap().to_string(),
    ));
    let log = m.fault_log();
    let logged: Vec<(FaultKind, String)> =
        log.iter().map(|r| (r.kind, r.subject.clone())).collect();
    assert_eq!(logged, fired);
    assert!(fired.iter().any(|(k, _)| *k == FaultKind::Error500));
    assert!(fired.iter().any(|(k, _)| *k == FaultKind::Error503));
    let now = m.now();
    for r in &log {
        assert_eq!(r.at, now, "{r:?}");
        assert!(!r.detail.is_empty(), "{r:?}");
    }
}

#[tokio::test]
async fn faults_apply_only_after_authentication() {
    let mut c = config();
    c.api.faults.errors.reset = 1.0;
    let m = mock(c).await;
    m.force_rate_limit(Duration::from_secs(30));
    let bad_key = [("Authorization", "Bearer sk_test_wrong")];
    for _ in 0..5 {
        assert_eq!(try_get(&m, &bad_key).await.unwrap().status(), 401);
    }
    // Every other check of the gate, too.
    let r = client()
        .post(format!("{}/v1/customers", m.api_url()))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = try_get(&m, &[("Stripe-Version", "2019-01-01")]).await;
    assert_eq!(r.unwrap().status(), 400);
    let r = try_get(&m, &[("Stripe-Account", "acct_1Unknown00000000")]).await;
    assert_eq!(r.unwrap().status(), 403);
    let r = client()
        .get(format!("{}/v1/nope", m.api_url()))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(m.fault_log(), Vec::new());
    // A request the gate refused takes no ordinal: the good requests draw as they would
    // alone.
    let a = mock(with_p500(0.2)).await;
    let b = mock(with_p500(0.2)).await;
    let alone = statuses(&a, 60, &[]).await;
    let mut mixed = Vec::new();
    for _ in 0..60 {
        assert_eq!(statuses(&b, 1, &bad_key).await, [401]);
        mixed.extend(statuses(&b, 1, &[]).await);
    }
    assert_eq!(mixed, alone);
}

/// The statuses of a request sequence; for each index not refused with 429, the status is
/// the one the same index got with no rate limit.
fn same_but_429(limited: &[u16], free: &[u16]) {
    assert_eq!(limited.len(), free.len());
    for (i, (l, f)) in limited.iter().zip(free).enumerate() {
        if *l != 429 {
            assert_eq!(l, f, "request {i}: {limited:?} against {free:?}");
        }
    }
    assert!(limited.contains(&429), "nothing was rate limited");
}

#[tokio::test]
async fn a_rate_limit_or_storm_does_not_change_which_requests_fail() {
    let free = statuses(&mock(with_p500(0.2)).await, 120, &[]).await;
    assert!(free[60..].contains(&500));
    // A storm in the middle: the requests it refused still took their ordinals.
    let m = mock(with_p500(0.2)).await;
    let mut stormy = statuses(&m, 40, &[]).await;
    m.force_rate_limit(Duration::from_secs(2));
    stormy.extend(statuses(&m, 20, &[]).await);
    // Only a lower bound: past the storm's end.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    stormy.extend(statuses(&m, 60, &[]).await);
    same_but_429(&stormy, &free);
    // A bucket emptied, then lifted.
    let m = mock(with_p500(0.2)).await;
    m.update_faults(|f| {
        f.api.rate_limit = Some(RateLimit {
            requests_per_second: 1.0,
            burst: 5,
        })
    })
    .unwrap();
    let mut limited = statuses(&m, 40, &[]).await;
    m.update_faults(|f| f.api.rate_limit = None).unwrap();
    limited.extend(statuses(&m, 80, &[]).await);
    same_but_429(&limited, &free);
}

#[tokio::test]
async fn raising_one_probability_does_not_move_another() {
    let only_500 = statuses(&mock(with_p500(0.2)).await, 200, &[]).await;
    let mut both = with_p500(0.2);
    both.api.faults.errors.p503 = 0.3;
    let both = statuses(&mock(both).await, 200, &[]).await;
    let mut overlap = 0;
    for (i, (a, b)) in only_500.iter().zip(&both).enumerate() {
        match (a, b) {
            (500, 500) | (200, 200) | (200, 503) => {}
            // Both fired: 503 takes precedence over 500.
            (500, 503) => overlap += 1,
            _ => panic!("request {i}: {a} alone, {b} with p503"),
        }
    }
    assert!(overlap > 0, "no request drew both");
    assert!(both.contains(&500));
}

#[tokio::test]
async fn defaults_draw_nothing_and_log_nothing() {
    let m = mock(config()).await;
    assert_eq!(statuses(&m, 50, &[]).await, vec![200; 50]);
    let r = get(&m, "/v1/customers").await;
    assert_eq!(header(&r, "Stripe-Should-Retry"), None);
    assert_eq!(m.fault_log(), Vec::new());
}

/// Sends a request in the background; returns once the fault log has a `kind` record.
async fn held_request(
    m: &MockStripe,
    kind: FaultKind,
) -> tokio::task::JoinHandle<Result<u16, String>> {
    let send = client()
        .get(format!("{}/v1/customers", m.api_url()))
        .bearer_auth(KEY)
        .send();
    let held = tokio::spawn(async move {
        send.await
            .map(|r| r.status().as_u16())
            .map_err(|e| e.to_string())
    });
    let fired = eventually(Duration::from_secs(5), || {
        m.fault_log().iter().any(|r| r.kind == kind)
    })
    .await;
    assert!(fired, "the {kind:?} fault never fired");
    held
}

#[tokio::test]
async fn a_request_held_by_timeout_blocks_no_other_request_nor_a_step() {
    let mut c = config();
    c.api.faults.errors.timeout = 1.0;
    c.api.faults.timeout_hold = Duration::from_secs(3);
    let m = mock(c).await;
    let held = held_request(&m, FaultKind::Timeout).await;
    m.update_faults(|f| f.api.errors.timeout = 0.0).unwrap();
    assert_eq!(get(&m, "/v1/customers").await.status(), 200);
    m.step(Duration::from_secs(60)).await.unwrap();
    assert!(!held.is_finished(), "the held request ended first");
    // That it then fails is `timeout_hangs_about_timeout_hold_then_drops`'s; not waited for.
    held.abort();
}

#[tokio::test]
async fn a_request_held_by_latency_blocks_no_other_request_nor_a_step() {
    let mut c = config();
    c.api.faults.latency = Some(Distribution::Fixed { ms: 3000 });
    let m = mock(c).await;
    let held = held_request(&m, FaultKind::Latency).await;
    m.update_faults(|f| f.api.latency = None).unwrap();
    assert_eq!(get(&m, "/v1/customers").await.status(), 200);
    m.step(Duration::from_secs(60)).await.unwrap();
    assert!(!held.is_finished(), "the held request ended first");
    held.abort();
}

/// The key of a config error.
fn key_of(r: Result<(), MockError>) -> String {
    match r {
        Err(MockError::Config { key, message }) => {
            assert!(!message.is_empty());
            key
        }
        other => panic!("expected a config error, got {other:?}"),
    }
}

#[tokio::test]
async fn fault_settings_are_validated() {
    type Edit = fn(&mut ApiFaults);
    let cases: [(Edit, &str); 16] = [
        (
            |f| f.latency = Some(Distribution::Fixed { ms: u64::MAX }),
            "api.latency",
        ),
        (
            |f| {
                f.latency = Some(Distribution::Lognormal {
                    median_ms: 10,
                    p99_ms: 100,
                    max_ms: 60_001,
                })
            },
            "api.latency",
        ),
        (
            |f| f.timeout_hold = Duration::from_millis(60_001),
            "api.timeout_hold",
        ),
        (|f| f.errors.p500 = -0.1, "api.errors.p500"),
        (|f| f.errors.p503 = 1.5, "api.errors.p503"),
        (|f| f.errors.timeout = f64::NAN, "api.errors.timeout"),
        (|f| f.errors.reset = 2.0, "api.errors.reset"),
        (
            |f| {
                f.errors.p500 = 0.6;
                f.errors.reset = 0.6;
            },
            "api.errors",
        ),
        (
            |f| {
                f.rate_limit = Some(RateLimit {
                    requests_per_second: 0.0,
                    burst: 1,
                })
            },
            "api.rate_limit.requests_per_second",
        ),
        (
            |f| {
                f.rate_limit = Some(RateLimit {
                    requests_per_second: -1.0,
                    burst: 1,
                })
            },
            "api.rate_limit.requests_per_second",
        ),
        (
            |f| {
                f.rate_limit = Some(RateLimit {
                    requests_per_second: f64::INFINITY,
                    burst: 1,
                })
            },
            "api.rate_limit.requests_per_second",
        ),
        (
            |f| {
                f.rate_limit = Some(RateLimit {
                    requests_per_second: 1.0,
                    burst: 0,
                })
            },
            "api.rate_limit.burst",
        ),
        (|f| f.timeout_hold = Duration::ZERO, "api.timeout_hold"),
        (|f| f.stale_read.probability = 0.5, "api.stale_read"),
        (|f| f.pagination_writes = 0.1, "api.pagination_writes"),
        (|f| f.errors.p500 = f64::NAN, "api.errors.p500"),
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
    // A refused update changed nothing: every fault is still off.
    assert_eq!(statuses(&m, 20, &[]).await, vec![200; 20]);
    assert_eq!(m.fault_log(), Vec::new());
    // The edges are valid.
    let mut c = config();
    c.api.faults.errors = ApiErrors {
        p500: 0.25,
        p503: 0.25,
        timeout: 0.25,
        reset: 0.25,
    };
    c.api.faults.timeout_hold = MAX_FAULT_WAIT;
    c.api.faults.latency = Some(Distribution::Fixed {
        ms: MAX_FAULT_WAIT.as_millis() as u64,
    });
    c.validate().unwrap();
}

#[test]
fn fault_settings_load_from_toml() {
    let c = Config::from_toml_str(
        r#"
api_version = "2026-11-18.endive"

[api]
keys = ["sk_test_a"]
latency = { Fixed = { ms = 5 } }
rate_limit = { requests_per_second = 25.0, burst = 25 }
timeout_hold = "200ms"

[api.errors]
p500 = 0.1
p503 = 0.05
timeout = 0.01
reset = 0.02
"#,
    )
    .unwrap();
    assert_eq!(c.api.keys, ["sk_test_a"]);
    let f = &c.api.faults;
    assert_eq!(f.latency, Some(Distribution::Fixed { ms: 5 }));
    assert_eq!(
        f.rate_limit,
        Some(RateLimit {
            requests_per_second: 25.0,
            burst: 25
        })
    );
    assert_eq!(f.timeout_hold, Duration::from_millis(200));
    assert_eq!(
        f.errors,
        ApiErrors {
            p500: 0.1,
            p503: 0.05,
            timeout: 0.01,
            reset: 0.02
        }
    );
    let v = "api_version = \"2026-11-18.endive\"\n";
    let key = |toml: &str| match Config::from_toml_str(&format!("{v}{toml}")) {
        Err(MockError::Config { key, .. }) => key,
        other => panic!("expected a config error, got {other:?}"),
    };
    assert_eq!(key("[api.errors]\np500 = 2.0\n"), "api.errors.p500");
    assert_eq!(key("[api.errors]\nnope = 0.1\n"), "api.errors.nope");
    assert_eq!(
        key("[api.rate_limit]\nrequests_per_second = 1.0\n"),
        "api.rate_limit.burst"
    );
    // Stale reads and pagination writes are not keys until they are built.
    assert_eq!(key("[api]\nstale_read = 0.1\n"), "api.stale_read");
    assert_eq!(
        key("[api]\npagination_writes = 0.1\n"),
        "api.pagination_writes"
    );
}
