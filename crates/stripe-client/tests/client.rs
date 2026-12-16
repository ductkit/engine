//! The client as a caller sees it: scopes, the configuration at run time, connected accounts,
//! the parameters of a list, and the encoding of IDs (design sections 4, 5, 9 and 11).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use ductkit_stripe_client::ratelimit::{AcquireError, LimitConfig, RateConfig};
use ductkit_stripe_client::{
    Account, AccountId, ApiVersion, ClientConfig, ClientError, ClientEvent, CreatedRange, Cursor,
    Fetched, ListParams, Resource, Scope, StripeClient, Work,
};
use futures_util::StreamExt;
use tokio::sync::watch;

fn connected(id: &str) -> Account {
    Account::Connected(AccountId::new(id).unwrap())
}

fn fetch() -> Scope {
    Scope::new(Work::EntityFetch)
}

/// A scripted Stripe that answers each list with an empty page and each retrieve with an
/// object of the path's resource.
fn echo() -> Arc<Scripted> {
    Scripted::new(|r| {
        let path = r.path.split('?').next().unwrap();
        let parts: Vec<&str> = path.trim_start_matches("/v1/").split('/').collect();
        match parts.as_slice() {
            ["account"] => ok(obj(
                "account",
                r.account.as_deref().unwrap_or("acct_platform"),
            )),
            ["customers", _, "payment_methods"] => ok(list(path, vec![], false)),
            ["events", id] => ok(obj("event", id)),
            [_] => ok(list(path, vec![], false)),
            ["checkout", "sessions"] => ok(list(path, vec![], false)),
            [segment, id] => {
                let route = format!("/v1/{segment}/{{id}}");
                let r = Resource::ALL
                    .into_iter()
                    .find(|r| r.spec().retrieve == Some(route.as_str()))
                    .unwrap_or_else(|| panic!("no resource for {route}"));
                ok(obj(r.spec().object, id))
            }
            _ => panic!("unexpected {path}"),
        }
    })
}

#[tokio::test(start_paused = true)]
async fn each_scope_gets_its_grant_at_its_path_and_a_connected_scope_sends_its_account() {
    let api = echo();
    let client = client(api.clone(), &Events::default());
    let works = [
        Work::EventPoll,
        Work::EntityFetch,
        Work::Backfill(Resource::Invoice),
        Work::Sweep(Resource::CheckoutSession),
    ];
    for account in [Account::Platform, connected("acct_1")] {
        for work in works {
            let scope = Scope::new(work).on(account.clone());
            client
                .scope(scope.clone())
                .retrieve(Resource::Customer, "cus_1")
                .await
                .unwrap();
            let snap = client.snapshot();
            assert_eq!(
                snap.node(scope.path().as_str()).unwrap().grants,
                1,
                "{scope:?}"
            );
            let sent = api.sent().pop().unwrap();
            let want = match &account {
                Account::Platform => None,
                Account::Connected(id) => Some(id.as_str()),
            };
            assert_eq!(sent.request.account.as_deref(), want);
            assert_eq!(
                sent.request.method,
                ductkit_stripe_client::http::Method::GET
            );
            assert_eq!(sent.request.version, ApiVersion::Endive);
        }
    }
}

/// The test config with one global limit on the root, so that the requests wait and the
/// weights decide the order.
fn contended() -> ClientConfig {
    let mut c = config();
    c.limiter.limits.insert(
        "global".into(),
        LimitConfig {
            rate: Some(RateConfig {
                rate: 100.0,
                burst: 1.0,
                adapt: None,
            }),
            concurrency: None,
            idle_ttl_ms: 600_000,
        },
    );
    c.limiter.root.limits = vec!["global".into()];
    c
}

#[tokio::test(start_paused = true)]
async fn with_the_connected_accounts_always_waiting_the_platform_gets_its_share() {
    let api = echo();
    let client = StripeClient::new(api.clone(), contended(), Events::default().emitter()).unwrap();
    let mut tasks = Vec::new();
    for account in [Account::Platform, connected("acct_1"), connected("acct_2")] {
        for _ in 0..60 {
            let s = client.scope(fetch().on(account.clone()));
            tasks.push(tokio::spawn(async move {
                s.retrieve(Resource::Customer, "cus_1").await
            }));
        }
    }
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    let first: Vec<_> = api.sent().into_iter().take(50).collect();
    let platform = first.iter().filter(|s| s.request.account.is_none()).count();
    // The weights are 80 for the platform and 20 for connect.
    assert!((36..=44).contains(&platform), "{platform} of 50");
    let a1 = first
        .iter()
        .filter(|s| s.request.account.as_deref() == Some("acct_1"))
        .count();
    let a2 = first
        .iter()
        .filter(|s| s.request.account.as_deref() == Some("acct_2"))
        .count();
    assert!(a1.abs_diff(a2) <= 1, "{a1} {a2}");
}

#[tokio::test(start_paused = true)]
async fn a_config_that_is_not_valid_is_refused_at_the_start() {
    let mut c = config();
    c.retry.sweep.max_attempts = 0;
    let e = StripeClient::new(echo(), c.clone(), Events::default().emitter())
        .err()
        .unwrap();
    assert_eq!(e.problems[0].path, "retry.sweep.max_attempts");
    let (_tx, rx) = watch::channel(c);
    assert!(StripeClient::follow(echo(), rx, |c| c.clone(), Events::default().emitter()).is_err());
}

