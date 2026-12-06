mod common;

use std::time::Duration;

use common::{Receiver, dest, get, get_as, get_ctx, mock_with};
use ductkit_stripe_mock::{
    AccountApi, AccountKind, Action, ChangeKind, CustomerUpdate, DeliveryRecordKind, EventFormat,
    EventInfo, MockError, MockStripe, NewCustomer, ObjectType, SimTime,
};
use serde_json::Value;

const CONNECT: &str = "[accounts]\nconnect = true\n";

fn events_of(m: &MockStripe, id: &str) -> Vec<EventInfo> {
    m.event_timeline()
        .into_iter()
        .filter(|e| e.object_id == id)
        .collect()
}

fn types(events: &[EventInfo], format: EventFormat) -> Vec<&str> {
    events
        .iter()
        .filter(|e| e.format == format)
        .map(|e| e.event_type.as_str())
        .collect()
}

async fn payload(r: reqwest::Response) -> Value {
    assert_eq!(r.status(), 200);
    r.json().await.unwrap()
}

#[tokio::test]
async fn connect_v1_emits_authorized() {
    let m = mock_with(CONNECT).await;
    // Calibration A.35: every kind sends `account.application.authorized` (snapshot only,
    // D.7); Express and Custom also send `capability.updated` twice, Standard nothing else.
    let mut seen = std::collections::BTreeSet::new();
    let mut id = String::new();
    for _ in 0..30 {
        id = m.connect_account(AccountApi::V1).unwrap();
        // Calibration J.8: `acct_` plus 16 characters.
        assert!(id.starts_with("acct_") && id.len() == 21, "{id}");
        let kind = m.accounts().last().unwrap().kind;
        seen.insert(format!("{kind:?}"));
        let evs = events_of(&m, &id);
        let (snapshot, thin) = if kind == AccountKind::Standard {
            (vec!["account.application.authorized"], vec![])
        } else {
            (
                vec![
                    "account.application.authorized",
                    "capability.updated",
                    "capability.updated",
                ],
                vec!["v1.capability.updated", "v1.capability.updated"],
            )
        };
        assert_eq!(types(&evs, EventFormat::Snapshot), snapshot, "{kind:?}");
        assert_eq!(types(&evs, EventFormat::Thin), thin, "{kind:?}");
        assert!(evs.iter().all(|e| e.account.as_deref() == Some(&*id)));
    }
    assert_eq!(seen.len(), 3, "{seen:?}");
    let evs = events_of(&m, &id);
    let platform = m.effective_config().api.platform_account;
    let snap = evs
        .iter()
        .find(|e| e.format == EventFormat::Snapshot)
        .unwrap();
    let body = payload(get_as(&m, &format!("/v1/events/{}", snap.id), &id).await).await;
    assert_eq!(body["data"]["object"]["object"], "application");
    assert_eq!(body["account"], id.as_str());
    // Calibration D.6: in `/v1/events` the context is a path.
    assert_eq!(body["context"], format!("{platform}/{id}").as_str());
    if let Some(thin) = evs.iter().find(|e| e.format == EventFormat::Thin) {
        let body = payload(get_ctx(&m, &format!("/v2/core/events/{}", thin.id), &id).await).await;
        assert_eq!(body["type"], "v1.capability.updated");
        assert_eq!(body["related_object"]["type"], "capability");
        let url = body["related_object"]["url"].as_str().unwrap().to_string();
        assert!(url.starts_with("/v1/account/capabilities/"), "{url}");
        assert_eq!(body["context"], format!("{platform}/{id}").as_str());
        // The related object can be fetched in the account's scope.
        let cap = payload(get_as(&m, &url, &id).await).await;
        assert_eq!(cap["object"], "capability");
        assert_eq!(cap["account"], id.as_str());
        assert_eq!(cap["status"], "active");
    }
    let created: Vec<_> = m
        .truth_log()
        .into_iter()
        .filter(|u| u.object_type == ObjectType::Account && u.kind == ChangeKind::Created)
        .collect();
    assert_eq!(created.len(), 30);
    assert_eq!(created[0].kind, ChangeKind::Created);
    assert_eq!(created[0].account, None);
}

