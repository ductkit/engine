//! The mock's configuration (spec 12.3): a Rust struct, loadable from TOML, validated as a
//! whole at `start`. Unknown keys are errors. A section arrives with its behaviour: keys of
//! sections not built yet are unknown keys too.

use std::time::Duration;

use chrono::DateTime;
use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_schema::spec::event_types;
use ductkit_stripe_world::{
    AccountsConfig, Distribution, HistoryConfig, Rates, SimTime, parse_duration,
};
use serde::{Deserialize, Deserializer};
use serde_path_to_error::Segment;

use crate::MockError;
use crate::events::thin_event_types;
use crate::faults::delivery::check_tolerance;
use crate::faults::{
    ApiErrors, ApiFaults, ClockSkew, DisableAfter, EventsConfig, FaultsConfig, LateTail, RateLimit,
    StaleRead, WebhookFaults,
};

/// The largest `clock.speed`: simulated seconds per real second.
pub const MAX_SPEED: f64 = 1_000_000.0;

/// The most `accounts.initial`. Each connected account is a scope with its own generator
/// lanes and its own `history` run before `start` returns, so starting costs about
/// `1 + initial` platforms' worth of work: like `MAX_SPEED`, the bound keeps one config
/// value from making the mock unboundedly slow, and 100 scopes is far beyond what a sync
/// test needs to show Connect.
pub const MAX_INITIAL_ACCOUNTS: u32 = 100;

/// The largest generator rate, per simulated hour, of a flow (`rates.*`) or of
/// `accounts.connect_rate` / `disconnect_rate`: 100 a simulated second. Like `MAX_SPEED`,
/// it keeps one value from making a step's work unbounded: a step of `d` runs at most
/// about `MAX_RATE * d` draws per lane.
pub const MAX_RATE: f64 = 360_000.0;

/// The largest `rates.retry_schedule` entry (a failed invoice payment's retry delay): a
/// year.
pub const MAX_DUNNING_DELAY: Duration = Duration::from_secs(365 * 86_400);

/// The largest cap of `webhooks.delivery_delay`, in simulated time: an hour, like the
/// event delays (`MAX_EVENT_DELAY`), so that `settle` can wait every first attempt out.
pub const MAX_DELIVERY_DELAY: Duration = Duration::from_secs(3600);

/// The largest `webhooks.retry_schedule` entry and `webhooks.max_retry_duration`, in
/// simulated time: 30 days (Stripe retries for up to 3 days).
pub const MAX_WEBHOOK_RETRY_DELAY: Duration = Duration::from_secs(30 * 86_400);

/// The largest `webhooks.response_timeout` and `connect_timeout`, in real time: 10 minutes.
pub const MAX_HTTP_TIMEOUT: Duration = Duration::from_secs(600);

/// The longest `history.duration`: about three years (1,096 days).
pub const MAX_HISTORY_DURATION: Duration = Duration::from_secs(1_096 * 86_400);

/// The largest `history.scale`.
pub const MAX_HISTORY_SCALE: f64 = 1_000.0;

/// The earliest world beginning (`clock.start - history.duration`): the Unix epoch, since
/// Stripe's timestamps are seconds after it.
pub const MIN_CLOCK_START: SimTime = SimTime(0);

/// The latest `clock.start`: 9000-08-30T23:59:59.999Z. The clock may run 1,000 years (of
/// 365 days) past the start, and this start is that span before 9999-12-31T23:59:59.999Z,
/// the last instant with a four-digit year, so every time the clock reaches renders with
/// four digits (`SimTime::rfc3339_millis`).
pub const MAX_CLOCK_START: SimTime = SimTime(253_402_300_799_999 - 1_000 * 365 * 86_400_000);

