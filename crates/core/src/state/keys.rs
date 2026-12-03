//! The one place the datastore key layout is defined.

use crate::ids::{EntityKey, EntityType, Scope};
use crate::ports::datastore::StoreKey;
use crate::ports::stripe::EventStream;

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

/// `platform`, or the connected account's ID.
fn scope_segment(scope: &Scope) -> &str {
    match scope {
        Scope::Platform => "platform",
        Scope::Connected(account) => account.0.as_str(),
    }
}

/// `cursor/{account|platform}/{v1|v2}`
pub fn event_cursor(scope: &Scope, stream: EventStream) -> StoreKey {
    let who = scope_segment(scope);
    let stream = match stream {
        EventStream::V1 => "v1",
        EventStream::V2 => "v2",
    };
    StoreKey(format!("cursor/{who}/{stream}"))
}

/// `gap/{account|platform}` — a scope that needs a backfill (read by stage 4).
pub fn gap_report(scope: &Scope) -> StoreKey {
    StoreKey(format!("gap/{}", scope_segment(scope)))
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
            event_cursor(&Scope::Platform, EventStream::V1).0,
            "cursor/platform/v1"
        );
        assert_eq!(
            event_cursor(
                &Scope::Connected(AccountId("acct_1".into())),
                EventStream::V2
            )
            .0,
            "cursor/acct_1/v2"
        );
        assert_eq!(gap_report(&Scope::Platform).0, "gap/platform");
        assert_eq!(
            gap_report(&Scope::Connected(AccountId("acct_1".into()))).0,
            "gap/acct_1"
        );
        assert_eq!(
            applied_mapping(EntityType::InvoiceLineItem).0,
            "mapping/invoice_line_item"
        );
    }
}