#[tokio::test]
async fn connect_v2_also_emits_thin_created() {
    let m = mock_with(CONNECT).await;
    let id = m.connect_account(AccountApi::V2).unwrap();
    let evs = events_of(&m, &id);
    // Calibration A.35, D.7, D.11: `account.application.authorized` (no thin twin),
    // `capability.updated` twice, and the thin-only v2 events, one per part.
    assert_eq!(
        types(&evs, EventFormat::Snapshot),
        [
            "account.application.authorized",
            "capability.updated",
            "capability.updated"
        ]
    );
    let thin = types(&evs, EventFormat::Thin);
    assert!(
        !thin.contains(&"v1.account.application.authorized"),
        "{thin:?}"
    );
    assert!(!thin.contains(&"v2.core.account.updated"), "{thin:?}");
    for want in [
        "v2.core.account.created",
        "v2.core.account[identity].updated",
        "v2.core.account[defaults].updated",
    ] {
        assert_eq!(thin.iter().filter(|t| **t == want).count(), 1, "{want}");
    }
    let configured = thin
        .iter()
        .filter(|t| t.starts_with("v2.core.account[configuration."))
        .count();
    assert_eq!(
        configured,
        m.accounts().last().unwrap().configurations.len(),
        "{thin:?}"
    );
    assert_eq!(
        thin.iter()
            .filter(|t| **t == "v1.capability.updated")
            .count(),
        2
    );
    let created = evs
        .iter()
        .find(|e| e.event_type == "v2.core.account.created")
        .unwrap();
    assert_eq!(created.account, None);
    assert_eq!(created.pair_id, "");
    // Schema wins: none of these is nullable, so a platform thin-only event omits them.
    let body = payload(get(&m, &format!("/v2/core/events/{}", created.id)).await).await;
    for absent in ["context", "snapshot_event", "changes", "data"] {
        assert!(body.get(absent).is_none(), "{absent}: {body}");
    }
}

#[tokio::test]
async fn disconnect_emits_deauthorized_and_closed() {
    let m = mock_with(CONNECT).await;
    let v1 = m.connect_account(AccountApi::V1).unwrap();
    let v2 = m.connect_account(AccountApi::V2).unwrap();
    m.disconnect_account(&v1).unwrap();
    m.disconnect_account(&v2).unwrap();
    let e1 = events_of(&m, &v1);
    assert_eq!(
        types(&e1, EventFormat::Snapshot)
            .into_iter()
            .filter(|t| *t != "capability.updated")
            .collect::<Vec<_>>(),
        [
            "account.application.authorized",
            "account.application.deauthorized"
        ]
    );
    assert!(!types(&e1, EventFormat::Thin).contains(&"v2.core.account.closed"));
    let e2 = events_of(&m, &v2);
    assert_eq!(
        types(&e2, EventFormat::Snapshot),
        [
            "account.application.authorized",
            "capability.updated",
            "capability.updated",
            "account.application.deauthorized"
        ]
    );
    let closed = e2
        .iter()
        .find(|e| e.event_type == "v2.core.account.closed")
        .expect("closed event");
    assert_eq!(closed.account, None);
    let deauth = e2
        .iter()
        .find(|e| e.event_type == "account.application.deauthorized")
        .unwrap();
    assert_eq!(deauth.account.as_deref(), Some(&*v2));
    // The account is disconnected, so its events are no longer reachable.
    let r = get_as(&m, &format!("/v1/events/{}", deauth.id), &v2).await;
    assert_eq!(r.status(), 403);
    for a in m.accounts() {
        assert!(!a.connected, "{a:?}");
    }
    let last = m.get(ObjectType::Account, &v1).unwrap();
    assert_eq!(last.kind, ChangeKind::Deleted);
    assert_eq!(last.state["deleted"], true);
    assert!(matches!(
        m.disconnect_account(&v1),
        Err(MockError::UnknownAccount(id)) if id == v1
    ));
    assert!(matches!(
        m.disconnect_account("acct_nope"),
        Err(MockError::UnknownAccount(_))
    ));
}