/// Checks the generator's rates (`rates`), as `Config::validate` does at `start` and
/// `MockStripe::update_rates` does later. The error is the TOML key path and a message.
pub(crate) fn check_rates(rates: &Rates) -> Result<(), (String, String)> {
    // Exhaustive, with no `..`: a field added to `Rates` must be validated here.
    let Rates {
        create_customer,
        update_customer,
        delete_customer,
        create_product,
        update_product,
        archive_product,
        delete_product,
        create_price,
        update_price,
        archive_price,
        start_subscription,
        cancel_subscription,
        update_subscription,
        one_off_invoice,
        update_invoice,
        create_invoice_item,
        delete_invoice_item,
        one_off_payment,
        refund,
        detach_payment_method,
        checkout,
        payment_failure_probability,
        retry_schedule,
    } = rates;
    for (name, rate) in [
        ("create_customer", create_customer),
        ("update_customer", update_customer),
        ("delete_customer", delete_customer),
        ("create_product", create_product),
        ("update_product", update_product),
        ("archive_product", archive_product),
        ("delete_product", delete_product),
        ("create_price", create_price),
        ("update_price", update_price),
        ("archive_price", archive_price),
        ("start_subscription", start_subscription),
        ("cancel_subscription", cancel_subscription),
        ("update_subscription", update_subscription),
        ("one_off_invoice", one_off_invoice),
        ("update_invoice", update_invoice),
        ("create_invoice_item", create_invoice_item),
        ("delete_invoice_item", delete_invoice_item),
        ("one_off_payment", one_off_payment),
        ("refund", refund),
        ("detach_payment_method", detach_payment_method),
        ("checkout", checkout),
    ] {
        check_rate(*rate).map_err(|m| (format!("rates.{name}"), m))?;
    }
    let p = *payment_failure_probability;
    if !(0.0..=1.0).contains(&p) {
        return Err((
            "rates.payment_failure_probability".to_string(),
            format!("must be between 0 and 1, got {p}"),
        ));
    }
    if let Some(i) = retry_schedule.iter().position(|d| *d > MAX_DUNNING_DELAY) {
        return Err((
            format!("rates.retry_schedule[{i}]"),
            format!(
                "must be at most {MAX_DUNNING_DELAY:?}, got {:?}",
                retry_schedule[i]
            ),
        ));
    }
    Ok(())
}

