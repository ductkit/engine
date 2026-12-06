mod common;

use std::time::{Duration, Instant};

use common::mock_with;
use ductkit_stripe_mock::{
    AccountApi, AccountInfo, AccountKind, Action, Config, Configuration, CustomerUpdate,
    DestinationConfig, DurationStr, InvoiceOutcome, MockError, NewCustomer, ObjectType,
    PayloadFormat, ScheduleEndBehavior, SubscribeFilter,
};
use serde_json::json;

const FULL: &str = r#"
seed = 7
[clock]
mode = "wall"
start = "2026-03-01T12:30:00Z"
speed = 60.0
[history]
duration = "90d"
scale = 0.5
[api]
keys = ["sk_test_a", "sk_test_b"]
latency = { distribution = "lognormal", median_ms = 20.0, p99_ms = 400.0 }
rate_limit = { requests_per_second = 25.0, burst = 30 }
errors = { "500" = 0.1, "503" = 0.05, timeout = 0.02, reset = 0.01 }
stale_read = { probability = 0.2, max_lag = "1500ms" }
pagination_writes = { probability = 0.3 }
[actions]
new_customer = 12.0
start_subscription = 4.0
cancel_subscription = 1.5
catalog_change = 0.5
one_off_invoice = 2.0
renew_subscription_cycle = "off"
step_delay = { distribution = "fixed", ms = 250 }
payment_failure_probability = 0.25
[churn.customer]
update = 3.0
delete = 0.2
[churn.product]
update = 0.5
archive = 0.1
[churn.price]
update = 0.4
archive = 0.2
[churn.subscription]
update = 1.0
[churn.invoice]
update = 0.7
[churn.account]
update = 0.6
[events]
visibility_lag = { distribution = "lognormal", median_ms = 200.0, p99_ms = 5000.0 }
late_tail = { probability = 0.001, min = "30s", max = "10m" }
same_second_shuffle = true
[event_retention]
window = "2d"
[webhooks]
delivery_delay = { distribution = "fixed", ms = 40 }
duplicate_probability = 0.1
reorder_window = "5s"
response_timeout = "3s"
retry_schedule = ["1s", "2s", "1m"]
max_retry_duration = "12h"
disable_after_failures = "1h"
signature_tolerance = "5m"
clock_skew = { probability = 0.1, max = "10m" }
invalid_signature_probability = 0.05
[payloads]
nested_list_page_size = 3
[accounts]
connect = true
connected_accounts = { initial = 4, connect_rate = 0.5, deauthorize_rate = 0.1 }
account_api = { v1 = 0.25, v2 = 0.75 }
account_types = { standard = 0.2, express = 0.3, custom = 0.5 }
[[destinations]]
name = "snapshot"
url = "http://127.0.0.1:4000/a"
payload = "snapshot"
enabled_events = ["*"]
connect = true
secret = "whsec_one"
[[destinations]]
name = "thin"
url = "http://127.0.0.1:4000/b"
payload = "thin"
enabled_events = ["v1.customer.*", "v1.invoice.*"]
events_from = ["@self", "@accounts"]
"#;

fn assert_round_trips(c: &Config) {
    let toml = toml::to_string(c).expect("serializes to TOML");
    assert_eq!(&Config::from_toml_str(&toml).expect("TOML parses"), c);
    let json = serde_json::to_value(c).expect("serializes to JSON");
    assert_eq!(&serde_json::from_value::<Config>(json).unwrap(), c);
}

#[test]
fn config_round_trips() {
    assert_round_trips(&Config::default());
    let c = Config::from_toml_str(FULL).unwrap();
    assert_eq!(c.destinations.len(), 2);
    assert_round_trips(&c);
    for (connect, v1, v2) in [(true, 1.0, 0.0), (true, 0.0, 1.0), (false, 0.5, 0.5)] {
        let mut c = Config::default();
        c.accounts.connect = connect;
        c.accounts.account_api.v1 = v1;
        c.accounts.account_api.v2 = v2;
        assert_round_trips(&c);
    }
    // Absent options stay absent.
    let toml = toml::to_string(&Config::default()).unwrap();
    assert!(!toml.contains("rate_limit"), "{toml}");
}

