//! The values that the client takes and returns, and its errors (design sections 5 and 8.3).

use std::time::SystemTime;

use ductkit_ratelimit::{AcquireError, NodePath};

use crate::api::{ApiError, StripeTransportError};
use crate::config::ConfigError;
use crate::resource::Resource;
use crate::scope::AccountId;

/// A Stripe object, with each of its lists complete.
#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    pub id: String,
    /// The `object` field, for example `invoice`.
    pub object: String,
    /// The full JSON, with each list complete.
    pub json: serde_json::Value,
    /// The time when the response of the request for this object arrived. For an object whose
    /// lists needed more requests, the time of the first response.
    pub fetched_at: SystemTime,
}

/// The result of a retrieve.
#[derive(Debug, Clone, PartialEq)]
pub enum Fetched {
    Found(Object),
    /// Stripe answered with a deleted stub: `{ id, object, deleted: true }`.
    Deleted(Object),
    /// Stripe answered 404 with the code `resource_missing`.
    NotFound,
}

/// One page of a list.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub objects: Vec<Object>,
    pub has_more: bool,
    /// The cursor of the next page, in the direction of the request: `After` the last object
    /// for a forward page, `Before` the first object for a backward page. None if the page is
    /// empty.
    pub next_cursor: Option<Cursor>,
}

/// The cursor of a list: `starting_after` or `ending_before`. A request has one direction.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Cursor {
    /// `starting_after`: the page after this object.
    After(String),
    /// `ending_before`: the page before this object.
    Before(String),
}

/// The `created` range of a list, in Unix seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreatedRange {
    pub gt: Option<i64>,
    pub gte: Option<i64>,
    pub lt: Option<i64>,
    pub lte: Option<i64>,
}

impl CreatedRange {
    pub fn is_empty(&self) -> bool {
        self.gt.is_none() && self.gte.is_none() && self.lt.is_none() && self.lte.is_none()
    }
}

/// The parameters of a list (design section 5).
///
/// The client checks them before it sends a request. A filter that the resource does not
/// have at the version of the request, a missing required filter, a missing or extra
/// `parent`, `created` on a list that does not take it, and a `limit` that is not in 1 to 100
/// give [`ClientError::UnsupportedFilter`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListParams {
    /// The number of objects of a page, 1 to 100. None: Stripe's default (10).
    pub limit: Option<u32>,
    pub cursor: Option<Cursor>,
    /// The ID of the parent, for a list route with a parent, for example the customer of
    /// `/v1/customers/{id}/payment_methods`.
    pub parent: Option<String>,
    pub created: CreatedRange,
    /// The other filters, by name, in order. A name can have a part in brackets, for example
    /// `payment[payment_intent]` or `lookup_keys[]`. The client checks the part before the
    /// first `[` against the table.
    pub filters: Vec<(String, String)>,
}

impl ListParams {
    pub fn new() -> ListParams {
        ListParams::default()
    }

    pub fn limit(mut self, limit: u32) -> ListParams {
        self.limit = Some(limit);
        self
    }

    /// The page after the object `id` (`starting_after`).
    pub fn after(mut self, id: impl Into<String>) -> ListParams {
        self.cursor = Some(Cursor::After(id.into()));
        self
    }

    /// The page before the object `id` (`ending_before`).
    pub fn before(mut self, id: impl Into<String>) -> ListParams {
        self.cursor = Some(Cursor::Before(id.into()));
        self
    }

    pub fn cursor(mut self, cursor: Option<Cursor>) -> ListParams {
        self.cursor = cursor;
        self
    }

    pub fn parent(mut self, id: impl Into<String>) -> ListParams {
        self.parent = Some(id.into());
        self
    }

    pub fn created(mut self, created: CreatedRange) -> ListParams {
        self.created = created;
        self
    }

    pub fn filter(mut self, name: impl Into<String>, value: impl Into<String>) -> ListParams {
        self.filters.push((name.into(), value.into()));
        self
    }
}

