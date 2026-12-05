//! The one place the datastore key layout is defined.

use crate::ids::{EntityType, Scope};
use crate::ports::datastore::StoreKey;
use crate::ports::stripe::EventStream;

pub const PIPELINE_ACCOUNT: &str = "pipeline/account";
pub const PIPELINE_STATE: &str = "pipeline/state";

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

/// The receiver silence record, written by the backfiller.
pub const RECEIVER_SILENCE: &str = "silence";

/// `pass/{account|platform}/{type}` — the pass in progress for a listed type.
pub fn pass(scope: &Scope, kind: EntityType) -> StoreKey {
    StoreKey(format!("pass/{}/{}", scope_segment(scope), kind.as_str()))
}

/// `done/{account|platform}/{type}` — the last completed pass covering a type.
pub fn pass_done(scope: &Scope, kind: EntityType) -> StoreKey {
    StoreKey(format!("done/{}/{}", scope_segment(scope), kind.as_str()))
}

/// `demand/{account|platform}`
pub fn demand(scope: &Scope) -> StoreKey {
    StoreKey(format!("demand/{}", scope_segment(scope)))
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
    fn keys_follow_the_layout() {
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
        assert_eq!(
            pass(&Scope::Platform, EntityType::Customer).0,
            "pass/platform/customer"
        );
        assert_eq!(
            pass_done(
                &Scope::Connected(AccountId("acct_1".into())),
                EntityType::Invoice
            )
            .0,
            "done/acct_1/invoice"
        );
        assert_eq!(demand(&Scope::Platform).0, "demand/platform");
    }
}