#[tokio::test]
async fn connect_disabled_by_default() {
    let m = mock_with("").await;
    assert!(matches!(
        m.connect_account(AccountApi::V1),
        Err(MockError::ConnectDisabled)
    ));
    assert!(matches!(
        m.disconnect_account("acct_x"),
        Err(MockError::ConnectDisabled)
    ));
    assert!(m.accounts().is_empty());
}

#[tokio::test]
async fn initial_accounts_at_history_start() {
    let rx = Receiver::start(|_| (200, Duration::ZERO));
    let m = mock_with(&format!(
        "{CONNECT}connected_accounts = {{ initial = 3 }}\n[history]\nduration = \"1h\"\n{}",
        dest(&rx.url("/h"), "snapshot", "*")
    ))
    .await;
    let accounts = m.accounts();
    assert_eq!(accounts.len(), 3);
    assert!(accounts.iter().all(|a| a.connected));
    let start = m.now().unix_seconds() - 3600;
    for a in &accounts {
        let u = m.get(ObjectType::Account, &a.id).unwrap();
        assert_eq!(u.state["created"], start);
        assert_eq!(u.at, SimTime(start * 1000));
    }
    m.quiesce().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(rx.requests().is_empty(), "history was delivered");
}

#[tokio::test]
async fn account_rates_follow_config() {
    let m = mock_with(
        "[accounts]\nconnect = true\nconnected_accounts = { connect_rate = 10.0, deauthorize_rate = 2.0 }\n[churn.account]\nupdate = 5.0\n",
    )
    .await;
    m.step(Duration::from_secs(10 * 3600)).await.unwrap();
    let log = m.truth_log();
    let count = |kind: ChangeKind| {
        log.iter()
            .filter(|u| u.object_type == ObjectType::Account && u.kind == kind)
            .count()
    };
    let connects = count(ChangeKind::Created);
    assert!((60..=140).contains(&connects), "{connects}");
    assert!(count(ChangeKind::Deleted) >= 1);
    let updated = m
        .event_timeline()
        .iter()
        .filter(|e| e.event_type == "account.updated")
        .count();
    assert!(updated >= 20, "{updated}");
    assert_eq!(
        m.accounts().iter().filter(|a| a.connected).count(),
        connects - count(ChangeKind::Deleted)
    );
}

#[tokio::test]
async fn same_seed_same_accounts() {
    let cfg = "seed = 9\n[accounts]\nconnect = true\nconnected_accounts = { initial = 2, connect_rate = 3.0, deauthorize_rate = 1.0 }\n[churn.account]\nupdate = 2.0\n";
    let run = || async {
        let m = mock_with(cfg).await;
        m.step(Duration::from_secs(5 * 3600)).await.unwrap();
        (m.accounts(), m.truth_log())
    };
    let (a1, t1) = run().await;
    let (a2, t2) = run().await;
    assert!(a1.len() > 2);
    assert_eq!(a1, a2);
    assert_eq!(t1, t2);
}

#[tokio::test]
async fn v2_accounts_have_configurations() {
    let m = mock_with(CONNECT).await;
    for _ in 0..20 {
        m.connect_account(AccountApi::V2).unwrap();
    }
    for a in m.accounts() {
        assert!(!a.configurations.is_empty(), "{a:?}");
    }
}

fn customers_in(m: &MockStripe, scope: Option<&str>) -> usize {
    m.truth_log()
        .iter()
        .filter(|u| {
            u.object_type == ObjectType::Customer
                && u.kind == ChangeKind::Created
                && u.account.as_deref() == scope
        })
        .count()
}