/// An error of the client (design section 8.3).
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// Stripe answered with an error, after the retries or with no retry.
    #[error("{error} ({})", attempts_text(*attempts))]
    Api { error: Box<ApiError>, attempts: u32 },
    /// The request got no response, after the retries or with no retry.
    #[error("{error} ({})", attempts_text(*attempts))]
    Transport {
        error: StripeTransportError,
        attempts: u32,
    },
    /// The attempt did not finish in `attempt_timeout_ms`, after the retries.
    #[error("the request did not finish in its time limit ({})", attempts_text(*attempts))]
    TimedOut { attempts: u32 },
    /// 401.
    #[error("Stripe refused the API key: {0}")]
    Unauthorized(Box<ApiError>),
    /// A retry budget had no room. `node` is the node of the budget. Holds the last error.
    #[error(
        "the retry budget of {} is exhausted; the last error: {last}",
        node_text(node)
    )]
    RetryBudgetExhausted {
        node: NodePath,
        last: Box<ClientError>,
    },
    /// The limiter refused the request, for example because its node was removed.
    #[error(transparent)]
    Limiter(AcquireError),
    /// The client failed, because [`StripeClient::follow`](crate::StripeClient::follow) got a
    /// configuration that is not valid (design section 9.3).
    #[error("the Stripe client failed: {0}")]
    ConfigInvalid(ConfigError),
    /// The resource is not at this version, or it is platform only.
    #[error("{resource} is not available: {reason}")]
    NotAvailable {
        resource: Resource,
        reason: &'static str,
    },
    /// A filter that the resource does not have, or a required filter that is missing.
    #[error(
        "the list of {resource} cannot take the parameter {filter:?} as given: it is unknown at this version, missing, or out of range"
    )]
    UnsupportedFilter { resource: Resource, filter: String },
    /// An empty ID, or the ID `.` or `..`.
    #[error("{id:?} is not a valid ID")]
    InvalidId { id: String },
    /// A list whose cursor names an object that does not exist, or an object that the list
    /// does not accept as its cursor. Stripe answered 400 or 404. Its `param` is the name of
    /// the cursor, or `invoice_payment` on invoice payments.
    /// A deleted object as the cursor does not give this error (design section 8.1). The
    /// caller starts the list again, or continues from another cursor.
    #[error("the cursor {cursor:?} of the list of {resource} names no object of the list")]
    CursorNotFound { resource: Resource, cursor: Cursor },
    /// A list whose parent or filter object does not exist, for example the payment methods
    /// of a deleted customer. Stripe answered 400 or 404 `resource_missing`. `param` is the
    /// name of the parent or the filter, and `id` is its value. When Stripe names `id`, the
    /// client uses the `list_parent` for a parent in the path, or the filter whose
    /// `error_param` is `id` (design section 8.1).
    #[error("the {param} {id} of the list of {resource} does not exist")]
    ParentNotFound {
        resource: Resource,
        param: String,
        id: String,
    },
    /// A connected account that the platform cannot use, for example after a disconnect (the
    /// code `account_invalid`).
    #[error("the connected account {account} is not valid: {error}")]
    AccountInvalid {
        account: AccountId,
        error: Box<ApiError>,
    },
    /// A 2xx body that is not the JSON that the client expects.
    #[error("the response of {route} is not valid: {reason}")]
    InvalidResponse { route: &'static str, reason: String },
}

/// "after 1 attempt" or "after N attempts".
fn attempts_text(attempts: u32) -> String {
    match attempts {
        1 => "after 1 attempt".to_owned(),
        n => format!("after {n} attempts"),
    }
}

/// The name of a node in a message: the root node has the empty path.
fn node_text(node: &NodePath) -> String {
    match node.as_str() {
        "" => "the root".to_owned(),
        path => format!("the node {path}"),
    }
}
