//! Scopes, their limiter paths and their limit keys (design section 4).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use ductkit_stripe_client::{Account, AccountId, Resource, Scope, Work};

fn acct(id: &str) -> Account {
    Account::Connected(AccountId::new(id).unwrap())
}

#[test]
fn each_platform_scope_has_its_fixed_path() {
    let cases = [
        (Work::EventPoll, "platform/events"),
        (Work::EntityFetch, "platform/bulk/fetch"),
        (
            Work::Backfill(Resource::Invoice),
            "platform/bulk/backfill/invoice",
        ),
        (
            Work::Backfill(Resource::CheckoutSession),
            "platform/bulk/backfill/checkout.session",
        ),
        (
            Work::Sweep(Resource::Customer),
            "platform/bulk/sweep/customer",
        ),
    ];
    for (work, path) in cases {
        assert_eq!(Scope::new(work).path().as_str(), path);
    }
}

#[test]
fn a_connected_scope_has_the_same_work_path_under_its_account() {
    let cases = [
        (Work::EventPoll, "connect/acct_123/events"),
        (Work::EntityFetch, "connect/acct_123/bulk/fetch"),
        (
            Work::Backfill(Resource::InvoiceItem),
            "connect/acct_123/bulk/backfill/invoiceitem",
        ),
        (
            Work::Sweep(Resource::Invoice),
            "connect/acct_123/bulk/sweep/invoice",
        ),
    ];
    for (work, path) in cases {
        let scope = Scope::new(work).on(acct("acct_123"));
        assert_eq!(scope.path().as_str(), path);
        assert_eq!(scope.work, work);
    }
}

#[test]
fn each_account_names_its_two_limit_keys() {
    assert_eq!(Account::Platform.limit_key().as_str(), "account:platform");
    assert_eq!(acct("acct_9").limit_key().as_str(), "account:acct_9");
    assert_eq!(
        Account::Platform
            .endpoint_key("/v1/invoices/{id}/lines")
            .as_str(),
        "endpoint:platform:/v1/invoices/{id}/lines"
    );
    assert_eq!(
        acct("acct_9")
            .endpoint_key("/v1/subscription_items")
            .as_str(),
        "endpoint:acct_9:/v1/subscription_items"
    );
}

#[test]
fn account_id_accepts_an_acct_value() {
    let id = AccountId::new("acct_1Connected000001").unwrap();
    assert_eq!(id.as_str(), "acct_1Connected000001");
    assert_eq!(id.to_string(), "acct_1Connected000001");
    assert_eq!("acct_x".parse::<AccountId>().unwrap().as_str(), "acct_x");
}

#[test]
fn account_id_rejects_a_value_without_acct_or_with_a_slash_or_a_colon() {
    for bad in [
        "",
        "acct",
        "acct_",
        "cus_123",
        "ACCT_123",
        "acct_1/2",
        "acct_1:2",
        "x/acct_1",
        "acct_1 2",
        "acct_1\n",
        "acct_\u{e9}",
        "acct_1-2",
    ] {
        let err = AccountId::new(bad).unwrap_err();
        assert_eq!(err.value, bad);
    }
}
