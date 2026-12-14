//! The world's configuration.

use std::time::Duration;

use serde::{Deserialize, Deserializer};

use crate::id::AccountId;
use crate::time::SimTime;

#[derive(Clone, Debug)]
pub struct WorldConfig {
    pub seed: u64,
    /// The simulated clock's start.
    pub start: SimTime,
    /// Whether silent writes stay silent (spec 8.2); off, each does what its `when_off` says.
    pub silent_changes: bool,
    /// The platform and its connected accounts (spec 5.2).
    pub accounts: AccountsConfig,
    pub nested_list_page_size: usize,
    /// The generator's rates (spec 8.5).
    pub rates: Rates,
    /// Activity generated before `start` (spec 8.5).
    pub history: Option<HistoryConfig>,
}

/// The platform's account and its connected accounts (spec 5.2, 12.3).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccountsConfig {
    /// The platform's own account ID.
    pub platform_account: AccountId,
    /// Accounts connected at the clock's first time, in order, before any other activity.
    pub initial: u32,
    /// How often an account connects, per simulated hour; drawn in the platform's scope.
    pub connect_rate: f64,
    /// How often a connected account disconnects, per simulated hour; the account is drawn
    /// among the connected ones.
    pub disconnect_rate: f64,
}

impl Default for AccountsConfig {
    fn default() -> AccountsConfig {
        AccountsConfig {
            platform_account: AccountId::parse("acct_1PlatformMock000")
                .expect("a valid account ID"),
            initial: 0,
            connect_rate: 0.0,
            disconnect_rate: 0.0,
        }
    }
}

/// How often the generator draws each flow, per simulated hour (spec 12.3). A rate of 0
/// never draws the flow. Rates of flows not built yet are accepted and ignored.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rates {
    pub create_customer: f64,
    pub update_customer: f64,
    pub delete_customer: f64,
    pub create_product: f64,
    pub update_product: f64,
    pub archive_product: f64,
    pub delete_product: f64,
    pub create_price: f64,
    pub update_price: f64,
    pub archive_price: f64,
    pub start_subscription: f64,
    pub cancel_subscription: f64,
    pub update_subscription: f64,
    pub one_off_invoice: f64,
    pub update_invoice: f64,
    pub create_invoice_item: f64,
    pub delete_invoice_item: f64,
    pub one_off_payment: f64,
    pub refund: f64,
    pub detach_payment_method: f64,
    pub checkout: f64,
    /// The chance that a payment fails.
    pub payment_failure_probability: f64,
    /// The delays of a failed invoice payment's retries (dunning). In config files, a list
    /// of duration strings such as `"3d"`.
    #[serde(deserialize_with = "durations")]
    pub retry_schedule: Vec<Duration>,
}

impl Default for Rates {
    fn default() -> Rates {
        Rates {
            create_customer: 0.0,
            update_customer: 0.0,
            delete_customer: 0.0,
            create_product: 0.0,
            update_product: 0.0,
            archive_product: 0.0,
            delete_product: 0.0,
            create_price: 0.0,
            update_price: 0.0,
            archive_price: 0.0,
            start_subscription: 0.0,
            cancel_subscription: 0.0,
            update_subscription: 0.0,
            one_off_invoice: 0.0,
            update_invoice: 0.0,
            create_invoice_item: 0.0,
            delete_invoice_item: 0.0,
            one_off_payment: 0.0,
            refund: 0.0,
            detach_payment_method: 0.0,
            checkout: 0.0,
            payment_failure_probability: 0.1,
            retry_schedule: vec![Duration::from_secs(3 * 24 * 3600)],
        }
    }
}

/// The generator runs over `duration` before the clock's start, at every rate times `scale`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    /// In config files, a duration string such as `"90d"`.
    #[serde(deserialize_with = "duration")]
    pub duration: Duration,
    pub scale: f64,
}

impl Default for HistoryConfig {
    fn default() -> HistoryConfig {
        HistoryConfig {
            duration: Duration::ZERO,
            scale: 1.0,
        }
    }
}

/// A duration written as a whole number and a unit: `ms`, `s`, `m`, `h` or `d`, such as
/// `"250ms"`, `"90s"` or `"3d"`. `None` for anything else, or when it overflows.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let split = s.find(|c: char| !c.is_ascii_digit())?;
    if split == 0 {
        return None;
    }
    let (num, unit) = s.split_at(split);
    let n: u64 = num.parse().ok()?;
    let ms_per_unit: u64 = match unit {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    n.checked_mul(ms_per_unit).map(Duration::from_millis)
}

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

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    #[test]
    fn rates_and_history_default_from_an_empty_table() {
        let rates: Rates = serde_json::from_str(r#"{"create_customer": 2.5}"#).unwrap();
        assert_eq!(
            rates,
            Rates {
                create_customer: 2.5,
                ..Rates::default()
            }
        );
        assert_eq!(rates.payment_failure_probability, 0.1);
        assert_eq!(rates.retry_schedule, [Duration::from_secs(3 * 24 * 3600)]);
        assert!(serde_json::from_str::<Rates>(r#"{"nope": 1.0}"#).is_err());
        let history: HistoryConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(history, HistoryConfig::default());
        assert_eq!(history.scale, 1.0);
    }

    #[test]
    fn accounts_default_and_load() {
        let a: AccountsConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(a, AccountsConfig::default());
        assert_eq!(a.platform_account.as_str(), "acct_1PlatformMock000");
        let a: AccountsConfig =
            serde_json::from_str(r#"{"platform_account": "acct_1234567890abcdef", "initial": 2}"#)
                .unwrap();
        assert_eq!(a.platform_account.as_str(), "acct_1234567890abcdef");
        assert_eq!(a.initial, 2);
        assert!(
            serde_json::from_str::<AccountsConfig>(r#"{"platform_account": "acct_x"}"#).is_err()
        );
    }

    #[test]
    fn durations_parse_with_units() {
        assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("10m"), Some(Duration::from_secs(600)));
        assert_eq!(parse_duration("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_duration("3d"), Some(Duration::from_secs(3 * 86_400)));
        assert_eq!(parse_duration("0s"), Some(Duration::ZERO));
        assert_eq!(parse_duration("0ms"), Some(Duration::ZERO));
    }

    #[test]
    fn bad_durations_are_refused() {
        for s in ["", "3", "d", "3x", "-3d", "3 d", "1.5h", "3D", "s3", "3dd"] {
            assert_eq!(parse_duration(s), None, "{s:?}");
        }
        // Overflows u64 milliseconds, and u64 itself.
        assert_eq!(parse_duration("18446744073709551615d"), None);
        assert_eq!(parse_duration("99999999999999999999ms"), None);
    }

    #[test]
    fn config_durations_are_strings() {
        let rates: Rates = serde_json::from_str(r#"{"retry_schedule": ["1d", "36h"]}"#).unwrap();
        assert_eq!(
            rates.retry_schedule,
            [Duration::from_secs(86_400), Duration::from_secs(36 * 3600)]
        );
        assert!(serde_json::from_str::<Rates>(r#"{"retry_schedule": ["soon"]}"#).is_err());
        let history: HistoryConfig = serde_json::from_str(r#"{"duration": "90s"}"#).unwrap();
        assert_eq!(history.duration, Duration::from_secs(90));
        assert!(
            serde_json::from_str::<HistoryConfig>(r#"{"duration": {"secs": 1, "nanos": 0}}"#)
                .is_err()
        );
    }
}
