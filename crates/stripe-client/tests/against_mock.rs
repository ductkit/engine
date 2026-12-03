//! `HttpStripe` against the Stripe mock, started as a library.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ductkit_core::fakes::StaticSecrets;
use ductkit_core::{
    AccountId, ApiVersion, EntityType, EventStream, EventsRequest, ListRequest, PortErrorKind,
    RetrieveRequest, Retrieved, Scope, SecretRef, SecretVersion, StripeApi,
};
use ductkit_stripe_client::{HttpStripe, HttpStripeConfig};
use ductkit_stripe_mock::{
    AccountApi, Config, EventFormat, MockStripe, NewCustomer, ObjectType, SubscribeFilter,
};
use serde_json::Value;

const KEY_REF: &str = "stripe_key";
const VERSION: &str = "2026-11-18.endive";
const HISTORY: &str =
    "[actions]\nnew_customer = 2.0\nstart_subscription = 1.0\n[history]\nduration = \"2d\"\n";

async fn mock(toml: &str) -> MockStripe {
    MockStripe::start(Config::from_toml_str(toml).expect("valid config"))
        .await
        .expect("mock starts")
}

fn client_with(m: &MockStripe, key: &str, timeout: Duration) -> (HttpStripe, StaticSecrets) {
    let secrets = StaticSecrets::new();
    secrets.set(KEY_REF, &[key]);
    let stripe = HttpStripe::new(
        HttpStripeConfig {
            base_url: m.api_url(),
            key: SecretRef(KEY_REF.into()),
            request_timeout: timeout,
        },
        Arc::new(secrets.clone()),
    )
    .expect("client builds");
    (stripe, secrets)
}

fn client(m: &MockStripe) -> HttpStripe {
    client_with(m, "sk_test_mock", Duration::from_secs(30)).0
}

fn retrieve(scope: Scope, kind: EntityType, id: &str) -> RetrieveRequest {
    RetrieveRequest {
        scope,
        kind,
        id: id.into(),
        api_version: ApiVersion(VERSION.into()),
    }
}

fn list(kind: EntityType, parent_id: Option<&str>, limit: u32) -> ListRequest {
    ListRequest {
        scope: Scope::Platform,
        kind,
        parent_id: parent_id.map(String::from),
        cursor: None,
        limit,
        api_version: ApiVersion(VERSION.into()),
    }
}

/// Every item of a list, page by page; panics on a repeated cursor.
async fn walk(s: &HttpStripe, mut req: ListRequest) -> Vec<Value> {
    let mut all = Vec::new();
    let mut cursors = HashSet::new();
    loop {
        let page = s.list(&req).await.expect("list page");
        assert!(page.items.len() <= req.limit as usize);
        all.extend(page.items);
        match page.next_cursor {
            Some(c) => {
                assert!(cursors.insert(c.clone()), "cursor {c} repeated");
                req.cursor = Some(c);
            }
            None => return all,
        }
    }
}

fn ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .map(|v| v["id"].as_str().expect("id").to_string())
        .collect()
}

