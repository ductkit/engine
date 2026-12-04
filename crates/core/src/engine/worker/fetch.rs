//! Fetching one entity, and the children listed under it, from Stripe.

use std::collections::BTreeSet;

use serde_json::Value;

use super::CHILD_PAGE_LIMIT;
use crate::engine::throttle::stamped;
use crate::error::{PortError, PortErrorKind};
use crate::ids::{AccountId, EntityKey, EntityType, Scope};
use crate::ports::stripe::{ListRequest, RetrieveRequest, Retrieved, StripeApi};
use crate::registry::{self, List, Retrieve};
use crate::settings::Settings;
use crate::time::{Clock, Timestamp};

/// An object as fetched, with the engine clock's reading when the throttle let its
/// request through (just before the request, without a throttle).
#[derive(Debug, Clone, PartialEq)]
pub struct FetchedRow {
    pub key: EntityKey,
    pub object: Value,
    pub fetched_at: Timestamp,
}

/// What fetching an entity found.
#[derive(Debug, Clone, PartialEq)]
pub enum Fetch {
    Live {
        row: FetchedRow,
        children: Vec<FetchedRow>,
    },
    DeletedStub {
        fetched_at: Timestamp,
    },
    NotFound {
        fetched_at: Timestamp,
    },
}

/// Fetches the entity `key` and, when it is live, its children of every mapped type
/// not in `skip_children` (halted child types are skipped like unmapped ones).
/// The caller passes a `StripeApi` that is already throttled and bounded.
pub async fn fetch_entity(
    stripe: &dyn StripeApi,
    clock: &dyn Clock,
    platform: &AccountId,
    key: &EntityKey,
    settings: &Settings,
    skip_children: &BTreeSet<EntityType>,
) -> Result<Fetch, PortError> {
    fetch_entity_by_type(stripe, clock, platform, key, settings, skip_children)
        .await
        .map_err(|(_, e)| e)
}