/// A generator rate: finite, at least 0, at most `MAX_RATE`.
fn check_rate(rate: f64) -> Result<(), String> {
    if !rate.is_finite() || !(0.0..=MAX_RATE).contains(&rate) {
        return Err(format!(
            "must be a finite rate >= 0 and at most {MAX_RATE}, got {rate}"
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Seeds every random stream of the world.
    #[serde(default)]
    pub seed: u64,
    /// The version served to a request without a `Stripe-Version` header. Required.
    #[serde(deserialize_with = "api_version")]
    pub api_version: ApiVersion,
    /// Whether silent writes stay silent (spec 8.2, 8.6).
    #[serde(default = "yes")]
    pub silent_changes: bool,
    #[serde(default)]
    pub clock: ClockConfig,
    /// Activity generated before the clock's start; none by default (`duration` 0).
    #[serde(default)]
    pub history: HistoryConfig,
    /// The generator's rates (spec 8.5).
    #[serde(default)]
    pub rates: Rates,
    /// The platform's account ID and its connected accounts (spec 5.2): how many connect
    /// at the clock's first time, and how often accounts connect and disconnect.
    #[serde(default)]
    pub accounts: AccountsConfig,
    #[serde(default)]
    pub payloads: PayloadsConfig,
    #[serde(default)]
    pub api: ApiConfig,
    /// The event faults (spec 10): visibility lag, late tail, same-second shuffle and
    /// retention; changed later by `MockStripe::update_faults`.
    #[serde(default)]
    pub events: EventsConfig,
    /// Webhook delivery (spec 9.5), and the webhook faults (spec 10), changed later by
    /// `MockStripe::update_faults`.
    #[serde(default)]
    pub webhooks: WebhooksConfig,
    /// The webhook destinations present from the start, added at the clock's start: history
    /// events are never delivered to them.
    #[serde(default)]
    pub destinations: Vec<DestinationConfig>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClockMode {
    /// Simulated time moves only when the handle steps it.
    Virtual,
    /// Simulated time follows real elapsed time multiplied by `speed`. A background task
    /// sends webhook attempts as the clock reaches them; `step` and `advance_to` still jump
    /// ahead.
    Wall,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClockConfig {
    pub mode: ClockMode,
    /// The simulated clock's start; RFC 3339 in TOML.
    #[serde(deserialize_with = "sim_time")]
    pub start: SimTime,
    /// Simulated seconds per real second, in wall mode.
    pub speed: f64,
}

impl Default for ClockConfig {
    fn default() -> ClockConfig {
        ClockConfig {
            mode: ClockMode::Virtual,
            // 2026-01-01T00:00:00Z.
            start: SimTime(1_767_225_600_000),
            speed: 1.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PayloadsConfig {
    /// The page size of embedded and nested lists that are cut at a page (`invoice.lines`,
    /// `charge.refunds`, `invoice.payments`); `subscription.items` is never cut.
    pub nested_list_page_size: usize,
}

impl Default for PayloadsConfig {
    fn default() -> PayloadsConfig {
        PayloadsConfig {
            nested_list_page_size: 10,
        }
    }
}

/// The `[api]` block: the keys, and the API faults, whose keys sit in the same block in TOML
/// (`latency`, `rate_limit`, `errors`, `timeout_hold`, `stale_read`, `pagination_writes`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(from = "ApiToml")]
pub struct ApiConfig {
    /// The API keys the server accepts as `Authorization: Bearer <key>`.
    pub keys: Vec<String>,
    /// The API faults, all off by default; changed later by `MockStripe::update_faults`.
    pub faults: ApiFaults,
}

impl Default for ApiConfig {
    fn default() -> ApiConfig {
        ApiConfig {
            keys: vec!["sk_test_mock".to_string()],
            faults: ApiFaults::default(),
        }
    }
}

/// The `[api]` block as TOML spells it: flat, with `stale_read { probability, max_lag }` and
/// `pagination_writes { probability }` as tables (spec 12.3).
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ApiToml {
    keys: Vec<String>,
    latency: Option<Distribution>,
    rate_limit: Option<RateLimit>,
    errors: ApiErrors,
    #[serde(deserialize_with = "duration")]
    timeout_hold: Duration,
    stale_read: StaleReadToml,
    pagination_writes: PaginationWritesToml,
}

/// `[api.stale_read]`: `max_lag` a duration string such as `"2s"`.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct StaleReadToml {
    probability: f64,
    #[serde(deserialize_with = "duration")]
    max_lag: Duration,
}

impl Default for StaleReadToml {
    fn default() -> StaleReadToml {
        let StaleRead {
            probability,
            max_lag,
        } = ApiFaults::default().stale_read;
        StaleReadToml {
            probability,
            max_lag,
        }
    }
}

/// `[api.pagination_writes]`.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PaginationWritesToml {
    probability: f64,
}

impl Default for PaginationWritesToml {
    fn default() -> PaginationWritesToml {
        PaginationWritesToml {
            probability: ApiFaults::default().pagination_writes,
        }
    }
}

impl Default for ApiToml {
    fn default() -> ApiToml {
        let ApiConfig { keys, faults } = ApiConfig::default();
        ApiToml {
            keys,
            latency: faults.latency,
            rate_limit: faults.rate_limit,
            errors: faults.errors,
            timeout_hold: faults.timeout_hold,
            stale_read: StaleReadToml::default(),
            pagination_writes: PaginationWritesToml::default(),
        }
    }
}

impl From<ApiToml> for ApiConfig {
    fn from(t: ApiToml) -> ApiConfig {
        ApiConfig {
            keys: t.keys,
            faults: ApiFaults {
                latency: t.latency,
                rate_limit: t.rate_limit,
                errors: t.errors,
                timeout_hold: t.timeout_hold,
                stale_read: StaleRead {
                    probability: t.stale_read.probability,
                    max_lag: t.stale_read.max_lag,
                },
                pagination_writes: t.pagination_writes.probability,
            },
        }
    }
}

/// The `[events]` block as TOML spells it: `retention` a duration string such as `"30d"`,
/// `late_tail` a table `{ probability, min, max }` with duration strings, `visibility_lag` a
/// distribution as `api.latency`.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct EventsToml {
    visibility_lag: Option<Distribution>,
    late_tail: Option<LateTailToml>,
    same_second_shuffle: bool,
    #[serde(deserialize_with = "duration")]
    retention: Duration,
}

/// `[events.late_tail]`: every key required.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LateTailToml {
    probability: f64,
    #[serde(deserialize_with = "duration")]
    min: Duration,
    #[serde(deserialize_with = "duration")]
    max: Duration,
}

impl Default for EventsToml {
    fn default() -> EventsToml {
        let EventsConfig {
            visibility_lag,
            late_tail,
            same_second_shuffle,
            retention,
        } = EventsConfig::default();
        EventsToml {
            visibility_lag,
            late_tail: late_tail.map(|t| LateTailToml {
                probability: t.probability,
                min: t.min,
                max: t.max,
            }),
            same_second_shuffle,
            retention,
        }
    }
}

impl From<EventsToml> for EventsConfig {
    fn from(t: EventsToml) -> EventsConfig {
        EventsConfig {
            visibility_lag: t.visibility_lag,
            late_tail: t.late_tail.map(|t| LateTail {
                probability: t.probability,
                min: t.min,
                max: t.max,
            }),
            same_second_shuffle: t.same_second_shuffle,
            retention: t.retention,
        }
    }
}

/// What a destination receives: snapshot events or thin notifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PayloadFormat {
    Snapshot,
    Thin,
}

/// One webhook destination (spec 9.5). Its `Debug` output hides the secret.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DestinationConfig {
    /// Unique among the destinations; the handle addresses a destination by it.
    pub name: String,
    /// An `http://` URL.
    pub url: String,
    pub payload: PayloadFormat,
    /// Snapshot: exact event types of the destination's version, or `"*"`. Thin: exact thin
    /// types (`thin_event_types()`), no patterns (F.3).
    pub enabled_events: Vec<String>,
    /// The signing secret.
    pub secret: String,
    /// Snapshot only: the version its events are rendered at; `None` is the config's.
    #[serde(default, deserialize_with = "optional_api_version")]
    pub api_version: Option<ApiVersion>,
    /// Snapshot only: also receive connected accounts' events.
    #[serde(default)]
    pub connect: bool,
    /// Thin only: `@self` and/or `@accounts`; empty means `["@self"]`.
    #[serde(default)]
    pub events_from: Vec<String>,
}

impl std::fmt::Debug for DestinationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DestinationConfig")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("payload", &self.payload)
            .field("enabled_events", &self.enabled_events)
            .field("secret", &"<redacted>")
            .field("api_version", &self.api_version)
            .field("connect", &self.connect)
            .field("events_from", &self.events_from)
            .finish()
    }
}

