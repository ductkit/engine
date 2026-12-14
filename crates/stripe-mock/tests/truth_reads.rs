//! Truth reads and the latest-state subscription, rendered per API version (spec 12.1).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use common::{get_with, json, mock};
use ductkit_stripe_mock::{
    AccountId, ApiVersion, ChangeKind, Config, Flow, MockStripe, ObjectKey, ObjectType,
    SubscribeFilter, SubscriptionItem, TruthEntry, TruthState,
};
use ductkit_stripe_world::{CustomerChange, DeleteStyle, descriptor};
use futures_util::{FutureExt, Stream, StreamExt};
use serde_json::Value;

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

/// A config whose generator creates, updates, archives and deletes customers, products and
/// prices, makes payments and refunds, bills invoices and invoice items, runs subscriptions,
/// and opens Checkout sessions.
fn busy_config() -> Config {
    let mut c = config();
    let r = &mut c.rates;
    r.create_customer = 20.0;
    r.update_customer = 10.0;
    r.delete_customer = 4.0;
    r.create_product = 6.0;
    r.update_product = 3.0;
    r.archive_product = 1.0;
    r.delete_product = 2.0;
    r.create_price = 10.0;
    r.update_price = 3.0;
    r.archive_price = 2.0;
    r.one_off_payment = 10.0;
    r.refund = 3.0;
    r.detach_payment_method = 1.0;
    r.one_off_invoice = 6.0;
    r.update_invoice = 3.0;
    r.create_invoice_item = 4.0;
    r.delete_invoice_item = 1.0;
    r.start_subscription = 6.0;
    r.cancel_subscription = 1.0;
    r.update_subscription = 2.0;
    r.checkout = 4.0;
    c
}

fn create_customer(m: &MockStripe) -> String {
    let run = m
        .run(
            &m.platform(),
            Flow::CreateCustomer {
                email: None,
                name: None,
            },
        )
        .expect("customer created");
    run.created[0].id.clone()
}

fn create_product(m: &MockStripe, name: &str) -> String {
    let run = m
        .run(
            &m.platform(),
            Flow::CreateProduct {
                name: name.to_string(),
            },
        )
        .expect("product created");
    run.created[0].id.clone()
}

fn rename_customer(m: &MockStripe, id: &str, name: &str) {
    m.run(
        &m.platform(),
        Flow::UpdateCustomer {
            id: id.to_string(),
            change: CustomerChange {
                name: Some(Some(name.to_string())),
                ..CustomerChange::default()
            },
        },
    )
    .expect("customer updated");
}

fn delete_customer(m: &MockStripe, id: &str) {
    m.run(&m.platform(), Flow::DeleteCustomer { id: id.to_string() })
        .expect("customer deleted");
}

fn key(m: &MockStripe, ty: ObjectType, id: &str) -> ObjectKey {
    ObjectKey {
        scope: m.platform(),
        ty,
        id: id.to_string(),
    }
}

/// The whole truth log at `v`.
fn whole_log(m: &MockStripe, v: ApiVersion) -> Vec<TruthEntry> {
    m.truth_log(v, 0..u64::MAX)
}

/// The retrieve body of every version, as the API serves it now.
async fn bodies(m: &MockStripe, path: &str) -> BTreeMap<ApiVersion, Value> {
    let mut out = BTreeMap::new();
    for v in ApiVersion::ALL {
        let r = get_with(m, path, &[("Stripe-Version", v.as_str())]).await;
        assert_eq!(r.status(), 200, "GET {path} at {}", v.as_str());
        out.insert(v, json(r).await);
    }
    out
}

/// The stream's next item if it has one ready: `Some(None)` once it has ended. Polled outside
/// tokio's cooperative budget, which would otherwise report a long ready run as pending.
fn now(s: &mut (impl Stream<Item = SubscriptionItem> + Unpin)) -> Option<Option<SubscriptionItem>> {
    tokio::task::unconstrained(s.next()).now_or_never()
}

