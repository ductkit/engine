//! Behaviour pinned by the 2026-12-05 sandbox calibration (`docs/stripe-mock-calibration.md`
//! and `docs/stripe-mock-calibration-log.md`). Each test names the rows it pins; what it
//! expects is what those rows record of Stripe, not what the mock happened to do.

mod common;

use std::time::Duration;

use common::{Receiver, dest, get, get_as, mock_with, recurring_prices};
use ductkit_stripe_mock::{
    AccountApi, AccountKind, Action, Cause, Config, EventFormat, EventInfo, MockStripe,
    NewCustomer, ObjectType, StateUpdate,
};
use serde_json::{Value, json};

const DAY: u64 = 86_400;

fn caused(m: &MockStripe, cause: &Cause) -> Vec<StateUpdate> {
    m.truth_log()
        .into_iter()
        .filter(|u| u.cause.as_ref() == Some(cause))
        .collect()
}

fn only_id(updates: &[StateUpdate], t: ObjectType) -> String {
    let mut ids: Vec<String> = updates
        .iter()
        .filter(|u| u.object_type == t)
        .map(|u| u.object_id.clone())
        .collect();
    ids.dedup();
    assert_eq!(ids.len(), 1, "{t:?}: {ids:?}");
    ids.pop().unwrap()
}

fn snapshots(m: &MockStripe) -> Vec<EventInfo> {
    m.event_timeline()
        .into_iter()
        .filter(|e| e.format == EventFormat::Snapshot)
        .collect()
}

fn types(events: &[EventInfo]) -> Vec<&str> {
    events.iter().map(|e| e.event_type.as_str()).collect()
}

async fn json_of(m: &MockStripe, path: &str) -> Value {
    let r = get(m, path).await;
    assert_eq!(r.status(), 200, "{path}");
    r.json().await.unwrap()
}

async fn status_and_body(r: reqwest::Response) -> (u16, Value) {
    let s = r.status().as_u16();
    (s, r.json().await.unwrap())
}

async fn event(m: &MockStripe, e: &EventInfo) -> Value {
    json_of(m, &format!("/v1/events/{}", e.id)).await
}

fn pay(m: &MockStripe, customer: Option<String>, amount: i64) -> Cause {
    m.run_action(Action::OneOffPayment {
        customer,
        amount: Some(amount),
        succeed: Some(true),
        pattern: None,
        recipient: None,
    })
    .unwrap()
}

fn start_subscription(m: &MockStripe) -> String {
    let prices = recurring_prices(m, 1, "month");
    m.run_action(Action::StartSubscription {
        customer: None,
        prices: Some(prices),
    })
    .unwrap();
    m.truth_log()
        .into_iter()
        .rev()
        .find(|u| u.object_type == ObjectType::Subscription)
        .unwrap()
        .object_id
}

/// A.13, B.6, L.1, D.5: a payment with no invoice. The intent is created
/// `requires_payment_method`; an unattached card is not attached; `charge.succeeded` names no
/// balance transaction; `charge.updated` follows about 3 s later with
/// `previous_attributes.balance_transaction: null`. Events of the request name it; the later
/// one, which no request caused, does not.
#[tokio::test]
async fn a_payment_is_followed_by_charge_updated() {
    let m = mock_with("").await;
    let customer = m.create_customer(NewCustomer::default()).unwrap();
    let before = snapshots(&m).len();
    let cause = pay(&m, Some(customer.clone()), 2500);
    let charge = only_id(&caused(&m, &cause), ObjectType::Charge);
    let now = snapshots(&m)[before..].to_vec();
    assert_eq!(
        types(&now),
        [
            "payment_intent.created",
            "charge.succeeded",
            "payment_intent.succeeded"
        ]
    );
    let created = event(&m, &now[0]).await;
    assert_eq!(
        created["data"]["object"]["status"],
        "requires_payment_method"
    );
    assert_eq!(created["data"]["object"]["payment_method"], Value::Null);
    assert!(created["request"]["id"].is_string(), "{created}");
    let succeeded = event(&m, &now[1]).await;
    assert_eq!(
        succeeded["data"]["object"]["balance_transaction"],
        Value::Null
    );
    // The card stays unattached.
    let cards = json_of(&m, &format!("/v1/payment_methods?customer={customer}")).await;
    assert_eq!(cards["data"], json!([]));

    m.step(Duration::from_secs(2)).await.unwrap();
    assert_eq!(snapshots(&m).len(), before + 3, "nothing before about 3 s");
    m.step(Duration::from_secs(2)).await.unwrap();
    let later: Vec<EventInfo> = snapshots(&m)[before + 3..]
        .iter()
        .filter(|e| e.object_id == charge)
        .cloned()
        .collect();
    assert_eq!(types(&later), ["charge.updated"]);
    let updated = event(&m, &later[0]).await;
    let previous = updated["data"]["previous_attributes"].as_object().unwrap();
    assert_eq!(previous.get("balance_transaction"), Some(&Value::Null));
    assert!(updated["data"]["object"]["balance_transaction"].is_string());
    assert!(updated["request"]["id"].is_null(), "{updated}");
}

