//! API versions (spec section 7.5): one simulation served at every supported version.
//!
//! Every payload is checked against the vendored OpenAPI spec of the version it was served
//! at, by a validator that reads the spec file itself (`tests/spec_validator`). The older
//! versions' fields are then compared with the pinned version's, which the calibrated tests
//! cover: an older rendering must say the same thing in its own shape.

mod common;
mod spec_validator;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use std::time::Duration;

use common::{Receiver, mock_with};
use ductkit_stripe_mock::stripe::check_payload;
use ductkit_stripe_mock::{
    MockStripe, ObjectType, PINNED_API_VERSION, SUPPORTED_API_VERSIONS, api_version_changes,
    expand_paths,
};
use serde_json::{Value, json};
use spec_validator::Spec;

const DAHLIA: &str = "2026-08-26.dahlia";
const ACACIA: &str = "2025-02-24.acacia";

/// The vendored spec of each supported version.
fn spec(version: &str) -> &'static Spec {
    static SPECS: OnceLock<BTreeMap<&'static str, Spec>> = OnceLock::new();
    SPECS
        .get_or_init(|| {
            SUPPORTED_API_VERSIONS
                .iter()
                .map(|v| (*v, Spec::load(v)))
                .collect()
        })
        .get(version)
        .unwrap_or_else(|| panic!("{version} is not supported"))
}

/// Panics unless `v` conforms to the spec of `version`. At the pinned version it must also
/// pass the library's own check, so the two checkers are held against each other.
fn assert_at(version: &str, v: &Value, what: &str) {
    if let Err(e) = spec(version).check(v) {
        panic!("{what} does not conform to {version}: {e}\n{v:#}");
    }
    if version == PINNED_API_VERSION {
        if let Err(e) = check_payload(v) {
            panic!("{what} passes the spec but not check_payload: {e}\n{v:#}");
        }
    } else if let Some(missing) = missing_older_field(version, v, "") {
        panic!("{what} at {version} lacks {missing}\n{v:#}");
    }
}

/// Fields an older version's schema has, the pinned one's lacks, and Stripe left out of an
/// object that had no value for them, so the mock leaves them out too.
const LEFT_OUT_WHEN_UNSET: &[(&str, &str)] = &[
    ("invoice", "subscription_proration_date"),
    ("line_item", "invoice_item"),
    ("line_item", "subscription_item"),
    ("invoiceitem", "subscription_item"),
    ("card", "iin"),
];

/// The fields of `kind` that `version`'s schema has and the pinned one's lacks: what a
/// change must put back, since most of them are optional in the schema and so pass the
/// conformance check when absent.
fn older_only(version: &'static str, kind: &str) -> Vec<&'static str> {
    let pinned = spec(PINNED_API_VERSION).fields(kind);
    if pinned.is_empty() {
        return Vec::new();
    }
    spec(version)
        .fields(kind)
        .into_iter()
        .filter(|f| !pinned.contains(f))
        .filter(|f| !LEFT_OUT_WHEN_UNSET.contains(&(kind, f)))
        .collect()
}

/// The first field only the older `version` has that an object in `v` lacks.
fn missing_older_field(version: &str, v: &Value, path: &str) -> Option<String> {
    let version = SUPPORTED_API_VERSIONS.iter().find(|s| **s == version)?;
    match v {
        Value::Object(o) => {
            if let Some(Value::String(kind)) = o.get("object")
                && o.get("deleted") != Some(&Value::Bool(true))
            {
                for field in older_only(version, kind) {
                    if !o.contains_key(field) {
                        return Some(format!("`{field}` of the `{kind}` at `{path}`"));
                    }
                }
            }
            o.iter()
                .find_map(|(k, c)| missing_older_field(version, c, &format!("{path}.{k}")))
        }
        Value::Array(a) => a
            .iter()
            .enumerate()
            .find_map(|(i, c)| missing_older_field(version, c, &format!("{path}[{i}]"))),
        _ => None,
    }
}

/// Every snapshot event `scope` can read, asked for at `version`. An event's `data` is in
/// the version its `api_version` names (the account's default), and is checked against
/// that; its envelope is the request's version's.
async fn walk_events(m: &MockStripe, version: &str, scope: Option<&str>) -> Vec<Value> {
    let envelope = spec(version).fields("event");
    let mut events: Vec<Value> = Vec::new();
    let mut after = String::new();
    loop {
        let path = format!("/v1/events?limit=100{after}");
        let (status, page) = get(m, &path, Some(version), scope).await;
        assert_eq!(status, 200, "{path} at {version} in {scope:?}: {page}");
        let data = page["data"].as_array().unwrap();
        for event in data {
            let rendered_at = event["api_version"].as_str().expect("api_version");
            assert_at(rendered_at, event, "/v1/events");
            for key in event.as_object().unwrap().keys() {
                assert!(envelope.contains(&key.as_str()), "{version}: event.{key}");
            }
        }
        if events.is_empty() {
            // A retrieve shows the same event.
            for event in data.iter().take(3) {
                let path = format!("/v1/events/{}", event["id"].as_str().unwrap());
                let (status, one) = get(m, &path, Some(version), scope).await;
                assert_eq!(status, 200, "{path}: {one}");
                assert_eq!(&one, event, "{path} at {version}");
            }
        }
        events.extend(data.iter().cloned());
        if page["has_more"] != true {
            return events;
        }
        after = format!(
            "&starting_after={}",
            data.last().unwrap()["id"].as_str().unwrap()
        );
    }
}

/// Whether anything but `null` sits at `path` in `v`: an ID or an object.
fn reaches(v: &Value, path: &str) -> bool {
    match v {
        Value::Null => false,
        Value::Array(a) => a.iter().any(|c| reaches(c, path)),
        Value::Object(o) if o.get("object") == Some(&json!("list")) && o.contains_key("data") => {
            reaches(&o["data"], path)
        }
        _ if path.is_empty() => true,
        Value::Object(o) => {
            let (head, rest) = path.split_once('.').unwrap_or((path, ""));
            o.get(head).is_some_and(|c| reaches(c, rest))
        }
        _ => false,
    }
}

/// How many objects sit at `path` (an `expand[]` path) in `v`: through arrays and lists.
fn expanded_at(v: &Value, path: &str) -> usize {
    match v {
        Value::Array(a) => a.iter().map(|c| expanded_at(c, path)).sum(),
        Value::Object(o) if o.get("object") == Some(&json!("list")) && o.contains_key("data") => {
            expanded_at(&o["data"], path)
        }
        Value::Object(o) if path.is_empty() => usize::from(o.contains_key("object")),
        Value::Object(o) => {
            let (head, rest) = path.split_once('.').unwrap_or((path, ""));
            o.get(head).map_or(0, |c| expanded_at(c, rest))
        }
        _ => 0,
    }
}

thread_local! {
    /// One client per test thread, so connections are reused.
    static CLIENT: reqwest::Client = reqwest::Client::new();
}

/// `GET path`, at `version` (`None` sends no `Stripe-Version`) in `scope`.
async fn get(
    m: &MockStripe,
    path: &str,
    version: Option<&str>,
    scope: Option<&str>,
) -> (u16, Value) {
    let mut req = CLIENT
        .with(|c| c.clone())
        .get(format!("{}{path}", m.api_url()))
        .bearer_auth("sk_test_mock");
    if let Some(version) = version {
        req = req.header("Stripe-Version", version);
    }
    if let Some(scope) = scope {
        let name = if path.starts_with("/v2/") {
            "Stripe-Context"
        } else {
            "Stripe-Account"
        };
        req = req.header(name, scope);
    }
    let r = req.send().await.expect("request sent");
    let status = r.status().as_u16();
    (status, r.json().await.expect("JSON body"))
}

/// `GET path` at `version`, which must answer 200 with a body that conforms to it.
async fn fetch(m: &MockStripe, path: &str, version: &str, scope: Option<&str>) -> Value {
    let (status, v) = get(m, path, Some(version), scope).await;
    assert_eq!(status, 200, "{path} at {version} in {scope:?}: {v}");
    assert_at(version, &v, path);
    v
}

/// Every item of a v1 list at `version`, each page checked.
async fn walk(m: &MockStripe, path: &str, version: &str, scope: Option<&str>) -> Vec<Value> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let mut items = Vec::new();
    let mut after = String::new();
    loop {
        let page = fetch(m, &format!("{path}{sep}limit=100{after}"), version, scope).await;
        let data = page["data"].as_array().unwrap();
        items.extend(data.iter().cloned());
        if page["has_more"] != true {
            return items;
        }
        let last = data.last().unwrap()["id"].as_str().unwrap();
        after = format!("&starting_after={last}");
    }
}