/// A larger value, as the engine's `Config`.
#[derive(Clone)]
struct Outer {
    client: ClientConfig,
    other: u32,
}

#[tokio::test(start_paused = true)]
async fn follow_applies_a_valid_change() {
    let api = echo();
    let events = Events::default();
    let (tx, rx) = watch::channel(Outer {
        client: config(),
        other: 0,
    });
    let client =
        StripeClient::follow(api.clone(), rx, |o| o.client.clone(), events.emitter()).unwrap();
    let s = client.scope(fetch());
    s.retrieve(Resource::Customer, "cus_1").await.unwrap();
    assert_eq!(api.sent()[0].request.version, ApiVersion::Endive);

    // A valid change applies to the next request.
    let mut good = config();
    good.api_version = ApiVersion::Dahlia;
    tx.send_modify(|o| o.client = good);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(events.own().await.last(), Some(&ClientEvent::ConfigApplied));
    s.retrieve(Resource::Customer, "cus_1").await.unwrap();
    assert_eq!(api.sent()[1].request.version, ApiVersion::Dahlia);

    // A change to another part of the value applies nothing.
    let applied = |own: Vec<ClientEvent>| {
        own.iter()
            .filter(|e| **e == ClientEvent::ConfigApplied)
            .count()
    };
    let before = applied(events.own().await);
    tx.send_modify(|o| o.other += 1);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(applied(events.own().await), before);
}

/// A change that is not valid fails the client: it does not keep the old configuration.
#[tokio::test(start_paused = true)]
async fn a_change_that_is_not_valid_fails_the_client() {
    // An account that is not valid gets a backoff of 60 s, so the next request waits.
    let api = Scripted::new(|r| {
        if r.path.starts_with("/v1/customers/cus_bad") {
            error(403, Some("account_invalid"), None)
        } else {
            ok(obj("customer", "cus_1"))
        }
    });
    let events = Events::default();
    let (tx, rx) = watch::channel(Outer {
        client: config(),
        other: 0,
    });
    let client =
        StripeClient::follow(api.clone(), rx, |o| o.client.clone(), events.emitter()).unwrap();
    let s = client.scope(fetch().on(connected("acct_1")));
    let r = s.retrieve(Resource::Customer, "cus_bad").await;
    assert!(matches!(r, Err(ClientError::AccountInvalid { .. })));
    let waiting = {
        let s = s.clone();
        tokio::spawn(async move { s.retrieve(Resource::Customer, "cus_1").await })
    };
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(client.snapshot().node("connect/acct_1").unwrap().waiting, 1);

    let mut bad = config();
    bad.api_version = ApiVersion::Acacia;
    bad.limiter.limit_templates.remove("account:");
    tx.send_modify(|o| o.client = bad);
    tokio::time::sleep(Duration::from_millis(10)).await;
    let invalid: Vec<_> = events
        .own()
        .await
        .into_iter()
        .filter_map(|e| match e {
            ClientEvent::ConfigInvalid { error } => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(invalid.len(), 1);
    let expected = invalid[0].clone();
    assert_eq!(
        expected.problems[0].path,
        "limiter.limit_templates.account:"
    );
    let is_failure = |r: &Result<Fetched, ClientError>| matches!(r, Err(ClientError::ConfigInvalid(e)) if *e == expected);
    let r = waiting.await.unwrap();
    assert!(is_failure(&r), "{r:?}");
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(is_failure(&r), "{r:?}");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), client.failed())
            .await
            .unwrap(),
        expected
    );
    // The failed client sent no request after the failure.
    assert_eq!(api.sent().len(), 1);

    // The failure stays: a valid change does not bring the client back. The task of
    // `follow` stopped, so the channel has no receiver.
    assert!(tx.is_closed());
    tx.send_replace(Outer {
        client: config(),
        other: 1,
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!events.own().await.contains(&ClientEvent::ConfigApplied));
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(is_failure(&r), "{r:?}");
    // The other calls that use the limiter fail too.
    let r = client.set_sweep_deadline(&Account::Platform, Resource::Customer, None);
    assert!(
        matches!(&r, Err(ClientError::ConfigInvalid(e)) if *e == expected),
        "{r:?}"
    );
    let r = client.forget_account(&AccountId::new("acct_1").unwrap());
    assert!(
        matches!(&r, Err(ClientError::ConfigInvalid(e)) if *e == expected),
        "{r:?}"
    );

    // The owner closes the failed client. After the close, a request gets `Closed`.
    client.close_and_wait().await;
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(
        matches!(r, Err(ClientError::Limiter(AcquireError::Closed))),
        "{r:?}"
    );
}

/// A request that waits for its retry when the client fails gives up with the failure.
#[tokio::test(start_paused = true)]
async fn a_request_with_a_retry_in_progress_gives_up_when_the_client_fails() {
    let (tx, rx) = watch::channel(config());
    // The first answer is a 500, and Stripe gets the change that is not valid at the same
    // time. So the client fails while the request waits for its retry.
    let api = Scripted::new(move |_| {
        tx.send_modify(|c| c.retry.entity_fetch.max_attempts = 0);
        error(500, None, None)
    });
    let events = Events::default();
    let client = StripeClient::follow(api.clone(), rx, |c| c.clone(), events.emitter()).unwrap();
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(
        matches!(&r, Err(ClientError::ConfigInvalid(e)) if e.problems[0].path == "retry.entity_fetch.max_attempts"),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 1);
    // The task of `follow` and the request run at the same time, so `ConfigInvalid` and
    // `Retry` can come in either order. `GaveUp` comes last.
    let own = events.own().await;
    assert!(
        matches!(
            own.as_slice(),
            [
                ClientEvent::ConfigInvalid { .. },
                ClientEvent::Retry { .. },
                ClientEvent::GaveUp { .. }
            ] | [
                ClientEvent::Retry { .. },
                ClientEvent::ConfigInvalid { .. },
                ClientEvent::GaveUp { .. }
            ]
        ),
        "{own:?}"
    );
}