/// The `[webhooks]` block (spec 12.3): webhook delivery settings, and the webhook faults,
/// whose keys sit in the same block in TOML (`duplicate_probability`, `reorder_window`,
/// `disable_after`, `clock_skew`, `invalid_signature_probability`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(from = "WebhooksToml")]
pub struct WebhooksConfig {
    /// From an event's `created` to its first attempt, in simulated time.
    pub delivery_delay: Distribution,
    /// How long an attempt waits for the response, in real time (F.6).
    pub response_timeout: Duration,
    /// How long an attempt waits for the connection, in real time; within
    /// `response_timeout`, which bounds the whole exchange. A connection not made by then
    /// is a connection failure.
    pub connect_timeout: Duration,
    /// The simulated wait after the `n`th failed attempt before the next; the last entry
    /// repeats. Empty: no retries.
    pub retry_schedule: Vec<Duration>,
    /// No retry is due later than this after the first attempt was due.
    pub max_retry_duration: Duration,
    /// The tolerance a consumer verifies `Stripe-Signature` with (the age of `t` it accepts),
    /// which `faults.clock_skew` must exceed; the mock itself verifies nothing. At least 1 s,
    /// at most `MAX_SIGNATURE_TOLERANCE`; 5 minutes by default.
    pub signature_tolerance: Duration,
    /// The webhook faults, all off by default; changed later by `MockStripe::update_faults`
    /// (delivery reads them from there, never from here).
    pub faults: WebhookFaults,
}

