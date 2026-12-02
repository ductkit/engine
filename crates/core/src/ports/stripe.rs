//! Stripe port: what the engine reads from Stripe. The HTTP implementation comes later.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::ids::{AccountId, ApiVersion, EntityType, Scope};
use crate::time::Timestamp;

/// Fetch one object by id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrieveRequest {
    pub scope: Scope,
    pub kind: EntityType,
    pub id: String,
    pub api_version: ApiVersion,
}

/// What a retrieve found.
#[derive(Debug, Clone, PartialEq)]
pub enum Retrieved {
    /// The object as Stripe returned it.
    Live(serde_json::Value),
    /// Stripe answered with a `deleted: true` stub.
    DeletedStub,
    /// Stripe has no such object.
    NotFound,
}

/// One page of a list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListRequest {
    pub scope: Scope,
    pub kind: EntityType,
    /// Required for a type listed per parent.
    pub parent_id: Option<String>,
    pub cursor: Option<String>,
    pub limit: u32,
    pub api_version: ApiVersion,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub items: Vec<serde_json::Value>,
    pub next_cursor: Option<String>,
}

/// Which event stream to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EventStream {
    V1,
    V2,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventsRequest {
    pub scope: Scope,
    pub stream: EventStream,
    pub created_gte: Option<Timestamp>,
    pub cursor: Option<String>,
    pub limit: u32,
}

/// What an event says about an object: which one, never its contents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventHint {
    pub event_id: String,
    pub created: Timestamp,
    pub event_type: String,
    pub object: String,
    pub object_id: String,
    pub account: Option<AccountId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventPage {
    pub events: Vec<EventHint>,
    pub next_cursor: Option<String>,
}

/// Read access to Stripe.
#[async_trait]
pub trait StripeApi: Send + Sync {
    /// The account the key belongs to. `NotPermitted` for a key that may not read it.
    async fn account(&self) -> Result<AccountId, PortError>;
    /// `Invalid` for a type whose registry entry is `Retrieve::None`.
    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError>;
    async fn list(&self, req: &ListRequest) -> Result<Page, PortError>;
    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError>;
}

#[allow(dead_code)]
fn _object_safe(_: &dyn StripeApi) {}