/// The items the stream has ready, without waiting; `None` at the end marks an ended stream.
fn ready(s: &mut (impl Stream<Item = SubscriptionItem> + Unpin)) -> Vec<Option<SubscriptionItem>> {
    let mut out = Vec::new();
    while let Some(item) = now(s) {
        let end = item.is_none();
        out.push(item);
        if end {
            break;
        }
    }
    out
}

/// The ready items up to and including `Synced`: the snapshot's entries.
fn snapshot(s: &mut (impl Stream<Item = SubscriptionItem> + Unpin)) -> Vec<TruthEntry> {
    let mut out = Vec::new();
    loop {
        match now(s) {
            Some(Some(SubscriptionItem::Update(e))) => out.push(e),
            Some(Some(SubscriptionItem::Synced)) => return out,
            other => panic!("expected the snapshot or Synced, got {other:?}"),
        }
    }
}

/// The ready `Update`s; panics on anything else.
fn updates(s: &mut (impl Stream<Item = SubscriptionItem> + Unpin)) -> Vec<TruthEntry> {
    ready(s)
        .into_iter()
        .map(|item| match item {
            Some(SubscriptionItem::Update(e)) => e,
            other => panic!("expected an update, got {other:?}"),
        })
        .collect()
}

/// Every item of the list at `path` at `v` in the scope `headers` select, following
/// `starting_after` while `has_more`.
async fn page_all_in(
    m: &MockStripe,
    path: &str,
    v: ApiVersion,
    headers: &[(&str, &str)],
) -> Vec<Value> {
    let mut all: Vec<Value> = Vec::new();
    let mut url = path.to_string();
    let mut headers = headers.to_vec();
    headers.push(("Stripe-Version", v.as_str()));
    loop {
        let r = get_with(m, &url, &headers).await;
        assert_eq!(r.status(), 200, "GET {url} at {}", v.as_str());
        let page = json(r).await;
        all.extend(page["data"].as_array().unwrap().iter().cloned());
        if page["has_more"] != true {
            return all;
        }
        let last = all.last().unwrap()["id"].as_str().unwrap().to_string();
        url = format!("{path}?starting_after={last}");
    }
}

