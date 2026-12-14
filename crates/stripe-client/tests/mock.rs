//! The client against the Stripe mock, over HTTP (design section 12): each resource at each
//! version, complete lists, the list errors of section 8.1 as the mock calibrated them,
//! connected accounts, and a backfill under the mock's rate-limit fault.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use common::*;
use ductkit_stripe_client::{
    Account, AccountId, ApiVersion, ClientError, ClientEvent, Fetched, ListParams, Object,
    Resource, Scope, ScopedClient, StripeClient, Work,
};
use ductkit_stripe_mock::{
    CheckoutMode, Config, Flow, Interval, InvoiceOutcome, MockStripe, ObjectKey, ObjectType,
    RateLimit, Recurring,
};
use futures_util::StreamExt;
use serde_json::Value;

const DAY_AND_A_MINUTE: std::time::Duration = std::time::Duration::from_secs(86_400 + 60);

async fn mock() -> MockStripe {
    let mut c = Config::new(7, ApiVersion::Endive);
    // With silent changes off, a payment attaches its card to the customer.
    c.silent_changes = false;
    MockStripe::start(c).await.expect("the mock starts")
}

fn run_in(m: &MockStripe, scope: &ductkit_stripe_mock::AccountId, flow: Flow) -> Vec<ObjectKey> {
    m.run(scope, flow).expect("the flow runs").created
}

fn run(m: &MockStripe, flow: Flow) -> Vec<ObjectKey> {
    run_in(m, &m.platform(), flow)
}

fn all_of(created: &[ObjectKey], ty: ObjectType) -> Vec<String> {
    created
        .iter()
        .filter(|k| k.ty == ty)
        .map(|k| k.id.clone())
        .collect()
}

fn one(created: &[ObjectKey], ty: ObjectType) -> String {
    let ids = all_of(created, ty);
    assert_eq!(ids.len(), 1, "{ty:?}: {created:?}");
    ids[0].clone()
}

fn customer(m: &MockStripe) -> String {
    one(
        &run(
            m,
            Flow::CreateCustomer {
                email: Some("a@example.com".into()),
                name: Some("A".into()),
            },
        ),
        ObjectType::Customer,
    )
}

fn product(m: &MockStripe) -> String {
    one(
        &run(
            m,
            Flow::CreateProduct {
                name: "Hours".into(),
            },
        ),
        ObjectType::Product,
    )
}

fn price(m: &MockStripe, product: &str, recurring: bool) -> String {
    let recurring = recurring.then_some(Recurring {
        interval: Interval::Month,
        interval_count: 1,
    });
    one(
        &run(
            m,
            Flow::CreatePrice {
                product: product.into(),
                unit_amount: 100,
                currency: "usd".into(),
                recurring,
            },
        ),
        ObjectType::Price,
    )
}

fn pay(m: &MockStripe, customer: &str) -> Vec<ObjectKey> {
    run(
        m,
        Flow::OneOffPayment {
            customer: Some(customer.into()),
            amount: 500,
            currency: "usd".into(),
            fail: Some(false),
        },
    )
}

fn invoice(
    m: &MockStripe,
    customer: &str,
    price: &str,
    lines: usize,
    outcome: InvoiceOutcome,
) -> Vec<ObjectKey> {
    run(
        m,
        Flow::OneOffInvoice {
            customer: customer.into(),
            lines: vec![(price.into(), 1); lines],
            outcome: Some(outcome),
        },
    )
}

/// The client at a version, for the mock.
fn client_for(m: &MockStripe, v: ApiVersion, events: &Events) -> StripeClient {
    client_at(Http::new(m.api_url()), events, v)
}

fn scoped(m: &MockStripe, v: ApiVersion, scope: Scope) -> ScopedClient {
    client_for(m, v, &Events::default()).scope(scope)
}

fn fetch() -> Scope {
    Scope::new(Work::EntityFetch)
}

fn ids(list: &Value) -> Vec<String> {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap().to_owned())
        .collect()
}

async fn found(s: &ScopedClient, r: Resource, id: &str) -> Object {
    match s.retrieve(r, id).await {
        Ok(Fetched::Found(o)) => o,
        other => panic!("{r:?} {id}: {other:?}"),
    }
}