/// A.14: a refund sends `refund.created`, `charge.refunded`, then `refund.updated` and
/// `charge.refund.updated`; its balance transaction is `pending` unless the charge had
/// settled.
#[tokio::test]
async fn a_refund_is_followed_by_its_updates() {
    let m = mock_with("").await;
    let unsettled = only_id(&caused(&m, &pay(&m, None, 1500)), ObjectType::Charge);
    let settled = only_id(&caused(&m, &pay(&m, None, 1500)), ObjectType::Charge);
    let before = snapshots(&m).len();
    let cause = m
        .run_action(Action::Refund {
            charge: Some(unsettled.clone()),
            amount: None,
        })
        .unwrap();
    let mine = caused(&m, &cause);
    let refund = only_id(&mine, ObjectType::Refund);
    let bt = only_id(&mine, ObjectType::BalanceTransaction);
    assert_eq!(
        m.get(ObjectType::BalanceTransaction, &bt).unwrap().state["status"],
        "pending"
    );
    m.step(Duration::from_secs(10)).await.unwrap();
    let about_it: Vec<EventInfo> = snapshots(&m)[before..]
        .iter()
        .filter(|e| e.object_id == refund || e.event_type == "charge.refunded")
        .cloned()
        .collect();
    assert_eq!(
        types(&about_it),
        [
            "refund.created",
            "charge.refunded",
            "refund.updated",
            "charge.refund.updated"
        ]
    );
    // D.4: `charge.refunded` is one of the named events that does carry a diff.
    let refunded = event(&m, &about_it[1]).await;
    assert_eq!(
        refunded["data"]["previous_attributes"]["amount_refunded"],
        0
    );

    // Once the charge has settled, its refund's balance transaction is available at once.
    m.step(Duration::from_secs(8 * DAY)).await.unwrap();
    let cause = m
        .run_action(Action::Refund {
            charge: Some(settled),
            amount: None,
        })
        .unwrap();
    let bt = only_id(&caused(&m, &cause), ObjectType::BalanceTransaction);
    assert_eq!(
        m.get(ObjectType::BalanceTransaction, &bt).unwrap().state["status"],
        "available"
    );
}

/// A.4, L.2, D.4: a subscription with a working card is created `active`, its first invoice
/// already paid. The named state events carry no `previous_attributes`.
#[tokio::test]
async fn a_subscription_starts_active() {
    let m = mock_with("").await;
    let before = snapshots(&m).len();
    let sub = start_subscription(&m);
    let first: Vec<EventInfo> = snapshots(&m)[before..]
        .iter()
        .filter(|e| !e.event_type.starts_with("price.") && !e.event_type.starts_with("product."))
        .filter(|e| e.event_type != "customer.created")
        .cloned()
        .collect();
    let created = first
        .iter()
        .find(|e| e.event_type == "customer.subscription.created")
        .unwrap();
    let body = event(&m, created).await;
    assert_eq!(body["data"]["object"]["id"], sub.as_str());
    assert_eq!(body["data"]["object"]["status"], "active");
    assert!(
        first
            .iter()
            .all(|e| e.event_type != "customer.subscription.updated"),
        "{:?}",
        types(&first)
    );
    for named in [
        "invoice.finalized",
        "invoice.paid",
        "payment_intent.succeeded",
    ] {
        let e = first.iter().find(|e| e.event_type == named).unwrap();
        let body = event(&m, e).await;
        assert_eq!(body["data"]["previous_attributes"], Value::Null, "{named}");
    }
}

