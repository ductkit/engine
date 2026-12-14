//! Loading and validating the configuration.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::time::Duration;

use ductkit_stripe_mock::{
    ApiErrors, ApiVersion, ClockMode, Config, HistoryConfig, MockError, Rates, SimTime,
};

/// The key of a config error; panics on any other result.
fn error_key(result: Result<Config, MockError>) -> String {
    match result {
        Err(MockError::Config { key, message }) => {
            assert!(!message.is_empty());
            key
        }
        other => panic!("expected a config error, got {other:?}"),
    }
}

fn invalid_key(config: Config) -> String {
    match config.validate() {
        Err(MockError::Config { key, .. }) => key,
        other => panic!("expected a config error, got {other:?}"),
    }
}

#[test]
fn api_version_is_required_in_toml() {
    assert_eq!(
        error_key(Config::from_toml_str("seed = 1\n")),
        "api_version"
    );
    assert_eq!(
        error_key(Config::from_toml_str("api_version = \"2019-01-01\"\n")),
        "api_version"
    );
    let c = Config::from_toml_str("api_version = \"2025-02-24.acacia\"\n").unwrap();
    assert_eq!(c.api_version, ApiVersion::Acacia);
}

#[test]
fn unknown_key_is_an_error() {
    let v = "api_version = \"2026-11-18.endive\"\n";
    assert_eq!(
        error_key(Config::from_toml_str(&format!("{v}nope = 1\n"))),
        "nope"
    );
    assert_eq!(
        error_key(Config::from_toml_str(&format!("{v}[clock]\nnope = 1\n"))),
        "clock.nope"
    );
    assert_eq!(
        error_key(Config::from_toml_str(&format!(
            "{v}[webhooks.clock_skew]\nnope = 0.1\n"
        ))),
        "webhooks.clock_skew.nope"
    );
    assert_eq!(
        error_key(Config::from_toml_str(&format!("{v}[events]\nnope = 1\n"))),
        "events.nope"
    );
    assert_eq!(
        error_key(Config::from_toml_str(&format!("{v}[api]\nlatency = 1\n"))),
        "api.latency"
    );
    assert_eq!(
        error_key(Config::from_toml_str(&format!("{v}[accounts]\nnope = 1\n"))),
        "accounts.nope"
    );
    assert_eq!(error_key(Config::from_toml_str("this is not toml")), "");
}

#[test]
fn defaults_have_every_fault_off() {
    // Each fault's block is asserted here as it arrives.
    let c = Config::new(3, ApiVersion::Dahlia);
    assert_eq!(c.seed, 3);
    assert_eq!(c.api_version, ApiVersion::Dahlia);
    assert!(c.silent_changes);
    assert_eq!(c.clock.mode, ClockMode::Virtual);
    assert_eq!(c.clock.start, SimTime(1_767_225_600_000));
    assert_eq!(c.clock.speed, 1.0);
    assert_eq!(c.history, HistoryConfig::default());
    assert_eq!(c.rates, Rates::default());
    assert_eq!(c.payloads.nested_list_page_size, 10);
    assert_eq!(c.api.keys, ["sk_test_mock"]);
    let api = &c.api.faults;
    assert_eq!(api.latency, None);
    assert_eq!(api.rate_limit, None);
    assert_eq!(api.errors, ApiErrors::default());
    assert_eq!(
        [
            api.errors.p500,
            api.errors.p503,
            api.errors.timeout,
            api.errors.reset
        ],
        [0.0; 4]
    );
    assert_eq!(api.timeout_hold, Duration::from_secs(2));
    assert_eq!(api.stale_read.probability, 0.0);
    assert_eq!(api.pagination_writes, 0.0);
    assert_eq!(c.events.visibility_lag, None);
    assert_eq!(c.events.late_tail, None);
    assert!(!c.events.same_second_shuffle);
    assert_eq!(c.events.retention, Duration::from_secs(30 * 86_400));
    c.validate().unwrap();
    // TOML gives the same defaults.
    let t = Config::from_toml_str("seed = 3\napi_version = \"2026-08-26.dahlia\"\n").unwrap();
    assert_eq!(t, c);
}

