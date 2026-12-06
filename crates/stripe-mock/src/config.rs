//! The mock's configuration (spec 12.3): a Rust struct, loadable from TOML, validated as a
//! whole at `start`. Unknown keys are errors. A section arrives with its behaviour: keys of
//! sections not built yet are unknown keys too.

use chrono::DateTime;
use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::{HistoryConfig, Rates, SimTime};
use serde::{Deserialize, Deserializer};
use serde_path_to_error::Segment;

use crate::MockError;

/// The largest `clock.speed`: simulated seconds per real second.
pub const MAX_SPEED: f64 = 1_000_000.0;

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
    #[serde(default)]
    pub payloads: PayloadsConfig,
    #[serde(default)]
    pub api: ApiConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClockMode {
    /// Simulated time moves only when the handle steps it.
    Virtual,
    /// Simulated time follows real elapsed time multiplied by `speed`.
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
    /// The page size of embedded and nested lists.
    pub nested_list_page_size: usize,
}

impl Default for PayloadsConfig {
    fn default() -> PayloadsConfig {
        PayloadsConfig {
            nested_list_page_size: 10,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiConfig {
    /// The API keys the server accepts as `Authorization: Bearer <key>`.
    pub keys: Vec<String>,
}

impl Default for ApiConfig {
    fn default() -> ApiConfig {
        ApiConfig {
            keys: vec!["sk_test_mock".to_string()],
        }
    }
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
            payloads: PayloadsConfig::default(),
            api: ApiConfig::default(),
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
            retry_schedule: _,
        } = &self.rates;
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
            let rate = *rate;
            if !rate.is_finite() || rate < 0.0 {
                return invalid(
                    &format!("rates.{name}"),
                    format!("must be a finite rate >= 0, got {rate}"),
                );
            }
        }
        let p = *payment_failure_probability;
        if !(0.0..=1.0).contains(&p) {
            return invalid(
                "rates.payment_failure_probability",
                format!("must be between 0 and 1, got {p}"),
            );
        }
        let scale = self.history.scale;
        if !scale.is_finite() || scale < 0.0 {
            return invalid(
                "history.scale",
                format!("must be a finite number >= 0, got {scale}"),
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
        if self.payloads.nested_list_page_size == 0 {
            return invalid(
                "payloads.nested_list_page_size",
                "must be at least 1".to_string(),
            );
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