/// A.5: a renewal sends `invoice.upcoming` (an invoice without an ID), `invoice.created` (a
/// draft) and `customer.subscription.updated`; the invoice stays a draft for about an hour;
/// then `invoice.updated`, `invoice.finalized`, the payment, `invoice_payment.paid`,
/// `invoice.paid` and `invoice.payment_succeeded`. No request caused any of them (D.5).
#[tokio::test]
async fn a_renewal_leaves_its_invoice_a_draft_for_an_hour() {
    let m = mock_with("").await;
    let sub = start_subscription(&m);
    let period_end = m.get(ObjectType::Subscription, &sub).unwrap().state["items"]["data"][0]
        ["current_period_end"]
        .as_i64()
        .unwrap();
    m.step(Duration::from_secs(33 * DAY)).await.unwrap();
    let all = snapshots(&m);
    let at = all
        .iter()
        .position(|e| e.event_type == "invoice.upcoming")
        .expect("invoice.upcoming");
    let renewal: Vec<EventInfo> = all[at..]
        .iter()
        .filter(|e| e.event_type != "balance.available" && e.event_type != "charge.updated")
        .cloned()
        .collect();
    assert_eq!(
        types(&renewal),
        [
            "invoice.upcoming",
            "invoice.created",
            "customer.subscription.updated",
            "invoice.updated",
            "invoice.finalized",
            "payment_intent.created",
            "charge.succeeded",
            "payment_intent.succeeded",
            "invoice_payment.paid",
            "invoice.paid",
            "invoice.payment_succeeded",
        ]
    );
    let upcoming = event(&m, &renewal[0]).await;
    assert_eq!(upcoming["data"]["object"]["object"], "invoice");
    assert!(upcoming["data"]["object"].get("id").is_none(), "{upcoming}");
    assert!(upcoming["request"]["id"].is_null());
    let created = event(&m, &renewal[1]).await;
    assert_eq!(created["data"]["object"]["status"], "draft");
    assert_eq!(created["created"], period_end);
    assert_eq!(
        created["data"]["object"]["automatically_finalizes_at"],
        period_end + 3600
    );
    let changed = event(&m, &renewal[2]).await;
    let previous = changed["data"]["previous_attributes"].as_object().unwrap();
    assert!(previous.contains_key("latest_invoice"), "{changed}");
    // About an hour as a draft.
    let finalized = event(&m, &renewal[4]).await;
    assert_eq!(finalized["created"], period_end + 3600);
    assert_eq!(finalized["data"]["previous_attributes"], Value::Null);
    let updated = event(&m, &renewal[3]).await;
    let previous = updated["data"]["previous_attributes"].as_object().unwrap();
    assert_eq!(previous.get("status"), Some(&json!("draft")), "{updated}");
    for e in &renewal {
        let body = event(&m, e).await;
        assert!(body["request"]["id"].is_null(), "{}", e.event_type);
    }
}