/// Line items have no retrieve: each is compared with its entry in its invoice's lines
/// sub-list. A deleted one is absent from its invoice's sub-list, or the sub-list is 404 if
/// the invoice is deleted too, as the invoice's own state says. Invoice payments exist from
/// dahlia: acacia's state has none.
///
/// For every scope: two accounts connected at the start run the same rates, read with
/// `Stripe-Account`; a third connects, runs a while and disconnects, after which every read
/// in its scope is `account_invalid`. The accounts themselves are the platform's objects:
/// a live one is its `/v1/accounts/{id}`, a disconnected one `account_invalid` there, and
/// its scope's `/v1/account`. A deleted object answers exactly what its type's descriptor
/// says (a stub or 404). One connected scope is read through `Stripe-Context` as well, with
/// the same answers; the platform's `/v1/account` is its `/v1/accounts/{id}`.
#[tokio::test]
async fn state_equals_the_api_for_every_object() {
    let mut c = busy_config();
    c.accounts.initial = 2;
    let m = mock(c).await;
    m.step(Duration::from_secs(2 * 3600)).await.unwrap();
    let gone = m.connect_account().unwrap();
    m.step(Duration::from_secs(3600)).await.unwrap();
    m.disconnect_account(&gone).unwrap();
    let mut scopes_seen = BTreeSet::new();
    // Each line's invoice, from its live states.
    let invoice_of: BTreeMap<String, String> = whole_log(&m, ApiVersion::Endive)
        .into_iter()
        .filter(|e| e.key.ty == ObjectType::InvoiceLineItem)
        .filter_map(|e| match e.state {
            TruthState::Live(x) => Some((e.key.id, x["invoice"].as_str()?.to_owned())),
            TruthState::Deleted => None,
        })
        .collect();
    let mut types = BTreeSet::new();
    let mut deleted = 0;
    let mut lines_compared = 0;
    let mut by_context = 0;
    // A connected scope still connected, read through `Stripe-Context` too.
    let context_scope = m
        .accounts()
        .into_iter()
        .map(|a| a.id)
        .find(|id| *id != m.platform() && *id != gone)
        .expect("a connected account");
    for v in ApiVersion::ALL {
        let state = m.state(v);
        assert!(!state.is_empty());
        let mut sub_lists: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for (key, s) in &state {
            scopes_seen.insert(key.scope.clone());
            types.insert(key.ty);
            assert_eq!(m.object(v, key).as_ref(), Some(s), "object({key:?})");
            let scope: Vec<(&str, &str)> = if key.scope == m.platform() {
                Vec::new()
            } else {
                vec![("Stripe-Account", key.scope.as_str())]
            };
            let mut headers = scope.clone();
            headers.push(("Stripe-Version", v.as_str()));
            if key.scope == gone {
                // The disconnected account's objects stay in the truth, unreadable.
                let path = format!("/v1/customers/{}", key.id);
                let r = get_with(&m, &path, &headers).await;
                assert_eq!(r.status(), 403, "{key:?}");
                assert_eq!(json(r).await["error"]["code"], "account_invalid");
                continue;
            }
            if key.ty == ObjectType::Account {
                let path = format!("/v1/accounts/{}", key.id);
                let r = get_with(&m, &path, &headers).await;
                let status = r.status();
                let body = json(r).await;
                match s {
                    TruthState::Live(x) => {
                        assert_eq!(status, 200, "{body}");
                        assert_eq!(&body, x);
                    }
                    TruthState::Deleted => {
                        deleted += 1;
                        assert_eq!(status, 403, "{body}");
                        assert_eq!(body["error"]["code"], "account_invalid");
                    }
                }
                continue;
            }
            if v == ApiVersion::Acacia {
                assert_ne!(key.ty, ObjectType::InvoicePayment, "{key:?} at acacia");
            }
            if key.ty == ObjectType::InvoiceLineItem {
                let invoice = &invoice_of[&key.id];
                let path = format!("/v1/invoices/{invoice}/lines");
                match s {
                    TruthState::Live(x) => {
                        if !sub_lists.contains_key(invoice) {
                            let lines = page_all_in(&m, &path, v, &scope).await;
                            sub_lists.insert(invoice.clone(), lines);
                        }
                        let listed = sub_lists[invoice]
                            .iter()
                            .find(|l| l["id"] == key.id.as_str());
                        assert_eq!(listed, Some(x), "{key:?} in {path} at {}", v.as_str());
                        lines_compared += 1;
                    }
                    TruthState::Deleted => {
                        deleted += 1;
                        // A deleted draft takes its lines along; a draft that lost an item
                        // keeps the others. The invoice's own state says which.
                        let invoice_key = ObjectKey {
                            ty: ObjectType::Invoice,
                            id: invoice.clone(),
                            ..key.clone()
                        };
                        let r = get_with(&m, &path, &headers).await;
                        match &state[&invoice_key] {
                            TruthState::Deleted => {
                                assert_eq!(r.status(), 404, "{path} of a deleted invoice");
                            }
                            TruthState::Live(_) => {
                                assert_eq!(r.status(), 200, "{path}");
                                let listed = page_all_in(&m, &path, v, &scope).await;
                                assert!(
                                    listed.iter().all(|l| l["id"] != key.id.as_str()),
                                    "deleted {key:?} still listed in {path}"
                                );
                            }
                        }
                    }
                }
                continue;
            }
            let path = descriptor(key.ty)
                .retrieve
                .expect("every type but line items has a retrieve")
                .replace("{id}", &key.id);
            let r = get_with(&m, &path, &headers).await;
            let status = r.status();
            let body = json(r).await;
            if key.scope == context_scope {
                let via = [
                    ("Stripe-Context", key.scope.as_str()),
                    ("Stripe-Version", v.as_str()),
                ];
                let r = get_with(&m, &path, &via).await;
                assert_eq!(r.status(), status, "GET {path} by Stripe-Context");
                assert_eq!(json(r).await, body, "GET {path} by Stripe-Context");
                by_context += 1;
            }
            match s {
                TruthState::Live(x) => {
                    assert_eq!(status, 200, "GET {path} at {}: {body}", v.as_str());
                    assert_eq!(&body, x, "GET {path} at {}", v.as_str());
                }
                TruthState::Deleted => {
                    deleted += 1;
                    match descriptor(key.ty).delete {
                        DeleteStyle::Stub => {
                            assert_eq!(status, 200, "GET {path} of a deleted object: {body}");
                            assert_eq!(body["deleted"], true, "{body}");
                            assert_eq!(body["id"], key.id.as_str());
                        }
                        DeleteStyle::NotFound => {
                            assert_eq!(status, 404, "GET {path} of a deleted object: {body}");
                            assert_eq!(body["error"]["code"], "resource_missing");
                        }
                        DeleteStyle::Never => panic!("{key:?} is deleted, but never deletes"),
                    }
                }
            }
        }
        // Each scope's `/v1/account`: the platform's is its `/v1/accounts/{id}`; a live
        // connected account's is its state.
        let own = |scope: Option<(&'static str, String)>| {
            let m = &m;
            async move {
                let mut headers = vec![("Stripe-Version", v.as_str().to_owned())];
                headers.extend(scope);
                let headers: Vec<(&str, &str)> =
                    headers.iter().map(|(h, x)| (*h, x.as_str())).collect();
                let r = get_with(m, "/v1/account", &headers).await;
                assert_eq!(r.status(), 200);
                json(r).await
            }
        };
        let platform = own(None).await;
        assert_eq!(platform["id"], m.platform().as_str());
        let path = format!("/v1/accounts/{}", m.platform().as_str());
        let r = get_with(&m, &path, &[("Stripe-Version", v.as_str())]).await;
        assert_eq!(json(r).await, platform, "/v1/account is {path}");
        for (key, s) in state.iter().filter(|(k, _)| k.ty == ObjectType::Account) {
            if let TruthState::Live(x) = s {
                let id = key.id.clone();
                assert_eq!(&own(Some(("Stripe-Account", id.clone()))).await, x);
                assert_eq!(&own(Some(("Stripe-Context", id))).await, x);
            }
        }
    }
    assert!(by_context > 0, "nothing read by Stripe-Context");
    assert_eq!(
        types,
        BTreeSet::from([
            ObjectType::Customer,
            ObjectType::Product,
            ObjectType::Price,
            ObjectType::Subscription,
            ObjectType::SubscriptionItem,
            ObjectType::PaymentIntent,
            ObjectType::Charge,
            ObjectType::Refund,
            ObjectType::PaymentMethod,
            ObjectType::Invoice,
            ObjectType::InvoiceItem,
            ObjectType::InvoiceLineItem,
            ObjectType::InvoicePayment,
            ObjectType::CheckoutSession,
            ObjectType::Account,
        ])
    );
    assert_eq!(scopes_seen.len(), 4, "{scopes_seen:?}");
    assert!(deleted > 0, "the run deleted nothing");
    assert!(lines_compared > 0);
    let missing = key(&m, ObjectType::Customer, "cus_nothing");
    assert_eq!(m.object(ApiVersion::Endive, &missing), None);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn truth_log_states_are_rendered_at_the_asked_version() {
    let m = mock(config()).await;
    let start = m.now();
    let id = create_customer(&m);
    let path = format!("/v1/customers/{id}");
    let created = bodies(&m, &path).await;
    m.step(Duration::from_secs(10)).await.unwrap();
    rename_customer(&m, &id, "Ada");
    let updated = bodies(&m, &path).await;
    delete_customer(&m, &id);
    // The versions render a customer differently.
    assert_ne!(created[&ApiVersion::Acacia], created[&ApiVersion::Dahlia]);

    let k = key(&m, ObjectType::Customer, &id);
    let mut event_ids: Option<Vec<Vec<String>>> = None;
    for v in ApiVersion::ALL {
        let log = whole_log(&m, v);
        assert_eq!(log.len(), 3, "{log:?}");
        let seqs: Vec<u64> = log.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, [1, 2, 3]);
        let kinds: Vec<ChangeKind> = log.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [
                ChangeKind::Created,
                ChangeKind::Updated,
                ChangeKind::Deleted
            ]
        );
        let versions: Vec<u64> = log.iter().map(|e| e.version).collect();
        assert_eq!(versions, [1, 2, 3]);
        assert!(log.iter().all(|e| e.key == k));
        assert_eq!(log[0].at, start);
        assert_eq!(log[1].at, start.plus(Duration::from_secs(10)));
        let flows: Vec<&str> = log.iter().map(|e| e.cause.flow).collect();
        assert_eq!(
            flows,
            ["create_customer", "update_customer", "delete_customer"]
        );
        assert_eq!(log[0].state, TruthState::Live(created[&v].clone()));
        assert_eq!(log[1].state, TruthState::Live(updated[&v].clone()));
        assert_eq!(log[2].state, TruthState::Deleted);
        // One snapshot event per write, the same at every version.
        let ids: Vec<Vec<String>> = log.iter().map(|e| e.events.clone()).collect();
        for e in &ids {
            assert_eq!(e.len(), 1, "{ids:?}");
            let suffix = e[0].strip_prefix("evt_").expect("evt_ prefix");
            assert_eq!(suffix.len(), 24, "{}", e[0]);
            assert!(
                suffix.bytes().all(|b| b.is_ascii_alphanumeric()),
                "{}",
                e[0]
            );
        }
        let distinct: BTreeSet<&String> = ids.iter().flatten().collect();
        assert_eq!(distinct.len(), 3);
        match &event_ids {
            None => event_ids = Some(ids),
            Some(first) => assert_eq!(first, &ids),
        }

        // `a..b` holds the entries with `seq` in `a + 1..=b`, cut to the log.
        let seqs = |r: std::ops::Range<u64>| -> Vec<u64> {
            m.truth_log(v, r).iter().map(|e| e.seq).collect()
        };
        assert_eq!(seqs(1..2), [2]);
        assert_eq!(seqs(2..100), [3]);
        assert_eq!(seqs(5..9), Vec::<u64>::new());
        // A start past the end is empty, not a panic.
        let backwards = std::ops::Range { start: 2, end: 1 };
        assert_eq!(seqs(backwards), Vec::<u64>::new());
    }
}