/// A world with one object or more of each resource.
struct World {
    ids: Vec<(Resource, String)>,
    /// The customer of the payment and its card.
    payer: String,
}

async fn world(m: &MockStripe) -> World {
    // The first payment of a new customer attaches a new card to it.
    let payer = customer(m);
    let paid = pay(m, &payer);
    let cus = customer(m);
    let prod = product(m);
    let one_time = price(m, &prod, false);
    let one_time_id = one_time.clone();
    let monthly = price(m, &prod, true);
    let sub = run(
        m,
        Flow::StartSubscription {
            customer: cus.clone(),
            items: vec![(monthly, 1)],
            fail: Some(false),
        },
    );
    let inv = invoice(m, &cus, &one_time, 3, InvoiceOutcome::Paid);
    let item = run(
        m,
        Flow::CreateInvoiceItem {
            customer: cus.clone(),
            price: one_time,
            quantity: 1,
        },
    );
    let charge = one(&paid, ObjectType::Charge);
    let refund = run(
        m,
        Flow::Refund {
            charge: charge.clone(),
            amount: None,
        },
    );
    // The flow reports no created keys for the session: the tests find it with a list.
    run(
        m,
        Flow::Checkout {
            customer: cus.clone(),
            mode: Some(CheckoutMode::Payment),
            completes: Some(false),
        },
    );
    // With silent changes off, the session is written when it expires, a day later.
    m.step(DAY_AND_A_MINUTE).await.unwrap();
    let connected = m.connect_account().unwrap().as_str().to_owned();
    let ids = vec![
        (Resource::Customer, cus),
        (Resource::Product, prod),
        (Resource::Price, one_time_id),
        (Resource::Subscription, one(&sub, ObjectType::Subscription)),
        (
            Resource::SubscriptionItem,
            one(&sub, ObjectType::SubscriptionItem),
        ),
        (Resource::Invoice, one(&inv, ObjectType::Invoice)),
        (Resource::InvoiceItem, one(&item, ObjectType::InvoiceItem)),
        (
            Resource::InvoicePayment,
            all_of(&sub, ObjectType::InvoicePayment)
                .first()
                .cloned()
                .unwrap_or_default(),
        ),
        (
            Resource::PaymentIntent,
            one(&paid, ObjectType::PaymentIntent),
        ),
        (Resource::Charge, charge),
        (Resource::Refund, one(&refund, ObjectType::Refund)),
        (
            Resource::PaymentMethod,
            one(&paid, ObjectType::PaymentMethod),
        ),
        (Resource::Account, connected.clone()),
    ];
    World { ids, payer }
}

/// The parameters that each resource needs for a list.
fn params_for(r: Resource, w: &World) -> ListParams {
    let id = |res: Resource| w.ids.iter().find(|(x, _)| *x == res).unwrap().1.clone();
    match r {
        Resource::SubscriptionItem => {
            ListParams::new().filter("subscription", id(Resource::Subscription))
        }
        Resource::PaymentMethod => ListParams::new().parent(w.payer.clone()),
        _ => ListParams::new(),
    }
}