#[test]
fn duration_serializes_compactly() {
    for (ms, text) in [
        (90_000, "90s"),
        (3_600_000, "1h"),
        (1_500, "1500ms"),
        (172_800_000, "2d"),
    ] {
        assert_eq!(serde_json::to_value(DurationStr(ms)).unwrap(), json!(text));
        let back: DurationStr = serde_json::from_value(json!(text)).unwrap();
        assert_eq!(back, DurationStr(ms));
    }
}

#[test]
fn actions_round_trip() {
    let actions = vec![
        Action::NewCustomer,
        Action::CatalogChange,
        Action::Archive {
            id: "prod_1".into(),
        },
        Action::OneOffInvoice {
            customer: None,
            outcome: None,
        },
        Action::OneOffInvoice {
            customer: Some("cus_1".into()),
            outcome: Some(InvoiceOutcome::Uncollectible),
        },
        Action::StartSubscription {
            customer: None,
            prices: None,
        },
        Action::StartSubscription {
            customer: Some("cus_1".into()),
            prices: Some(vec!["price_1".into(), "price_2".into()]),
        },
        Action::CancelSubscription {
            id: None,
            at_period_end: None,
        },
        Action::CancelSubscription {
            id: Some("sub_1".into()),
            at_period_end: Some(true),
        },
        Action::BillingCatalogChange,
        Action::DeleteCoupon {
            id: "AbCd1234".into(),
        },
        Action::CreateInvoiceItem {
            customer: Some("cus_1".into()),
            price: Some("price_1".into()),
            quantity: Some(2),
        },
        Action::DeleteInvoiceItem {
            id: Some("ii_1".into()),
        },
        Action::AddDiscount {
            customer: Some("cus_1".into()),
            subscription: None,
            coupon: Some("AbCd1234".into()),
            promotion_code: None,
        },
        Action::RemoveDiscount {
            id: Some("di_1".into()),
        },
        Action::CreditNote {
            invoice: Some("in_1".into()),
            amount: Some(100),
            lines: Some(false),
        },
        Action::VoidCreditNote {
            id: Some("cn_1".into()),
        },
        Action::ScheduleSubscription {
            customer: Some("cus_1".into()),
            end_behavior: Some(ScheduleEndBehavior::Cancel),
        },
        Action::CancelSubscriptionSchedule {
            id: Some("sub_sched_1".into()),
        },
    ];
    for a in actions {
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(serde_json::from_value::<Action>(v).unwrap(), a);
    }
    assert_eq!(
        serde_json::to_value(Action::NewCustomer).unwrap(),
        json!({"type": "new_customer"})
    );
    assert_eq!(
        serde_json::to_value(Action::BillingCatalogChange).unwrap(),
        json!({"type": "billing_catalog_change"})
    );
    assert_eq!(
        serde_json::to_value(Action::DeleteCoupon { id: "c".into() }).unwrap(),
        json!({"type": "delete_coupon", "id": "c"})
    );
    // `price` and `quantity` may be left out.
    assert_eq!(
        serde_json::from_value::<Action>(json!({"type": "create_invoice_item", "customer": null}))
            .unwrap(),
        Action::CreateInvoiceItem {
            customer: None,
            price: None,
            quantity: None,
        }
    );
    assert_eq!(
        serde_json::to_value(Action::DeleteInvoiceItem { id: None }).unwrap(),
        json!({"type": "delete_invoice_item", "id": null})
    );
    // Every field of `add_discount` may be left out.
    assert_eq!(
        serde_json::from_value::<Action>(json!({"type": "add_discount"})).unwrap(),
        Action::AddDiscount {
            customer: None,
            subscription: None,
            coupon: None,
            promotion_code: None,
        }
    );
    assert_eq!(
        serde_json::to_value(Action::RemoveDiscount { id: None }).unwrap(),
        json!({"type": "remove_discount", "id": null})
    );
    // Both fields of `credit_note` may be left out.
    assert_eq!(
        serde_json::from_value::<Action>(json!({"type": "credit_note"})).unwrap(),
        Action::CreditNote {
            invoice: None,
            amount: None,
            lines: None,
        }
    );
    assert_eq!(
        serde_json::to_value(Action::VoidCreditNote { id: None }).unwrap(),
        json!({"type": "void_credit_note", "id": null})
    );
    assert_eq!(
        serde_json::from_value::<Action>(
            json!({"type": "schedule_subscription", "end_behavior": "release"})
        )
        .unwrap(),
        Action::ScheduleSubscription {
            customer: None,
            end_behavior: Some(ScheduleEndBehavior::Release),
        }
    );
    assert_eq!(
        serde_json::to_value(Action::CancelSubscriptionSchedule { id: None }).unwrap(),
        json!({"type": "cancel_subscription_schedule", "id": null})
    );
    for o in [
        InvoiceOutcome::DeleteDraft,
        InvoiceOutcome::Paid,
        InvoiceOutcome::Void,
        InvoiceOutcome::Uncollectible,
    ] {
        let v = serde_json::to_value(o).unwrap();
        assert_eq!(serde_json::from_value::<InvoiceOutcome>(v).unwrap(), o);
    }
    let updates = vec![
        CustomerUpdate::SetEmail(Some("a@example.com".into())),
        CustomerUpdate::SetEmail(None),
        CustomerUpdate::SetName(Some("Zoe".into())),
        CustomerUpdate::SetName(None),
        CustomerUpdate::SetDescription(Some("d".into())),
        CustomerUpdate::SetDescription(None),
        CustomerUpdate::SetMetadata {
            key: "k".into(),
            value: "v".into(),
        },
        CustomerUpdate::RemoveMetadata { key: "k".into() },
    ];
    for u in updates {
        let v = serde_json::to_value(&u).unwrap();
        assert_eq!(serde_json::from_value::<CustomerUpdate>(v).unwrap(), u);
    }
    let mut new = NewCustomer::default();
    let v = serde_json::to_value(&new).unwrap();
    assert_eq!(serde_json::from_value::<NewCustomer>(v).unwrap(), new);
    new.email = Some("a@example.com".into());
    new.metadata.insert("k".into(), "v".into());
    let v = serde_json::to_value(&new).unwrap();
    assert_eq!(serde_json::from_value::<NewCustomer>(v).unwrap(), new);
}