/// `fetch_entity`, with each error paired with the type whose request failed: the
/// entity's, or the child type whose list failed.
pub(crate) async fn fetch_entity_by_type(
    stripe: &dyn StripeApi,
    clock: &dyn Clock,
    platform: &AccountId,
    key: &EntityKey,
    settings: &Settings,
    skip_children: &BTreeSet<EntityType>,
) -> Result<Fetch, (EntityType, PortError)> {
    let entity = |e: PortError| (key.kind, e);
    if matches!(registry::info(key.kind).retrieve, Retrieve::None) {
        return Err(entity(PortError::new(
            PortErrorKind::Invalid,
            format!("{} is fetched through its parent", key.kind.as_str()),
        )));
    }
    let mapping = settings.mappings.get(&key.kind).ok_or_else(|| {
        entity(PortError::new(
            PortErrorKind::Invalid,
            format!("{} has no mapping", key.kind.as_str()),
        ))
    })?;
    let scope = if key.account == *platform {
        Scope::Platform
    } else {
        Scope::Connected(key.account.clone())
    };
    // The throttle's reading when it let the request through; the time before the call
    // when there is no throttle.
    let before = clock.now();
    let (retrieved, stamp) = stamped(stripe.retrieve(&RetrieveRequest {
        scope: scope.clone(),
        kind: key.kind,
        id: key.id.clone(),
        api_version: mapping.api_version.clone(),
    }))
    .await;
    let retrieved = retrieved.map_err(entity)?;
    let fetched_at = stamp.unwrap_or(before);
    let object = match retrieved {
        Retrieved::DeletedStub => return Ok(Fetch::DeletedStub { fetched_at }),
        Retrieved::NotFound => return Ok(Fetch::NotFound { fetched_at }),
        Retrieved::Live(object) => object,
    };
    let mut children = Vec::new();
    for child in registry::children(key.kind) {
        if settings.mappings.contains_key(&child) && !skip_children.contains(&child) {
            children.extend(
                children_of(
                    stripe, clock, &scope, key, &object, fetched_at, child, settings,
                )
                .await
                .map_err(|e| (child, e))?,
            );
        }
    }
    Ok(Fetch::Live {
        row: FetchedRow {
            key: key.clone(),
            object,
            fetched_at,
        },
        children,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn children_of(
    stripe: &dyn StripeApi,
    clock: &dyn Clock,
    scope: &Scope,
    parent: &EntityKey,
    parent_object: &Value,
    parent_fetched_at: Timestamp,
    child: EntityType,
    settings: &Settings,
) -> Result<Vec<FetchedRow>, PortError> {
    let child_version = &settings.mappings[&child].api_version;
    let same_version = *child_version == settings.mappings[&parent.kind].api_version;
    let List::OfParent { embedded_field, .. } = registry::info(child).list else {
        unreachable!("a child type is listed per parent");
    };
    // A child without a string ID cannot be keyed: the parent's fetch fails.
    let row = |object: Value, fetched_at: Timestamp| {
        let Some(id) = object["id"].as_str().map(str::to_string) else {
            return Err(PortError::new(
                PortErrorKind::Invalid,
                format!("a {} of {} has no string id", child.as_str(), parent.id),
            ));
        };
        Ok(FetchedRow {
            key: EntityKey {
                account: parent.account.clone(),
                kind: child,
                id,
            },
            object,
            fetched_at,
        })
    };

    // Only a whole embedded list object is the parent's child list. An absent or `null`
    // field is not "no children" (the response left it out, say on another API
    // version): the children are listed, since a pass takes their absence as evidence
    // that their rows are gone.
    if same_version && let Value::Object(list) = &parent_object[embedded_field] {
        let whole = list.get("has_more") != Some(&Value::Bool(true));
        if let Some(data) = list.get("data").and_then(Value::as_array).filter(|_| whole) {
            return data
                .iter()
                .map(|o| row(o.clone(), parent_fetched_at))
                .collect();
        }
    }

    let mut rows = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let before = clock.now();
        let (page, stamp) = stamped(stripe.list(&ListRequest {
            scope: scope.clone(),
            kind: child,
            parent_id: Some(parent.id.clone()),
            cursor: cursor.clone(),
            limit: CHILD_PAGE_LIMIT,
            api_version: child_version.clone(),
        }))
        .await;
        let page = page?;
        let fetched_at = stamp.unwrap_or(before);
        for object in page.items {
            rows.push(row(object, fetched_at)?);
        }
        match page.next_cursor {
            None => return Ok(rows),
            Some(next) if cursor.as_ref() == Some(&next) => {
                return Err(PortError::new(
                    PortErrorKind::Unavailable,
                    format!(
                        "the {} list of {} did not advance",
                        child.as_str(),
                        parent.id
                    ),
                ));
            }
            Some(next) => cursor = Some(next),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::engine::testutil::finish;
    use crate::engine::{Lane, Throttle};
    use crate::fakes::settings::with_mappings;
    use crate::fakes::{FakeClock, FakeStripe};
    use crate::ids::ApiVersion;
    use crate::rules::testutil::t;
    use crate::settings::Limits;

    fn acct() -> AccountId {
        AccountId("acct_test".into())
    }

    fn key_of(kind: EntityType, id: &str) -> EntityKey {
        EntityKey {
            account: acct(),
            kind,
            id: id.into(),
        }
    }

    fn setup() -> (FakeStripe, FakeClock) {
        (FakeStripe::new(acct()), FakeClock::new(t(100)))
    }

    async fn fetch(
        stripe: &FakeStripe,
        clock: &FakeClock,
        key: &EntityKey,
        settings: &Settings,
    ) -> Result<Fetch, PortError> {
        fetch_entity(stripe, clock, &acct(), key, settings, &BTreeSet::new()).await
    }

    fn sub_settings() -> Settings {
        with_mappings(&[EntityType::Subscription, EntityType::SubscriptionItem])
    }

    #[tokio::test]
    async fn a_live_entity_is_fetched_at_the_time_of_the_request() {
        let (stripe, clock) = setup();
        let obj = json!({"id": "cus_1"});
        stripe.put(&Scope::Platform, EntityType::Customer, obj.clone());
        let settings = with_mappings(&[EntityType::Customer]);
        let k = key_of(EntityType::Customer, "cus_1");
        let got = fetch(&stripe, &clock, &k, &settings).await.unwrap();
        assert_eq!(
            got,
            Fetch::Live {
                row: FetchedRow {
                    key: k,
                    object: obj,
                    fetched_at: t(100)
                },
                children: vec![]
            }
        );
        clock.advance(std::time::Duration::from_secs(5));
        let k = key_of(EntityType::Customer, "cus_1");
        let Fetch::Live { row, .. } = fetch(&stripe, &clock, &k, &settings).await.unwrap() else {
            panic!("live")
        };
        assert_eq!(row.fetched_at, t(105));
    }

    #[tokio::test]
    async fn a_deleted_stub_and_a_missing_entity_are_told_apart() {
        let (stripe, clock) = setup();
        stripe.delete(&Scope::Platform, EntityType::Customer, "cus_stub", true);
        stripe.delete(&Scope::Platform, EntityType::Customer, "cus_gone", false);
        let settings = with_mappings(&[EntityType::Customer]);
        let stub = key_of(EntityType::Customer, "cus_stub");
        let gone = key_of(EntityType::Customer, "cus_gone");
        assert_eq!(
            fetch(&stripe, &clock, &stub, &settings).await.unwrap(),
            Fetch::DeletedStub { fetched_at: t(100) }
        );
        assert_eq!(
            fetch(&stripe, &clock, &gone, &settings).await.unwrap(),
            Fetch::NotFound { fetched_at: t(100) }
        );
    }

    #[tokio::test]
    async fn embedded_children_come_with_the_parent() {
        let (stripe, clock) = setup();
        let items = json!([
            {"id": "si_1", "subscription": "sub_1"},
            {"id": "si_2", "subscription": "sub_1"},
        ]);
        stripe.put(
            &Scope::Platform,
            EntityType::Subscription,
            json!({"id": "sub_1", "items": {"data": items, "has_more": false}}),
        );
        let k = key_of(EntityType::Subscription, "sub_1");
        let Fetch::Live { children, .. } =
            fetch(&stripe, &clock, &k, &sub_settings()).await.unwrap()
        else {
            panic!("live")
        };
        assert_eq!(children.len(), 2);
        assert_eq!(
            children[0].key,
            key_of(EntityType::SubscriptionItem, "si_1")
        );
        assert_eq!(children[1].key.id, "si_2");
        assert!(children.iter().all(|c| c.fetched_at == t(100)));
        assert_eq!(stripe.requests(), ["retrieve subscription sub_1"]);
    }

    #[tokio::test]
    async fn a_child_without_an_id_is_invalid() {
        let (stripe, clock) = setup();
        stripe.put(
            &Scope::Platform,
            EntityType::Subscription,
            json!({"id": "sub_1", "items": {"data": [
                {"id": "si_1"},
                {"subscription": "sub_1"},
            ], "has_more": false}}),
        );
        let k = key_of(EntityType::Subscription, "sub_1");
        let err = fetch(&stripe, &clock, &k, &sub_settings())
            .await
            .unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Invalid);
        assert_eq!(err.message, "a subscription_item of sub_1 has no string id");
    }

    #[tokio::test]
    async fn a_truncated_list_is_paged() {
        let (stripe, clock) = setup();
        stripe.put(
            &Scope::Platform,
            EntityType::Subscription,
            json!({"id": "sub_1", "items": {"data": [], "has_more": true}}),
        );
        for i in 0..150 {
            stripe.put(
                &Scope::Platform,
                EntityType::SubscriptionItem,
                json!({"id": format!("si_{i:03}"), "subscription": "sub_1"}),
            );
        }
        let k = key_of(EntityType::Subscription, "sub_1");
        let Fetch::Live { row, children } =
            fetch(&stripe, &clock, &k, &sub_settings()).await.unwrap()
        else {
            panic!("live")
        };
        assert_eq!(children.len(), 150);
        assert!(children.iter().all(|c| c.fetched_at >= row.fetched_at));
        let lists = stripe
            .requests()
            .iter()
            .filter(|r| *r == "list subscription_item")
            .count();
        assert_eq!(lists, 2);
    }

    /// A Live-lane throttle at one request a second over `stripe`.
    fn slow_api(stripe: &FakeStripe, clock: &FakeClock) -> Arc<dyn StripeApi> {
        let limits = Limits {
            api_rps: 1.0,
            events_rps: 5.0,
            backfill_reserved_share: 0.0,
            worker_concurrency: 8,
        };
        Throttle::new(Arc::new(clock.clone()), &limits).stripe(Arc::new(stripe.clone()), Lane::Live)
    }

    #[tokio::test]
    async fn fetched_at_is_read_after_the_throttle_wait() {
        let (stripe, clock) = setup();
        for id in ["cus_1", "cus_2"] {
            stripe.put(&Scope::Platform, EntityType::Customer, json!({"id": id}));
        }
        let api = slow_api(&stripe, &clock);
        let settings = with_mappings(&[EntityType::Customer]);
        let mut calls = Vec::new();
        for id in ["cus_1", "cus_2"] {
            let (api, clock, settings) = (api.clone(), clock.clone(), settings.clone());
            let key = key_of(EntityType::Customer, id);
            calls.push(tokio::spawn(async move {
                fetch_entity(&*api, &clock, &acct(), &key, &settings, &BTreeSet::new()).await
            }));
            // The first call is through (the burst token) before the second starts.
            tokio::task::yield_now().await;
        }
        let mut at = Vec::new();
        for call in calls {
            let got = finish(&clock, call, Duration::from_secs(10)).await.unwrap();
            let Fetch::Live { row, .. } = got else {
                panic!("live")
            };
            at.push(row.fetched_at);
        }
        assert_eq!(at, [t(100), t(101)]);
    }

    #[tokio::test]
    async fn a_paged_child_list_is_stamped_per_page_after_the_wait() {
        let (stripe, clock) = setup();
        stripe.put(
            &Scope::Platform,
            EntityType::Subscription,
            json!({"id": "sub_1", "items": {"data": [], "has_more": true}}),
        );
        for i in 0..150 {
            stripe.put(
                &Scope::Platform,
                EntityType::SubscriptionItem,
                json!({"id": format!("si_{i:03}"), "subscription": "sub_1"}),
            );
        }
        let api = slow_api(&stripe, &clock);
        let (task_clock, settings) = (clock.clone(), sub_settings());
        let key = key_of(EntityType::Subscription, "sub_1");
        let call = tokio::spawn(async move {
            fetch_entity(
                &*api,
                &task_clock,
                &acct(),
                &key,
                &settings,
                &BTreeSet::new(),
            )
            .await
        });
        let Fetch::Live { row, children } =
            finish(&clock, call, Duration::from_secs(10)).await.unwrap()
        else {
            panic!("live")
        };
        // The parent took the burst token; each page waited a second for its own.
        assert_eq!(row.fetched_at, t(100));
        assert_eq!(children.len(), 150);
        assert_eq!(children[0].fetched_at, t(101));
        assert_eq!(children[149].fetched_at, t(102));
    }

    #[tokio::test]
    async fn a_child_on_another_api_version_is_listed() {
        let (stripe, clock) = setup();
        stripe.put(
            &Scope::Platform,
            EntityType::Subscription,
            json!({"id": "sub_1", "items": {"data": [], "has_more": false}}),
        );
        stripe.put(
            &Scope::Platform,
            EntityType::SubscriptionItem,
            json!({"id": "si_1", "subscription": "sub_1"}),
        );
        let mut settings = sub_settings();
        settings
            .mappings
            .get_mut(&EntityType::SubscriptionItem)
            .unwrap()
            .api_version = ApiVersion("2025-01-01".into());
        let k = key_of(EntityType::Subscription, "sub_1");
        let Fetch::Live { children, .. } = fetch(&stripe, &clock, &k, &settings).await.unwrap()
        else {
            panic!("live")
        };
        assert_eq!(children.len(), 1);
        assert!(
            stripe
                .requests()
                .contains(&"list subscription_item".to_string())
        );
    }

    #[tokio::test]
    async fn a_missing_embedded_list_is_listed_not_taken_as_empty() {
        let (stripe, clock) = setup();
        stripe.put(
            &Scope::Platform,
            EntityType::SubscriptionItem,
            json!({"id": "si_1", "subscription": "sub_1"}),
        );
        // Absent, `null`, and an object that is not a list.
        for parent in [
            json!({"id": "sub_1"}),
            json!({"id": "sub_1", "items": null}),
            json!({"id": "sub_1", "items": {"has_more": false}}),
        ] {
            stripe.put(&Scope::Platform, EntityType::Subscription, parent.clone());
            let k = key_of(EntityType::Subscription, "sub_1");
            let before = stripe.requests().len();
            let Fetch::Live { children, .. } =
                fetch(&stripe, &clock, &k, &sub_settings()).await.unwrap()
            else {
                panic!("live")
            };
            assert_eq!(children.len(), 1, "{parent}");
            assert_eq!(children[0].key.id, "si_1");
            assert_eq!(
                stripe.requests()[before..],
                ["retrieve subscription sub_1", "list subscription_item"],
                "{parent}"
            );
        }
    }

    #[tokio::test]
    async fn an_empty_embedded_list_means_no_children() {
        let (stripe, clock) = setup();
        stripe.put(
            &Scope::Platform,
            EntityType::Subscription,
            json!({"id": "sub_1", "items": {"data": [], "has_more": false}}),
        );
        let k = key_of(EntityType::Subscription, "sub_1");
        let Fetch::Live { children, .. } =
            fetch(&stripe, &clock, &k, &sub_settings()).await.unwrap()
        else {
            panic!("live")
        };
        assert!(children.is_empty());
        assert_eq!(stripe.requests().len(), 1);
    }

    #[tokio::test]
    async fn an_unmapped_child_type_is_not_fetched() {
        let (stripe, clock) = setup();
        stripe.put(
            &Scope::Platform,
            EntityType::Subscription,
            json!({"id": "sub_1", "items": {"data": [{"id": "si_1"}], "has_more": true}}),
        );
        let settings = with_mappings(&[EntityType::Subscription]);
        let k = key_of(EntityType::Subscription, "sub_1");
        let Fetch::Live { children, .. } = fetch(&stripe, &clock, &k, &settings).await.unwrap()
        else {
            panic!("live")
        };
        assert!(children.is_empty());
        assert_eq!(stripe.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_skipped_child_type_is_not_fetched() {
        let (stripe, clock) = setup();
        stripe.put(
            &Scope::Platform,
            EntityType::Subscription,
            json!({"id": "sub_1", "items": {"data": [{"id": "si_1"}], "has_more": true}}),
        );
        let k = key_of(EntityType::Subscription, "sub_1");
        let skip = BTreeSet::from([EntityType::SubscriptionItem]);
        let got = fetch_entity(&stripe, &clock, &acct(), &k, &sub_settings(), &skip)
            .await
            .unwrap();
        let Fetch::Live { children, .. } = got else {
            panic!("live")
        };
        assert!(children.is_empty());
        assert_eq!(stripe.requests(), ["retrieve subscription sub_1"]);
    }

    #[tokio::test]
    async fn another_account_is_fetched_in_its_scope() {
        let (stripe, clock) = setup();
        let other = AccountId("acct_2".into());
        stripe.put(
            &Scope::Connected(other.clone()),
            EntityType::Customer,
            json!({"id": "cus_1"}),
        );
        let k = EntityKey {
            account: other,
            kind: EntityType::Customer,
            id: "cus_1".into(),
        };
        let settings = with_mappings(&[EntityType::Customer]);
        assert!(matches!(
            fetch(&stripe, &clock, &k, &settings).await.unwrap(),
            Fetch::Live { .. }
        ));
    }

    #[tokio::test]
    async fn a_type_without_retrieve_is_invalid() {
        let (stripe, clock) = setup();
        let settings = with_mappings(&[EntityType::Invoice, EntityType::InvoiceLineItem]);
        let k = key_of(EntityType::InvoiceLineItem, "il_1");
        let err = fetch(&stripe, &clock, &k, &settings).await.unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Invalid);
        assert!(stripe.requests().is_empty());
    }
}