#[tokio::test]
async fn each_resource_lists_and_retrieves_at_each_version_that_has_it() {
    let m = mock().await;
    let w = world(&m).await;
    for v in ApiVersion::ALL {
        let s = scoped(&m, v, fetch());
        for r in Resource::ALL {
            let spec = r.spec();
            if !spec.has_version(v) {
                let e = s.list(r, &ListParams::new()).await.unwrap_err();
                assert!(
                    matches!(e, ClientError::NotAvailable { .. }),
                    "{r:?} at {v:?}: {e:?}"
                );
                continue;
            }
            let page = s
                .list(r, &params_for(r, &w))
                .await
                .unwrap_or_else(|e| panic!("{r:?} at {v:?}: {e}"));
            assert!(!page.objects.is_empty(), "{r:?} at {v:?}: an empty list");
            for o in &page.objects {
                assert_eq!(o.object, spec.object);
            }
            let id = match r {
                Resource::Event | Resource::CheckoutSession => page.objects[0].id.clone(),
                _ => w.ids.iter().find(|(x, _)| *x == r).unwrap().1.clone(),
            };
            let o = found(&s, r, &id).await;
            assert_eq!(o.id, id);
            assert_eq!(o.object, spec.object);
            assert!(
                page.objects.iter().any(|p| p.id == id) || r == Resource::Account,
                "{r:?}: {id} not in the first page"
            );
        }
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn an_unavailable_resource_is_refused_before_the_mock() {
    let m = mock().await;
    let s = scoped(&m, ApiVersion::Acacia, fetch());
    let e = s
        .retrieve(Resource::InvoicePayment, "inpay_1")
        .await
        .unwrap_err();
    assert!(matches!(e, ClientError::NotAvailable { .. }), "{e:?}");
    let acct = m.connect_account().unwrap().as_str().to_owned();
    let c = scoped(
        &m,
        ApiVersion::Endive,
        fetch().on(Account::Connected(AccountId::new(acct).unwrap())),
    );
    let e = c
        .list(Resource::Account, &ListParams::new())
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            ClientError::NotAvailable {
                resource: Resource::Account,
                ..
            }
        ),
        "{e:?}"
    );
}