#[tokio::test]
async fn subscribe_sends_snapshot_then_synced_then_changes() {
    let m = mock(config()).await;
    let a = create_customer(&m);
    let b = create_customer(&m);
    let product = create_product(&m, "Thing");
    delete_customer(&m, &b);

    let v = ApiVersion::Dahlia;
    let mut s = m.subscribe(v, SubscribeFilter::default());
    let snap = snapshot(&mut s);
    let want: Vec<(ObjectKey, TruthState)> = m.state(v).into_iter().collect();
    let got: Vec<(ObjectKey, TruthState)> = snap
        .iter()
        .map(|e| (e.key.clone(), e.state.clone()))
        .collect();
    assert_eq!(got, want);
    assert_eq!(got.len(), 3);
    assert!(got.contains(&(key(&m, ObjectType::Customer, &b), TruthState::Deleted)));
    // Each snapshot entry is the object's latest entry.
    let log = whole_log(&m, v);
    for e in &snap {
        let latest = log.iter().rfind(|l| l.key == e.key).unwrap();
        assert_eq!(e, latest);
    }
    assert!(
        snap.iter()
            .any(|e| e.key == key(&m, ObjectType::Product, &product))
    );
    // Nothing more until the world changes.
    assert_eq!(ready(&mut s), Vec::new());

    let before = log.len() as u64;
    rename_customer(&m, &a, "Ada");
    let c = create_customer(&m);
    let live = updates(&mut s);
    assert_eq!(live, m.truth_log(v, before..before + 2));
    assert_eq!(live[0].key, key(&m, ObjectType::Customer, &a));
    assert_eq!(live[0].kind, ChangeKind::Updated);
    assert_eq!(live[0].version, 2);
    assert_eq!(live[1].key, key(&m, ObjectType::Customer, &c));
    assert_eq!(live[1].kind, ChangeKind::Created);
    assert_eq!(ready(&mut s), Vec::new());
}