#[test]
fn account_types_round_trip() {
    assert_eq!(serde_json::to_value(AccountApi::V1).unwrap(), json!("v1"));
    assert_eq!(serde_json::to_value(AccountApi::V2).unwrap(), json!("v2"));
    let info = AccountInfo {
        id: "acct_1".into(),
        api: AccountApi::V2,
        kind: AccountKind::V2,
        configurations: vec![Configuration::Merchant, Configuration::Recipient],
        connected: true,
    };
    let v = serde_json::to_value(&info).unwrap();
    assert_eq!(serde_json::from_value::<AccountInfo>(v).unwrap(), info);
}

#[tokio::test]
async fn dump_state_lists_live_objects() {
    let m = mock_with("[accounts]\nconnect = true").await;
    let keep = m.create_customer(NewCustomer::default()).unwrap();
    let gone = m.create_customer(NewCustomer::default()).unwrap();
    m.delete_customer(&gone).unwrap();
    let acct = m.connect_account(AccountApi::V1).unwrap();
    m.account(&acct)
        .create_customer(NewCustomer::default())
        .unwrap();

    let dump = m.dump_state(&SubscribeFilter::default());
    let scopes = dump["scopes"].as_array().unwrap();
    assert_eq!(scopes.len(), 2);
    assert_eq!(scopes[0]["account"], json!(null));
    assert_eq!(scopes[1]["account"], json!(acct));
    let platform = &scopes[0]["objects"];
    assert_eq!(platform["customer"].as_array().unwrap().len(), 1);
    assert_eq!(platform["customer"][0]["id"], json!(keep));
    assert_eq!(platform["account"].as_array().unwrap().len(), 1);
    assert_eq!(platform.as_object().unwrap().len(), 2);
    assert_eq!(
        scopes[1]["objects"]["customer"].as_array().unwrap().len(),
        1
    );
    assert_eq!(dump["at"], json!(m.now()));

    let only_platform = m.dump_state(&SubscribeFilter {
        accounts: Some(vec![None]),
        ..Default::default()
    });
    assert_eq!(only_platform["scopes"].as_array().unwrap().len(), 1);

    let customers = m.dump_state(&SubscribeFilter {
        object_types: Some(vec![ObjectType::Customer]),
        ..Default::default()
    });
    assert_eq!(
        customers["scopes"][0]["objects"].as_object().unwrap().len(),
        1
    );
}