/// A.6, A.7: a failed renewal makes the customer `delinquent` and the subscription
/// `past_due`; when dunning ends the subscription is cancelled for `payment_failed`, and
/// the invoice and its payment stay `open`, the customer `delinquent`.
#[tokio::test]
async fn the_end_of_dunning_leaves_the_invoice_open() {
    let m = mock_with("").await;
    let sub = start_subscription(&m);
    let customer = m.get(ObjectType::Subscription, &sub).unwrap().state["customer"]
        .as_str()
        .unwrap()
        .to_string();
    m.update_actions_config(|a| a.payment_failure_probability = 1.0)
        .unwrap();
    m.step(Duration::from_secs(32 * DAY)).await.unwrap();
    let state = |t, id: &str| m.get(t, id).unwrap().state;
    assert_eq!(state(ObjectType::Subscription, &sub)["status"], "past_due");
    assert_eq!(state(ObjectType::Customer, &customer)["delinquent"], true);
    let all = snapshots(&m);
    let failed = all
        .iter()
        .position(|e| e.event_type == "charge.failed")
        .unwrap();
    // The log's order for a failed renewal, in full. `payment_intent.created` is listed
    // after the failure, as Stripe lists it.
    let after: Vec<&str> = types(&all[failed..])
        .into_iter()
        .filter(|t| *t != "balance.available")
        .collect();
    assert_eq!(
        after,
        [
            "charge.failed",
            "payment_intent.payment_failed",
            "payment_intent.created",
            "invoice.updated",
            "invoice.finalized",
            "customer.updated",
            "customer.subscription.updated",
            "invoice.updated",
            "invoice.payment_failed",
        ]
    );
    assert!(!after.contains(&"invoice.marked_uncollectible"));

    m.step(Duration::from_secs(30 * DAY)).await.unwrap();
    let ended = state(ObjectType::Subscription, &sub);
    assert_eq!(ended["status"], "canceled");
    assert_eq!(ended["cancellation_details"]["reason"], "payment_failed");
    let invoice = ended["latest_invoice"].as_str().unwrap().to_string();
    let invoice = state(ObjectType::Invoice, &invoice);
    assert_eq!(invoice["status"], "open");
    assert_eq!(invoice["auto_advance"], false);
    assert_eq!(invoice["next_payment_attempt"], Value::Null);
    assert_eq!(state(ObjectType::Customer, &customer)["delinquent"], true);
    let payments = json_of(
        &m,
        &format!(
            "/v1/invoice_payments?invoice={}",
            invoice["id"].as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(payments["data"][0]["status"], "open");
    assert!(
        types(&snapshots(&m))
            .iter()
            .all(|t| *t != "invoice.marked_uncollectible")
    );
}

/// Calibration log, "silent/volatile": `invoice.webhooks_delivered_at` is set a little
/// after the invoice's events, with no event.
#[tokio::test]
async fn webhooks_delivered_at_is_set_silently() {
    let m = mock_with("").await;
    let sub = start_subscription(&m);
    let invoice = m.get(ObjectType::Subscription, &sub).unwrap().state["latest_invoice"]
        .as_str()
        .unwrap()
        .to_string();
    let before = m.get(ObjectType::Invoice, &invoice).unwrap();
    assert_eq!(before.state["webhooks_delivered_at"], Value::Null);
    m.step(Duration::from_secs(60)).await.unwrap();
    let after = m.get(ObjectType::Invoice, &invoice).unwrap();
    assert!(
        after.state["webhooks_delivered_at"].is_i64(),
        "{}",
        after.state
    );
    assert_eq!(after.version, before.version + 1);
    assert!(after.events.snapshot.is_empty() && after.events.thin.is_empty());
}

/// C.4: `balance.available` is sent after money moves, in the scope it moved in.
#[tokio::test]
async fn balance_available_follows_money() {
    let m = mock_with("[accounts]\nconnect = true\n").await;
    let acct = m.connect_account(AccountApi::V1).unwrap();
    pay(&m, None, 4000);
    m.account(&acct)
        .run_action(Action::OneOffPayment {
            customer: None,
            amount: Some(4000),
            succeed: Some(true),
            pattern: None,
            recipient: None,
        })
        .unwrap();
    m.step(Duration::from_secs(8 * DAY)).await.unwrap();
    let sent: Vec<Option<String>> = snapshots(&m)
        .into_iter()
        .filter(|e| e.event_type == "balance.available")
        .map(|e| e.account)
        .collect();
    assert!(sent.contains(&None), "{sent:?}");
    assert!(sent.contains(&Some(acct.clone())), "{sent:?}");
    // The balance itself is served, per scope.
    let platform = json_of(&m, "/v1/balance").await;
    assert_eq!(platform["object"], "balance");
    assert!(platform["available"][0]["amount"].as_i64().unwrap() > 0);
    let r = get_as(&m, "/v1/balance", &acct).await;
    assert_eq!(r.status(), 200);
    let account: Value = r.json().await.unwrap();
    assert!(account["available"][0]["amount"].as_i64().unwrap() > 0);
}

/// J.4, J.8: every kind of account is controlled by the application; the kinds differ in
/// who pays fees, who bears losses, who collects requirements and the dashboard. IDs are
/// `acct_` plus 16 characters, and every kind has the `external_accounts` key.
#[tokio::test]
async fn controllers_differ_by_kind() {
    let m = mock_with("[accounts]\nconnect = true\n").await;
    let mut seen = std::collections::BTreeMap::new();
    for _ in 0..40 {
        let id = m.connect_account(AccountApi::V1).unwrap();
        assert_eq!(id.len(), "acct_".len() + 16, "{id}");
        seen.insert(format!("{:?}", m.accounts().last().unwrap().kind), id);
    }
    let v2 = m.connect_account(AccountApi::V2).unwrap();
    assert_eq!(v2.len(), "acct_".len() + 16, "{v2}");
    let want = [
        ("Standard", "account", "stripe", "stripe", "full"),
        (
            "Express",
            "application_express",
            "application",
            "stripe",
            "express",
        ),
        (
            "Custom",
            "application_custom",
            "application",
            "application",
            "none",
        ),
    ];
    for (kind, payer, losses, requirements, dashboard) in want {
        let id = seen
            .get(kind)
            .unwrap_or_else(|| panic!("no {kind} account"));
        let a = json_of(&m, &format!("/v1/accounts/{id}")).await;
        let c = &a["controller"];
        assert_eq!(c["type"], "application", "{kind}");
        assert_eq!(c["is_controller"], true, "{kind}");
        assert_eq!(c["fees"]["payer"], payer, "{kind}");
        assert_eq!(c["requirement_collection"], requirements, "{kind}");
        assert_eq!(c["stripe_dashboard"]["type"], dashboard, "{kind}");
        // The log records `losses` for Standard only, and `requirement_collection` for
        // Standard and Custom; the rest are the mock's assumption (spec 19.7).
        if kind == "Standard" {
            assert_eq!(c["losses"]["payments"], losses, "{kind}");
        }
        assert_eq!(a["external_accounts"]["object"], "list", "{kind}");
    }
    assert!(AccountKind::Standard != AccountKind::Custom);
}

/// A.29 (failure): a failed payout marks its bank account `errored` and announces it
/// (`account.external_account.updated`).
#[tokio::test]
async fn a_failed_payout_marks_the_bank_account_errored() {
    let m = mock_with(
        "[accounts]\nconnect = true\n\
         account_types = { standard = 0.0, express = 0.0, custom = 1.0 }\n\
         [actions]\npayout = \"daily\"\npayout_failure_probability = 1.0\n",
    )
    .await;
    let acct = m.connect_account(AccountApi::V1).unwrap();
    m.account(&acct)
        .run_action(Action::OneOffPayment {
            customer: None,
            amount: Some(10_000),
            succeed: Some(true),
            pattern: None,
            recipient: None,
        })
        .unwrap();
    m.step(Duration::from_secs(8 * DAY)).await.unwrap();
    let r = get(&m, &format!("/v1/accounts/{acct}/external_accounts")).await;
    let banks: Value = r.json().await.unwrap();
    let errored: Vec<&Value> = banks["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["status"] == "errored")
        .collect();
    assert_eq!(errored.len(), 1, "{banks}");
    let id = errored[0]["id"].as_str().unwrap();
    let all = snapshots(&m);
    let failed = all
        .iter()
        .position(|e| e.event_type == "payout.failed")
        .expect("payout.failed");
    let told = all[failed..]
        .iter()
        .find(|e| e.event_type == "account.external_account.updated" && e.object_id == id)
        .expect("account.external_account.updated");
    assert_eq!(told.account.as_deref(), Some(acct.as_str()));
    let body: Value = get_as(&m, &format!("/v1/events/{}", told.id), &acct)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body["data"]["object"]["status"], "errored");
    assert_eq!(body["data"]["previous_attributes"]["status"], "new");
}

/// I.2: a deleted external account is neither a 404 nor a stub: reading it is an
/// `invalid_request_error`, "has been deleted and can no longer be used".
#[tokio::test]
async fn a_deleted_external_account_cannot_be_read() {
    let m = mock_with(
        "[accounts]\nconnect = true\n\
         account_types = { standard = 0.0, express = 0.0, custom = 1.0 }\n",
    )
    .await;
    let acct = m.connect_account(AccountApi::V1).unwrap();
    let cause = m
        .account(&acct)
        .run_action(Action::CreateExternalAccount { kind: None })
        .unwrap();
    let made = caused(&m, &cause)
        .into_iter()
        .find(|u| u.version == 1 && u.object_id != acct)
        .unwrap()
        .object_id;
    m.account(&acct)
        .run_action(Action::DeleteExternalAccount {
            id: Some(made.clone()),
        })
        .unwrap();
    let path = format!("/v1/accounts/{acct}/external_accounts/{made}");
    let (status, body) = status_and_body(get(&m, &path).await).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["type"], "invalid_request_error");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("has been deleted and can no longer be used"),
        "{message}"
    );
}