#[tokio::test]
async fn snapshot_and_changes_cover_the_log_without_gap_or_duplicate() {
    let m = mock(busy_config()).await;
    m.step(Duration::from_secs(3600)).await.unwrap();
    let v = ApiVersion::Endive;
    let mut s = m.subscribe(v, SubscribeFilter::default());
    let snap = snapshot(&mut s);
    let synced_at = whole_log(&m, v).len() as u64;
    assert!(synced_at > 0);
    assert_eq!(snap.len(), m.state(v).len());
    m.step(Duration::from_secs(3600)).await.unwrap();
    let live = updates(&mut s);
    let log = whole_log(&m, v);
    assert!(
        log.len() as u64 > synced_at,
        "the second hour wrote nothing"
    );
    assert_eq!(live, log[synced_at as usize..]);
}

#[tokio::test]
async fn filter_by_type_and_scope() {
    let m = mock(config()).await;
    create_customer(&m);
    let p1 = create_product(&m, "One");
    let other = AccountId::parse("acct_1Other0000000000").unwrap();
    let v = ApiVersion::Endive;

    let mut products = m.subscribe(
        v,
        SubscribeFilter {
            types: Some(vec![ObjectType::Product]),
            scopes: None,
        },
    );
    let mut platform = m.subscribe(
        v,
        SubscribeFilter {
            types: None,
            scopes: Some(vec![m.platform()]),
        },
    );
    let mut elsewhere = m.subscribe(
        v,
        SubscribeFilter {
            types: None,
            scopes: Some(vec![other]),
        },
    );
    let mut no_types = m.subscribe(
        v,
        SubscribeFilter {
            types: Some(vec![]),
            scopes: None,
        },
    );

    let ids = |entries: &[TruthEntry]| -> Vec<String> {
        entries.iter().map(|e| e.key.id.clone()).collect()
    };
    assert_eq!(ids(&snapshot(&mut products)), std::slice::from_ref(&p1));
    assert_eq!(snapshot(&mut platform).len(), 2);
    assert!(snapshot(&mut elsewhere).is_empty());
    assert!(snapshot(&mut no_types).is_empty());

    let c2 = create_customer(&m);
    let p2 = create_product(&m, "Two");
    assert_eq!(ids(&updates(&mut products)), std::slice::from_ref(&p2));
    assert_eq!(ids(&updates(&mut platform)), [c2, p2]);
    assert!(updates(&mut elsewhere).is_empty());
    assert!(updates(&mut no_types).is_empty());
}

