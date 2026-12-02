//! The one place the datastore key layout is defined.

use crate::ids::{EntityKey, EntityType, Scope};
use crate::ports::datastore::StoreKey;

pub const PIPELINE_ACCOUNT: &str = "pipeline/account";
pub const PIPELINE_STATE: &str = "pipeline/state";

/// `tomb/{account}/{type}/{id}`
pub fn tombstone(key: &EntityKey) -> StoreKey {
    StoreKey(format!(
        "tomb/{}/{}/{}",
        key.account.0,
        key.kind.as_str(),
        key.id
    ))
}

/// `cursor/{account|platform}/{stream}`
pub fn event_cursor(scope: &Scope, stream: &str) -> StoreKey {
    let who = match scope {
        Scope::Platform => "platform",
        Scope::Connected(account) => account.0.as_str(),
    };
    StoreKey(format!("cursor/{who}/{stream}"))
}

/// `mapping/{type}`
pub fn applied_mapping(kind: EntityType) -> StoreKey {
    StoreKey(format!("mapping/{}", kind.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::AccountId;

    #[test]
    fn tombstone_keys_keep_entities_apart() {
        let k = |acct: &str, kind, id: &str| {
            tombstone(&EntityKey {
                account: AccountId(acct.into()),
                kind,
                id: id.into(),
            })
        };
        assert_ne!(
            k("acct_1", EntityType::Customer, "x"),
            k("acct_2", EntityType::Customer, "x")
        );
        assert_ne!(
            k("acct_1", EntityType::Customer, "x"),
            k("acct_1", EntityType::Product, "x")
        );
        assert_eq!(
            k("acct_1", EntityType::Customer, "cus_1").0,
            "tomb/acct_1/customer/cus_1"
        );
    }

    #[test]
    fn the_other_keys_follow_the_layout() {
        assert_eq!(
            event_cursor(&Scope::Platform, "events").0,
            "cursor/platform/events"
        );
        assert_eq!(
            event_cursor(&Scope::Connected(AccountId("acct_1".into())), "events").0,
            "cursor/acct_1/events"
        );
        assert_eq!(
            applied_mapping(EntityType::InvoiceLineItem).0,
            "mapping/invoice_line_item"
        );
    }
}