#[tokio::test]
async fn an_invoice_with_more_than_10_lines_has_all_of_them() {
    let m = mock().await;
    let cus = customer(&m);
    let p = price(&m, &product(&m), false);
    for n in [11, 120] {
        let created = invoice(&m, &cus, &p, n, InvoiceOutcome::Paid);
        let inv = one(&created, ObjectType::Invoice);
        let mut want = all_of(&created, ObjectType::InvoiceLineItem);
        want.reverse();
        assert_eq!(want.len(), n);
        for v in ApiVersion::ALL {
            let s = scoped(&m, v, fetch());
            let o = found(&s, Resource::Invoice, &inv).await;
            assert_eq!(ids(&o.json["lines"]), want, "{v:?}");
            assert_eq!(o.json["lines"]["has_more"], false);
            let page = s
                .list(
                    Resource::Invoice,
                    &ListParams::new().filter("customer", cus.as_str()).limit(1),
                )
                .await
                .unwrap();
            assert_eq!(page.objects[0].id, inv);
            assert_eq!(ids(&page.objects[0].json["lines"]), want);
            assert_eq!(page.objects[0].json["lines"]["has_more"], false);
        }
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn the_includable_lists_are_there_and_complete() {
    let m = mock().await;
    let cus = customer(&m);
    let prod = product(&m);
    let monthly = price(&m, &prod, true);
    // A checkout in payment mode needs an active one-time price.
    price(&m, &prod, false);
    let sub = run(
        &m,
        Flow::StartSubscription {
            customer: cus.clone(),
            items: vec![(monthly, 1)],
            fail: Some(false),
        },
    );
    let inv = one(&sub, ObjectType::Invoice);
    let paid = pay(&m, &cus);
    let charge = one(&paid, ObjectType::Charge);
    let pi = one(&paid, ObjectType::PaymentIntent);
    let mut refunds = Vec::new();
    for _ in 0..3 {
        refunds.extend(all_of(
            &run(
                &m,
                Flow::Refund {
                    charge: charge.clone(),
                    amount: Some(10),
                },
            ),
            ObjectType::Refund,
        ));
    }
    run(
        &m,
        Flow::Checkout {
            customer: cus.clone(),
            mode: Some(CheckoutMode::Payment),
            completes: Some(false),
        },
    );
    // With silent changes off, the session is written when it expires, a day later.
    m.step(DAY_AND_A_MINUTE).await.unwrap();
    for v in ApiVersion::ALL {
        let s = scoped(&m, v, fetch());
        // charge.refunds: newest first.
        let o = found(&s, Resource::Charge, &charge).await;
        let mut want = refunds.clone();
        want.reverse();
        assert_eq!(ids(&o.json["refunds"]), want, "{v:?}");
        let page = s
            .list(
                Resource::Charge,
                &ListParams::new().filter("customer", cus.as_str()),
            )
            .await
            .unwrap();
        let c = page.objects.iter().find(|o| o.id == charge).unwrap();
        assert_eq!(ids(&c.json["refunds"]), want);
        // invoice.payments, at dahlia and endive only.
        let o = found(&s, Resource::Invoice, &inv).await;
        let payments = all_of(&sub, ObjectType::InvoicePayment);
        if v == ApiVersion::Acacia {
            assert!(o.json.get("payments").is_none());
        } else {
            assert_eq!(ids(&o.json["payments"]), payments);
            assert_eq!(
                o.json["payments"]["url"],
                format!("/v1/invoice_payments?invoice={inv}")
            );
        }
        // The line items of a checkout session.
        let page = s
            .list(Resource::CheckoutSession, &ListParams::new())
            .await
            .unwrap();
        assert_eq!(page.objects.len(), 1);
        let o = found(&s, Resource::CheckoutSession, &page.objects[0].id).await;
        assert_eq!(o.json["line_items"]["object"], "list");
        assert_eq!(o.json["line_items"]["data"].as_array().unwrap().len(), 1);
        let page = s
            .list(Resource::CheckoutSession, &ListParams::new())
            .await
            .unwrap();
        assert_eq!(page.objects[0].json["line_items"]["object"], "list");
        // A customer's tax_ids, and a payment intent's line items from dahlia: empty lists.
        let o = found(&s, Resource::Customer, &cus).await;
        assert_eq!(o.json["tax_ids"]["data"], Value::Array(vec![]));
        assert_eq!(o.json["tax_ids"]["has_more"], false);
        let page = s
            .list(Resource::Customer, &ListParams::new())
            .await
            .unwrap();
        assert_eq!(page.objects[0].json["tax_ids"]["object"], "list");
        let o = found(&s, Resource::PaymentIntent, &pi).await;
        let items = &o.json["amount_details"]["line_items"];
        if v == ApiVersion::Acacia {
            assert!(items.is_null(), "{items}");
        } else {
            assert_eq!(items["data"], Value::Array(vec![]));
            assert_eq!(
                items["url"],
                format!("/v1/payment_intents/{pi}/amount_details_line_items")
            );
            let page = s
                .list(Resource::PaymentIntent, &ListParams::new())
                .await
                .unwrap();
            assert_eq!(
                page.objects[0].json["amount_details"]["line_items"]["object"],
                "list"
            );
        }
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn a_deleted_customer_is_a_stub_and_a_deleted_product_is_not_found() {
    let m = mock().await;
    let cus = customer(&m);
    run(&m, Flow::DeleteCustomer { id: cus.clone() });
    let prod = product(&m);
    run(&m, Flow::DeleteProduct { id: prod.clone() });
    let s = scoped(&m, ApiVersion::Endive, fetch());
    match s.retrieve(Resource::Customer, &cus).await.unwrap() {
        Fetched::Deleted(o) => assert_eq!(o.id, cus),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        s.retrieve(Resource::Product, &prod).await.unwrap(),
        Fetched::NotFound
    );
    assert_eq!(
        s.retrieve(Resource::Invoice, "in_NotARealId0000")
            .await
            .unwrap(),
        Fetched::NotFound
    );
}

fn no_backoff(client: &StripeClient, scope: &Scope) {
    let snap = client.snapshot();
    let node = snap.node(scope.path().as_str()).unwrap();
    assert!(node.backoff_until.is_none(), "{node:?}");
}

#[tokio::test]
async fn the_payment_methods_of_a_deleted_customer_give_parent_not_found() {
    let m = mock().await;
    let cus = customer(&m);
    let card = one(&pay(&m, &cus), ObjectType::PaymentMethod);
    run(&m, Flow::DeleteCustomer { id: cus.clone() });
    let client = client_for(&m, ApiVersion::Endive, &Events::default());
    let scope = Scope::new(Work::Sweep(Resource::PaymentMethod));
    let s = client.scope(scope.clone());
    let parent = |e: ClientError| match e {
        ClientError::ParentNotFound {
            resource,
            param,
            id,
        } => {
            assert_eq!(resource, Resource::PaymentMethod);
            assert_eq!(param, "customer");
            assert_eq!(id, cus);
        }
        other => panic!("{other:?}"),
    };
    parent(
        s.list(
            Resource::PaymentMethod,
            &ListParams::new().parent(cus.as_str()),
        )
        .await
        .unwrap_err(),
    );
    // With a cursor that names a payment method: the parent.
    parent(
        s.list(
            Resource::PaymentMethod,
            &ListParams::new().parent(cus.as_str()).after(card.as_str()),
        )
        .await
        .unwrap_err(),
    );
    // With a cursor that names nothing: the cursor first, then, with no cursor, the parent.
    let e = s
        .list(
            Resource::PaymentMethod,
            &ListParams::new()
                .parent(cus.as_str())
                .after("pm_NotARealId0000"),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, ClientError::CursorNotFound { .. }), "{e:?}");
    parent(
        s.list(
            Resource::PaymentMethod,
            &ListParams::new().parent(cus.as_str()),
        )
        .await
        .unwrap_err(),
    );
    no_backoff(&client, &scope);
}

#[tokio::test]
async fn a_cursor_that_the_list_does_not_accept_gives_cursor_not_found() {
    let m = mock().await;
    let cus = customer(&m);
    let prod = product(&m);
    let monthly = price(&m, &prod, true);
    let monthly2 = price(&m, &prod, true);
    let s1 = run(
        &m,
        Flow::StartSubscription {
            customer: cus.clone(),
            items: vec![(monthly, 1)],
            fail: Some(false),
        },
    );
    let s2 = run(
        &m,
        Flow::StartSubscription {
            customer: cus.clone(),
            items: vec![(monthly2, 1)],
            fail: Some(false),
        },
    );
    let client = client_for(&m, ApiVersion::Endive, &Events::default());
    let scope = Scope::new(Work::Backfill(Resource::Customer));
    let s = client.scope(scope.clone());
    let cases = [
        (
            Resource::Customer,
            ListParams::new().after("cus_NotARealId0000"),
        ),
        (
            Resource::InvoicePayment,
            ListParams::new().after("inpay_NotARealId0000"),
        ),
        (
            Resource::SubscriptionItem,
            ListParams::new()
                .filter("subscription", one(&s1, ObjectType::Subscription))
                .after(one(&s2, ObjectType::SubscriptionItem)),
        ),
    ];
    for (r, params) in cases {
        let e = s.list(r, &params).await.unwrap_err();
        match e {
            ClientError::CursorNotFound { resource, cursor } => {
                assert_eq!(resource, r);
                assert_eq!(Some(cursor), params.cursor);
            }
            other => panic!("{r:?}: {other:?}"),
        }
    }
    no_backoff(&client, &scope);
}

#[tokio::test]
async fn a_cursor_that_is_a_position_continues_the_list() {
    let m = mock().await;
    let cus = customer(&m);
    let other = customer(&m);
    // A card detached between two pages, and a card of another customer. The first payment of
    // a customer with no card attaches a new card.
    let first = one(&pay(&m, &cus), ObjectType::PaymentMethod);
    run(&m, Flow::DetachPaymentMethod { id: first.clone() });
    let second = one(&pay(&m, &cus), ObjectType::PaymentMethod);
    let foreign = one(&pay(&m, &other), ObjectType::PaymentMethod);
    let p = price(&m, &product(&m), false);
    let kept = one(
        &invoice(&m, &cus, &p, 1, InvoiceOutcome::Paid),
        ObjectType::Invoice,
    );
    let deleted = one(
        &invoice(&m, &cus, &p, 1, InvoiceOutcome::DeletedDraft),
        ObjectType::Invoice,
    );
    let s = scoped(&m, ApiVersion::Endive, fetch());
    // A deleted invoice as the cursor.
    let page = s
        .list(
            Resource::Invoice,
            &ListParams::new().after(deleted.as_str()),
        )
        .await
        .unwrap();
    assert!(
        page.objects.iter().any(|o| o.id == kept),
        "{:?}",
        page.objects
    );
    for cursor in [first, foreign] {
        let page = s
            .list(
                Resource::PaymentMethod,
                &ListParams::new()
                    .parent(cus.as_str())
                    .before(cursor.as_str()),
            )
            .await;
        let page2 = s
            .list(
                Resource::PaymentMethod,
                &ListParams::new()
                    .parent(cus.as_str())
                    .after(cursor.as_str()),
            )
            .await;
        let all: Vec<String> = page
            .unwrap()
            .objects
            .into_iter()
            .chain(page2.unwrap().objects)
            .map(|o| o.id)
            .collect();
        assert_eq!(all, std::slice::from_ref(&second), "{cursor}");
    }
}

#[tokio::test]
async fn a_parent_or_filter_that_does_not_exist_gives_parent_not_found() {
    let m = mock().await;
    let cus = customer(&m);
    let client = client_for(&m, ApiVersion::Endive, &Events::default());
    let scope = Scope::new(Work::Sweep(Resource::Invoice));
    let s = client.scope(scope.clone());
    let cases: Vec<(Resource, ListParams, &str, &str)> = vec![
        (
            Resource::SubscriptionItem,
            ListParams::new().filter("subscription", "sub_NotARealId0000"),
            "subscription",
            "sub_NotARealId0000",
        ),
        (
            Resource::Refund,
            ListParams::new().filter("charge", "ch_NotARealId0000"),
            "charge",
            "ch_NotARealId0000",
        ),
        (
            Resource::Invoice,
            ListParams::new().filter("subscription", "sub_NotARealId0000"),
            "subscription",
            "sub_NotARealId0000",
        ),
        (
            Resource::Invoice,
            ListParams::new()
                .filter("customer", cus.as_str())
                .filter("subscription", "sub_NotARealId0000"),
            "subscription",
            "sub_NotARealId0000",
        ),
        // The list names the parent before the cursor (T.23).
        (
            Resource::SubscriptionItem,
            ListParams::new()
                .filter("subscription", "sub_NotARealId0000")
                .after("si_NotARealId0000"),
            "subscription",
            "sub_NotARealId0000",
        ),
    ];
    for (r, params, want_param, want_id) in cases {
        match s.list(r, &params).await.unwrap_err() {
            ClientError::ParentNotFound {
                resource,
                param,
                id,
            } => {
                assert_eq!(
                    (resource, param.as_str(), id.as_str()),
                    (r, want_param, want_id)
                );
            }
            other => panic!("{r:?} {params:?}: {other:?}"),
        }
    }
    no_backoff(&client, &scope);
}

#[tokio::test]
async fn a_deleted_object_as_a_filter_is_a_list_or_parent_not_found_as_calibrated() {
    let m = mock().await;
    let cus = customer(&m);
    let p = price(&m, &product(&m), false);
    let inv = one(
        &invoice(&m, &cus, &p, 1, InvoiceOutcome::Paid),
        ObjectType::Invoice,
    );
    run(&m, Flow::DeleteCustomer { id: cus.clone() });
    let s = scoped(&m, ApiVersion::Endive, fetch());
    let page = s
        .list(
            Resource::Invoice,
            &ListParams::new().filter("customer", cus.as_str()),
        )
        .await
        .unwrap();
    assert_eq!(
        page.objects
            .iter()
            .map(|o| o.id.clone())
            .collect::<Vec<_>>(),
        [inv]
    );
    // A deleted product as prices?product= (T.27).
    let prod = product(&m);
    run(&m, Flow::DeleteProduct { id: prod.clone() });
    match s
        .list(
            Resource::Price,
            &ListParams::new().filter("product", prod.as_str()),
        )
        .await
        .unwrap_err()
    {
        ClientError::ParentNotFound { param, id, .. } => {
            assert_eq!((param.as_str(), id.as_str()), ("product", prod.as_str()))
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn own_account_reads_the_account_of_the_scope() {
    let m = mock().await;
    let acct = m.connect_account().unwrap().as_str().to_owned();
    let client = client_for(&m, ApiVersion::Endive, &Events::default());
    let o = client.scope(fetch()).own_account().await.unwrap();
    assert_eq!(o.id, m.platform().as_str().to_owned());
    let connected = Account::Connected(AccountId::new(acct.as_str()).unwrap());
    let o = client
        .scope(fetch().on(connected))
        .own_account()
        .await
        .unwrap();
    assert_eq!(o.id, acct);
    assert_eq!(o.json["external_accounts"]["has_more"], false);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn a_connected_scope_reads_the_objects_of_its_account() {
    let m = mock().await;
    let acct = m.connect_account().unwrap();
    let theirs = one(
        &run_in(
            &m,
            &acct,
            Flow::CreateCustomer {
                email: None,
                name: None,
            },
        ),
        ObjectType::Customer,
    );
    let ours = customer(&m);
    let client = client_for(&m, ApiVersion::Endive, &Events::default());
    let connected = Account::Connected(AccountId::new(acct.as_str()).unwrap());
    let c = client.scope(Scope::new(Work::Backfill(Resource::Customer)).on(connected));
    let page = c
        .list(Resource::Customer, &ListParams::new())
        .await
        .unwrap();
    let listed: Vec<String> = page.objects.into_iter().map(|o| o.id).collect();
    assert_eq!(listed, std::slice::from_ref(&theirs));
    found(&c, Resource::Customer, &theirs).await;
    let p = client
        .scope(fetch())
        .list(Resource::Customer, &ListParams::new())
        .await
        .unwrap();
    assert_eq!(
        p.objects.into_iter().map(|o| o.id).collect::<Vec<_>>(),
        [ours]
    );
}

#[tokio::test]
async fn a_disconnected_account_gives_account_invalid() {
    let m = mock().await;
    let acct = m.connect_account().unwrap();
    m.disconnect_account(&acct).unwrap();
    let events = Events::default();
    let client = client_for(&m, ApiVersion::Endive, &events);
    let id = AccountId::new(acct.as_str()).unwrap();
    let scope = Scope::new(Work::Sweep(Resource::Customer)).on(Account::Connected(id.clone()));
    let e = client
        .scope(scope)
        .list(Resource::Customer, &ListParams::new())
        .await
        .unwrap_err();
    assert!(
        matches!(&e, ClientError::AccountInvalid { account, .. } if *account == id),
        "{e:?}"
    );
    assert!(events.own().await.contains(&ClientEvent::AccountInvalid {
        account: id.clone()
    }));
    let snap = client.snapshot();
    assert!(
        snap.node(&format!("connect/{id}"))
            .unwrap()
            .backoff_until
            .is_some()
    );
}

#[tokio::test]
async fn a_backfill_of_each_resource_finishes_under_the_rate_limit_fault() {
    let mut c = Config::new(7, ApiVersion::Endive);
    c.silent_changes = false;
    let m = MockStripe::start(c).await.unwrap();
    let w = world(&m).await;
    for _ in 0..12 {
        customer(&m);
    }
    // The objects of each resource with no fault, to compare.
    let plain = client_for(&m, ApiVersion::Endive, &Events::default());
    let mut want = Vec::new();
    for r in Resource::ALL {
        let ids: Vec<String> = plain
            .scope(fetch())
            .list_all(r, params_for(r, &w).limit(100))
            .map(|o| o.unwrap().id)
            .collect()
            .await;
        want.push(ids);
    }
    m.update_faults(|f| {
        f.api.rate_limit = Some(RateLimit {
            requests_per_second: 20.0,
            burst: 5,
        })
    })
    .unwrap();
    let mut config = config();
    config.retry.backfill.max_attempts = 20;
    config.retry.backfill.base_ms = 50;
    config.retry.backfill.cap_ms = 500;
    let events = Events::default();
    let client = StripeClient::new(Http::new(m.api_url()), config, events.emitter()).unwrap();
    for (r, want) in Resource::ALL.into_iter().zip(want) {
        let s = client.scope(Scope::new(Work::Backfill(r)));
        let objects: Vec<Object> = s
            .list_all(r, params_for(r, &w).limit(3))
            .map(|o| o.unwrap_or_else(|e| panic!("{r:?}: {e}")))
            .collect()
            .await;
        assert!(!objects.is_empty(), "{r:?}");
        let got: Vec<String> = objects.into_iter().map(|o| o.id).collect();
        assert_eq!(got, want, "{r:?}");
        if r == Resource::Customer {
            // The world's 2 customers and 12 more.
            assert_eq!(got.len(), 14);
        }
    }
    let retries = events
        .own()
        .await
        .iter()
        .filter(|e| matches!(e, ClientEvent::Retry { .. }))
        .count();
    assert!(retries > 0, "the fault gave no 429");
    let rate = client
        .snapshot()
        .limit("account:platform")
        .unwrap()
        .rate
        .unwrap();
    assert!(rate < 10_000.0, "{rate}");
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

fn id_set(list: &Value) -> std::collections::BTreeSet<String> {
    ids(list).into_iter().collect()
}

#[tokio::test]
async fn the_client_completes_the_lists_that_the_mock_cuts() {
    let mut c = Config::new(7, ApiVersion::Endive);
    c.silent_changes = false;
    // The mock embeds one item of each list, so each list with more items needs its sub-list.
    c.payloads.nested_list_page_size = 1;
    let m = MockStripe::start(c).await.unwrap();
    let cus = customer(&m);
    let prod = product(&m);
    let (a, b) = (price(&m, &prod, true), price(&m, &prod, true));
    let sub = run(
        &m,
        Flow::StartSubscription {
            customer: cus.clone(),
            items: vec![(a, 1), (b, 2)],
            fail: Some(false),
        },
    );
    let sub_id = one(&sub, ObjectType::Subscription);
    let items: std::collections::BTreeSet<String> = all_of(&sub, ObjectType::SubscriptionItem)
        .into_iter()
        .collect();
    assert_eq!(items.len(), 2);
    let one_time = price(&m, &prod, false);
    let inv = invoice(&m, &cus, &one_time, 3, InvoiceOutcome::Paid);
    let inv_id = one(&inv, ObjectType::Invoice);
    let lines: std::collections::BTreeSet<String> = all_of(&inv, ObjectType::InvoiceLineItem)
        .into_iter()
        .collect();
    let charge = one(&pay(&m, &cus), ObjectType::Charge);
    let mut refunds = std::collections::BTreeSet::new();
    for _ in 0..3 {
        refunds.extend(all_of(
            &run(
                &m,
                Flow::Refund {
                    charge: charge.clone(),
                    amount: Some(10),
                },
            ),
            ObjectType::Refund,
        ));
    }
    let client = client_for(&m, ApiVersion::Endive, &Events::default());
    let s = client.scope(fetch());
    let o = found(&s, Resource::Subscription, &sub_id).await;
    assert_eq!(id_set(&o.json["items"]), items);
    assert_eq!(o.json["items"]["has_more"], false);
    let o = found(&s, Resource::Invoice, &inv_id).await;
    assert_eq!(id_set(&o.json["lines"]), lines);
    assert_eq!(o.json["lines"]["has_more"], false);
    let o = found(&s, Resource::Charge, &charge).await;
    assert_eq!(id_set(&o.json["refunds"]), refunds);
    assert_eq!(o.json["refunds"]["has_more"], false);
    // The same through list pages.
    let page = s
        .list(
            Resource::Subscription,
            &ListParams::new().filter("customer", cus.as_str()),
        )
        .await
        .unwrap();
    assert_eq!(id_set(&page.objects[0].json["items"]), items);
    let page = s
        .list(
            Resource::Invoice,
            &ListParams::new().filter("customer", cus.as_str()),
        )
        .await
        .unwrap();
    let o = page.objects.iter().find(|o| o.id == inv_id).unwrap();
    assert_eq!(id_set(&o.json["lines"]), lines);
    let page = s
        .list(
            Resource::Charge,
            &ListParams::new().filter("customer", cus.as_str()),
        )
        .await
        .unwrap();
    assert_eq!(id_set(&page.objects[0].json["refunds"]), refunds);
    // The client listed each cut sub-list through its own route. The mock sends every item of
    // a subscription (calibration T.16), so `items` needs no sub-list.
    let snap = client.snapshot();
    assert!(
        snap.limit("endpoint:platform:/v1/subscription_items")
            .is_none()
    );
    for route in ["/v1/invoices/{id}/lines", "/v1/charges/{id}/refunds"] {
        let key = format!("endpoint:platform:{route}");
        assert!(snap.limit(&key).is_some(), "{key}");
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}