#[tokio::test]
async fn slow_subscriber_is_told_it_lagged() {
    let m = mock(config()).await;
    let v = ApiVersion::Endive;
    let mut slow = m.subscribe(v, SubscribeFilter::default());
    let mut products = m.subscribe(
        v,
        SubscribeFilter {
            types: Some(vec![ObjectType::Product]),
            scopes: None,
        },
    );
    for _ in 0..2_000 {
        create_customer(&m);
    }
    let p = create_product(&m, "After");

    assert!(snapshot(&mut slow).is_empty());
    let items = ready(&mut slow);
    assert_eq!(items.len(), 1024 + 2, "1024 updates, Lagged, the end");
    assert!(
        items[..1024]
            .iter()
            .all(|i| matches!(i, Some(SubscriptionItem::Update(_))))
    );
    let seqs: Vec<u64> = items[..1024]
        .iter()
        .map(|i| match i {
            Some(SubscriptionItem::Update(e)) => e.seq,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(seqs, (1..=1024).collect::<Vec<u64>>());
    assert_eq!(items[1024], Some(SubscriptionItem::Lagged));
    assert_eq!(items[1025], None);

    // The other subscriber did not lag.
    assert!(snapshot(&mut products).is_empty());
    let got = updates(&mut products);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].key.id, p);

    // A new subscription starts from a fresh snapshot.
    let mut again = m.subscribe(v, SubscribeFilter::default());
    assert_eq!(snapshot(&mut again).len(), 2_001);
}