#[test]
fn every_section_loads() {
    let c = Config::from_toml_str(
        r#"
seed = 42
api_version = "2026-11-18.endive"
silent_changes = false

[clock]
mode = "wall"
start = "2026-03-01T12:00:00Z"
speed = 60.0

[history]
duration = "3d"
scale = 0.5

[rates]
create_customer = 2.0
retry_schedule = ["1d", "36h", "90s", "250ms"]

[payloads]
nested_list_page_size = 3

[api]
keys = ["sk_test_a", "sk_test_b"]

[accounts]
platform_account = "acct_1Platform0000001"
initial = 2
connect_rate = 0.5
disconnect_rate = 0.25
"#,
    )
    .unwrap();
    assert_eq!(c.seed, 42);
    assert!(!c.silent_changes);
    assert_eq!(c.clock.mode, ClockMode::Wall);
    assert_eq!(c.clock.start, SimTime(1_772_366_400_000));
    assert_eq!(c.clock.speed, 60.0);
    assert_eq!(c.history.duration, Duration::from_secs(3 * 86_400));
    assert_eq!(c.history.scale, 0.5);
    assert_eq!(c.rates.create_customer, 2.0);
    assert_eq!(
        c.rates.retry_schedule,
        [
            Duration::from_secs(86_400),
            Duration::from_secs(36 * 3600),
            Duration::from_secs(90),
            Duration::from_millis(250)
        ]
    );
    assert_eq!(c.payloads.nested_list_page_size, 3);
    assert_eq!(c.api.keys, ["sk_test_a", "sk_test_b"]);
    assert_eq!(
        c.accounts.platform_account.as_str(),
        "acct_1Platform0000001"
    );
    assert_eq!(c.accounts.initial, 2);
    assert_eq!(c.accounts.connect_rate, 0.5);
    assert_eq!(c.accounts.disconnect_rate, 0.25);
}

#[test]
fn bad_values_name_their_key() {
    let v = "api_version = \"2026-11-18.endive\"\n";
    assert_eq!(
        error_key(Config::from_toml_str(&format!(
            "{v}[history]\nduration = \"soon\"\n"
        ))),
        "history.duration"
    );
    assert_eq!(
        error_key(Config::from_toml_str(&format!(
            "{v}[clock]\nstart = \"yesterday\"\n"
        ))),
        "clock.start"
    );
    assert_eq!(
        error_key(Config::from_toml_str(&format!(
            "{v}[clock]\nmode = \"fast\"\n"
        ))),
        "clock.mode"
    );
    assert_eq!(
        error_key(Config::from_toml_str(&format!(
            "{v}[rates]\ncreate_customer = -1.0\n"
        ))),
        "rates.create_customer"
    );
}

#[test]
fn validate_rejects_bad_values() {
    let base = || Config::new(1, ApiVersion::Endive);
    let mut c = base();
    c.rates.update_customer = -0.5;
    assert_eq!(invalid_key(c), "rates.update_customer");
    let mut c = base();
    c.rates.checkout = f64::INFINITY;
    assert_eq!(invalid_key(c), "rates.checkout");
    let mut c = base();
    c.rates.create_price = f64::NAN;
    assert_eq!(invalid_key(c), "rates.create_price");
    for p in [-0.1, 1.5, f64::NAN] {
        let mut c = base();
        c.rates.payment_failure_probability = p;
        assert_eq!(invalid_key(c), "rates.payment_failure_probability", "{p}");
    }
    for speed in [0.0, -1.0, f64::NAN, f64::INFINITY, 1_000_001.0] {
        let mut c = base();
        c.clock.speed = speed;
        assert_eq!(invalid_key(c), "clock.speed", "{speed}");
    }
    let mut c = base();
    c.api.keys.clear();
    assert_eq!(invalid_key(c), "api.keys");
    let mut c = base();
    c.payloads.nested_list_page_size = 0;
    assert_eq!(invalid_key(c), "payloads.nested_list_page_size");
    let mut c = base();
    c.history.scale = -1.0;
    assert_eq!(invalid_key(c), "history.scale");
    let mut c = base();
    c.accounts.initial = ductkit_stripe_mock::MAX_INITIAL_ACCOUNTS + 1;
    assert_eq!(invalid_key(c), "accounts.initial");
    // Edges that are fine.
    let mut c = base();
    c.accounts.initial = ductkit_stripe_mock::MAX_INITIAL_ACCOUNTS;
    c.rates.payment_failure_probability = 1.0;
    c.rates.create_customer = 0.0;
    c.clock.speed = ductkit_stripe_mock::MAX_SPEED;
    c.validate().unwrap();
}