/// IDs of the live platform objects of `t` in the mock's state.
fn state_ids(m: &MockStripe, t: ObjectType, key: &str) -> Vec<Value> {
    let filter = SubscribeFilter {
        object_types: Some(vec![t]),
        accounts: Some(vec![None]),
    };
    m.dump_state(&filter)["scopes"][0]["objects"][key]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn account_returns_the_platform_id() {
    let m = mock("").await;
    assert_eq!(
        client(&m).account().await.unwrap(),
        AccountId("acct_1PlatformMock000".into())
    );
}

#[tokio::test]
async fn retrieve_live_deleted_and_missing() {
    let m = mock("").await;
    let live = m.create_customer(NewCustomer::default()).unwrap();
    let gone = m.create_customer(NewCustomer::default()).unwrap();
    m.delete_customer(&gone).unwrap();
    let s = client(&m);

    match s
        .retrieve(&retrieve(Scope::Platform, EntityType::Customer, &live))
        .await
        .unwrap()
    {
        Retrieved::Live(v) => {
            assert_eq!(v["id"], live.as_str());
            assert_eq!(v["object"], "customer");
        }
        other => panic!("expected Live, got {other:?}"),
    }
    assert_eq!(
        s.retrieve(&retrieve(Scope::Platform, EntityType::Customer, &gone))
            .await
            .unwrap(),
        Retrieved::DeletedStub
    );
    assert_eq!(
        s.retrieve(&retrieve(Scope::Platform, EntityType::Customer, "cus_nope"))
            .await
            .unwrap(),
        Retrieved::NotFound
    );
    // A type with no retrieve endpoint.
    let e = s
        .retrieve(&retrieve(
            Scope::Platform,
            EntityType::InvoiceLineItem,
            "il_1",
        ))
        .await
        .unwrap_err();
    assert_eq!(e.kind, PortErrorKind::Invalid);
}

#[tokio::test]
async fn list_pages_through_customers() {
    let m = mock("").await;
    for _ in 0..5 {
        m.create_customer(NewCustomer::default()).unwrap();
    }
    let s = client(&m);
    let got = ids(&walk(&s, list(EntityType::Customer, None, 2)).await);
    let unique: BTreeSet<String> = got.iter().cloned().collect();
    assert_eq!(unique.len(), got.len(), "a customer was listed twice");
    let want: BTreeSet<String> = ids(&state_ids(&m, ObjectType::Customer, "customer"))
        .into_iter()
        .collect();
    assert_eq!(want.len(), 5);
    assert_eq!(unique, want);
}

#[tokio::test]
async fn subscription_items_list_per_parent() {
    let m = mock(HISTORY).await;
    let s = client(&m);
    let subs = state_ids(&m, ObjectType::Subscription, "subscription");
    let sub = subs
        .iter()
        .find(|v| {
            v["items"]["data"].as_array().is_some_and(|d| d.len() > 1)
                && v["items"]["has_more"] == false
        })
        .or_else(|| subs.first())
        .expect("history made a subscription");
    let sub_id = sub["id"].as_str().unwrap();
    let want = ids(sub["items"]["data"].as_array().unwrap());
    assert!(!want.is_empty());

    let got = walk(&s, list(EntityType::SubscriptionItem, Some(sub_id), 1)).await;
    assert_eq!(ids(&got), want);
    assert!(got.iter().all(|v| v["subscription"] == sub_id));

    let e = s
        .list(&list(EntityType::SubscriptionItem, None, 1))
        .await
        .unwrap_err();
    assert_eq!(e.kind, PortErrorKind::Invalid);
}

/// Every event of `stream` created at or after `from`, paged `limit` at a time.
async fn walk_events(
    s: &HttpStripe,
    scope: Scope,
    stream: EventStream,
    from: ductkit_core::Timestamp,
    limit: u32,
) -> Vec<ductkit_core::EventHint> {
    let mut req = EventsRequest {
        scope,
        stream,
        created_gte: Some(from),
        cursor: None,
        limit,
    };
    let mut all = Vec::new();
    loop {
        let page = s.events(&req).await.expect("events page");
        assert!(page.events.len() <= limit as usize);
        all.extend(page.events);
        match page.next_cursor {
            Some(c) => req.cursor = Some(c),
            None => return all,
        }
    }
}

#[tokio::test]
async fn v1_and_v2_events_page_and_filter_by_created() {
    let m = mock(HISTORY).await;
    let s = client(&m);
    let now = m.now();
    // A whole second, a day before the start.
    let from = ductkit_stripe_mock::SimTime(now.0 - 86_400_000);
    let from_ts = from.to_datetime();

    let mut counts = Vec::new();
    for (stream, format) in [
        (EventStream::V1, EventFormat::Snapshot),
        (EventStream::V2, EventFormat::Thin),
    ] {
        let want: BTreeSet<String> = m
            .event_timeline()
            .into_iter()
            .filter(|e| {
                e.format == format
                    && e.account.is_none()
                    && e.created >= from
                    && e.visible_at <= now
            })
            .map(|e| e.id)
            .collect();
        assert!(
            want.len() > 7,
            "history made too few events: {}",
            want.len()
        );

        let got = walk_events(&s, Scope::Platform, stream, from_ts, 7).await;
        let unique: BTreeSet<String> = got.iter().map(|h| h.event_id.clone()).collect();
        assert_eq!(unique.len(), got.len(), "{stream:?}: an event came twice");
        assert_eq!(unique, want, "{stream:?}");
        for h in &got {
            assert!(h.created >= from_ts, "{h:?}");
            assert!(!h.object.is_empty() && !h.object_id.is_empty(), "{h:?}");
            assert!(!h.event_type.is_empty(), "{h:?}");
            assert_eq!(h.account, None);
        }
        counts.push(got.len());
    }
    assert_eq!(counts[0], counts[1]);
}

#[tokio::test]
async fn connected_scope_sends_stripe_context() {
    let m = mock("[accounts]\nconnect = true\n").await;
    let acct = m.connect_account(AccountApi::V1).unwrap();
    let cus = m
        .account(&acct)
        .create_customer(NewCustomer::default())
        .unwrap();
    let s = client(&m);
    let scope = Scope::Connected(AccountId(acct.clone()));

    match s
        .retrieve(&retrieve(scope.clone(), EntityType::Customer, &cus))
        .await
        .unwrap()
    {
        Retrieved::Live(v) => assert_eq!(v["id"], cus.as_str()),
        other => panic!("expected Live, got {other:?}"),
    }
    // Not visible to the platform.
    assert_eq!(
        s.retrieve(&retrieve(Scope::Platform, EntityType::Customer, &cus))
            .await
            .unwrap(),
        Retrieved::NotFound
    );
    // v2 rejects `Stripe-Account`, so this passes only with `Stripe-Context`.
    m.quiesce().await.unwrap();
    let from = m.now().0 - 86_400_000;
    let v2 = walk_events(
        &s,
        scope.clone(),
        EventStream::V2,
        ductkit_stripe_mock::SimTime(from).to_datetime(),
        10,
    )
    .await;
    assert!(
        v2.iter()
            .any(|h| h.object_id == cus && h.account == Some(AccountId(acct.clone()))),
        "{v2:?}"
    );
    let v1 = walk_events(
        &s,
        scope.clone(),
        EventStream::V1,
        ductkit_stripe_mock::SimTime(from).to_datetime(),
        10,
    )
    .await;
    assert!(
        v1.iter()
            .any(|h| h.object_id == cus && h.account == Some(AccountId(acct.clone()))),
        "{v1:?}"
    );

    m.disconnect_account(&acct).unwrap();
    let e = s
        .retrieve(&retrieve(scope, EntityType::Customer, &cus))
        .await
        .unwrap_err();
    assert_eq!(e.kind, PortErrorKind::AccountDisconnected, "{e}");
}

#[tokio::test]
async fn faults_map_to_transient_errors() {
    let m = mock("").await;
    m.create_customer(NewCustomer::default()).unwrap();
    let (s, _) = client_with(&m, "sk_test_mock", Duration::from_secs(1));
    let req = list(EntityType::Customer, None, 10);

    m.update_api_config(|a| a.errors.e500 = 1.0).unwrap();
    assert_eq!(
        s.list(&req).await.unwrap_err().kind,
        PortErrorKind::Unavailable
    );
    assert_eq!(
        s.account().await.unwrap_err().kind,
        PortErrorKind::Unavailable
    );

    m.update_api_config(|a| {
        a.errors.e500 = 0.0;
        a.errors.e503 = 1.0;
    })
    .unwrap();
    assert_eq!(
        s.list(&req).await.unwrap_err().kind,
        PortErrorKind::Unavailable
    );

    m.update_api_config(|a| {
        a.errors.e503 = 0.0;
        a.errors.reset = 1.0;
    })
    .unwrap();
    assert_eq!(
        s.list(&req).await.unwrap_err().kind,
        PortErrorKind::Unavailable
    );

    m.update_api_config(|a| {
        a.errors.reset = 0.0;
        a.errors.timeout = 1.0;
    })
    .unwrap();
    let started = Instant::now();
    assert_eq!(s.list(&req).await.unwrap_err().kind, PortErrorKind::Timeout);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );

    m.update_api_config(|a| a.errors.timeout = 0.0).unwrap();
    assert!(s.list(&req).await.is_ok());

    m.force_rate_limit(Duration::from_secs(60));
    assert!(matches!(
        s.list(&req).await.unwrap_err().kind,
        PortErrorKind::RateLimited { .. }
    ));
    let e = s
        .events(&EventsRequest {
            scope: Scope::Platform,
            stream: EventStream::V2,
            created_gte: None,
            cursor: None,
            limit: 10,
        })
        .await
        .unwrap_err();
    assert!(matches!(e.kind, PortErrorKind::RateLimited { .. }), "{e}");
}