/// Counts every `object` value in `v`, nested ones included.
fn record(seen: &mut BTreeMap<String, usize>, v: &Value) {
    match v {
        Value::Object(o) => {
            if let Some(Value::String(kind)) = o.get("object") {
                *seen.entry(kind.clone()).or_default() += 1;
            }
            o.values().for_each(|c| record(seen, c));
        }
        Value::Array(a) => a.iter().for_each(|c| record(seen, c)),
        _ => {}
    }
}

/// The first place where `older` holds something `newer` does not hold equally; `None` if
/// `older` is `newer` with fields left out.
fn not_subset(older: &Value, newer: &Value, path: &str) -> Option<String> {
    match (older, newer) {
        (Value::Object(o), Value::Object(n)) => o.iter().find_map(|(k, ov)| match n.get(k) {
            None => Some(format!("{path}.{k}: only in the older version")),
            Some(nv) => not_subset(ov, nv, &format!("{path}.{k}")),
        }),
        (Value::Array(o), Value::Array(n)) if o.len() == n.len() => o
            .iter()
            .zip(n)
            .enumerate()
            .find_map(|(i, (ov, nv))| not_subset(ov, nv, &format!("{path}[{i}]"))),
        _ if older == newer => None,
        _ => Some(format!("{path}: {older} is not {newer}")),
    }
}

/// Every action and churn rate above zero, so every object type and most states appear.
const BUSY_RATES: &str = "[actions]\n\
    new_customer = 0.4\nstart_subscription = 0.15\ncancel_subscription = 0.03\n\
    catalog_change = 0.05\none_off_invoice = 0.1\none_off_payment = 0.3\nrefund = 0.05\n\
    billing_catalog_change = 0.05\ninvoice_item = 0.05\ndiscount_change = 0.1\n\
    credit_note = 0.05\nschedule_subscription = 0.2\n\
    dispute = 0.04\nsave_payment_method = 0.1\ncheckout = 0.15\n\
    application_fee_refund = 0.05\ntransfer_reversal = 0.05\n\
    payment_failure_probability = 0.3\n\
    payout = \"daily\"\npayout_failure_probability = 0.2\n\
    [churn.customer]\nupdate = 0.1\ndelete = 0.02\n\
    [churn.product]\nupdate = 0.02\narchive = 0.01\n\
    [churn.price]\nupdate = 0.02\narchive = 0.01\n\
    [churn.subscription]\nupdate = 0.05\n\
    [churn.invoice]\nupdate = 0.05\n\
    [churn.coupon]\nupdate = 0.02\n\
    [churn.invoiceitem]\ndelete = 0.02\n\
    [churn.account]\nupdate = 0.02\n\
    [churn.payment_method]\ndetach = 0.02\n\
    [churn.person]\nupdate = 0.02\ndelete = 0.005\n\
    [churn.external_account]\ncreate = 0.02\ndelete = 0.01\n";

/// A busy Connect run: `history` of activity before the destinations exist.
fn busy_config(api_version: &str, history: &str, destinations: &str) -> String {
    format!(
        "seed = 11\napi_version = \"{api_version}\"\n\
         [accounts]\nconnect = true\n\
         connected_accounts = {{ initial = 2, connect_rate = 0.004, deauthorize_rate = 0.0 }}\n\
         account_api = {{ v1 = 0.5, v2 = 0.5 }}\n\
         platform_payments = {{ own = 0.4, destination = 0.3, separate = 0.3 }}\n\
         application_fee = {{ probability = 0.5, percent = 10.0 }}\n\
         [history]\nduration = \"{history}\"\nscale = 0.25\n\
         {BUSY_RATES}{destinations}"
    )
}

/// One snapshot destination taking every event, of the platform and of its accounts, at
/// `api_version` (`None`: the account's default).
fn snapshot_destination(name: &str, url: &str, api_version: Option<&str>) -> String {
    let version = api_version
        .map(|v| format!("api_version = \"{v}\"\n"))
        .unwrap_or_default();
    format!(
        "[[destinations]]\nname = \"{name}\"\nurl = \"{url}\"\npayload = \"snapshot\"\n\
         enabled_events = [\"*\"]\nconnect = true\n{version}"
    )
}

/// The top-level v1 lists of a scope.
const LISTS: &[(&str, ObjectType)] = &[
    ("/v1/customers", ObjectType::Customer),
    ("/v1/products", ObjectType::Product),
    ("/v1/prices", ObjectType::Price),
    ("/v1/subscriptions?status=all", ObjectType::Subscription),
    ("/v1/invoices", ObjectType::Invoice),
    ("/v1/payment_intents", ObjectType::PaymentIntent),
    ("/v1/charges", ObjectType::Charge),
    ("/v1/refunds", ObjectType::Refund),
    ("/v1/disputes", ObjectType::Dispute),
    ("/v1/balance_transactions", ObjectType::BalanceTransaction),
    ("/v1/setup_intents", ObjectType::SetupIntent),
    ("/v1/checkout/sessions", ObjectType::CheckoutSession),
    ("/v1/invoice_payments", ObjectType::InvoicePayment),
    ("/v1/transfers", ObjectType::Transfer),
    ("/v1/application_fees", ObjectType::ApplicationFee),
    ("/v1/payouts", ObjectType::Payout),
    ("/v1/coupons", ObjectType::Coupon),
    ("/v1/promotion_codes", ObjectType::PromotionCode),
    ("/v1/invoiceitems", ObjectType::InvoiceItem),
    ("/v1/credit_notes", ObjectType::CreditNote),
    ("/v1/tax_rates", ObjectType::TaxRate),
    (
        "/v1/subscription_schedules",
        ObjectType::SubscriptionSchedule,
    ),
];