#[tokio::test]
async fn effective_config_reflects_updates() {
    let m = mock_with(
        "[[destinations]]\nname = \"snap\"\nurl = \"http://127.0.0.1:9/a\"\npayload = \"snapshot\"\nenabled_events = [\"*\"]",
    )
    .await;
    m.update_api_config(|c| c.stale_read.probability = 0.5)
        .unwrap();
    m.update_webhooks_config(|c| c.duplicate_probability = 0.25)
        .unwrap();
    m.update_events_config(|c| c.same_second_shuffle = true)
        .unwrap();
    m.update_actions_config(|c| c.new_customer = 3.0).unwrap();
    let info = m
        .add_destination(DestinationConfig {
            name: "thin".into(),
            url: "http://127.0.0.1:9/b".into(),
            payload: PayloadFormat::Thin,
            enabled_events: vec!["v1.customer.*".into()],
            connect: false,
            events_from: None,
            secret: None,
            enabled: true,
            api_version: None,
        })
        .unwrap();
    let off = m
        .add_destination(DestinationConfig {
            name: "off".into(),
            url: "http://127.0.0.1:9/c".into(),
            payload: PayloadFormat::Snapshot,
            enabled_events: vec!["*".into()],
            connect: false,
            events_from: None,
            secret: None,
            enabled: false,
            api_version: None,
        })
        .unwrap();
    assert!(!off.enabled, "created disabled");
    m.set_destination_enabled(&info.id, false).unwrap();
    m.set_destination_enabled(&info.id, true).unwrap();
    let c = m.effective_config();
    assert_eq!(c.destinations.len(), 3);
    assert!(c.destinations[0].enabled);
    assert!(c.destinations[1].enabled);
    assert!(!c.destinations[2].enabled);
    let toml = toml::to_string(&c).unwrap();
    assert!(toml.contains("enabled = false"), "{toml}");
    assert_eq!(toml.matches("enabled = ").count(), 1, "{toml}");
    m.remove_destination(&off.id).unwrap();
    let c = m.effective_config();
    assert_eq!(c.api.stale_read.probability, 0.5);
    assert_eq!(c.webhooks.duplicate_probability, 0.25);
    assert!(c.events.same_second_shuffle);
    assert_eq!(c.actions.new_customer, 3.0);
    assert_eq!(c.destinations.len(), 2);
    assert_eq!(c.destinations[0].name, "snap");
    assert_eq!(
        c.destinations[0].secret.as_deref(),
        Some(m.destinations()[0].secret.as_str())
    );
    assert_eq!(
        c.destinations[1].events_from,
        Some(vec!["@self".to_string()])
    );
    assert_eq!(
        c.destinations[1].secret.as_deref(),
        Some(info.secret.as_str())
    );
    c.validate().unwrap();
    let toml = toml::to_string(&c).unwrap();
    assert_eq!(Config::from_toml_str(&toml).unwrap(), c);
}

#[tokio::test]
async fn set_speed_needs_wall() {
    let m = mock_with("").await;
    assert!(matches!(m.set_speed(2.0), Err(MockError::ClockMode(_))));
}