#[tokio::test]
async fn start_validates() {
    let mut c = Config::new(1, ApiVersion::Endive);
    c.api.keys.clear();
    let err = ductkit_stripe_mock::MockStripe::start(c)
        .await
        .err()
        .unwrap();
    assert!(matches!(err, MockError::Config { ref key, .. } if key == "api.keys"));
    assert!(err.to_string().contains("api.keys"), "{err}");
}

/// `update_rates` validates with the same rules as `start`: a refused update leaves the old
/// rates in force.
#[tokio::test]
async fn update_rates_refuses_what_start_refuses() {
    let m = ductkit_stripe_mock::MockStripe::start(Config::new(1, ApiVersion::Endive))
        .await
        .unwrap();
    let bad: Vec<(Rates, &str)> = vec![
        (
            Rates {
                payment_failure_probability: 1.5,
                ..Rates::default()
            },
            "rates.payment_failure_probability",
        ),
        (
            Rates {
                update_customer: f64::NAN,
                ..Rates::default()
            },
            "rates.update_customer",
        ),
        (
            Rates {
                refund: -1.0,
                ..Rates::default()
            },
            "rates.refund",
        ),
        (
            Rates {
                checkout: ductkit_stripe_mock::MAX_RATE * 2.0,
                ..Rates::default()
            },
            "rates.checkout",
        ),
    ];
    for (mut rates, key) in bad {
        // Each refused update would otherwise create customers.
        rates.create_customer = 3600.0;
        match m.update_rates(rates) {
            Err(MockError::Config { key: got, .. }) => assert_eq!(got, key),
            other => panic!("expected a config error at {key}, got {other:?}"),
        }
    }
    m.step(Duration::from_secs(3600)).await.unwrap();
    let state = m.state(ApiVersion::Endive);
    assert!(
        state
            .keys()
            .all(|k| k.ty != ductkit_stripe_mock::ObjectType::Customer),
        "the old rates (all 0) stayed in force"
    );
    m.update_rates(Rates::default()).unwrap();
}