/// The `[webhooks]` block as TOML spells it: flat, durations as strings such as `"5s"`,
/// `disable_after` and `clock_skew` as tables with every key required.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WebhooksToml {
    delivery_delay: Distribution,
    #[serde(deserialize_with = "duration")]
    response_timeout: Duration,
    #[serde(deserialize_with = "duration")]
    connect_timeout: Duration,
    #[serde(deserialize_with = "durations")]
    retry_schedule: Vec<Duration>,
    #[serde(deserialize_with = "duration")]
    max_retry_duration: Duration,
    #[serde(deserialize_with = "duration")]
    signature_tolerance: Duration,
    duplicate_probability: f64,
    #[serde(deserialize_with = "duration")]
    reorder_window: Duration,
    disable_after: Option<DisableAfterToml>,
    clock_skew: Option<ClockSkewToml>,
    invalid_signature_probability: f64,
}

/// `[webhooks.disable_after]`: every key required.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DisableAfterToml {
    failures: u32,
    #[serde(deserialize_with = "duration")]
    within: Duration,
}

/// `[webhooks.clock_skew]`: every key required.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClockSkewToml {
    probability: f64,
    #[serde(deserialize_with = "duration")]
    max: Duration,
}

impl Default for WebhooksToml {
    fn default() -> WebhooksToml {
        let WebhooksConfig {
            delivery_delay,
            response_timeout,
            connect_timeout,
            retry_schedule,
            max_retry_duration,
            signature_tolerance,
            faults,
        } = WebhooksConfig::default();
        WebhooksToml {
            delivery_delay,
            response_timeout,
            connect_timeout,
            retry_schedule,
            max_retry_duration,
            signature_tolerance,
            duplicate_probability: faults.duplicate_probability,
            reorder_window: faults.reorder_window,
            disable_after: faults.disable_after.map(|d| DisableAfterToml {
                failures: d.failures,
                within: d.within,
            }),
            clock_skew: None,
            invalid_signature_probability: faults.invalid_signature_probability,
        }
    }
}

impl From<WebhooksToml> for WebhooksConfig {
    fn from(t: WebhooksToml) -> WebhooksConfig {
        WebhooksConfig {
            delivery_delay: t.delivery_delay,
            response_timeout: t.response_timeout,
            connect_timeout: t.connect_timeout,
            retry_schedule: t.retry_schedule,
            max_retry_duration: t.max_retry_duration,
            signature_tolerance: t.signature_tolerance,
            faults: WebhookFaults {
                duplicate_probability: t.duplicate_probability,
                reorder_window: t.reorder_window,
                disable_after: t.disable_after.map(|d| DisableAfter {
                    failures: d.failures,
                    within: d.within,
                }),
                clock_skew: t.clock_skew.map_or_else(ClockSkew::default, |c| ClockSkew {
                    probability: c.probability,
                    max: c.max,
                }),
                invalid_signature_probability: t.invalid_signature_probability,
            },
        }
    }
}

impl Default for WebhooksConfig {
    fn default() -> WebhooksConfig {
        let minutes = |m: u64| Duration::from_secs(60 * m);
        WebhooksConfig {
            delivery_delay: Distribution::Fixed { ms: 0 },
            response_timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            retry_schedule: vec![
                minutes(1),
                minutes(5),
                minutes(30),
                minutes(120),
                minutes(300),
                minutes(600),
            ],
            max_retry_duration: Duration::from_secs(3 * 86_400),
            signature_tolerance: Duration::from_secs(300),
            faults: WebhookFaults::default(),
        }
    }
}

