//! Identifiers used throughout the engine.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

macro_rules! string_id {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub struct $name(pub String);
    };
}

macro_rules! num_id {
    ($(#[$m:meta])* $name:ident, $ty:ty) => {
        $(#[$m])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        pub struct $name(pub $ty);
    };
}

string_id!(
    /// A Stripe account identifier.
    AccountId
);
string_id!(
    /// A pipeline identifier.
    PipelineId
);
string_id!(
    /// A Stripe API version string.
    ApiVersion
);
num_id!(
    /// Monotonic token that fences out stale writers.
    FencingToken,
    u64
);
num_id!(
    /// Position in an ordered sequence.
    Seq,
    u64
);
num_id!(
    /// Generation counter.
    Generation,
    u32
);

/// The kinds of Stripe entity the engine syncs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EntityType {
    Customer,
    Product,
    Price,
    Subscription,
    SubscriptionItem,
    Invoice,
    InvoiceLineItem,
}

impl EntityType {
    /// The snake_case name of the variant.
    pub fn as_str(self) -> &'static str {
        match self {
            EntityType::Customer => "customer",
            EntityType::Product => "product",
            EntityType::Price => "price",
            EntityType::Subscription => "subscription",
            EntityType::SubscriptionItem => "subscription_item",
            EntityType::Invoice => "invoice",
            EntityType::InvoiceLineItem => "invoice_line_item",
        }
    }

    /// Every entity type.
    pub fn all() -> &'static [EntityType] {
        &[
            EntityType::Customer,
            EntityType::Product,
            EntityType::Price,
            EntityType::Subscription,
            EntityType::SubscriptionItem,
            EntityType::Invoice,
            EntityType::InvoiceLineItem,
        ]
    }
}

impl FromStr for EntityType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        EntityType::all()
            .iter()
            .copied()
            .find(|t| t.as_str() == s)
            .ok_or_else(|| format!("unknown entity type: {s}"))
    }
}

/// Fully qualified key of one entity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EntityKey {
    pub account: AccountId,
    pub kind: EntityType,
    pub id: String,
}

/// Whether a sync covers the platform account or a connected account.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Scope {
    Platform,
    Connected(AccountId),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_type_round_trips_through_its_string() {
        for t in EntityType::all() {
            assert_eq!(t.as_str().parse::<EntityType>().unwrap(), *t);
        }
        assert_eq!(EntityType::InvoiceLineItem.as_str(), "invoice_line_item");
        assert_eq!(
            serde_json::to_string(&EntityType::Customer).unwrap(),
            "\"customer\""
        );
        assert!("charge".parse::<EntityType>().is_err());
    }
}
