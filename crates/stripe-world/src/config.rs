//! The world's configuration.

use std::time::Duration;

use serde::Deserialize;

use crate::id::AccountId;
use crate::time::SimTime;

#[derive(Clone, Debug)]
pub struct WorldConfig {
    pub seed: u64,
    /// The simulated clock's start.
    pub start: SimTime,
    /// Whether silent writes stay silent (spec 8.2); off, each does what its `when_off` says.
    pub silent_changes: bool,
    pub platform_account: AccountId,
    pub nested_list_page_size: usize,
    /// The generator's rates (spec 8.5).
    pub rates: Rates,
    /// Activity generated before `start` (spec 8.5).
    pub history: Option<HistoryConfig>,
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
    /// The delays of a failed invoice payment's retries (dunning).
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

#[cfg(test)]
mod tests {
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
}
