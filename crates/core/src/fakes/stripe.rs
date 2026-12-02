//! In-memory `StripeApi` for tests.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::Faults;
use crate::error::{PortError, PortErrorKind};
use crate::ids::{AccountId, EntityType, Scope};
use crate::ports::stripe::{
    EventHint, EventPage, EventStream, EventsRequest, ListRequest, Page, RetrieveRequest,
    Retrieved, StripeApi,
};
use crate::registry::{self, List, Retrieve};

type ObjectKey = (Scope, EntityType, String);

#[derive(Default)]
struct State {
    objects: BTreeMap<ObjectKey, serde_json::Value>,
    /// Deleted objects: whether Stripe still answers with a stub.
    deleted: HashMap<ObjectKey, bool>,
    events: HashMap<(Scope, EventStream), Vec<EventHint>>,
    scripts: HashMap<String, VecDeque<Retrieved>>,
    requests: Vec<String>,
}

/// A `StripeApi` over stored objects. Clones share state.
#[derive(Clone)]
pub struct FakeStripe {
    platform: AccountId,
    faults: Faults,
    state: Arc<Mutex<State>>,
}

impl FakeStripe {
    pub fn new(platform: AccountId) -> Self {
        Self {
            platform,
            faults: Faults::default(),
            state: Arc::default(),
        }
    }

    /// Stores `object` under its `id`, replacing any earlier one and undoing a delete.
    pub fn put(&self, scope: &Scope, kind: EntityType, object: serde_json::Value) {
        let id = object["id"]
            .as_str()
            .expect("the object has a string id")
            .to_string();
        let key = (scope.clone(), kind, id);
        let mut s = self.state.lock().unwrap();
        s.deleted.remove(&key);
        s.objects.insert(key, object);
    }

    /// Removes the object; a later retrieve gives `DeletedStub` if `leaves_stub`,
    /// else `NotFound`.
    pub fn delete(&self, scope: &Scope, kind: EntityType, id: &str, leaves_stub: bool) {
        let key = (scope.clone(), kind, id.to_string());
        let mut s = self.state.lock().unwrap();
        s.objects.remove(&key);
        s.deleted.insert(key, leaves_stub);
    }

    pub fn push_event(&self, scope: &Scope, stream: EventStream, hint: EventHint) {
        self.state
            .lock()
            .unwrap()
            .events
            .entry((scope.clone(), stream))
            .or_default()
            .push(hint);
    }

    /// The next retrieves of `id` return `answers` in order, before the stored state.
    pub fn script_retrieve(&self, id: &str, answers: Vec<Retrieved>) {
        self.state
            .lock()
            .unwrap()
            .scripts
            .entry(id.to_string())
            .or_default()
            .extend(answers);
    }

    /// "retrieve customer cus_1", "list customer", "events v1", in call order.
    pub fn requests(&self) -> Vec<String> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn faults(&self) -> &Faults {
        &self.faults
    }
}

/// The items after `cursor` (by `id_of`), at most `limit`, and the cursor for the rest.
fn page_of<T>(
    items: Vec<T>,
    cursor: Option<&str>,
    limit: u32,
    id_of: impl Fn(&T) -> String,
) -> (Vec<T>, Option<String>) {
    let start = cursor
        .and_then(|c| items.iter().position(|i| id_of(i) == c).map(|p| p + 1))
        .unwrap_or(0);
    let mut rest: Vec<T> = items.into_iter().skip(start).collect();
    let more = rest.len() > limit as usize;
    rest.truncate(limit as usize);
    let next = if more { rest.last().map(&id_of) } else { None };
    (rest, next)
}

#[async_trait]
impl StripeApi for FakeStripe {
    async fn account(&self) -> Result<AccountId, PortError> {
        self.faults.check().await?;
        Ok(self.platform.clone())
    }

    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError> {
        self.faults.check().await?;
        let mut s = self.state.lock().unwrap();
        s.requests
            .push(format!("retrieve {} {}", req.kind.as_str(), req.id));
        if matches!(registry::info(req.kind).retrieve, Retrieve::None) {
            return Err(PortError::new(
                PortErrorKind::Invalid,
                format!("{} cannot be retrieved", req.kind.as_str()),
            ));
        }
        if let Some(answer) = s.scripts.get_mut(&req.id).and_then(|q| q.pop_front()) {
            return Ok(answer);
        }
        let key = (req.scope.clone(), req.kind, req.id.clone());
        if let Some(object) = s.objects.get(&key) {
            return Ok(Retrieved::Live(object.clone()));
        }
        Ok(match s.deleted.get(&key) {
            Some(true) => Retrieved::DeletedStub,
            _ => Retrieved::NotFound,
        })
    }

