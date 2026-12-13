//! Scopes: which work, for which account, and their limiter paths and limit keys (design
//! section 4).

use std::fmt;

use ductkit_ratelimit::{LimitKey, NodePath};

use crate::resource::Resource;

/// A scope: which work, and for which account. Each scope has one leaf in the scheduling tree
/// of the rate limiter (design section 4.2).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Scope {
    pub account: Account,
    pub work: Work,
}

/// The account of a scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Account {
    Platform,
    /// A connected account, `acct_...`. The client sends it in the `Stripe-Account` header.
    Connected(AccountId),
}

/// The kind of work of a scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Work {
    EventPoll,
    EntityFetch,
    Backfill(Resource),
    Sweep(Resource),
}

/// The ID of a connected account: `acct_`, then one or more ASCII letters, digits or `_`. So it
/// contains no `/` and no `:`, because it goes into a limiter path and into limit keys, and it
/// is a valid value of the `Stripe-Account` header.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountId(String);

/// A value that is not a valid [`AccountId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{value:?} is not a connected account ID: {reason}")]
pub struct InvalidAccountId {
    pub value: String,
    pub reason: &'static str,
}

impl AccountId {
    /// Checks the value: it must start with `acct_`, and have one or more ASCII letters, digits
    /// or `_` after it.
    pub fn new(value: impl Into<String>) -> Result<AccountId, InvalidAccountId> {
        let value = value.into();
        let reason = if !value.starts_with("acct_") {
            Some("it must start with acct_")
        } else if value.len() == "acct_".len() {
            Some("it must have more after acct_")
        } else if value.contains('/') {
            Some("it must not contain /")
        } else if value.contains(':') {
            Some("it must not contain :")
        } else if !value["acct_".len()..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            Some("after acct_ it must have only ASCII letters, digits and _")
        } else {
            None
        };
        match reason {
            Some(reason) => Err(InvalidAccountId { value, reason }),
            None => Ok(AccountId(value)),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for AccountId {
    type Err = InvalidAccountId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        AccountId::new(s)
    }
}

impl Account {
    /// The name of the account in a limit key: `platform` or the `acct_` ID.
    pub fn key_name(&self) -> &str {
        match self {
            Account::Platform => "platform",
            Account::Connected(id) => id.as_str(),
        }
    }

    /// The node of the account: `platform` or `connect/<A>`.
    pub fn node(&self) -> NodePath {
        match self {
            Account::Platform => NodePath::new("platform"),
            Account::Connected(id) => NodePath::new(format!("connect/{id}")),
        }
    }

    /// The limit key of all requests for this account: `account:<a>` (design section 4.4).
    pub fn limit_key(&self) -> LimitKey {
        LimitKey::new(format!("account:{}", self.key_name()))
    }

    /// The limit key of all requests for this account to one route:
    /// `endpoint:<a>:<route>`. `route` is the path of the route only.
    pub fn endpoint_key(&self, route: &str) -> LimitKey {
        LimitKey::new(format!("endpoint:{}:{route}", self.key_name()))
    }
}

impl Work {
    /// The path of the work under the node of the account, for example `bulk/sweep/invoice`.
    pub fn subpath(&self) -> String {
        match self {
            Work::EventPoll => "events".to_owned(),
            Work::EntityFetch => "bulk/fetch".to_owned(),
            Work::Backfill(r) => format!("bulk/backfill/{}", r.spec().object),
            Work::Sweep(r) => format!("bulk/sweep/{}", r.spec().object),
        }
    }

    /// True for a backfill or a sweep.
    pub fn is_bulk_resource(&self) -> bool {
        matches!(self, Work::Backfill(_) | Work::Sweep(_))
    }
}

impl Scope {
    /// A scope for the platform.
    pub fn new(work: Work) -> Scope {
        Scope {
            account: Account::Platform,
            work,
        }
    }

    /// The same work for another account.
    pub fn on(self, account: Account) -> Scope {
        Scope { account, ..self }
    }

    /// The leaf of the scope in the scheduling tree (design section 4.2).
    pub fn path(&self) -> NodePath {
        NodePath::new(format!(
            "{}/{}",
            self.account.node().as_str(),
            self.work.subpath()
        ))
    }
}