/// H.9, E.3, the list checks of the log: `/v1/payment_methods` needs no customer; an
/// unknown cursor is a 404 `resource_missing` ("No such notification" for events); refunds
/// of an unknown charge are a 404.
#[tokio::test]
async fn list_rules() {
    let m = mock_with("").await;
    pay(&m, None, 900);
    let (status, body) = status_and_body(get(&m, "/v1/payment_methods").await).await;
    assert_eq!((status, body["object"].as_str()), (200, Some("list")));
    for path in [
        "/v1/events?starting_after=evt_nope",
        "/v1/events?ending_before=evt_nope",
    ] {
        let (status, body) = status_and_body(get(&m, path).await).await;
        assert_eq!(status, 404, "{path}");
        assert_eq!(body["error"]["code"], "resource_missing", "{path}");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("No such notification"), "{message}");
    }
    let (status, body) =
        status_and_body(get(&m, "/v1/customers?starting_after=cus_nope").await).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "resource_missing");
    let (status, body) = status_and_body(get(&m, "/v1/refunds?charge=ch_nope").await).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "resource_missing");
    // H.1: an out-of-range `limit` is not refused.
    for path in ["/v1/customers?limit=0", "/v1/customers?limit=101"] {
        assert_eq!(get(&m, path).await.status(), 200, "{path}");
    }
}

