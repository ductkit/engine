//! In-memory `StripeApi` for tests.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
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
    /// IDs lists leave out.
    hidden: HashSet<String>,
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

    /// Lists leave this object out from now on; a retrieve still finds it.
    pub fn hide_from_lists(&self, id: &str) {
        self.state.lock().unwrap().hidden.insert(id.to_string());
    }

    /// "retrieve customer cus_1", "list customer", "events v1", in call order.
    pub fn requests(&self) -> Vec<String> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn faults(&self) -> &Faults {
        &self.faults
    }
}

/// At most `limit` of `rest`, and the cursor for what remains.
fn take_page<T>(
    mut rest: Vec<T>,
    limit: u32,
    id_of: impl Fn(&T) -> String,
) -> (Vec<T>, Option<String>) {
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
            (None, List::OfParent { .. }) => {
                return Err(PortError::new(
                    PortErrorKind::Invalid,
                    format!(
                        "{} is listed per parent: parent_id is required",
                        req.kind.as_str()
                    ),
                ));
            }
            (Some(_), List::TopLevel { .. }) => {
                return Err(PortError::new(
                    PortErrorKind::Invalid,
                    format!(
                        "{} is listed at the top level: no parent_id",
                        req.kind.as_str()
                    ),
                ));
            }
            (None, List::TopLevel { .. }) => None,
        };
        let items: Vec<serde_json::Value> = s
            .objects
            .iter()
            .filter(|((scope, kind, id), _)| {
                *scope == req.scope && *kind == req.kind && !s.hidden.contains(id)
            })
            .map(|(_, object)| object)
            .filter(|object| {
                parent_field.is_none_or(|(field, id)| object[field].as_str() == Some(id))
            })
            .cloned()
            .collect();
        let id_of = |o: &serde_json::Value| o["id"].as_str().unwrap_or_default().to_string();
        // Items are in id order, so "after the cursor" needs no lookup and still holds
        // when the cursor's object has been deleted.
        let rest: Vec<_> = items
            .into_iter()
            .filter(|o| req.cursor.as_deref().is_none_or(|c| id_of(o).as_str() > c))
            .collect();
        let (items, next_cursor) = take_page(rest, req.limit, id_of);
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
        let start = match req.cursor.as_deref() {
            None => 0,
            Some(c) => hints
                .iter()
                .position(|h| h.event_id == c)
                .map(|p| p + 1)
                .ok_or_else(|| {
                    PortError::new(PortErrorKind::Invalid, format!("unknown cursor {c}"))
                })?,
        };
        let rest = hints.split_off(start);
        let (events, next_cursor) = take_page(rest, req.limit, |h| h.event_id.clone());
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
    async fn a_list_needs_a_parent_exactly_when_the_type_is_listed_per_parent() {
        let s = FakeStripe::new(AccountId("acct_p".into()));
        assert_eq!(
            s.list(&list(EntityType::SubscriptionItem, None, None, 10))
                .await
                .unwrap_err()
                .kind,
            PortErrorKind::Invalid,
            "a child type without parent_id"
        );
        assert_eq!(
            s.list(&list(EntityType::Customer, Some("cus_1"), None, 10))
                .await
                .unwrap_err()
                .kind,
            PortErrorKind::Invalid,
            "a top-level type with a parent_id"
        );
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

    #[tokio::test]
    async fn a_hidden_object_is_left_out_of_lists_only() {
        let s = FakeStripe::new(AccountId("acct_p".into()));
        for id in ["cus_1", "cus_2"] {
            s.put(&Scope::Platform, EntityType::Customer, json!({ "id": id }));
        }
        s.hide_from_lists("cus_1");
        let page = s
            .list(&list(EntityType::Customer, None, None, 10))
            .await
            .unwrap();
        let ids: Vec<&str> = page
            .items
            .iter()
            .map(|o| o["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["cus_2"]);
        assert!(matches!(
            s.retrieve(&retrieve("cus_1")).await.unwrap(),
            Retrieved::Live(_)
        ));
    }

    #[tokio::test]
    async fn a_list_cursor_survives_deletion_of_its_object() {
        let s = FakeStripe::new(AccountId("acct_p".into()));
        let scope = Scope::Platform;
        for i in 1..=5 {
            s.put(
                &scope,
                EntityType::Customer,
                json!({ "id": format!("cus_{i}"), "object": "customer" }),
            );
        }
        let first = s
            .list(&list(EntityType::Customer, None, None, 2))
            .await
            .unwrap();
        let cursor = first.next_cursor.unwrap();
        assert_eq!(cursor, "cus_2");
        s.delete(&scope, EntityType::Customer, "cus_2", false);
        let second = s
            .list(&list(EntityType::Customer, None, Some(cursor), 10))
            .await
            .unwrap();
        let ids: Vec<&str> = second
            .items
            .iter()
            .map(|o| o["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["cus_3", "cus_4", "cus_5"]);
        assert_eq!(second.next_cursor, None);
    }

    #[tokio::test]
    async fn events_with_an_unknown_cursor_are_invalid() {
        use crate::ports::stripe::{EventStream, EventsRequest};
        let s = FakeStripe::new(AccountId("acct_p".into()));
        let req = EventsRequest {
            scope: Scope::Platform,
            stream: EventStream::V1,
            created_gte: None,
            cursor: Some("evt_gone".into()),
            limit: 10,
        };
        assert_eq!(
            s.events(&req).await.unwrap_err().kind,
            PortErrorKind::Invalid
        );
    }
}
