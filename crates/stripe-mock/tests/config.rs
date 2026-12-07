//! Loading and validating the configuration.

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
    // Sections whose behaviour does not exist yet are unknown too.
    assert_eq!(
        error_key(Config::from_toml_str(&format!(
            "{v}[webhooks]\nduplicate_probability = 0.1\n"
        ))),
        "webhooks.duplicate_probability"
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
