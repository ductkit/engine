//! Performance (spec 14): a mock with 30 days of busy history starts quickly.
//!
//! Ignored in the ordinary run. Run it in release:
//!
//! ```sh
//! cargo test -p ductkit-stripe-mock --release --test perf -- --ignored
//! ```
//!
//! A debug build is several times slower and proves nothing about the target, so the test
//! fails there, saying it must be run with `--release`.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::time::{Duration, Instant};

use ductkit_stripe_mock::{
    ApiVersion, Config, Distribution, LateTail, MockStripe, Rates, StaleRead,
};

const SEC: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(86_400);

/// The acceptance scenario's hourly rates per scope (`tests/acceptance/scenario.rs`).
fn busy_rates() -> Rates {
    Rates {
        create_customer: 6.0,
        update_customer: 4.0,
        delete_customer: 0.8,
        create_product: 1.5,
        update_product: 0.8,
        archive_product: 0.4,
        delete_product: 0.4,
        create_price: 2.0,
        update_price: 0.8,
        archive_price: 0.4,
        start_subscription: 2.0,
        cancel_subscription: 1.0,
        update_subscription: 0.8,
        one_off_invoice: 1.5,
        update_invoice: 0.8,
        create_invoice_item: 1.0,
        delete_invoice_item: 0.4,
        one_off_payment: 2.0,
        refund: 0.8,
        detach_payment_method: 0.4,
        checkout: 1.0,
        ..Rates::default()
    }
}

/// The acceptance scenario's config (the platform and two connected accounts, its rates and
/// faults), with no destinations and 30 days of history.
fn config() -> Config {
    let mut c = Config::new(7, ApiVersion::Endive);
    c.accounts.initial = 2;
    c.history.duration = 30 * DAY;
    c.rates = busy_rates();
    c.events.visibility_lag = Some(Distribution::Lognormal {
        median_ms: 200,
        p99_ms: 5_000,
        max_ms: 10_000,
    });
    c.events.late_tail = Some(LateTail {
        probability: 0.05,
        min: 30 * SEC,
        max: 10 * MINUTE,
    });
    c.events.same_second_shuffle = true;
    c.webhooks.retry_schedule = vec![30 * MINUTE];
    c.webhooks.faults.duplicate_probability = 0.05;
    c.webhooks.faults.reorder_window = 5 * SEC;
    c.api.faults.stale_read = StaleRead {
        probability: 0.2,
        max_lag: 10 * MINUTE,
    };
    c.api.faults.pagination_writes = 0.2;
    c.api.faults.errors.p500 = 0.01;
    c
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a release-build timing: cargo test --release --test perf -- --ignored"]
async fn thirty_days_of_history_starts_quickly() {
    if cfg!(debug_assertions) {
        panic!(
            "thirty_days_of_history_starts_quickly measures a release build: run it with \
             cargo test -p ductkit-stripe-mock --release --test perf -- --ignored"
        );
    }
    let began = Instant::now();
    let m = MockStripe::start(config()).await.expect("start");
    let took = began.elapsed();
    let events = m.event_timeline().len();
    eprintln!("30 days of busy history: start took {took:?} ({events} events)");
    assert!(events > 10_000, "the history is not busy: {events} events");
    assert!(took < Duration::from_secs(10), "start took {took:?}");
}