/// A change that only the limiter's own checks refuse fails the client too, with the path in
/// the client's configuration.
#[tokio::test(start_paused = true)]
async fn a_change_that_the_limiter_refuses_fails_the_client() {
    let (tx, rx) = watch::channel(config());
    let client =
        StripeClient::follow(echo(), rx, |c| c.clone(), Events::default().emitter()).unwrap();
    let mut bad = config();
    bad.limiter
        .limit_templates
        .get_mut("account:")
        .unwrap()
        .rate
        .as_mut()
        .unwrap()
        .rate = 0.0;
    tx.send(bad).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(1), client.failed())
        .await
        .unwrap();
    assert!(
        error.problems[0]
            .path
            .starts_with("limiter.limit_templates.account:"),
        "{error}"
    );
}

#[tokio::test(start_paused = true)]
async fn failed_waits_while_the_client_works() {
    let (tx, rx) = watch::channel(config());
    let client =
        StripeClient::follow(echo(), rx, |c| c.clone(), Events::default().emitter()).unwrap();
    let mut good = config();
    good.api_version = ApiVersion::Dahlia;
    tx.send(good).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(60), client.failed())
            .await
            .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn a_changed_limiter_config_reaches_the_limiter() {
    let events = Events::default();
    let (tx, rx) = watch::channel(config());
    let client = StripeClient::follow(echo(), rx, |c| c.clone(), events.emitter()).unwrap();
    client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await
        .unwrap();
    let mut c = config();
    c.limiter
        .limit_templates
        .get_mut("account:")
        .unwrap()
        .rate
        .as_mut()
        .unwrap()
        .rate = 7.0;
    c.limiter
        .limit_templates
        .get_mut("account:")
        .unwrap()
        .rate
        .as_mut()
        .unwrap()
        .adapt = None;
    tx.send(c).unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        client.snapshot().limit("account:platform").unwrap().rate,
        Some(7.0)
    );
}