/// Whether `version` has the list at `path`: older versions lack invoice payments.
fn has_list(version: &str, path: &str) -> bool {
    !(version == ACACIA && path == "/v1/invoice_payments")
}

/// The object types every version must have served for the run to count as coverage.
const MUST_SERVE: &[&str] = &[
    "customer",
    "product",
    "price",
    "subscription",
    "subscription_item",
    "invoice",
    "line_item",
    "invoiceitem",
    "payment_intent",
    "charge",
    "refund",
    "dispute",
    "balance_transaction",
    "payment_method",
    "setup_intent",
    "checkout.session",
    "transfer",
    "application_fee",
    "payout",
    "coupon",
    "promotion_code",
    "discount",
    "credit_note",
    "credit_note_line_item",
    "tax_rate",
    "subscription_schedule",
    "account",
    "person",
    "bank_account",
    "balance",
    "capability",
    "event",
    "webhook_endpoint",
];

/// Everything the API serves in `scope`, at `version`, each response checked against the
/// version's spec. Returns how often each object type was served.
async fn walk_scope(
    m: &MockStripe,
    version: &str,
    scope: Option<&str>,
    expanded: &mut BTreeMap<String, usize>,
) -> BTreeMap<String, usize> {
    let mut seen = BTreeMap::new();
    for (path, t) in LISTS {
        if !has_list(version, path) {
            continue;
        }
        let items = walk(m, path, version, scope).await;
        record(&mut seen, &json!(items));
        let base = path.split('?').next().unwrap();
        for item in items.iter().take(12) {
            let id = item["id"].as_str().unwrap();
            let one = fetch(m, &format!("{base}/{id}"), version, scope).await;
            record(&mut seen, &one);
            // A retrieve and a list show the same object.
            assert_eq!(&one, item, "{base}/{id} at {version}");
        }
        // Every path the mock expands at the pinned version still answers and conforms,
        // and expands as many objects as at the pinned version (walked first), unless the
        // version has no such field.
        for expand in expand_paths(*t) {
            let sep = if path.contains('?') { '&' } else { '?' };
            let url = format!("{path}{sep}limit=8&expand[]=data.{expand}");
            let page = fetch(m, &url, version, scope).await;
            let n = expanded_at(&page["data"], expand);
            let key = format!("{scope:?} {url}");
            if version == PINNED_API_VERSION {
                expanded.insert(key, n);
            } else if n != expanded[&key] {
                // Fewer only where the version has no such field at all: an ID left
                // unexpanded would still be there.
                assert!(
                    n == 0 && !reaches(&page["data"], expand),
                    "{url} at {version}: {n} expanded, {} at the pinned version",
                    expanded[&key]
                );
            }
            record(&mut seen, &page);
        }
        let sub = match t {
            ObjectType::Invoice | ObjectType::CreditNote => Some("lines"),
            ObjectType::Customer => Some("payment_methods"),
            ObjectType::Transfer => Some("reversals"),
            ObjectType::ApplicationFee => Some("refunds"),
            _ => None,
        };
        if let Some(sub) = sub {
            for item in items.iter().take(25) {
                if item["deleted"] == true {
                    continue;
                }
                let id = item["id"].as_str().unwrap();
                let children = walk(m, &format!("{base}/{id}/{sub}"), version, scope).await;
                record(&mut seen, &json!(children));
            }
        }
    }
    for path in ["/v1/account", "/v1/balance", "/v1/account/capabilities"] {
        record(&mut seen, &fetch(m, path, version, scope).await);
    }
    seen
}

/// The platform-only endpoints, at `version`.
async fn walk_platform(m: &MockStripe, version: &str, seen: &mut BTreeMap<String, usize>) {
    let accounts = walk(m, "/v1/accounts", version, None).await;
    record(seen, &json!(accounts));
    for account in &accounts {
        let id = account["id"].as_str().unwrap();
        for sub in ["external_accounts", "persons", "capabilities"] {
            let path = format!("/v1/accounts/{id}/{sub}");
            let items = walk(m, &path, version, None).await;
            record(seen, &json!(items));
            for item in items.iter().take(3) {
                let child = item["id"].as_str().unwrap();
                record(
                    seen,
                    &fetch(m, &format!("{path}/{child}"), version, None).await,
                );
            }
        }
    }
    record(
        seen,
        &json!(walk(m, "/v1/webhook_endpoints", version, None).await),
    );
    // The older specs do not describe `/v2/` in full (acacia not at all), so only the
    // versions that have its schemas are checked there.
    if spec(version).has_schema("v2.core.account") {
        for path in ["/v2/core/accounts", "/v2/core/event_destinations"] {
            record(seen, &fetch(m, path, version, None).await);
        }
        let (status, mut events) = get(m, "/v2/core/events?limit=100", Some(version), None).await;
        assert_eq!(status, 200, "{events}");
        // The thin events of a discount and of the balance name no `related_object.id`
        // (neither object has one to retrieve by). The pinned schema lets it be absent;
        // dahlia's requires it, so there the rest of the event is checked.
        if version != PINNED_API_VERSION {
            for event in events["data"].as_array_mut().unwrap() {
                let related = event["related_object"].as_object_mut().unwrap();
                if related["type"] == "discount" || related["type"] == "balance" {
                    related.entry("id").or_insert(json!("placeholder"));
                }
            }
        }
        assert_at(version, &events, "/v2/core/events");
        record(seen, &events);
    }
}