/// F.10, F.6: a snapshot delivery's User-Agent is `Stripe/1.0` and a thin one's
/// `Stripe/2.0`; a slow answer is tolerated beyond 15 s (the mock's default is 30 s).
#[tokio::test]
async fn deliveries_name_their_format() {
    let snap = Receiver::start(|_| (200, Duration::ZERO));
    let thin = Receiver::start(|_| (200, Duration::ZERO));
    let m = mock_with(&format!(
        "{}{}",
        dest(&snap.url("/s"), "snapshot", "*"),
        dest(&thin.url("/t"), "thin", "v1.customer.created"),
    ))
    .await;
    m.create_customer(NewCustomer::default()).unwrap();
    m.step(Duration::from_secs(60)).await.unwrap();
    let agent = |rx: &Receiver| {
        rx.requests()[0].headers["user-agent"]
            .to_str()
            .unwrap()
            .to_string()
    };
    snap.wait_for(1, Duration::from_secs(5)).await;
    thin.wait_for(1, Duration::from_secs(5)).await;
    assert!(agent(&snap).starts_with("Stripe/1.0"), "{}", agent(&snap));
    assert!(agent(&thin).starts_with("Stripe/2.0"), "{}", agent(&thin));
    let timeout = Config::default().webhooks.response_timeout.ms();
    assert!(timeout > 15_000 && timeout < 36_000, "{timeout}");
}

/// The object comparison of the log: a real card's `checks.cvc_check` is `"pass"`.
#[tokio::test]
async fn cards_pass_the_cvc_check() {
    let m = mock_with("").await;
    pay(&m, None, 900);
    let cards = json_of(&m, "/v1/payment_methods").await;
    let card = &cards["data"][0];
    assert_eq!(card["card"]["checks"]["cvc_check"], "pass", "{card}");
}