impl DestinationConfig {
    /// Checks the destination on its own, at the config's version `default`: the error is the
    /// failing key relative to the destination, such as `enabled_events[1]`, and a message.
    pub(crate) fn check(&self, default: ApiVersion) -> Result<(), (String, String)> {
        let fail = |key: &str, message: String| Err((key.to_string(), message));
        if self.name.is_empty() {
            return fail("name", "must not be empty".to_string());
        }
        check_url(&self.url).or_else(|m| fail("url", m))?;
        if self.secret.is_empty() {
            return fail("secret", "must not be empty".to_string());
        }
        if self.enabled_events.is_empty() {
            return fail(
                "enabled_events",
                "must name at least one event type".to_string(),
            );
        }
        match self.payload {
            PayloadFormat::Snapshot => {
                if !self.events_from.is_empty() {
                    return fail(
                        "events_from",
                        "is for thin destinations; a snapshot one takes `connect`".to_string(),
                    );
                }
                let version = self.api_version.unwrap_or(default);
                let known = event_types(version);
                for (i, e) in self.enabled_events.iter().enumerate() {
                    if e != "*" && !known.contains(e) {
                        return fail(
                            &format!("enabled_events[{i}]"),
                            format!("`{e}` is not an event type of {} nor `*`", version.as_str()),
                        );
                    }
                }
            }
            PayloadFormat::Thin => {
                if self.connect {
                    return fail(
                        "connect",
                        "is for snapshot destinations; a thin one takes `events_from`".to_string(),
                    );
                }
                if self.api_version.is_some() {
                    return fail(
                        "api_version",
                        "is for snapshot destinations; thin notifications are unversioned"
                            .to_string(),
                    );
                }
                for (i, f) in self.events_from.iter().enumerate() {
                    if f != "@self" && f != "@accounts" {
                        return fail(
                            &format!("events_from[{i}]"),
                            format!("`{f}` is neither `@self` nor `@accounts`"),
                        );
                    }
                }
                let known = thin_event_types();
                for (i, e) in self.enabled_events.iter().enumerate() {
                    if !known.contains(e) {
                        return fail(
                            &format!("enabled_events[{i}]"),
                            format!(
                                "`{e}` is not a thin event type; a thin destination takes \
                                 exact types only, no patterns"
                            ),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// `events_from` with its default: `["@self"]` for a thin destination that names none.
    pub(crate) fn events_from(&self) -> Vec<String> {
        match self.payload {
            PayloadFormat::Thin if self.events_from.is_empty() => vec!["@self".to_string()],
            _ => self.events_from.clone(),
        }
    }
}

/// An `http://` URL with a host. The mock sends over plain HTTP only.
fn check_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("`{url}` is not a URL: {e}"))?;
    if parsed.scheme() != "http" {
        return Err(format!(
            "`{url}`: the mock sends over plain http only, not {}",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!("`{url}` has no host"));
    }
    Ok(())
}

impl Config {
    /// A config with every key but `seed` and `api_version` at its default.
    pub fn new(seed: u64, api_version: ApiVersion) -> Config {
        Config {
            seed,
            api_version,
            silent_changes: true,
            clock: ClockConfig::default(),
            history: HistoryConfig::default(),
            rates: Rates::default(),
            accounts: AccountsConfig::default(),
            payloads: PayloadsConfig::default(),
            api: ApiConfig::default(),
            events: EventsConfig::default(),
            webhooks: WebhooksConfig::default(),
            destinations: Vec::new(),
        }
    }

    /// The fault settings the mock starts with.
    pub(crate) fn faults(&self) -> FaultsConfig {
        FaultsConfig {
            api: self.api.faults.clone(),
            events: self.events.clone(),
            webhooks: self.webhooks.faults.clone(),
        }
    }

    /// Parses and validates a TOML config. An error names the TOML key path.
    pub fn from_toml_str(s: &str) -> Result<Config, MockError> {
        let de = toml::Deserializer::parse(s).map_err(|e| MockError::Config {
            key: String::new(),
            message: e.message().to_string(),
        })?;
        let config: Config = serde_path_to_error::deserialize(de).map_err(|e| {
            let key = key_of(e.path());
            let message = e.into_inner().message().to_string();
            // A missing field is reported at its table; the key names the field.
            let field = message
                .strip_prefix("missing field `")
                .and_then(|rest| rest.split('`').next());
            let key = match field {
                Some(f) if key.is_empty() => f.to_string(),
                Some(f) => format!("{key}.{f}"),
                None => key,
            };
            MockError::Config { key, message }
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Checks what the types alone cannot.
    pub fn validate(&self) -> Result<(), MockError> {
        if let Err((key, message)) = check_rates(&self.rates) {
            return invalid(&key, message);
        }
        for (name, rate) in [
            ("connect_rate", self.accounts.connect_rate),
            ("disconnect_rate", self.accounts.disconnect_rate),
        ] {
            if let Err(message) = check_rate(rate) {
                return invalid(&format!("accounts.{name}"), message);
            }
        }
        let initial = self.accounts.initial;
        if initial > MAX_INITIAL_ACCOUNTS {
            return invalid(
                "accounts.initial",
                format!("must be at most {MAX_INITIAL_ACCOUNTS}, got {initial}"),
            );
        }
        let scale = self.history.scale;
        if !scale.is_finite() || !(0.0..=MAX_HISTORY_SCALE).contains(&scale) {
            return invalid(
                "history.scale",
                format!(
                    "must be a finite number >= 0 and at most {MAX_HISTORY_SCALE}, got {scale}"
                ),
            );
        }
        let start = self.clock.start;
        if start < MIN_CLOCK_START || start > MAX_CLOCK_START {
            return invalid(
                "clock.start",
                format!(
                    "must be from {} to {}, got {} ms since the epoch",
                    MIN_CLOCK_START.rfc3339_millis(),
                    MAX_CLOCK_START.rfc3339_millis(),
                    start.0
                ),
            );
        }
        let duration = self.history.duration;
        if duration > MAX_HISTORY_DURATION {
            return invalid(
                "history.duration",
                format!("must be at most {MAX_HISTORY_DURATION:?}, got {duration:?}"),
            );
        }
        if start.minus(duration) < MIN_CLOCK_START {
            return invalid(
                "history.duration",
                format!(
                    "the world would begin before {}: `clock.start` minus {duration:?}",
                    MIN_CLOCK_START.rfc3339_millis()
                ),
            );
        }
        let speed = self.clock.speed;
        if !speed.is_finite() || speed <= 0.0 || speed > MAX_SPEED {
            return invalid(
                "clock.speed",
                format!("must be a finite number > 0 and at most {MAX_SPEED}, got {speed}"),
            );
        }
        if self.api.keys.is_empty() {
            return invalid("api.keys", "must hold at least one key".to_string());
        }
        if let Some(i) = self.api.keys.iter().position(String::is_empty) {
            return invalid(&format!("api.keys[{i}]"), "must not be empty".to_string());
        }
        if let Err(message) = check_tolerance(self.webhooks.signature_tolerance) {
            return invalid("webhooks.signature_tolerance", message);
        }
        if let Err((key, message)) = self.faults().check(self.webhooks.signature_tolerance) {
            return invalid(&key, message);
        }
        if self.payloads.nested_list_page_size == 0 {
            return invalid(
                "payloads.nested_list_page_size",
                "must be at least 1".to_string(),
            );
        }
        let cap = self.webhooks.delivery_delay.cap();
        if cap > MAX_DELIVERY_DELAY {
            return invalid(
                "webhooks.delivery_delay",
                format!(
                    "its cap must be at most {MAX_DELIVERY_DELAY:?} of simulated time, got {cap:?}"
                ),
            );
        }
        for (key, timeout) in [
            ("response_timeout", self.webhooks.response_timeout),
            ("connect_timeout", self.webhooks.connect_timeout),
        ] {
            if timeout.is_zero() || timeout > MAX_HTTP_TIMEOUT {
                return invalid(
                    &format!("webhooks.{key}"),
                    format!(
                        "must be longer than 0 and at most {MAX_HTTP_TIMEOUT:?}, got {timeout:?}"
                    ),
                );
            }
        }
        if let Some(i) = self
            .webhooks
            .retry_schedule
            .iter()
            .position(|d| d.is_zero() || *d > MAX_WEBHOOK_RETRY_DELAY)
        {
            return invalid(
                &format!("webhooks.retry_schedule[{i}]"),
                format!(
                    "must be longer than 0 and at most {MAX_WEBHOOK_RETRY_DELAY:?}, got {:?}",
                    self.webhooks.retry_schedule[i]
                ),
            );
        }
        let max = self.webhooks.max_retry_duration;
        if max > MAX_WEBHOOK_RETRY_DELAY {
            return invalid(
                "webhooks.max_retry_duration",
                format!("must be at most {MAX_WEBHOOK_RETRY_DELAY:?}, got {max:?}"),
            );
        }
        for (i, d) in self.destinations.iter().enumerate() {
            if self.destinations[..i].iter().any(|o| o.name == d.name) {
                return invalid(
                    &format!("destinations[{i}].name"),
                    format!("`{}` names an earlier destination too", d.name),
                );
            }
            if let Err((key, message)) = d.check(self.api_version) {
                return invalid(&format!("destinations[{i}].{key}"), message);
            }
        }
        Ok(())
    }
}

fn invalid(key: &str, message: String) -> Result<(), MockError> {
    Err(MockError::Config {
        key: key.to_string(),
        message,
    })
}

/// The dotted TOML key path, such as `rates.retry_schedule[1]`; empty at the top.
fn key_of(path: &serde_path_to_error::Path) -> String {
    let mut key = String::new();
    for segment in path.iter() {
        match segment {
            Segment::Seq { index } => key.push_str(&format!("[{index}]")),
            Segment::Map { key: k } => {
                if !key.is_empty() {
                    key.push('.');
                }
                key.push_str(k);
            }
            Segment::Enum { variant } => {
                if !key.is_empty() {
                    key.push('.');
                }
                key.push_str(variant);
            }
            Segment::Unknown => {}
        }
    }
    key
}

fn yes() -> bool {
    true
}

fn api_version<'de, D: Deserializer<'de>>(d: D) -> Result<ApiVersion, D::Error> {
    let s = String::deserialize(d)?;
    ApiVersion::parse(&s).ok_or_else(|| {
        let supported: Vec<&str> = ApiVersion::ALL.iter().map(|v| v.as_str()).collect();
        serde::de::Error::custom(format!(
            "unsupported API version `{s}`; the mock serves {}",
            supported.join(", ")
        ))
    })
}

fn optional_api_version<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ApiVersion>, D::Error> {
    api_version(d).map(Some)
}

/// A duration string such as `"30s"` (as `history.duration`).
fn duration<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    let s = String::deserialize(d)?;
    parse_duration(&s).ok_or_else(|| bad_duration(&s))
}

fn durations<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Duration>, D::Error> {
    Vec::<String>::deserialize(d)?
        .iter()
        .map(|s| parse_duration(s).ok_or_else(|| bad_duration(s)))
        .collect()
}

fn bad_duration<E: serde::de::Error>(s: &str) -> E {
    E::custom(format!(
        "invalid duration `{s}`; expected a whole number and a unit, such as \"250ms\", \"90s\", \"10m\", \"2h\" or \"3d\""
    ))
}

fn sim_time<'de, D: Deserializer<'de>>(d: D) -> Result<SimTime, D::Error> {
    let s = String::deserialize(d)?;
    DateTime::parse_from_rfc3339(&s)
        .map(|t| SimTime(t.timestamp_millis()))
        .map_err(|e| {
            serde::de::Error::custom(format!(
                "invalid time `{s}` ({e}); expected RFC 3339, such as \"2026-01-01T00:00:00Z\""
            ))
        })
}