/// The snapshot events `rx` got, each checked against `version`'s spec.
fn deliveries(rx: &Receiver, version: &str) -> Vec<Value> {
    let events: Vec<Value> = rx
        .requests()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).expect("a delivery is JSON"))
        .collect();
    for event in &events {
        assert_eq!(event["api_version"], version, "{event}");
        assert_at(version, event, "delivery");
    }
    events
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_run_conforms_at_every_version() {
    let receivers: Vec<(&str, Receiver)> = SUPPORTED_API_VERSIONS
        .iter()
        .map(|v| (*v, Receiver::start(|_| (200, Duration::ZERO))))
        .collect();
    let destinations: String = receivers
        .iter()
        .map(|(v, rx)| snapshot_destination(v, &rx.url("/hook"), Some(v)))
        .collect();
    let m = mock_with(&busy_config(PINNED_API_VERSION, "45d", &destinations)).await;
    m.step(Duration::from_secs(2 * 86_400)).await.unwrap();
    m.quiesce().await.unwrap();

    let accounts: Vec<String> = m.accounts().into_iter().map(|a| a.id).collect();
    assert!(accounts.len() >= 2);
    let mut expanded = BTreeMap::new();
    for version in SUPPORTED_API_VERSIONS {
        let mut seen = walk_scope(&m, version, None, &mut expanded).await;
        let mut connected: BTreeMap<String, usize> = BTreeMap::new();
        for account in &accounts {
            for (kind, n) in walk_scope(&m, version, Some(account), &mut expanded).await {
                *connected.entry(kind).or_default() += n;
            }
            record(
                &mut connected,
                &json!(walk_events(&m, version, Some(account)).await),
            );
        }
        // The connected accounts have payments and billing of their own.
        for kind in [
            "customer",
            "charge",
            "payment_intent",
            "balance_transaction",
            "event",
        ] {
            assert!(
                connected.contains_key(kind),
                "{version}: no `{kind}` in a connected account: {connected:?}"
            );
        }
        for (kind, n) in connected {
            *seen.entry(kind).or_default() += n;
        }
        walk_platform(&m, version, &mut seen).await;
        // Events are served in the account's default version, the pinned one here,
        // whatever version asks.
        let events = walk_events(&m, version, None).await;
        assert!(
            events
                .iter()
                .all(|e| e["api_version"] == PINNED_API_VERSION)
        );
        record(&mut seen, &json!(events));
        // A deleted customer is its stub at every version.
        let deleted: Vec<&str> = events
            .iter()
            .filter(|e| e["type"] == "customer.deleted")
            .filter_map(|e| e["data"]["object"]["id"].as_str())
            .take(3)
            .collect();
        assert!(!deleted.is_empty(), "no customer was deleted");
        for id in deleted {
            let stub = fetch(&m, &format!("/v1/customers/{id}"), version, None).await;
            assert_eq!(stub["deleted"], true, "{stub}");
        }
        for kind in MUST_SERVE {
            assert!(
                seen.get(*kind).is_some_and(|n| *n > 0),
                "{version}: no `{kind}` was served: {seen:?}"
            );
        }
    }

    // Each destination got the run's events in its own version's shape.
    let mut types: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for (version, rx) in &receivers {
        let events = deliveries(rx, version);
        assert!(events.len() > 200, "{version}: {} deliveries", events.len());
        let mut kinds = BTreeMap::new();
        record(&mut kinds, &json!(events));
        for kind in [
            "invoice",
            "subscription",
            "charge",
            "payment_intent",
            "customer",
        ] {
            assert!(kinds.contains_key(kind), "{version}: no `{kind}` event");
        }
        types.insert(
            version,
            events
                .iter()
                .map(|e| e["type"].as_str().unwrap().to_string())
                .collect(),
        );
    }
    // Acacia has no invoice payments, so no event about one; otherwise the destinations
    // got the same event types.
    assert!(types[PINNED_API_VERSION].contains("invoice_payment.paid"));
    assert!(types[DAHLIA].contains("invoice_payment.paid"));
    assert!(!types[ACACIA].contains("invoice_payment.paid"));
    let mut without = types[PINNED_API_VERSION].clone();
    without.remove("invoice_payment.paid");
    assert_eq!(types[ACACIA], without);
    assert_eq!(types[DAHLIA], types[PINNED_API_VERSION]);
}

/// A smaller run for the checks that compare versions.
async fn small_run(api_version: &str, destinations: &str) -> MockStripe {
    run(api_version, "30d", destinations).await
}

/// A run with `history` of activity, then a day with the destinations.
async fn run(api_version: &str, history: &str, destinations: &str) -> MockStripe {
    let m = mock_with(&busy_config(api_version, history, destinations)).await;
    m.step(Duration::from_secs(86_400)).await.unwrap();
    m.quiesce().await.unwrap();
    m
}

/// Every item of `path` at the pinned version and at `older`, by ID.
async fn both(m: &MockStripe, path: &str, older: &str) -> Vec<(Value, Value)> {
    both_in(m, path, older, None).await
}

async fn both_in(
    m: &MockStripe,
    path: &str,
    older: &str,
    scope: Option<&str>,
) -> Vec<(Value, Value)> {
    let newest = walk(m, path, PINNED_API_VERSION, scope).await;
    let old: BTreeMap<String, Value> = walk(m, path, older, scope)
        .await
        .into_iter()
        .map(|v| (v["id"].as_str().unwrap().to_string(), v))
        .collect();
    assert_eq!(newest.len(), old.len(), "{path}");
    newest
        .into_iter()
        .map(|n| {
            let o = old[n["id"].as_str().unwrap()].clone();
            (n, o)
        })
        .collect()
}

/// One step into a payload.
#[derive(Clone, Debug)]
enum Step {
    Key(String),
    Index(usize),
}

/// Every field `newer` has and `older` lacks, wherever both hold an object at the same
/// place: the steps to the object, the field and its pinned value.
fn dropped_fields(
    older: &Value,
    newer: &Value,
    at: &mut Vec<Step>,
    out: &mut Vec<(Vec<Step>, String, Value)>,
) {
    match (older, newer) {
        (Value::Object(o), Value::Object(n)) => {
            for (key, value) in n {
                match o.get(key) {
                    None => out.push((at.clone(), key.clone(), value.clone())),
                    Some(old) => {
                        at.push(Step::Key(key.clone()));
                        dropped_fields(old, value, at, out);
                        at.pop();
                    }
                }
            }
        }
        (Value::Array(o), Value::Array(n)) if o.len() == n.len() => {
            for (i, (old, new)) in o.iter().zip(n).enumerate() {
                at.push(Step::Index(i));
                dropped_fields(old, new, at, out);
                at.pop();
            }
        }
        _ => {}
    }
}

/// `at` as the validator writes a place, and without its indexes (one name per field).
fn place(at: &[Step], field: &str) -> (String, String) {
    let (mut exact, mut general) = (String::new(), String::new());
    for step in at {
        match step {
            Step::Key(k) => {
                for s in [&mut exact, &mut general] {
                    if !s.is_empty() {
                        s.push('.');
                    }
                    s.push_str(k);
                }
            }
            Step::Index(i) => {
                exact.push_str(&format!("[{i}]"));
                general.push_str("[]");
            }
        }
    }
    for s in [&mut exact, &mut general] {
        if !s.is_empty() {
            s.push('.');
        }
        s.push_str(field);
    }
    (exact, general)
}