    async fn list(&self, req: &ListRequest) -> Result<Page, PortError> {
        self.faults.check().await?;
        let mut s = self.state.lock().unwrap();
        s.requests.push(format!("list {}", req.kind.as_str()));
        let parent_field = match (&req.parent_id, registry::info(req.kind).list) {
            (Some(id), List::OfParent { parent, .. }) => {
                Some((registry::info(parent).object, id.as_str()))
            }
            _ => None,
        };
        let items: Vec<serde_json::Value> = s
            .objects
            .iter()
            .filter(|((scope, kind, _), _)| *scope == req.scope && *kind == req.kind)
            .map(|(_, object)| object)
            .filter(|object| {
                parent_field.is_none_or(|(field, id)| object[field].as_str() == Some(id))
            })
            .cloned()
            .collect();
        let (items, next_cursor) = page_of(items, req.cursor.as_deref(), req.limit, |o| {
            o["id"].as_str().unwrap_or_default().to_string()
        });
        Ok(Page { items, next_cursor })
    }

    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        self.faults.check().await?;
        let mut s = self.state.lock().unwrap();
        s.requests.push(match req.stream {
            EventStream::V1 => "events v1".to_string(),
            EventStream::V2 => "events v2".to_string(),
        });
        let mut hints: Vec<EventHint> = s
            .events
            .get(&(req.scope.clone(), req.stream))
            .into_iter()
            .flatten()
            .filter(|h| req.created_gte.is_none_or(|gte| h.created >= gte))
            .cloned()
            .collect();
        hints.sort_by(|a, b| {
            b.created
                .cmp(&a.created)
                .then_with(|| b.event_id.cmp(&a.event_id))
        });
        let (events, next_cursor) = page_of(hints, req.cursor.as_deref(), req.limit, |h| {
            h.event_id.clone()
        });
        Ok(EventPage {
            events,
            next_cursor,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::PortErrorKind;
    use crate::ids::{AccountId, ApiVersion, EntityType, Scope};
    use crate::ports::stripe::{ListRequest, RetrieveRequest, Retrieved, StripeApi};
    use serde_json::json;

    fn retrieve(id: &str) -> RetrieveRequest {
        RetrieveRequest {
            scope: Scope::Platform,
            kind: EntityType::Customer,
            id: id.into(),
            api_version: ApiVersion("2025-01-01".into()),
        }
    }

    fn list(
        kind: EntityType,
        parent_id: Option<&str>,
        cursor: Option<String>,
        limit: u32,
    ) -> ListRequest {
        ListRequest {
            scope: Scope::Platform,
            kind,
            parent_id: parent_id.map(String::from),
            cursor,
            limit,
            api_version: ApiVersion("2025-01-01".into()),
        }
    }

    #[tokio::test]
    async fn fake_stripe_tells_a_stub_from_not_found_and_serves_scripts_first() {
        let s = FakeStripe::new(AccountId("acct_p".into()));
        let scope = Scope::Platform;
        s.put(
            &scope,
            EntityType::Customer,
            json!({ "id": "cus_1", "object": "customer" }),
        );
        s.script_retrieve("cus_1", vec![Retrieved::NotFound]);
        // the scripted stale read
        assert!(matches!(
            s.retrieve(&retrieve("cus_1")).await.unwrap(),
            Retrieved::NotFound
        ));
        assert!(matches!(
            s.retrieve(&retrieve("cus_1")).await.unwrap(),
            Retrieved::Live(_)
        ));
        s.delete(&scope, EntityType::Customer, "cus_1", true);
        assert!(matches!(
            s.retrieve(&retrieve("cus_1")).await.unwrap(),
            Retrieved::DeletedStub
        ));
        assert!(matches!(
            s.retrieve(&retrieve("cus_never")).await.unwrap(),
            Retrieved::NotFound
        ));
        assert_eq!(s.requests().len(), 4);
        assert_eq!(s.requests()[0], "retrieve customer cus_1");
    }

    #[tokio::test]
    async fn fake_stripe_pages_lists_and_filters_children() {
        let s = FakeStripe::new(AccountId("acct_p".into()));
        let scope = Scope::Platform;
        for i in 1..=6 {
            s.put(
                &scope,
                EntityType::Customer,
                json!({ "id": format!("cus_{i}"), "object": "customer" }),
            );
        }
        s.delete(&scope, EntityType::Customer, "cus_6", false);
        let mut seen = Vec::new();
        let mut sizes = Vec::new();
        let mut cursor = None;
        loop {
            let page = s
                .list(&list(EntityType::Customer, None, cursor, 2))
                .await
                .unwrap();
            sizes.push(page.items.len());
            seen.extend(
                page.items
                    .iter()
                    .map(|o| o["id"].as_str().unwrap().to_string()),
            );
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(sizes, [2, 2, 1]);
        assert_eq!(seen, ["cus_1", "cus_2", "cus_3", "cus_4", "cus_5"]);

        for (id, sub) in [("si_1", "sub_1"), ("si_2", "sub_2"), ("si_3", "sub_1")] {
            s.put(
                &scope,
                EntityType::SubscriptionItem,
                json!({ "id": id, "subscription": sub }),
            );
        }
        let page = s
            .list(&list(EntityType::SubscriptionItem, Some("sub_1"), None, 10))
            .await
            .unwrap();
        let ids: Vec<&str> = page
            .items
            .iter()
            .map(|o| o["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["si_1", "si_3"]);
        assert_eq!(page.next_cursor, None);
        assert_eq!(s.requests().last().unwrap(), "list subscription_item");
    }

    #[tokio::test]
    async fn fake_stripe_refuses_to_retrieve_a_line_item() {
        let s = FakeStripe::new(AccountId("acct_p".into()));
        let req = RetrieveRequest {
            kind: EntityType::InvoiceLineItem,
            ..retrieve("il_1")
        };
        assert_eq!(
            s.retrieve(&req).await.unwrap_err().kind,
            PortErrorKind::Invalid
        );
    }
}