#[tokio::test]
async fn the_watch_task_stops_when_the_channel_closes_and_when_the_last_client_is_dropped() {
    let metrics = tokio::runtime::Handle::current().metrics();
    // When the last client is dropped, the task drops its receiver.
    let (tx, rx) = watch::channel(config());
    let client =
        StripeClient::follow(echo(), rx, |c| c.clone(), Events::default().emitter()).unwrap();
    let clone = client.clone();
    drop(client);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(tx.receiver_count(), 1);
    drop(clone);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(tx.receiver_count(), 0);

    // When the channel closes, the task stops, and the client still works.
    let base = metrics.num_alive_tasks();
    let (tx, rx) = watch::channel(config());
    let client =
        StripeClient::follow(echo(), rx, |c| c.clone(), Events::default().emitter()).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let with_task = metrics.num_alive_tasks();
    assert!(with_task > base);
    drop(tx);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(metrics.num_alive_tasks(), with_task - 1);
    client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn forget_account_removes_its_nodes_and_fails_its_waiting_requests() {
    // An account that is not valid gets a backoff of 60 s, so the next request waits.
    let api = Scripted::new(|r| {
        if r.path.starts_with("/v1/customers/cus_bad") {
            error(403, Some("account_invalid"), None)
        } else {
            ok(obj("customer", "cus_1"))
        }
    });
    let client = client(api.clone(), &Events::default());
    let account = AccountId::new("acct_1").unwrap();
    let s = client.scope(fetch().on(Account::Connected(account.clone())));
    let r = s.retrieve(Resource::Customer, "cus_bad").await;
    assert!(matches!(r, Err(ClientError::AccountInvalid { .. })));
    let waiting = {
        let s = s.clone();
        tokio::spawn(async move { s.retrieve(Resource::Customer, "cus_1").await })
    };
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(client.snapshot().node("connect/acct_1").unwrap().waiting, 1);
    client.forget_account(&account).unwrap();
    let r = waiting.await.unwrap();
    assert!(
        matches!(r, Err(ClientError::Limiter(AcquireError::NodeRemoved(_)))),
        "{r:?}"
    );
    assert!(client.snapshot().node("connect/acct_1").is_none());
    // The next request makes the nodes again, with no backoff.
    s.retrieve(Resource::Customer, "cus_1").await.unwrap();
    assert!(client.snapshot().node("connect/acct_1").is_some());
    // An account with no nodes: nothing to remove.
    client
        .forget_account(&AccountId::new("acct_none").unwrap())
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn set_sweep_deadline_changes_the_order_of_the_sweeps() {
    let api = echo();
    let client = StripeClient::new(api.clone(), contended(), Events::default().emitter()).unwrap();
    // The first request takes the only token.
    client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_0")
        .await
        .unwrap();
    let start = tokio::time::Instant::now();
    client
        .set_sweep_deadline(
            &Account::Platform,
            Resource::Customer,
            Some(start + Duration::from_secs(1)),
        )
        .unwrap();
    client
        .set_sweep_deadline(
            &Account::Platform,
            Resource::Invoice,
            Some(start + Duration::from_secs(60)),
        )
        .unwrap();
    let invoice = client.scope(Scope::new(Work::Sweep(Resource::Invoice)));
    let customer = client.scope(Scope::new(Work::Sweep(Resource::Customer)));
    let a = tokio::spawn(async move { invoice.retrieve(Resource::Invoice, "in_1").await });
    tokio::task::yield_now().await;
    let b = tokio::spawn(async move { customer.retrieve(Resource::Customer, "cus_1").await });
    a.await.unwrap().unwrap();
    b.await.unwrap().unwrap();
    let paths = api.paths();
    assert!(paths[1].starts_with("/v1/customers/cus_1"), "{paths:?}");
    assert!(paths[2].starts_with("/v1/invoices/in_1"), "{paths:?}");
    // Clear one deadline.
    client
        .set_sweep_deadline(&Account::Platform, Resource::Customer, None)
        .unwrap();
    let snap = client.snapshot();
    assert_eq!(
        snap.node("platform/bulk/sweep/customer").unwrap().deadline,
        None
    );
    assert!(
        snap.node("platform/bulk/sweep/invoice")
            .unwrap()
            .deadline
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn list_all_gives_each_object_in_order_and_stops_after_the_last_page() {
    let api = Scripted::new(|r| {
        let after = query_value(&r.path, "starting_after");
        let (ids, more) = match after.as_deref() {
            None => (vec!["cus_1", "cus_2"], true),
            Some("cus_2") => (vec!["cus_3", "cus_4"], true),
            Some("cus_4") => (vec!["cus_5"], false),
            other => panic!("{other:?}"),
        };
        ok(list(
            "/v1/customers",
            ids.into_iter().map(|i| obj("customer", i)).collect(),
            more,
        ))
    });
    let client = client(api.clone(), &Events::default());
    let all: Vec<String> = client
        .scope(Scope::new(Work::Backfill(Resource::Customer)))
        .list_all(Resource::Customer, ListParams::new().limit(2))
        .map(|r| r.unwrap().id)
        .collect()
        .await;
    assert_eq!(all, ["cus_1", "cus_2", "cus_3", "cus_4", "cus_5"]);
    assert_eq!(api.sent().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn list_all_requests_the_next_page_only_when_the_caller_needs_it() {
    let api = Scripted::new(|r| {
        let (ids, more) = match query_value(&r.path, "starting_after").as_deref() {
            None => (vec!["cus_1", "cus_2"], true),
            Some("cus_2") => (vec!["cus_3"], false),
            other => panic!("{other:?}"),
        };
        ok(list(
            "/v1/customers",
            ids.into_iter().map(|i| obj("customer", i)).collect(),
            more,
        ))
    });
    let client = client(api.clone(), &Events::default());
    let stream = client
        .scope(Scope::new(Work::Backfill(Resource::Customer)))
        .list_all(Resource::Customer, ListParams::new().limit(2));
    // A stream that nobody polls sends no request.
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(api.sent().len(), 0);
    let mut stream = std::pin::pin!(stream);
    assert_eq!(stream.next().await.unwrap().unwrap().id, "cus_1");
    // The caller waits: the stream does not fetch ahead.
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(api.sent().len(), 1);
    assert_eq!(stream.next().await.unwrap().unwrap().id, "cus_2");
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(api.sent().len(), 1);
    // The next poll after the last object of the page requests the next page.
    assert_eq!(stream.next().await.unwrap().unwrap().id, "cus_3");
    assert_eq!(api.sent().len(), 2);
    assert!(stream.next().await.is_none());
    assert_eq!(api.sent().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_error_in_a_page_ends_the_stream_with_that_error() {
    let api = Scripted::new(|r| match query_value(&r.path, "starting_after") {
        None => ok(list("/v1/customers", vec![obj("customer", "cus_1")], true)),
        Some(_) => error(400, Some("resource_missing"), Some("starting_after")),
    });
    let client = client(api.clone(), &Events::default());
    let items: Vec<_> = client
        .scope(fetch())
        .list_all(Resource::Customer, ListParams::new())
        .collect()
        .await;
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].as_ref().unwrap().id, "cus_1");
    assert!(
        matches!(items[1], Err(ClientError::CursorNotFound { .. })),
        "{:?}",
        items[1]
    );
}

#[tokio::test(start_paused = true)]
async fn a_backward_page_gives_a_before_cursor_of_its_first_object() {
    let api = Scripted::new(|_| {
        ok(list(
            "/v1/customers",
            vec![obj("customer", "cus_2"), obj("customer", "cus_3")],
            true,
        ))
    });
    let client = client(api.clone(), &Events::default());
    let s = client.scope(fetch());
    let page = s
        .list(Resource::Customer, &ListParams::new().before("cus_9"))
        .await
        .unwrap();
    assert_eq!(page.next_cursor, Some(Cursor::Before("cus_2".into())));
    assert_eq!(
        query_value(&api.paths()[0], "ending_before").as_deref(),
        Some("cus_9")
    );
    assert_eq!(query_value(&api.paths()[0], "starting_after"), None);
    let page = s
        .list(Resource::Customer, &ListParams::new().after("cus_1"))
        .await
        .unwrap();
    assert_eq!(page.next_cursor, Some(Cursor::After("cus_3".into())));
    assert!(page.has_more);
    let api = Scripted::new(|_| ok(list("/v1/customers", vec![], false)));
    let client = common::client(api, &Events::default());
    let page = client
        .scope(fetch())
        .list(Resource::Customer, &ListParams::new())
        .await
        .unwrap();
    assert_eq!(page.next_cursor, None);
    assert!(!page.has_more);
}

#[tokio::test(start_paused = true)]
async fn the_query_of_a_list_has_each_parameter() {
    let api = echo();
    let client = client(api.clone(), &Events::default());
    let params = ListParams::new()
        .limit(50)
        .after("in_0")
        .created(CreatedRange {
            gt: Some(1),
            gte: Some(2),
            lt: Some(3),
            lte: Some(4),
        })
        .filter("customer", "cus_1")
        .filter("status", "paid");
    client
        .scope(fetch())
        .list(Resource::Invoice, &params)
        .await
        .unwrap();
    let path = api.paths()[0].clone();
    assert!(path.starts_with("/v1/invoices?"), "{path}");
    let q: BTreeMap<String, String> = query(&path).into_iter().collect();
    assert_eq!(q["limit"], "50");
    assert_eq!(q["starting_after"], "in_0");
    assert_eq!(q["created%5Bgt%5D"], "1");
    assert_eq!(q["created%5Bgte%5D"], "2");
    assert_eq!(q["created%5Blt%5D"], "3");
    assert_eq!(q["created%5Blte%5D"], "4");
    assert_eq!(q["customer"], "cus_1");
    assert_eq!(q["status"], "paid");
    assert_eq!(q["expand%5B%5D"], "data.payments");
}

#[tokio::test(start_paused = true)]
async fn a_nested_filter_is_checked_by_its_name_before_the_bracket() {
    let api = echo();
    let client = client(api.clone(), &Events::default());
    let params = ListParams::new()
        .filter("payment[payment_intent]", "pi_1")
        .filter("lookup", "x");
    let r = client
        .scope(fetch())
        .list(Resource::InvoicePayment, &params)
        .await;
    assert!(
        matches!(&r, Err(ClientError::UnsupportedFilter { filter, .. }) if filter == "lookup"),
        "{r:?}"
    );
    let params = ListParams::new().filter("payment[payment_intent]", "pi_1");
    client
        .scope(fetch())
        .list(Resource::InvoicePayment, &params)
        .await
        .unwrap();
    assert_eq!(
        query_value(&api.paths()[0], "payment%5Bpayment_intent%5D").as_deref(),
        Some("pi_1")
    );
}

#[tokio::test(start_paused = true)]
async fn a_missing_nested_filter_object_names_the_whole_filter() {
    let api = Scripted::new(|_| {
        error_with(
            404,
            Some("resource_missing"),
            Some("payment[payment_intent]"),
            &[],
        )
    });
    let client = client(api.clone(), &Events::default());
    let params = ListParams::new().filter("payment[payment_intent]", "pi_1");
    let r = client
        .scope(fetch())
        .list(Resource::InvoicePayment, &params)
        .await;
    match r {
        Err(ClientError::ParentNotFound {
            resource,
            param,
            id,
        }) => {
            assert_eq!(resource, Resource::InvoicePayment);
            assert_eq!(param, "payment[payment_intent]");
            assert_eq!(id, "pi_1");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_messages_name_the_root_and_the_parameter() {
    let e = ClientError::RetryBudgetExhausted {
        node: ductkit_stripe_client::ratelimit::NodePath::from(""),
        last: Box::new(ClientError::TimedOut { attempts: 2 }),
    };
    assert!(e.to_string().contains("the root"), "{e}");
    let e = ClientError::UnsupportedFilter {
        resource: Resource::Customer,
        filter: "limit".into(),
    };
    let text = e.to_string();
    assert!(
        text.contains("\"limit\"") && text.contains("out of range") && text.contains("missing"),
        "{text}"
    );
    let e = ClientError::Api {
        error: Box::new(ductkit_stripe_client::ApiError::from_response(
            ductkit_stripe_client::StripeResponse {
                status: ductkit_stripe_client::http::StatusCode::BAD_REQUEST,
                headers: Default::default(),
                body: Default::default(),
            },
        )),
        attempts: 1,
    };
    assert!(e.to_string().contains("after 1 attempt)"), "{e}");
}

#[tokio::test(start_paused = true)]
async fn a_list_with_wrong_parameters_fails_with_no_request() {
    let api = Scripted::queue(vec![]);
    let client = client(api.clone(), &Events::default());
    let s = client.scope(fetch());
    let cases: Vec<(Resource, ListParams, &str)> = vec![
        (
            Resource::Customer,
            ListParams::new().filter("nope", "1"),
            "nope",
        ),
        (
            Resource::SubscriptionItem,
            ListParams::new(),
            "subscription",
        ),
        (Resource::PaymentMethod, ListParams::new(), "customer"),
        (Resource::Customer, ListParams::new().parent("x"), "parent"),
        (
            Resource::PaymentMethod,
            ListParams::new().parent("cus_1").created(CreatedRange {
                gt: Some(1),
                ..Default::default()
            }),
            "created",
        ),
        (Resource::Customer, ListParams::new().limit(0), "limit"),
        (Resource::Customer, ListParams::new().limit(101), "limit"),
        (
            Resource::Customer,
            ListParams::new().filter("email&x", "1"),
            "email&x",
        ),
    ];
    for (resource, params, want) in cases {
        let r = s.list(resource, &params).await;
        match r {
            Err(ClientError::UnsupportedFilter {
                resource: got,
                filter,
            }) => {
                assert_eq!(got, resource);
                assert_eq!(filter, want);
            }
            other => panic!("{resource:?} {want}: {other:?}"),
        }
    }
    assert!(api.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_filter_of_a_later_version_is_not_supported_at_acacia() {
    let api = Scripted::queue(vec![]);
    let client = client_at(api.clone(), &Events::default(), ApiVersion::Acacia);
    let r = client
        .scope(fetch())
        .list(
            Resource::Invoice,
            &ListParams::new().filter("customer_account", "x"),
        )
        .await;
    assert!(
        matches!(r, Err(ClientError::UnsupportedFilter { .. })),
        "{r:?}"
    );
    assert!(api.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn payment_methods_are_listed_through_their_customer() {
    let api = echo();
    let client = client(api.clone(), &Events::default());
    client
        .scope(fetch())
        .list(
            Resource::PaymentMethod,
            &ListParams::new().parent("cus_1").filter("type", "card"),
        )
        .await
        .unwrap();
    assert_eq!(
        api.paths()[0],
        "/v1/customers/cus_1/payment_methods?type=card"
    );
    assert!(
        client
            .snapshot()
            .limit("endpoint:platform:/v1/customers/{id}/payment_methods")
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn ids_and_filter_values_are_percent_encoded() {
    let api = echo();
    let client = client(api.clone(), &Events::default());
    let s = client.scope(fetch());
    s.retrieve(Resource::Customer, "a/b?c#d%e").await.unwrap();
    assert!(
        api.paths()[0].starts_with("/v1/customers/a%2Fb%3Fc%23d%25e?"),
        "{:?}",
        api.paths()
    );
    s.retrieve(Resource::Product, "gold-plan").await.unwrap();
    assert_eq!(api.paths()[1], "/v1/products/gold-plan");
    s.list(Resource::Product, &ListParams::new().after("gold-plan"))
        .await
        .unwrap();
    assert_eq!(
        query_value(&api.paths()[2], "starting_after").as_deref(),
        Some("gold-plan")
    );
    s.list(
        Resource::Customer,
        &ListParams::new().filter("email", "a&b=c d"),
    )
    .await
    .unwrap();
    assert_eq!(
        query_value(&api.paths()[3], "email").as_deref(),
        Some("a%26b%3Dc%20d")
    );
    s.list(Resource::Customer, &ListParams::new().after("x&y"))
        .await
        .unwrap();
    assert_eq!(
        query_value(&api.paths()[4], "starting_after").as_deref(),
        Some("x%26y")
    );
    s.list(Resource::PaymentMethod, &ListParams::new().parent("cus/1"))
        .await
        .unwrap();
    assert!(
        api.paths()[5].starts_with("/v1/customers/cus%2F1/payment_methods"),
        "{:?}",
        api.paths()
    );
    s.retrieve(Resource::Customer, "caf\u{e9}").await.unwrap();
    assert!(api.paths()[6].starts_with("/v1/customers/caf%C3%A9?"));
}

#[tokio::test(start_paused = true)]
async fn an_empty_id_or_a_dot_segment_is_refused_with_no_request() {
    let api = Scripted::queue(vec![]);
    let client = client(api.clone(), &Events::default());
    let s = client.scope(fetch());
    for id in ["", ".", ".."] {
        let r = s.retrieve(Resource::Customer, id).await;
        assert!(
            matches!(&r, Err(ClientError::InvalidId { id: got }) if got == id),
            "{r:?}"
        );
        let r = s
            .list(Resource::Customer, &ListParams::new().after(id))
            .await;
        assert!(matches!(r, Err(ClientError::InvalidId { .. })), "{r:?}");
        let r = s
            .list(Resource::PaymentMethod, &ListParams::new().parent(id))
            .await;
        assert!(matches!(r, Err(ClientError::InvalidId { .. })), "{r:?}");
    }
    assert!(api.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_resource_that_is_not_available_fails_with_no_request() {
    let api = Scripted::queue(vec![]);
    let client = client_at(api.clone(), &Events::default(), ApiVersion::Acacia);
    let s = client.scope(fetch());
    let r = s.retrieve(Resource::InvoicePayment, "inpay_1").await;
    assert!(
        matches!(
            r,
            Err(ClientError::NotAvailable {
                resource: Resource::InvoicePayment,
                ..
            })
        ),
        "{r:?}"
    );
    let r = s.list(Resource::InvoicePayment, &ListParams::new()).await;
    assert!(matches!(r, Err(ClientError::NotAvailable { .. })), "{r:?}");
    let c = client.scope(fetch().on(connected("acct_1")));
    let r = c.list(Resource::Account, &ListParams::new()).await;
    assert!(
        matches!(
            r,
            Err(ClientError::NotAvailable {
                resource: Resource::Account,
                ..
            })
        ),
        "{r:?}"
    );
    let r = c.retrieve(Resource::Account, "acct_2").await;
    assert!(matches!(r, Err(ClientError::NotAvailable { .. })), "{r:?}");
    assert!(api.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn own_account_reads_v1_account_in_the_scope() {
    let api = echo();
    let client = client(api.clone(), &Events::default());
    let o = client.scope(fetch()).own_account().await.unwrap();
    assert_eq!(o.object, "account");
    assert_eq!(api.paths()[0], "/v1/account");
    assert_eq!(api.sent()[0].request.account, None);
    let o = client
        .scope(fetch().on(connected("acct_4")))
        .own_account()
        .await
        .unwrap();
    assert_eq!(o.id, "acct_4");
    assert_eq!(api.sent()[1].request.account.as_deref(), Some("acct_4"));
}

#[tokio::test(start_paused = true)]
async fn a_retrieve_of_an_event_sends_no_expand() {
    let api = echo();
    let client = client(api.clone(), &Events::default());
    let r = client
        .scope(Scope::new(Work::EventPoll))
        .retrieve(Resource::Event, "evt_1")
        .await
        .unwrap();
    assert!(matches!(r, Fetched::Found(_)));
    assert_eq!(api.paths()[0], "/v1/events/evt_1");
}

#[tokio::test(start_paused = true)]
async fn a_request_in_progress_keeps_its_settings_and_the_next_one_gets_the_new_ones() {
    let (tx, rx) = watch::channel(config());
    let tx = Arc::new(tx);
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (t, f) = (tx.clone(), first.clone());
    let api = Scripted::new(move |_| {
        // The first attempt changes the configuration: another version and one attempt.
        if f.swap(false, std::sync::atomic::Ordering::SeqCst) {
            t.send_modify(|c| {
                c.api_version = ApiVersion::Dahlia;
                c.retry.entity_fetch.max_attempts = 1;
            });
        }
        error(500, None, None)
    });
    let events = Events::default();
    let client = StripeClient::follow(api.clone(), rx, |c| c.clone(), events.emitter()).unwrap();
    let s = client.scope(fetch());
    let r = s.retrieve(Resource::Customer, "cus_1").await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 3, .. })),
        "{r:?}"
    );
    assert!(events.own().await.contains(&ClientEvent::ConfigApplied));
    let sent = api.sent();
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|s| s.request.version == ApiVersion::Endive));
    let r = s.retrieve(Resource::Customer, "cus_1").await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 1, .. })),
        "{r:?}"
    );
    let sent = api.sent();
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[3].request.version, ApiVersion::Dahlia);
}

#[tokio::test(start_paused = true)]
async fn a_change_of_the_seed_after_the_start_has_no_effect() {
    let (tx, rx) = watch::channel(config());
    let api = Scripted::new(|_| error(500, None, None));
    let events = Events::default();
    let client = StripeClient::follow(api.clone(), rx, |c| c.clone(), events.emitter()).unwrap();
    tx.send_modify(|c| c.seed = Some(7));
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(events.own().await.contains(&ClientEvent::ConfigApplied));
    let _ = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    // The delays come from the seed of the start, 42.
    use ductkit_stripe_client::ratelimit::full_jitter;
    use rand::SeedableRng;
    let mut rng = rand::rngs::StdRng::seed_from_u64(42);
    let (base, cap) = (Duration::from_millis(100), Duration::from_millis(1000));
    let sent = api.sent();
    for i in 0..2 {
        let want = full_jitter(base, cap, i as u32, &mut rng);
        let got = sent[i + 1].at - sent[i].at;
        assert!(
            got >= want && got <= want + Duration::from_millis(1),
            "{got:?} for {want:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_scoped_client_gives_its_scope_and_its_stream_can_move_to_a_task() {
    let api = Scripted::new(|r| ok(list(&r.path, vec![obj("customer", "cus_1")], false)));
    let client = client(api.clone(), &Events::default());
    let scope = fetch().on(connected("acct_2"));
    let s = client.scope(scope.clone());
    assert_eq!(s.scope(), &scope);
    // The stream is Send and 'static: a task can own it.
    let stream = s.list_all(Resource::Customer, ListParams::new());
    let ids = tokio::spawn(async move { stream.map(|o| o.unwrap().id).collect::<Vec<_>>().await })
        .await
        .unwrap();
    assert_eq!(ids, ["cus_1"]);
}

#[tokio::test(start_paused = true)]
async fn list_all_from_a_before_cursor_pages_backward() {
    let api = Scripted::new(|r| {
        let page = match query_value(&r.path, "ending_before").as_deref() {
            Some("cus_9") => (vec!["cus_7", "cus_8"], true),
            Some("cus_7") => (vec!["cus_5", "cus_6"], false),
            other => panic!("{other:?}"),
        };
        let data = page.0.into_iter().map(|id| obj("customer", id)).collect();
        ok(list("/v1/customers", data, page.1))
    });
    let client = client(api.clone(), &Events::default());
    let ids: Vec<String> = client
        .scope(fetch())
        .list_all(Resource::Customer, ListParams::new().before("cus_9"))
        .map(|o| o.unwrap().id)
        .collect()
        .await;
    assert_eq!(ids, ["cus_7", "cus_8", "cus_5", "cus_6"]);
    assert_eq!(api.sent().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_page_that_does_not_move_forward_is_an_invalid_response() {
    // Each page gives the cursor of the request as its last object, and more objects.
    let api = Scripted::new(|r| {
        let last = query_value(&r.path, "starting_after").unwrap_or("cus_1".into());
        ok(list("/v1/customers", vec![obj("customer", &last)], true))
    });
    let client = client(api.clone(), &Events::default());
    let results: Vec<_> = client
        .scope(fetch())
        .list_all(Resource::Customer, ListParams::new())
        .collect()
        .await;
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results[0].as_ref().unwrap().id, "cus_1");
    assert!(
        matches!(&results[1], Err(ClientError::InvalidResponse { route, .. }) if *route == "/v1/customers"),
        "{results:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn set_sweep_deadline_works_for_a_connected_account() {
    let client = client(echo(), &Events::default());
    let account = connected("acct_3");
    let at = tokio::time::Instant::now() + Duration::from_secs(60);
    client
        .set_sweep_deadline(&account, Resource::Invoice, Some(at))
        .unwrap();
    let snap = client.snapshot();
    let node = snap.node("connect/acct_3/bulk/sweep/invoice").unwrap();
    assert_eq!(node.deadline, Some(at));
    client
        .set_sweep_deadline(&account, Resource::Invoice, None)
        .unwrap();
    let snap = client.snapshot();
    assert_eq!(
        snap.node("connect/acct_3/bulk/sweep/invoice")
            .unwrap()
            .deadline,
        None
    );
}

#[tokio::test(start_paused = true)]
async fn a_cursor_error_names_the_cursor_and_a_cursor_param_with_no_cursor_is_an_api_error() {
    let api = Scripted::new(|_| error(400, Some("resource_missing"), Some("ending_before")));
    let client = client(api.clone(), &Events::default());
    let r = client
        .scope(fetch())
        .list(Resource::Customer, &ListParams::new().before("cus_x"))
        .await;
    assert!(
        matches!(&r, Err(ClientError::CursorNotFound { cursor: Cursor::Before(id), .. }) if id == "cus_x"),
        "{r:?}"
    );
    let api = Scripted::new(|_| error(400, Some("resource_missing"), Some("starting_after")));
    let other = common::client(api.clone(), &Events::default());
    let r = other
        .scope(fetch())
        .list(Resource::Customer, &ListParams::new())
        .await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 1, .. })),
        "{r:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_filter_of_a_later_version_is_sent_at_that_version() {
    let api = echo();
    let client = client_at(api.clone(), &Events::default(), ApiVersion::Dahlia);
    client
        .scope(fetch())
        .list(
            Resource::Invoice,
            &ListParams::new().filter("customer_account", "acct_x"),
        )
        .await
        .unwrap();
    assert_eq!(
        query_value(&api.paths()[0], "customer_account").as_deref(),
        Some("acct_x")
    );
}

#[tokio::test(start_paused = true)]
async fn only_the_exact_name_satisfies_a_required_filter() {
    let api = echo();
    let client = client(api.clone(), &Events::default());
    let r = client
        .scope(fetch())
        .list(
            Resource::SubscriptionItem,
            &ListParams::new().filter("subscription[x]", "sub_1"),
        )
        .await;
    assert!(
        matches!(&r, Err(ClientError::UnsupportedFilter { filter, .. }) if filter == "subscription"),
        "{r:?}"
    );
    assert!(api.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_filter_name_must_be_a_word_with_well_formed_brackets() {
    let api = echo();
    let client = client(api.clone(), &Events::default());
    let s = client.scope(fetch());
    for bad in [
        "",
        "[x]",
        "a&b",
        "email[",
        "email]x",
        "email[x]y",
        "Email",
        "email x",
        "email[a&b]",
    ] {
        let r = s
            .list(Resource::Customer, &ListParams::new().filter(bad, "v"))
            .await;
        assert!(
            matches!(&r, Err(ClientError::UnsupportedFilter { filter, .. }) if filter == bad),
            "{bad:?}: {r:?}"
        );
    }
    assert!(api.sent().is_empty());
    for good in ["email", "lookup_keys[]", "lookup_keys[0]"] {
        let resource = if good.starts_with("lookup") {
            Resource::Price
        } else {
            Resource::Customer
        };
        s.list(resource, &ListParams::new().filter(good, "v"))
            .await
            .unwrap_or_else(|e| panic!("{good}: {e}"));
    }
}

#[tokio::test(start_paused = true)]
async fn list_all_ends_with_an_invalid_response_when_a_cursor_comes_back() {
    // The pages alternate: after A comes B, after B comes A again.
    let api = Scripted::new(|r| {
        let id = match query_value(&r.path, "starting_after").as_deref() {
            None | Some("cus_b") => "cus_a",
            Some(_) => "cus_b",
        };
        ok(list("/v1/customers", vec![obj("customer", id)], true))
    });
    let client = client(api.clone(), &Events::default());
    let results: Vec<_> = client
        .scope(fetch())
        .list_all(Resource::Customer, ListParams::new())
        .collect()
        .await;
    let ok_ids: Vec<&str> = results
        .iter()
        .filter_map(|r| r.as_ref().ok().map(|o| o.id.as_str()))
        .collect();
    assert_eq!(ok_ids, ["cus_a", "cus_b"]);
    assert!(
        matches!(results.last(), Some(Err(ClientError::InvalidResponse { route, .. })) if *route == "/v1/customers"),
        "{results:?}"
    );
    assert_eq!(api.sent().len(), 3);
}