#[tokio::test]
async fn set_speed_changes_rate() {
    let m = mock_with("[clock]\nmode = \"wall\"\nspeed = 1.0").await;
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert!(
            matches!(m.set_speed(bad), Err(MockError::Config(_))),
            "{bad}"
        );
    }
    // `real` is taken before `set_speed` anchors, and its elapsed time is read after
    // `pause` ticks, so it spans the whole simulated interval: a sound upper bound.
    // The 200 ms sleep lies inside the interval: a sound lower bound (with 20%
    // slack for timer granularity).
    let real = Instant::now();
    m.set_speed(3600.0).unwrap();
    let before = m.now();
    tokio::time::sleep(Duration::from_millis(200)).await;
    m.pause().unwrap();
    let elapsed_secs = real.elapsed().as_secs_f64();
    let minutes = (m.now().0 - before.0) as f64 / 60_000.0;
    let upper = elapsed_secs * 60.0;
    let lower = 0.2 * 60.0 * 0.8;
    assert!(
        (lower..=upper).contains(&minutes),
        "advanced {minutes} simulated minutes in {elapsed_secs} s (bounds {lower}..={upper})"
    );

    // Slowing down does not make simulated time jump: everything `set_speed(1.0)`
    // catches up happened at 3600x since `resume` anchored, after `real`.
    let real = Instant::now();
    m.resume().unwrap();
    let before = m.now();
    m.set_speed(1.0).unwrap();
    let after = m.now();
    let bound_ms = real.elapsed().as_secs_f64() * 3600.0 * 1000.0;
    assert!(
        ((after.0 - before.0) as f64) <= bound_ms,
        "jumped {} ms (bound {bound_ms})",
        after.0 - before.0
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    m.pause().unwrap();
    let slow_ms = m.now().0 - after.0;
    assert!(slow_ms < 10_000, "advanced {slow_ms} ms at speed 1");
}

#[test]
fn durations_over_100_years_are_rejected_at_the_limit_they_pass() {
    const MAX: i64 = 3_153_600_000_000;
    let ok = |toml: String| Config::from_toml_str(&toml).map(|_| ());
    let rejects = |toml: String| match Config::from_toml_str(&toml) {
        Ok(_) => panic!("accepted: {toml}"),
        Err(e) => {
            let m = e.to_string();
            assert!(m.contains("100 years"), "names the limit: {m}");
        }
    };
    let cases = [
        "[history]\nduration = \"{}\"",
        "[event_retention]\nwindow = \"{}\"",
        "[api]\nstale_read = {{ max_lag = \"{}\" }}",
        "[events]\nlate_tail = {{ min = \"1ms\", max = \"{}\" }}",
        "[webhooks]\nreorder_window = \"{}\"",
        "[webhooks]\nresponse_timeout = \"{}\"",
        "[webhooks]\nretry_schedule = [\"1s\", \"{}\"]",
        "[webhooks]\nmax_retry_duration = \"{}\"",
        "[webhooks]\ndisable_after_failures = \"{}\"",
        "[webhooks]\nsignature_tolerance = \"{}\"",
        "[webhooks]\nclock_skew = {{ probability = 0.5, max = \"{}\" }}",
    ];
    for case in cases {
        let at = case
            .replace("{}", &format!("{MAX}ms"))
            .replace("{{", "{")
            .replace("}}", "}");
        ok(at.clone()).unwrap_or_else(|e| panic!("{at}: {e}"));
        let over = case
            .replace("{}", &format!("{}ms", MAX + 1))
            .replace("{{", "{")
            .replace("}}", "}");
        rejects(over);
    }
    for key in [
        "api.latency",
        "actions.step_delay",
        "events.visibility_lag",
        "webhooks.delivery_delay",
    ] {
        let (section, name) = key.split_once('.').unwrap();
        let at = format!("[{section}]\n{name} = {{ distribution = \"fixed\", ms = {MAX} }}");
        ok(at.clone()).unwrap_or_else(|e| panic!("{at}: {e}"));
        rejects(format!(
            "[{section}]\n{name} = {{ distribution = \"fixed\", ms = {} }}",
            MAX + 1
        ));
        rejects(format!(
            "[{section}]\n{name} = {{ distribution = \"lognormal\", median_ms = 1, p99_ms = 1e300 }}"
        ));
    }
}

#[test]
fn clock_speed_is_capped() {
    assert!(Config::from_toml_str("clock = { speed = 1000000.0 }").is_ok());
    let e = Config::from_toml_str("clock = { speed = 1000000.5 }").unwrap_err();
    assert!(e.to_string().contains("clock.speed"), "{e}");
    assert!(Config::from_toml_str("clock = { speed = 1e300 }").is_err());
}