/// An older rendering leaves out only what the older version's published schema does not
/// have. Every field the pinned payload has and the older one lacks is put back into the
/// older payload, which the older spec must then refuse for that very field. This is what
/// catches a rendering that drops too much: an absent optional field conforms.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn older_versions_leave_out_only_what_they_lack() {
    // Nothing breaking was introduced after dahlia, so a dahlia rendering only drops what
    // endive added.
    assert!(api_version_changes().iter().all(|c| c.introduced <= DAHLIA));
    let m = small_run(PINNED_API_VERSION, "").await;
    let account = m.accounts().into_iter().next().expect("an account").id;
    for older in [DAHLIA, ACACIA] {
        let mut checked: BTreeSet<String> = BTreeSet::new();
        for scope in [None, Some(account.as_str())] {
            for (path, _) in LISTS {
                if !has_list(older, path) {
                    continue;
                }
                for (newest, old) in both_in(&m, path, older, scope).await {
                    if older == DAHLIA
                        && let Some(difference) = not_subset(&old, &newest, path)
                    {
                        panic!("{difference}");
                    }
                    let mut dropped = Vec::new();
                    dropped_fields(&old, &newest, &mut Vec::new(), &mut dropped);
                    for (at, field, value) in dropped {
                        let (exact, general) = place(&at, &field);
                        let kind = newest["object"].as_str().unwrap();
                        if !checked.insert(format!("{kind}: {general}")) {
                            continue;
                        }
                        let mut with = old.clone();
                        let mut target = &mut with;
                        for step in &at {
                            target = match step {
                                Step::Key(k) => &mut target[k.as_str()],
                                Step::Index(i) => &mut target[*i],
                            };
                        }
                        target[field.as_str()] = value;
                        let refusal = spec(older).check(&with).expect_err(&format!(
                            "{older} has `{general}` on a {kind}, but the rendering left it out"
                        ));
                        assert!(
                            refusal.contains(&format!("{exact}: unknown field")),
                            "{older} {kind} `{general}`: {refusal}"
                        );
                    }
                }
            }
        }
        // The rendering is not a no-op.
        assert!(checked.len() >= 10, "{older}: {checked:?}");
        assert!(checked.contains("invoice: lines.data[].taxes") == (older == ACACIA));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acacia_invoices_say_what_the_pinned_ones_say() {
    // Long enough for discounted subscriptions to renew.
    let m = run(PINNED_API_VERSION, "75d", "").await;
    let (mut with_subscription, mut with_charge, mut with_tax, mut with_discount) = (0, 0, 0, 0);
    let (mut from_item, mut from_subscription) = (0, 0);
    let mut discount_counts: BTreeMap<usize, usize> = BTreeMap::new();
    let pairs = both(&m, "/v1/invoices?expand[]=data.payments", ACACIA).await;
    assert!(pairs.len() > 50, "{} invoices", pairs.len());
    for (new, old) in pairs {
        let id = new["id"].as_str().unwrap();
        for gone in ["parent", "payments", "total_taxes", "amount_overpaid"] {
            assert!(old.get(gone).is_none(), "{id}: acacia has no `{gone}`");
        }
        // `subscription` and its details came from `parent`.
        let details = &new["parent"]["subscription_details"];
        assert_eq!(old["subscription"], details["subscription"], "{id}");
        if details.is_object() {
            with_subscription += 1;
            assert_eq!(old["subscription_details"]["metadata"], details["metadata"]);
        } else {
            assert_eq!(old["subscription_details"], Value::Null, "{id}");
        }
        // `payment_intent` and `charge` are the default payment's.
        let payments = new["payments"]["data"].as_array().unwrap();
        let payment = payments
            .iter()
            .rev()
            .find(|p| p["is_default"] == true)
            .or(payments.last());
        match payment {
            None => {
                assert_eq!(old["payment_intent"], Value::Null, "{id}");
                assert_eq!(old["charge"], Value::Null, "{id}");
            }
            Some(payment) => {
                let intent = payment["payment"]["payment_intent"].as_str().unwrap();
                assert_eq!(old["payment_intent"], intent, "{id}");
                let pi = fetch(&m, &format!("/v1/payment_intents/{intent}"), ACACIA, None).await;
                assert_eq!(pi["invoice"], id, "{intent} names its invoice");
                assert_eq!(old["charge"], pi["latest_charge"], "{id}");
                if let Some(charge) = old["charge"].as_str() {
                    with_charge += 1;
                    let ch = fetch(&m, &format!("/v1/charges/{charge}"), ACACIA, None).await;
                    assert_eq!(ch["invoice"], id, "{charge} names its invoice");
                }
            }
        }
        assert_eq!(old["paid"], new["status"] == "paid", "{id}");
        assert_eq!(old["paid_out_of_band"], false, "{id}");
        // `tax` and `total_tax_amounts` are `total_taxes` in the older words.
        let taxes = new["total_taxes"].as_array().unwrap();
        let amounts = old["total_tax_amounts"].as_array().unwrap();
        assert_eq!(amounts.len(), taxes.len(), "{id}");
        if taxes.is_empty() {
            assert_eq!(old["tax"], Value::Null, "{id}");
        } else {
            with_tax += 1;
            let total: i64 = taxes.iter().map(|t| t["amount"].as_i64().unwrap()).sum();
            assert_eq!(old["tax"], total, "{id}");
        }
        for (amount, tax) in amounts.iter().zip(taxes) {
            assert_eq!(amount["amount"], tax["amount"]);
            assert_eq!(amount["tax_rate"], tax["tax_rate_details"]["tax_rate"]);
            assert_eq!(amount["inclusive"], tax["tax_behavior"] == "inclusive");
        }
        // The single `discount` is the one of `discounts`, with its coupon embedded.
        let discounts = new["discounts"].as_array().unwrap();
        *discount_counts.entry(discounts.len().min(2)).or_default() += 1;
        if let [only] = discounts.as_slice() {
            with_discount += 1;
            assert_eq!(old["discount"]["id"], *only, "{id}");
            assert_eq!(old["discount"]["coupon"]["object"], "coupon", "{id}");
        } else {
            assert_eq!(old["discount"], Value::Null, "{id}");
        }
        assert_eq!(old["discounts"], new["discounts"], "{id}");
        // The lines, one for one.
        let lines = old["lines"]["data"].as_array().unwrap();
        let new_lines = new["lines"]["data"].as_array().unwrap();
        assert_eq!(lines.len(), new_lines.len(), "{id}");
        for (line, new_line) in lines.iter().zip(new_lines) {
            let parent = &new_line["parent"];
            let details = if parent["type"] == "subscription_item_details" {
                from_subscription += 1;
                assert_eq!(line["type"], "subscription");
                &parent["subscription_item_details"]
            } else {
                from_item += 1;
                assert_eq!(line["type"], "invoiceitem");
                &parent["invoice_item_details"]
            };
            for field in ["invoice_item", "subscription_item"] {
                match details.get(field).filter(|v| !v.is_null()) {
                    Some(id) => assert_eq!(line[field], *id),
                    None => assert!(line.get(field).is_none(), "{line}"),
                }
            }
            assert_eq!(line["proration"], details["proration"]);
            assert_eq!(
                line["price"]["id"],
                new_line["pricing"]["price_details"]["price"]
            );
            assert!(line.get("pricing").is_none() && line.get("parent").is_none());
            assert_eq!(line["amount"], new_line["amount"]);
            assert_eq!(
                line["tax_amounts"].as_array().unwrap().len(),
                new_line["taxes"].as_array().unwrap().len()
            );
        }
    }
    // The run exercised every branch above.
    for (what, n) in [
        ("subscription invoices", with_subscription),
        ("charged invoices", with_charge),
        ("taxed invoices", with_tax),
        ("discounted invoices", with_discount),
        ("invoice item lines", from_item),
        ("subscription lines", from_subscription),
    ] {
        assert!(n > 0, "no {what} in the run ({discount_counts:?})");
    }
    // (No invoice of the run has several discounts, which leave `discount` empty: the
    // library's own tests cover that.)
    assert!(discount_counts.contains_key(&0) && discount_counts.contains_key(&1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acacia_billing_objects_say_what_the_pinned_ones_say() {
    let m = small_run(PINNED_API_VERSION, "").await;
    // A subscription's period is its items'.
    let subscriptions = both(&m, "/v1/subscriptions?status=all", ACACIA).await;
    assert!(!subscriptions.is_empty());
    let mut discounted = 0;
    for (new, old) in subscriptions {
        let item = &new["items"]["data"][0];
        assert_eq!(old["current_period_start"], item["current_period_start"]);
        assert_eq!(old["current_period_end"], item["current_period_end"]);
        for old_item in old["items"]["data"].as_array().unwrap() {
            assert!(old_item.get("current_period_end").is_none(), "{old_item}");
            // The embedded price has the field legacy usage billing had.
            if old_item["price"]["recurring"].is_object() {
                assert_eq!(
                    old_item["price"]["recurring"]["aggregate_usage"],
                    Value::Null
                );
                assert!(
                    old_item["price"]["recurring"]
                        .get("aggregate_usage")
                        .is_some()
                );
            }
        }
        if let [only] = new["discounts"].as_array().unwrap().as_slice() {
            discounted += 1;
            assert_eq!(old["discount"]["id"], *only);
        } else {
            assert_eq!(old["discount"], Value::Null);
        }
    }
    assert!(discounted > 0, "no discounted subscription in the run");

    // A promotion code embeds its coupon, as the coupon is served at the same version.
    let codes = both(&m, "/v1/promotion_codes", ACACIA).await;
    assert!(!codes.is_empty());
    let mut same_coupon = 0;
    for (new, old) in codes {
        let coupon = new["promotion"]["coupon"].as_str().unwrap();
        assert_eq!(old["coupon"]["id"], coupon);
        assert!(old.get("promotion").is_none());
        let (status, served) = get(&m, &format!("/v1/coupons/{coupon}"), Some(ACACIA), None).await;
        if status == 200 {
            same_coupon += 1;
            assert_eq!(old["coupon"], served);
        }
    }
    assert!(same_coupon > 0, "no promotion code of a live coupon");

    // An invoice item's price and amount came out of `pricing`.
    let items = both(&m, "/v1/invoiceitems", ACACIA).await;
    assert!(!items.is_empty());
    for (new, old) in items {
        let pricing = &new["pricing"];
        assert_eq!(old["price"]["id"], pricing["price_details"]["price"]);
        assert_eq!(old["unit_amount_decimal"], pricing["unit_amount_decimal"]);
        let whole = pricing["unit_amount_decimal"]
            .as_str()
            .and_then(|d| d.parse::<i64>().ok());
        assert_eq!(old["unit_amount"], json!(whole));
        assert_eq!(
            old["subscription"],
            new["parent"]["subscription_details"]["subscription"]
        );
    }

    // A credit note names its one refund.
    let notes = both(&m, "/v1/credit_notes", ACACIA).await;
    assert!(!notes.is_empty());
    let mut refunded = 0;
    for (new, old) in notes {
        let refund = new["refunds"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|r| r["refund"].as_str());
        refunded += usize::from(refund.is_some());
        assert_eq!(old["refund"], json!(refund));
        assert!(old.get("refunds").is_none() && old.get("total_taxes").is_none());
        assert_eq!(
            old["tax_amounts"].as_array().unwrap().len(),
            new["total_taxes"].as_array().unwrap().len()
        );
    }
    assert!(refunded > 0, "no refunding credit note in the run");

    // A checkout session's `ui_mode` has each version's name.
    let sessions = both(&m, "/v1/checkout/sessions", ACACIA).await;
    assert!(!sessions.is_empty());
    for (new, old) in &sessions {
        assert_eq!(new["ui_mode"], "hosted_page");
        assert_eq!(old["ui_mode"], "hosted");
        assert_eq!(old["shipping_details"], Value::Null);
    }
    let id = sessions[0].0["id"].as_str().unwrap();
    let path = format!("/v1/checkout/sessions/{id}");
    assert_eq!(
        fetch(&m, &path, DAHLIA, None).await["ui_mode"],
        "hosted_page"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fields_only_an_older_version_has_expand() {
    let m = small_run(PINNED_API_VERSION, "").await;
    let invoices = walk(&m, "/v1/invoices", ACACIA, None).await;
    let invoice = invoices
        .iter()
        .find(|i| i["charge"].is_string() && i["subscription"].is_string())
        .expect("a charged subscription invoice");
    let id = invoice["id"].as_str().unwrap();
    let query = "expand[]=charge&expand[]=payment_intent&expand[]=subscription\
                 &expand[]=lines.data.price.product&expand[]=customer";
    let one = fetch(&m, &format!("/v1/invoices/{id}?{query}"), ACACIA, None).await;
    assert_eq!(one["charge"]["object"], "charge");
    assert_eq!(one["charge"]["id"], invoice["charge"]);
    // The expanded objects are in acacia's shape too.
    assert_eq!(one["charge"]["invoice"], id);
    assert_eq!(one["payment_intent"]["invoice"], id);
    assert_eq!(one["payment_intent"]["id"], invoice["payment_intent"]);
    assert_eq!(one["subscription"]["id"], invoice["subscription"]);
    assert!(one["subscription"]["current_period_end"].is_i64());
    assert_eq!(one["customer"]["object"], "customer");
    let line = &one["lines"]["data"][0];
    assert_eq!(line["price"]["product"]["object"], "product", "{line}");

    // Lists take the same paths after `data.`.
    let list = fetch(
        &m,
        "/v1/invoices?limit=20&expand[]=data.charge&expand[]=data.subscription",
        ACACIA,
        None,
    )
    .await;
    let rows = list["data"].as_array().unwrap();
    assert!(rows.iter().any(|i| i["charge"]["object"] == "charge"));
    assert!(rows.iter().all(|i| !i["charge"].is_string()));
    assert!(
        rows.iter()
            .any(|i| i["subscription"]["object"] == "subscription")
    );

    let charges = walk(&m, "/v1/charges", ACACIA, None).await;
    let charge = charges
        .iter()
        .find(|c| c["invoice"].is_string())
        .expect("an invoice's charge");
    let path = format!(
        "/v1/charges/{}?expand[]=invoice",
        charge["id"].as_str().unwrap()
    );
    let expanded = fetch(&m, &path, ACACIA, None).await;
    assert_eq!(expanded["invoice"]["object"], "invoice");
    assert_eq!(expanded["invoice"]["charge"], charge["id"]);

    // The pinned version has none of these fields, and no version expands a made-up one.
    for (path, version) in [
        (
            format!("/v1/invoices/{id}?expand[]=charge"),
            PINNED_API_VERSION,
        ),
        (format!("/v1/invoices/{id}?expand[]=charge"), DAHLIA),
        (format!("/v1/invoices/{id}?expand[]=made_up"), ACACIA),
        (format!("/v1/invoices/{id}?expand[]=status"), ACACIA),
    ] {
        let (status, v) = get(&m, &path, Some(version), None).await;
        assert_eq!(status, 400, "{path} at {version}: {v}");
        assert_eq!(v["error"]["param"], "expand");
    }
}

#[tokio::test]
async fn the_version_is_the_requests_or_the_accounts_default() {
    let m = small_run(PINNED_API_VERSION, "").await;
    // No header: the default, here the pinned version.
    let (_, plain) = get(&m, "/v1/invoices?limit=3", None, None).await;
    let (_, pinned) = get(&m, "/v1/invoices?limit=3", Some(PINNED_API_VERSION), None).await;
    assert_eq!(plain, pinned);
    assert!(plain["data"][0].get("parent").is_some());
    let (_, older) = get(&m, "/v1/invoices?limit=3", Some(ACACIA), None).await;
    assert!(older["data"][0].get("parent").is_none());
    assert!(older["data"][0].get("paid").is_some());

    // A version the mock does not serve is refused, naming the ones it does.
    for unknown in ["2020-08-27", "2025-03-31.basil", "acacia", ""] {
        let (status, v) = get(&m, "/v1/customers", Some(unknown), None).await;
        assert_eq!(status, 400, "{unknown}: {v}");
        let message = v["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("Invalid Stripe API version"),
            "{message}"
        );
        for version in SUPPORTED_API_VERSIONS {
            assert!(message.contains(version), "{message}");
        }
    }

    // Acacia has no invoice payments: the path is unknown there.
    for (version, expected) in [(ACACIA, 404), (DAHLIA, 200), (PINNED_API_VERSION, 200)] {
        let (status, v) = get(&m, "/v1/invoice_payments", Some(version), None).await;
        assert_eq!(status, expected, "{version}: {v}");
        if status == 404 {
            let message = v["error"]["message"].as_str().unwrap();
            assert!(message.starts_with("Unrecognized request URL"), "{message}");
        }
    }

    // Errors keep their envelope at every version.
    for version in SUPPORTED_API_VERSIONS {
        let (status, v) = get(&m, "/v1/customers/cus_nope", Some(version), None).await;
        assert_eq!(status, 404);
        assert_at(version, &v, "error");
        assert_eq!(v["error"]["code"], "resource_missing");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_are_in_the_accounts_default_version() {
    let default_rx = Receiver::start(|_| (200, Duration::ZERO));
    let pinned_rx = Receiver::start(|_| (200, Duration::ZERO));
    let destinations = snapshot_destination("default", &default_rx.url("/d"), None)
        + &snapshot_destination("pinned", &pinned_rx.url("/p"), Some(PINNED_API_VERSION));
    let m = small_run(ACACIA, &destinations).await;

    // A request without a version is served at the default.
    let (_, invoices) = get(&m, "/v1/invoices?limit=3", None, None).await;
    assert_at(ACACIA, &invoices, "/v1/invoices");
    assert!(invoices["data"][0].get("paid").is_some());

    // Events are rendered at the default version, whatever version asks for them, in
    // every scope.
    for account in m.accounts() {
        for version in [ACACIA, PINNED_API_VERSION] {
            let events = walk_events(&m, version, Some(&account.id)).await;
            assert!(events.iter().all(|e| e["api_version"] == ACACIA));
        }
    }
    let at_pinned = walk_events(&m, PINNED_API_VERSION, None).await;
    let events = walk_events(&m, ACACIA, None).await;
    assert_eq!(at_pinned, events);
    assert!(events.len() > 200, "{} events", events.len());
    let mut kinds = BTreeMap::new();
    record(&mut kinds, &json!(events));
    for kind in [
        "invoice",
        "subscription",
        "charge",
        "discount",
        "credit_note",
    ] {
        assert!(kinds.contains_key(kind), "no `{kind}` event: {kinds:?}");
    }
    assert!(events.iter().all(|e| e["api_version"] == ACACIA));
    assert!(events.iter().all(|e| e["type"] != "invoice_payment.paid"));
    let first = events[0]["id"].as_str().unwrap();
    let (_, at_pinned) = get(
        &m,
        &format!("/v1/events/{first}"),
        Some(PINNED_API_VERSION),
        None,
    )
    .await;
    assert_eq!(at_pinned["api_version"], ACACIA);
    assert_eq!(at_pinned["data"], events[0]["data"]);

    // `previous_attributes` is the change as acacia sees it: an invoice that gets paid
    // had `paid: false`, a field the pinned version does not have.
    let paid: Vec<&Value> = events
        .iter()
        .filter(|e| {
            e["type"] == "invoice.updated"
                && e["data"]["object"]["status"] == "paid"
                && e["data"]["previous_attributes"]["status"] == "open"
        })
        .collect();
    assert!(!paid.is_empty());
    for event in paid {
        let previous = &event["data"]["previous_attributes"];
        assert_eq!(previous["paid"], false, "{event}");
        assert_eq!(event["data"]["object"]["paid"], true);
        assert!(previous.get("parent").is_none() && previous.get("payments").is_none());
    }
    // An invoice's charge appears on the invoice once the payment is made.
    assert!(events.iter().any(|e| {
        e["data"]["object"]["object"] == "invoice"
            && e["data"]["previous_attributes"]
                .as_object()
                .is_some_and(|p| p.get("charge") == Some(&Value::Null))
            && e["data"]["object"]["charge"].is_string()
    }));
    // What announces a payment names it, as integrations of that time expect: the paid
    // invoice its intent and charge, and those their invoice. (The pinned shape keeps the
    // link on the invoice payment, which is written after them.)
    let object_of = |e: &'_ Value| e["data"]["object"].clone();
    let mut paid_invoices = BTreeMap::new();
    for event in &events {
        let invoice = object_of(event);
        let announces = ["invoice.paid", "invoice.payment_succeeded"]
            .contains(&event["type"].as_str().unwrap());
        if announces && invoice["amount_paid"].as_i64() > Some(0) {
            assert!(invoice["charge"].is_string(), "{event}");
            assert!(invoice["payment_intent"].is_string(), "{event}");
            paid_invoices.insert(
                invoice["payment_intent"].as_str().unwrap().to_string(),
                (invoice["id"].clone(), invoice["billing_reason"].clone()),
            );
        }
    }
    let reasons: BTreeSet<&str> = paid_invoices
        .values()
        .filter_map(|(_, reason)| reason.as_str())
        .collect();
    assert!(
        reasons.contains("subscription_create") && reasons.contains("manual"),
        "{reasons:?}"
    );
    let (mut intents, mut charges) = (0, 0);
    for event in &events {
        let object = object_of(event);
        let intent = match object["object"].as_str() {
            Some("payment_intent") => object["id"].as_str(),
            Some("charge") => object["payment_intent"].as_str(),
            _ => None,
        };
        if let Some((invoice, _)) = intent.and_then(|pi| paid_invoices.get(pi)) {
            assert_eq!(object["invoice"], *invoice, "{event}");
            intents += usize::from(event["type"] == "payment_intent.succeeded");
            charges += usize::from(event["type"] == "charge.succeeded");
        }
    }
    assert!(intents > 0 && charges > 0, "{intents} {charges}");

    // An event shows the object as it was then, not as it is now.
    let created = events
        .iter()
        .find(|e| e["type"] == "invoice.created" && e["data"]["object"]["status"] == "draft")
        .expect("a draft invoice's creation");
    assert_eq!(created["data"]["object"]["charge"], Value::Null);
    assert_eq!(created["data"]["object"]["paid"], false);

    // A destination without a version of its own gets the default; one with gets its own.
    let old = deliveries(&default_rx, ACACIA);
    let new = deliveries(&pinned_rx, PINNED_API_VERSION);
    assert!(
        old.len() > 50 && new.len() > old.len(),
        "{} {}",
        old.len(),
        new.len()
    );
    assert!(new.iter().any(|e| e["type"] == "invoice_payment.paid"));
    assert!(old.iter().all(|e| e["type"] != "invoice_payment.paid"));
    let by_id: BTreeMap<&str, &Value> =
        new.iter().map(|e| (e["id"].as_str().unwrap(), e)).collect();
    for event in &old {
        let twin = by_id[event["id"].as_str().unwrap()];
        assert_eq!(event["type"], twin["type"]);
        assert_eq!(event["created"], twin["created"]);
        assert_eq!(event["data"]["object"]["id"], twin["data"]["object"]["id"]);
    }

    // The endpoints say which version they were given.
    let endpoints = walk(&m, "/v1/webhook_endpoints", ACACIA, None).await;
    let version_of = |name: &str| {
        endpoints
            .iter()
            .find(|e| e["description"] == name)
            .map(|e| e["api_version"].clone())
            .unwrap()
    };
    assert_eq!(version_of("default"), Value::Null);
    assert_eq!(version_of("pinned"), PINNED_API_VERSION);
}

/// A dahlia default: events and deliveries are dahlia's, in every scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_conform_with_a_dahlia_default() {
    let rx = Receiver::start(|_| (200, Duration::ZERO));
    let m = small_run(
        DAHLIA,
        &snapshot_destination("default", &rx.url("/d"), None),
    )
    .await;
    let mut kinds = BTreeMap::new();
    let scopes: Vec<Option<String>> = std::iter::once(None)
        .chain(m.accounts().into_iter().map(|a| Some(a.id)))
        .collect();
    for scope in &scopes {
        for version in [DAHLIA, ACACIA] {
            let events = walk_events(&m, version, scope.as_deref()).await;
            assert!(events.iter().all(|e| e["api_version"] == DAHLIA));
            record(&mut kinds, &json!(events));
        }
    }
    for kind in [
        "invoice",
        "subscription",
        "charge",
        "invoice_payment",
        "checkout.session",
    ] {
        assert!(kinds.contains_key(kind), "no `{kind}` event: {kinds:?}");
    }
    assert!(deliveries(&rx, DAHLIA).len() > 50);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_simulation_is_the_same_whatever_the_default_version() {
    let pinned = small_run(PINNED_API_VERSION, "").await;
    let older = small_run(ACACIA, "").await;
    let (a, b) = (pinned.truth_log(), older.truth_log());
    assert!(a.len() > 1000);
    assert_eq!(a.len(), b.len());
    for (x, y) in a.iter().zip(&b) {
        assert_eq!(x, y);
    }
    // The same request at the same version is answered the same by both.
    for path in [
        "/v1/invoices?limit=20",
        "/v1/subscriptions?limit=20",
        "/v1/charges?limit=20",
    ] {
        for version in SUPPORTED_API_VERSIONS {
            let (_, x) = get(&pinned, path, Some(version), None).await;
            let (_, y) = get(&older, path, Some(version), None).await;
            assert_eq!(x, y, "{path} at {version}");
        }
    }
}

#[test]
fn the_validator_refuses_what_the_spec_does_not_allow() {
    let customer = json!({
        "object": "customer", "id": "cus_1", "created": 1, "livemode": false,
    });
    for version in SUPPORTED_API_VERSIONS {
        let s = spec(version);
        s.check(&customer).unwrap();
        let broken = |f: &dyn Fn(&mut Value)| {
            let mut v = customer.clone();
            f(&mut v);
            s.check(&v).unwrap_err()
        };
        let e = broken(&|v| v["made_up"] = json!(1));
        assert!(e.contains("made_up") && e.contains("unknown field"), "{e}");
        let e = broken(&|v| {
            v.as_object_mut().unwrap().remove("livemode");
        });
        assert!(e.contains("livemode") && e.contains("required"), "{e}");
        let e = broken(&|v| v["created"] = json!("yesterday"));
        assert!(e.contains("created") && e.contains("integer"), "{e}");
        let e = broken(&|v| v["created"] = Value::Null);
        assert!(e.contains("not nullable"), "{e}");
        let e = broken(&|v| v["tax_exempt"] = json!("sometimes"));
        assert!(e.contains("tax_exempt") && e.contains("values"), "{e}");
        let e = broken(&|v| v["invoice_settings"] = json!({"footer": null, "made_up": 1}));
        assert!(e.contains("invoice_settings.made_up"), "{e}");
        // A list checks its items, an event its object.
        let list = json!({"object": "list", "url": "/v1/customers", "has_more": false,
                          "data": [customer, {"object": "customer", "id": "cus_2"}]});
        let e = s.check(&list).unwrap_err();
        assert!(e.contains("data[1]"), "{e}");
        let e = s.check(&json!({"object": "made_up"})).unwrap_err();
        assert!(e.contains("unknown object"), "{e}");
        // An expandable field takes an ID or the object, checked like any other.
        let mut with = customer.clone();
        with["default_source"] = json!("card_1");
        s.check(&with).unwrap();
        with["default_source"] = json!(7);
        s.check(&with).unwrap_err();
        with["default_source"] = json!({"object": "card", "id": "card_1", "made_up": 1});
        s.check(&with).unwrap_err();
        // An event's object and what changed in it.
        let event = |object: Value, previous: Value| {
            json!({
                "object": "event", "id": "evt_1", "type": "customer.updated", "created": 1,
                "livemode": false, "pending_webhooks": 0, "api_version": version,
                "request": null,
                "data": {"object": object, "previous_attributes": previous},
            })
        };
        s.check(&event(customer.clone(), json!({"name": null})))
            .unwrap();
        let e = s.check(&event(with, json!({}))).unwrap_err();
        assert!(e.contains("data.object"), "{e}");
        let e = s
            .check(&event(customer.clone(), json!({"made_up": 1})))
            .unwrap_err();
        assert!(e.contains("previous_attributes.made_up"), "{e}");
        let changed = json!({"invoice_settings": {"footer": "x", "made_up": 1}});
        let e = s.check(&event(customer.clone(), changed)).unwrap_err();
        assert!(e.contains("invoice_settings.made_up"), "{e}");
        // Only a list has a `total_count`.
        let mut counted = customer.clone();
        counted["total_count"] = json!(1);
        s.check(&counted).unwrap_err();
    }
    // What one version has, another may not.
    let invoice_field =
        |version: &str, field: &str| spec(version).fields("invoice").contains(&field);
    assert!(invoice_field(ACACIA, "paid") && !invoice_field(DAHLIA, "paid"));
    assert!(!invoice_field(ACACIA, "parent") && invoice_field(DAHLIA, "parent"));
    assert!(!spec(ACACIA).has_schema("invoice_payment"));
}