#[tokio::test]
async fn connected_accounts_get_platform_rates() {
    let m = mock_with(
        "[actions]\nnew_customer = 20\n[accounts]\nconnect = true\nconnected_accounts = { initial = 2 }\n",
    )
    .await;
    m.step(Duration::from_secs(5 * 3600)).await.unwrap();
    let accounts = m.accounts();
    assert_eq!(accounts.len(), 2);
    let platform = customers_in(&m, None);
    assert!((60..=140).contains(&platform), "platform {platform}");
    for a in &accounts {
        let n = customers_in(&m, Some(&a.id));
        assert!((60..=140).contains(&n), "{} {n}", a.id);
    }
}

const TENTH: &str = "[actions]
new_customer = 1.0
start_subscription = 0.4
cancel_subscription = 0.05
catalog_change = 0.02
one_off_invoice = 0.2
[churn.customer]
update = 0.3
delete = 0.02
[churn.product]
update = 0.05
archive = 0.01
[churn.price]
update = 0.05
archive = 0.01
[churn.subscription]
update = 0.05
[churn.invoice]
update = 0.05
[accounts]
connect = true
connected_accounts = { initial = 1 }
";

#[tokio::test]
async fn connected_account_event_types_match_platform() {
    let m = mock_with(TENTH).await;
    m.step(Duration::from_secs(10 * 24 * 3600)).await.unwrap();
    let acct = m.accounts()[0].id.clone();
    let set_of = |scope: Option<&str>| -> std::collections::BTreeSet<String> {
        m.event_timeline()
            .into_iter()
            .filter(|e| e.account.as_deref() == scope)
            .map(|e| e.event_type)
            .filter(|t| !t.starts_with("account.") && !t.starts_with("v1.account."))
            .collect()
    };
    let (platform, account) = (set_of(None), set_of(Some(&acct)));
    assert!(platform.len() > 8, "{platform:?}");
    assert_eq!(platform, account);
}

#[tokio::test]
async fn disconnect_stops_continuations() {
    let m = mock_with(
        "[actions]\nstep_delay = { distribution = \"fixed\", ms = 60000 }\n[accounts]\nconnect = true\n",
    )
    .await;
    let id = m.connect_account(AccountApi::V1).unwrap();
    m.account(&id)
        .run_action(Action::StartSubscription {
            customer: None,
            prices: None,
        })
        .unwrap();
    // Continuations are pending: the first invoice has not been created yet.
    m.step(Duration::from_secs(30)).await.unwrap();
    let before = m.truth_log().len();
    m.disconnect_account(&id).unwrap();
    let at = m.now();
    m.step(Duration::from_secs(40 * 86400)).await.unwrap();
    let late: Vec<_> = m
        .truth_log()
        .into_iter()
        .filter(|u| u.account.as_deref() == Some(&*id) && u.at > at)
        .collect();
    // Only the settlement of what was already paid still runs, silently.
    assert!(
        late.iter().all(|u| {
            u.object_type == ObjectType::BalanceTransaction && u.events.snapshot.is_empty()
        }),
        "{late:?}"
    );
    assert!(
        m.truth_log().len() > before,
        "the disconnect itself is logged"
    );
    assert!(matches!(
        m.account(&id).create_customer(NewCustomer::default()),
        Err(MockError::UnknownAccount(_))
    ));
}

#[tokio::test]
async fn control_connect_and_disconnect_manage_generators() {
    let m = mock_with("[actions]\nnew_customer = 20\n[accounts]\nconnect = true\n").await;
    let id = m.connect_account(AccountApi::V2).unwrap();
    m.step(Duration::from_secs(3600)).await.unwrap();
    let n = customers_in(&m, Some(&id));
    assert!(n > 5, "{n}");
    m.disconnect_account(&id).unwrap();
    m.step(Duration::from_secs(3600)).await.unwrap();
    assert_eq!(customers_in(&m, Some(&id)), n);
}