/// `StaticSecrets` that, on a rejection, serves `refresh_to` as a new version.
struct RefreshingSecrets {
    inner: StaticSecrets,
    refresh_to: &'static str,
}

#[async_trait::async_trait]
impl ductkit_core::Secrets for RefreshingSecrets {
    async fn get(&self, r: &SecretRef) -> Result<ductkit_core::Secret, ductkit_core::PortError> {
        self.inner.get(r).await
    }

    async fn report_rejected(
        &self,
        r: &SecretRef,
        version: &SecretVersion,
    ) -> Result<(), ductkit_core::PortError> {
        self.inner.report_rejected(r, version).await?;
        self.inner.set(&r.0, &[self.refresh_to]);
        Ok(())
    }
}

fn refreshing_client(m: &MockStripe, refresh_to: &'static str) -> (HttpStripe, StaticSecrets) {
    let inner = StaticSecrets::new();
    inner.set(KEY_REF, &["sk_test_unknown"]);
    let stripe = HttpStripe::new(
        HttpStripeConfig {
            base_url: m.api_url(),
            key: SecretRef(KEY_REF.into()),
            request_timeout: Duration::from_secs(30),
        },
        Arc::new(RefreshingSecrets {
            inner: inner.clone(),
            refresh_to,
        }),
    )
    .expect("client builds");
    (stripe, inner)
}