/// The bounds on config values that had none (spec 12.3): each refused just above its
/// bound, and accepted at it.
#[test]
fn unbounded_values_are_bounded() {
    use ductkit_stripe_mock::{
        Distribution, MAX_CLOCK_START, MAX_DELIVERY_DELAY, MAX_DUNNING_DELAY, MAX_HISTORY_DURATION,
        MAX_HISTORY_SCALE, MAX_HTTP_TIMEOUT, MAX_RATE, MAX_WEBHOOK_RETRY_DELAY, MIN_CLOCK_START,
    };
    let base = || Config::new(1, ApiVersion::Endive);
    let ms = Duration::from_millis(1);
    let fixed = |d: Duration| Distribution::Fixed {
        ms: d.as_millis() as u64,
    };
    let mut c = base();
    c.webhooks.delivery_delay = fixed(MAX_DELIVERY_DELAY + ms);
    assert_eq!(invalid_key(c), "webhooks.delivery_delay");
    let mut c = base();
    c.webhooks.delivery_delay = Distribution::Lognormal {
        median_ms: 10,
        p99_ms: 100,
        max_ms: MAX_DELIVERY_DELAY.as_millis() as u64 + 1,
    };
    assert_eq!(invalid_key(c), "webhooks.delivery_delay");
    let mut c = base();
    c.webhooks.retry_schedule = vec![ms, MAX_WEBHOOK_RETRY_DELAY + ms];
    assert_eq!(invalid_key(c), "webhooks.retry_schedule[1]");
    let mut c = base();
    c.webhooks.max_retry_duration = MAX_WEBHOOK_RETRY_DELAY + ms;
    assert_eq!(invalid_key(c), "webhooks.max_retry_duration");
    let mut c = base();
    c.webhooks.response_timeout = MAX_HTTP_TIMEOUT + ms;
    assert_eq!(invalid_key(c), "webhooks.response_timeout");
    let mut c = base();
    c.webhooks.connect_timeout = MAX_HTTP_TIMEOUT + ms;
    assert_eq!(invalid_key(c), "webhooks.connect_timeout");
    let mut c = base();
    c.history.duration = MAX_HISTORY_DURATION + ms;
    assert_eq!(invalid_key(c), "history.duration");
    for scale in [MAX_HISTORY_SCALE * 1.5, f64::INFINITY] {
        let mut c = base();
        c.history.scale = scale;
        assert_eq!(invalid_key(c), "history.scale");
    }
    let mut c = base();
    c.rates.create_customer = MAX_RATE * 1.01;
    assert_eq!(invalid_key(c), "rates.create_customer");
    let mut c = base();
    c.accounts.connect_rate = MAX_RATE * 1.01;
    assert_eq!(invalid_key(c), "accounts.connect_rate");
    let mut c = base();
    c.rates.retry_schedule = vec![MAX_DUNNING_DELAY + ms];
    assert_eq!(invalid_key(c), "rates.retry_schedule[0]");
    let mut c = base();
    c.clock.start = SimTime(MAX_CLOCK_START.0 + 1);
    assert_eq!(invalid_key(c), "clock.start");
    let mut c = base();
    c.clock.start = SimTime(MIN_CLOCK_START.0 - 1);
    assert_eq!(invalid_key(c), "clock.start");
    // The world's beginning, `start - history.duration`, is held to the same range.
    let mut c = base();
    c.clock.start = SimTime(MIN_CLOCK_START.0 + 1000);
    c.history.duration = Duration::from_secs(2);
    assert_eq!(invalid_key(c), "history.duration");
    let mut c = base();
    c.api.keys = vec!["sk_test_mock".into(), String::new()];
    assert_eq!(invalid_key(c), "api.keys[1]");
    // At the bounds: accepted.
    let mut c = base();
    c.webhooks.delivery_delay = fixed(MAX_DELIVERY_DELAY);
    c.webhooks.retry_schedule = vec![MAX_WEBHOOK_RETRY_DELAY];
    c.webhooks.max_retry_duration = MAX_WEBHOOK_RETRY_DELAY;
    c.webhooks.response_timeout = MAX_HTTP_TIMEOUT;
    c.webhooks.connect_timeout = MAX_HTTP_TIMEOUT;
    c.history.duration = MAX_HISTORY_DURATION;
    c.history.scale = MAX_HISTORY_SCALE;
    c.rates.create_customer = MAX_RATE;
    c.accounts.disconnect_rate = MAX_RATE;
    c.rates.retry_schedule = vec![MAX_DUNNING_DELAY];
    c.clock.start = MAX_CLOCK_START;
    c.validate().unwrap();
    let mut c = base();
    c.clock.start = MIN_CLOCK_START;
    c.validate().unwrap();
    // From the latest start, the clock's furthest reach (1,000 years of 365 days) still
    // renders a four-digit year.
    let furthest = MAX_CLOCK_START.plus(Duration::from_secs(1_000 * 365 * 86_400));
    assert!(
        furthest.rfc3339_millis().starts_with("9999-"),
        "{}",
        furthest.rfc3339_millis()
    );
}