#[tokio::test]
async fn quiesce_covers_accounts() {
    let rx = Receiver::start(|_| (200, Duration::ZERO));
    let m = mock_with(&format!(
        "{}connect = true\n[actions]\nnew_customer = 20\n[accounts]\nconnect = true\nconnected_accounts = {{ initial = 2 }}\n",
        dest(&rx.url("/h"), "snapshot", "*")
    ))
    .await;
    let t0 = m.now();
    m.step(Duration::from_secs(3600)).await.unwrap();
    m.quiesce().await.unwrap();
    let log = m.delivery_log();
    let has = |id: &str, f: fn(&DeliveryRecordKind) -> bool| {
        log.iter().any(|r| r.event_id == id && f(&r.kind))
    };
    let events: Vec<_> = m
        .event_timeline()
        .into_iter()
        .filter(|e| e.account.is_some() && e.format == EventFormat::Snapshot && e.created > t0)
        .collect();
    assert!(events.len() > 20, "{}", events.len());
    for e in &events {
        assert!(
            has(&e.id, |k| matches!(k, DeliveryRecordKind::Scheduled { .. })),
            "{e:?}"
        );
        assert!(
            has(&e.id, |k| matches!(k, DeliveryRecordKind::Attempt { .. })),
            "never attempted: {e:?}"
        );
    }
    let n = m.truth_log().len();
    m.step(Duration::from_secs(3600)).await.unwrap();
    assert_eq!(m.truth_log().len(), n);
    m.resume_generation();
    m.step(Duration::from_secs(2 * 3600)).await.unwrap();
    let log = m.truth_log();
    assert!(log.len() > n);
    for a in m.accounts() {
        assert!(
            log[n..]
                .iter()
                .any(|u| u.account.as_deref() == Some(&*a.id)),
            "{}",
            a.id
        );
    }
    assert!(log[n..].iter().any(|u| u.account.is_none()));
    assert!(log.windows(2).all(|w| w[0].at <= w[1].at));
}

#[tokio::test]
async fn account_handle_scopes_writes() {
    let m = mock_with(CONNECT).await;
    let id = m.connect_account(AccountApi::V1).unwrap();
    let h = m.account(&id);
    let cus = h.create_customer(NewCustomer::default()).unwrap();
    let got = h.get(ObjectType::Customer, &cus).unwrap().unwrap();
    assert_eq!(got.account.as_deref(), Some(&*id));
    assert!(m.get(ObjectType::Customer, &cus).is_none());
    h.update_customer(&cus, CustomerUpdate::SetName(Some("N".into())))
        .unwrap();
    assert_eq!(
        h.get(ObjectType::Customer, &cus).unwrap().unwrap().version,
        2
    );
    h.delete_customer(&cus).unwrap();
    assert!(matches!(
        m.account("acct_nope")
            .create_customer(NewCustomer::default()),
        Err(MockError::UnknownAccount(_))
    ));
}

#[tokio::test]
async fn v2_account_events_point_at_the_v2_resource() {
    let m = mock_with(CONNECT).await;
    let id = m.connect_account(AccountApi::V2).unwrap();
    // Calibration D.11: a bracketed type names the part of the account it is about.
    let identity = events_of(&m, &id)
        .into_iter()
        .find(|e| e.event_type == "v2.core.account[identity].updated")
        .unwrap();
    let body = payload(common::get(&m, &format!("/v2/core/events/{}", identity.id)).await).await;
    assert_eq!(body["related_object"]["type"], "v2.core.account");
    assert_eq!(
        body["related_object"]["url"],
        format!("/v2/core/accounts/{id}?include=identity").as_str()
    );
    m.disconnect_account(&id).unwrap();
    let evs = events_of(&m, &id);
    let url = format!("/v2/core/accounts/{id}");
    for ty in ["v2.core.account.created", "v2.core.account.closed"] {
        let e = evs.iter().find(|e| e.event_type == ty).unwrap();
        let body = payload(common::get(&m, &format!("/v2/core/events/{}", e.id)).await).await;
        let rel = &body["related_object"];
        assert_eq!(rel["id"], id.as_str(), "{ty}");
        assert_eq!(rel["type"], "v2.core.account", "{ty}");
        assert_eq!(rel["url"], url.as_str(), "{ty}");
        let acct = payload(common::get(&m, rel["url"].as_str().unwrap()).await).await;
        assert_eq!(acct["closed"], true, "{ty}");
    }
}