#[tokio::test]
async fn a_rotated_key_is_retried_once_after_the_rejection() {
    let m = mock("").await;
    let (s, secrets) = refreshing_client(&m, "sk_test_mock");
    assert_eq!(
        s.account().await.unwrap(),
        AccountId("acct_1PlatformMock000".into())
    );
    assert_eq!(
        secrets.rejected(),
        vec![(SecretRef(KEY_REF.into()), SecretVersion("1".into()))]
    );
}

#[tokio::test]
async fn a_refreshed_key_still_rejected_is_unauthorized() {
    let m = mock("").await;
    let (s, secrets) = refreshing_client(&m, "sk_test_also_unknown");
    let e = s.account().await.unwrap_err();
    assert_eq!(e.kind, PortErrorKind::Unauthorized, "{e}");
    assert_eq!(
        secrets.rejected(),
        vec![
            (SecretRef(KEY_REF.into()), SecretVersion("1".into())),
            (SecretRef(KEY_REF.into()), SecretVersion("2".into())),
        ],
        "both versions are reported, and there is no third try"
    );
}

#[tokio::test]
async fn an_unknown_key_reports_the_rejection() {
    let m = mock("").await;
    let (s, secrets) = client_with(&m, "sk_test_unknown", Duration::from_secs(30));
    let e = s.account().await.unwrap_err();
    assert_eq!(e.kind, PortErrorKind::Unauthorized, "{e}");
    assert_eq!(
        secrets.rejected(),
        vec![(SecretRef(KEY_REF.into()), SecretVersion("1".into()))]
    );
}