/// The seam of `subscribe`: an entry is the rendering of its own object at that entry, and
/// an object embedding a changed one gets no entry of its own. After a price update a
/// subscription (which embeds the price in its items) sends nothing, while its body in
/// `state(v)` carries the new price: a verifier accumulating `subscribe` messages holds a
/// stale embedded price and must compare against `state(v)`.
#[tokio::test]
async fn an_embedded_change_sends_no_entry_for_the_embedding_object() {
    let m = mock(config()).await;
    let customer = create_customer(&m);
    let product = create_product(&m, "Plan");
    let created = |flow: Flow, ty: ObjectType| {
        m.run(&m.platform(), flow)
            .expect("flow runs")
            .created
            .iter()
            .find(|k| k.ty == ty)
            .expect("created")
            .id
            .clone()
    };
    let price = created(
        Flow::CreatePrice {
            product,
            unit_amount: 900,
            currency: "usd".into(),
            recurring: Some(ductkit_stripe_world::Recurring {
                interval: ductkit_stripe_world::Interval::Month,
                interval_count: 1,
            }),
        },
        ObjectType::Price,
    );
    let sub = created(
        Flow::StartSubscription {
            customer,
            items: vec![(price.clone(), 1)],
            fail: Some(false),
        },
        ObjectType::Subscription,
    );
    // Let the subscription's follow-ups (fill-ins, the first invoice's payment) run out.
    m.step(Duration::from_secs(3600)).await.unwrap();

    let v = ApiVersion::Endive;
    let sub_key = key(&m, ObjectType::Subscription, &sub);
    let embedded_nickname = |m: &MockStripe| match m.state(v).remove(&sub_key) {
        Some(TruthState::Live(s)) => s["items"]["data"][0]["price"]["nickname"].clone(),
        other => panic!("the subscription is not live: {other:?}"),
    };
    let mut s = m.subscribe(v, SubscribeFilter::default());
    let snap = snapshot(&mut s);
    let held = snap
        .iter()
        .find(|e| e.key == sub_key)
        .expect("the subscription in the snapshot")
        .state
        .clone();
    let TruthState::Live(held) = held else {
        panic!("the subscription is deleted")
    };
    assert_eq!(held["items"]["data"][0]["price"]["id"], price.as_str());
    assert_eq!(held["items"]["data"][0]["price"]["nickname"], Value::Null);
    assert_eq!(ready(&mut s), Vec::new());

    m.run(
        &m.platform(),
        Flow::UpdatePrice {
            id: price.clone(),
            nickname: "Monthly".into(),
        },
    )
    .expect("price updated");

    let live = updates(&mut s);
    assert!(
        live.iter()
            .any(|e| e.key == key(&m, ObjectType::Price, &price)),
        "the price's own entry arrives: {live:?}"
    );
    assert!(
        live.iter()
            .all(|e| e.key.ty != ObjectType::Subscription
                && e.key.ty != ObjectType::SubscriptionItem),
        "no subscription or item entry for the price change: {live:?}"
    );
    // The subscription's latest state embeds the updated price; the held message does not.
    assert_eq!(embedded_nickname(&m), "Monthly");
    assert_ne!(
        embedded_nickname(&m),
        held["items"]["data"][0]["price"]["nickname"]
    );
}
