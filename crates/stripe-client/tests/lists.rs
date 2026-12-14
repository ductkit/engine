//! The completion of lists (design section 7), with the scripted adapter.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use common::*;
use ductkit_stripe_client::{
    Account, AccountId, ApiVersion, ClientError, ClientEvent, Fetched, ListParams, Resource, Scope,
    Work,
};
use serde_json::{Value, json};

fn fetch() -> Scope {
    Scope::new(Work::EntityFetch)
}

fn lines(n: usize, from: usize) -> Vec<Value> {
    (from..from + n)
        .map(|i| obj("line_item", &format!("il_{i}")))
        .collect()
}

fn ids(list: &Value) -> Vec<String> {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap().to_owned())
        .collect()
}

/// An invoice with `total` lines: the body has the first 10. The sub-list serves pages of 100.
fn invoice_api(total: usize) -> Arc<Scripted> {
    Scripted::new(move |r| {
        let path = r.path.as_str();
        if path.starts_with("/v1/invoices/in_1/lines") {
            assert_eq!(query_value(path, "limit").as_deref(), Some("100"));
            let start = match query_value(path, "starting_after") {
                Some(id) => id.trim_start_matches("il_").parse::<usize>().unwrap() + 1,
                None => 0,
            };
            let n = 100.min(total - start);
            ok(list(
                "/v1/invoices/in_1/lines",
                lines(n, start),
                start + n < total,
            ))
        } else if path.starts_with("/v1/invoices/in_1") {
            let mut inv = obj("invoice", "in_1");
            let mut l = list(
                "/v1/invoices/in_1/lines",
                lines(10.min(total), 0),
                total > 10,
            );
            l["total_count"] = json!(total);
            inv["lines"] = l;
            ok(inv)
        } else if path.starts_with("/v1/invoices") {
            let mut inv = obj("invoice", "in_1");
            inv["lines"] = list(
                "/v1/invoices/in_1/lines",
                lines(10.min(total), 0),
                total > 10,
            );
            ok(list("/v1/invoices", vec![inv], false))
        } else {
            panic!("unexpected {path}")
        }
    })
}

#[tokio::test(start_paused = true)]
async fn an_invoice_with_11_lines_has_all_its_lines_by_retrieve_and_in_a_list() {
    for total in [11, 250] {
        let api = invoice_api(total);
        let events = Events::default();
        let client = client(api.clone(), &events);
        let s = client.scope(fetch());
        let Fetched::Found(o) = s.retrieve(Resource::Invoice, "in_1").await.unwrap() else {
            panic!()
        };
        let want: Vec<String> = (0..total).map(|i| format!("il_{i}")).collect();
        assert_eq!(ids(&o.json["lines"]), want);
        assert_eq!(o.json["lines"]["has_more"], false);
        // total_count and url stay as Stripe sent them.
        assert_eq!(o.json["lines"]["total_count"], total);
        assert_eq!(o.json["lines"]["url"], "/v1/invoices/in_1/lines");
        // The client lists the whole sub-list again, from the start.
        let pages = total.div_ceil(100);
        assert_eq!(api.sent().len(), 1 + pages);
        assert!(
            api.paths()[1].ends_with("/v1/invoices/in_1/lines?limit=100"),
            "{:?}",
            api.paths()
        );

        let page = s.list(Resource::Invoice, &ListParams::new()).await.unwrap();
        assert_eq!(ids(&page.objects[0].json["lines"]), want);
        assert_eq!(page.objects[0].json["lines"]["has_more"], false);
    }
}

#[tokio::test(start_paused = true)]
async fn a_complete_list_needs_no_more_requests() {
    let api = invoice_api(10);
    let events = Events::default();
    let client = client(api.clone(), &events);
    let r = client
        .scope(fetch())
        .retrieve(Resource::Invoice, "in_1")
        .await
        .unwrap();
    assert!(matches!(r, Fetched::Found(_)));
    assert_eq!(api.sent().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn subscription_items_are_completed_through_their_url_with_its_query() {
    let api = Scripted::new(|r| {
        let path = r.path.as_str();
        if path.starts_with("/v1/subscription_items") {
            ok(list(
                "/v1/subscription_items?subscription=sub_1",
                vec![
                    obj("subscription_item", "si_1"),
                    obj("subscription_item", "si_2"),
                ],
                false,
            ))
        } else {
            let mut s = obj("subscription", "sub_1");
            s["items"] = list(
                "/v1/subscription_items?subscription=sub_1",
                vec![obj("subscription_item", "si_1")],
                true,
            );
            ok(s)
        }
    });
    let events = Events::default();
    let client = client(api.clone(), &events);
    let s = client.scope(fetch());
    let Fetched::Found(o) = s.retrieve(Resource::Subscription, "sub_1").await.unwrap() else {
        panic!()
    };
    assert_eq!(ids(&o.json["items"]), ["si_1", "si_2"]);
    let sub = &api.paths()[1];
    assert_eq!(sub.matches('?').count(), 1, "{sub}");
    assert!(
        sub.starts_with("/v1/subscription_items?subscription=sub_1&"),
        "{sub}"
    );
    assert_eq!(query_value(sub, "limit").as_deref(), Some("100"));
    // Its route is known: no UnknownRoute.
    assert!(events.own().await.is_empty(), "{:?}", events.own().await);
    // The direct list of /v1/subscription_items uses the same endpoint key.
    s.list(
        Resource::SubscriptionItem,
        &ListParams::new().filter("subscription", "sub_1"),
    )
    .await
    .unwrap();
    let snap = client.snapshot();
    let keys: Vec<&str> = snap
        .limits
        .iter()
        .map(|l| l.key.as_str())
        .filter(|k| k.starts_with("endpoint:"))
        .collect();
    assert!(
        keys.contains(&"endpoint:platform:/v1/subscription_items"),
        "{keys:?}"
    );
    assert!(
        !keys.iter().any(|k| k.contains('?') || k.contains("sub_1")),
        "{keys:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_sub_list_of_many_pages_continues_after_the_last_item() {
    let api = Scripted::new(|r| {
        let path = r.path.as_str();
        if path.starts_with("/v1/subscription_items") {
            match query_value(path, "starting_after").as_deref() {
                None => ok(list(
                    "/v1/subscription_items?subscription=sub_1",
                    vec![obj("subscription_item", "si_1")],
                    true,
                )),
                Some("si_1") => ok(list(
                    "/v1/subscription_items?subscription=sub_1",
                    vec![obj("subscription_item", "si_2")],
                    false,
                )),
                other => panic!("{other:?}"),
            }
        } else {
            let mut s = obj("subscription", "sub_1");
            s["items"] = list("/v1/subscription_items?subscription=sub_1", vec![], true);
            ok(s)
        }
    });
    let client = client(api.clone(), &Events::default());
    let Fetched::Found(o) = client
        .scope(fetch())
        .retrieve(Resource::Subscription, "sub_1")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(ids(&o.json["items"]), ["si_1", "si_2"]);
}

/// A payment intent whose `amount_details.line_items` has more.
fn intent(id: &str) -> Value {
    let mut pi = obj("payment_intent", id);
    pi["amount_details"] = json!({
        "line_items": list(&format!("/v1/payment_intents/{id}/amount_details_line_items"), vec![obj("payment_intent_amount_details_line_item", "li_1")], true)
    });
    pi
}

#[tokio::test(start_paused = true)]
async fn payment_intent_line_items_are_expanded_and_completed() {
    let api = Scripted::new(|r| {
        let path = r.path.as_str();
        if path.starts_with("/v1/payment_intents/pi_1/amount_details_line_items") {
            ok(list(
                "/v1/payment_intents/pi_1/amount_details_line_items",
                vec![obj("x", "li_1"), obj("x", "li_2")],
                false,
            ))
        } else if path.starts_with("/v1/payment_intents/pi_1") {
            ok(intent("pi_1"))
        } else {
            ok(list("/v1/payment_intents", vec![intent("pi_1")], false))
        }
    });
    let client = client_at(api.clone(), &Events::default(), ApiVersion::Dahlia);
    let s = client.scope(fetch());
    let Fetched::Found(o) = s.retrieve(Resource::PaymentIntent, "pi_1").await.unwrap() else {
        panic!()
    };
    assert_eq!(
        ids(&o.json["amount_details"]["line_items"]),
        ["li_1", "li_2"]
    );
    assert_eq!(o.json["amount_details"]["line_items"]["has_more"], false);
    assert_eq!(
        query_value(&api.paths()[0], "expand%5B%5D").as_deref(),
        Some("amount_details.line_items")
    );
    let page = s
        .list(Resource::PaymentIntent, &ListParams::new())
        .await
        .unwrap();
    assert_eq!(
        ids(&page.objects[0].json["amount_details"]["line_items"]),
        ["li_1", "li_2"]
    );
    let list_path = api.paths()[2].clone();
    assert!(list_path.starts_with("/v1/payment_intents?"), "{list_path}");
    assert_eq!(
        query_value(&list_path, "expand%5B%5D").as_deref(),
        Some("data.amount_details.line_items")
    );
}

#[tokio::test(start_paused = true)]
async fn a_list_is_expanded_only_at_the_versions_that_have_it() {
    for (v, expand) in [
        (ApiVersion::Acacia, None),
        (ApiVersion::Dahlia, Some("payments")),
        (ApiVersion::Endive, Some("payments")),
    ] {
        let api = Scripted::new(|_| ok(obj("invoice", "in_1")));
        let client = client_at(api.clone(), &Events::default(), v);
        client
            .scope(fetch())
            .retrieve(Resource::Invoice, "in_1")
            .await
            .unwrap();
        assert_eq!(
            query_value(&api.paths()[0], "expand%5B%5D").as_deref(),
            expand,
            "{v:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn customer_tax_ids_are_expanded_and_completed() {
    let api = Scripted::new(|r| {
        let path = r.path.as_str();
        if path.starts_with("/v1/customers/cus_1/tax_ids") {
            ok(list(
                "/v1/customers/cus_1/tax_ids",
                vec![obj("tax_id", "txi_1"), obj("tax_id", "txi_2")],
                false,
            ))
        } else {
            let mut c = obj("customer", "cus_1");
            c["tax_ids"] = list(
                "/v1/customers/cus_1/tax_ids",
                vec![obj("tax_id", "txi_1")],
                true,
            );
            ok(c)
        }
    });
    let client = client(api.clone(), &Events::default());
    let Fetched::Found(o) = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(ids(&o.json["tax_ids"]), ["txi_1", "txi_2"]);
    let paths = api.paths();
    assert_eq!(
        query_value(&paths[0], "expand%5B%5D").as_deref(),
        Some("tax_ids")
    );
    assert!(
        paths[1].starts_with("/v1/customers/cus_1/tax_ids?limit=100"),
        "{paths:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_list_in_a_list_item_with_more_is_an_invalid_response() {
    // In the body of the object.
    let api = Scripted::new(|_| {
        let mut inv = obj("invoice", "in_1");
        let mut line = obj("line_item", "il_1");
        line["nested"] = list("/v1/x", vec![], true);
        inv["lines"] = list("/v1/invoices/in_1/lines", vec![line], false);
        ok(inv)
    });
    let client = client(api.clone(), &Events::default());
    let r = client
        .scope(fetch())
        .retrieve(Resource::Invoice, "in_1")
        .await;
    assert!(
        matches!(r, Err(ClientError::InvalidResponse { .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 1);

    // In a page of a sub-list.
    let api = Scripted::new(|r| {
        if r.path.contains("/lines") {
            let mut line = obj("line_item", "il_2");
            line["nested"] = list("/v1/x", vec![], true);
            ok(list("/v1/invoices/in_1/lines", vec![line], false))
        } else {
            let mut inv = obj("invoice", "in_1");
            inv["lines"] = list(
                "/v1/invoices/in_1/lines",
                vec![obj("line_item", "il_1")],
                true,
            );
            ok(inv)
        }
    });
    let client = common::client(api.clone(), &Events::default());
    let r = client
        .scope(fetch())
        .retrieve(Resource::Invoice, "in_1")
        .await;
    assert!(
        matches!(r, Err(ClientError::InvalidResponse { .. })),
        "{r:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_nested_object_that_is_not_a_list_is_walked() {
    let api = Scripted::new(|r| {
        if r.path.starts_with("/v1/charges/ch_9/refunds") {
            ok(list(
                "/v1/charges/ch_9/refunds",
                vec![obj("refund", "re_1"), obj("refund", "re_2")],
                false,
            ))
        } else {
            let mut c = obj("customer", "cus_1");
            c["deep"] = json!({ "inner": [ { "refunds": list("/v1/charges/ch_9/refunds", vec![obj("refund", "re_1")], true) } ] });
            ok(c)
        }
    });
    let client = client(api.clone(), &Events::default());
    let Fetched::Found(o) = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        ids(&o.json["deep"]["inner"][0]["refunds"]),
        ["re_1", "re_2"]
    );
}

#[tokio::test(start_paused = true)]
async fn each_request_for_a_sub_list_of_a_connected_scope_sends_the_account() {
    let api = invoice_api(30);
    let client = client(api.clone(), &Events::default());
    let scope = fetch().on(Account::Connected(AccountId::new("acct_5").unwrap()));
    client
        .scope(scope)
        .retrieve(Resource::Invoice, "in_1")
        .await
        .unwrap();
    let sent = api.sent();
    assert_eq!(sent.len(), 2);
    for s in sent {
        assert_eq!(s.request.account.as_deref(), Some("acct_5"));
    }
    // The sub-list uses the leaf of the scope and its own endpoint key.
    let snap = client.snapshot();
    assert_eq!(snap.node("connect/acct_5/bulk/fetch").unwrap().grants, 2);
    assert!(
        snap.limit("endpoint:acct_5:/v1/invoices/{id}/lines")
            .is_some()
    );
}

#[tokio::test]
async fn fetched_at_is_the_time_of_the_first_response() {
    let sub_list_at = Arc::new(Mutex::new(None));
    let at = sub_list_at.clone();
    let api = Scripted::new(move |r| {
        if r.path.contains("/lines") {
            *at.lock().unwrap() = Some(SystemTime::now());
            Reply::After(
                Duration::from_millis(30),
                Box::new(ok(list("/v1/invoices/in_1/lines", lines(11, 0), false))),
            )
        } else {
            ok({
                let mut inv = obj("invoice", "in_1");
                inv["lines"] = list("/v1/invoices/in_1/lines", lines(10, 0), true);
                inv
            })
        }
    });
    let before = SystemTime::now();
    let client = client(api.clone(), &Events::default());
    let Fetched::Found(o) = client
        .scope(fetch())
        .retrieve(Resource::Invoice, "in_1")
        .await
        .unwrap()
    else {
        panic!()
    };
    let after = SystemTime::now();
    let sub = sub_list_at.lock().unwrap().unwrap();
    assert!(o.fetched_at >= before);
    assert!(
        o.fetched_at <= sub,
        "the first response comes before the sub-list request"
    );
    assert!(after.duration_since(o.fetched_at).unwrap() >= Duration::from_millis(30));
}

#[tokio::test(start_paused = true)]
async fn a_failed_request_for_a_sub_list_fails_the_whole_request() {
    let api = Scripted::new(|r| {
        if r.path.contains("/lines") {
            error(500, None, None)
        } else {
            let mut inv = obj("invoice", "in_1");
            inv["lines"] = list("/v1/invoices/in_1/lines", lines(10, 0), true);
            ok(list("/v1/invoices", vec![inv], false))
        }
    });
    let client = client(api.clone(), &Events::default());
    let r = client
        .scope(fetch())
        .list(Resource::Invoice, &ListParams::new())
        .await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 3, .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn an_event_is_returned_as_stripe_sent_it() {
    let mut inv = obj("invoice", "in_1");
    inv["lines"] = list("/v1/invoices/in_1/lines", lines(10, 0), true);
    let mut item = inv.clone();
    item["lines"]["data"][0]["nested"] = list("/v1/x", vec![], true);
    let event = json!({ "id": "evt_1", "object": "event", "type": "invoice.updated", "data": { "object": item } });
    let e = event.clone();
    let api = Scripted::new(move |r| {
        if r.path.starts_with("/v1/events/evt_1") {
            ok(e.clone())
        } else {
            ok(list("/v1/events", vec![e.clone()], false))
        }
    });
    let client = client(api.clone(), &Events::default());
    let s = client.scope(Scope::new(Work::EventPoll));
    let page = s.list(Resource::Event, &ListParams::new()).await.unwrap();
    assert_eq!(page.objects[0].json, event);
    let Fetched::Found(o) = s.retrieve(Resource::Event, "evt_1").await.unwrap() else {
        panic!()
    };
    assert_eq!(o.json, event);
    assert_eq!(api.sent().len(), 2);
    // The client sends no expand[] for an event.
    assert!(!api.paths().iter().any(|p| p.contains("expand")));
}

#[tokio::test(start_paused = true)]
async fn an_unknown_sub_list_url_gets_a_fallback_route_and_an_event() {
    let api = Scripted::new(|r| {
        if r.path.starts_with("/v1/products/prod_1/parts") {
            ok(list(
                "/v1/products/prod_1/parts?kind=big",
                vec![obj("part", "pt_1"), obj("part", "pt_2")],
                false,
            ))
        } else {
            let mut p = obj("product", "prod_1");
            p["parts"] = list(
                "/v1/products/prod_1/parts?kind=big",
                vec![obj("part", "pt_1")],
                true,
            );
            ok(p)
        }
    });
    let events = Events::default();
    let client = client(api.clone(), &events);
    let Fetched::Found(o) = client
        .scope(fetch())
        .retrieve(Resource::Product, "prod_1")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(ids(&o.json["parts"]), ["pt_1", "pt_2"]);
    assert!(api.paths()[1].starts_with("/v1/products/prod_1/parts?kind=big&limit=100"));
    assert_eq!(
        events.own().await,
        vec![ClientEvent::UnknownRoute {
            url: "/v1/products/prod_1/parts?kind=big".into()
        }]
    );
    let snap = client.snapshot();
    assert!(
        snap.limit("endpoint:platform:/v1/products/{id}/parts")
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn an_unknown_route_sends_one_event_for_many_objects() {
    let api = Scripted::new(|r| {
        if r.path.contains("/parts") {
            let url = r.path.split('?').next().unwrap().to_owned();
            ok(list(&url, vec![obj("part", "pt_1")], false))
        } else {
            // All lower-case IDs: a guess from the letters alone does not find them.
            let products = [
                "prod_abcdefghijklmn",
                "prod_nmlkjihgfedcba",
                "prod_qwertyuiopasdf",
            ]
            .into_iter()
            .map(|id| {
                let mut p = obj("product", id);
                p["parts"] = list(&format!("/v1/products/{id}/parts"), vec![], true);
                p
            })
            .collect();
            ok(list("/v1/products", products, false))
        }
    });
    let events = Events::default();
    let client = client(api.clone(), &events);
    let page = client
        .scope(fetch())
        .list(Resource::Product, &ListParams::new())
        .await
        .unwrap();
    assert_eq!(page.objects.len(), 3);
    let unknown: Vec<_> = events
        .own()
        .await
        .into_iter()
        .filter(|e| matches!(e, ClientEvent::UnknownRoute { .. }))
        .collect();
    assert_eq!(
        unknown,
        vec![ClientEvent::UnknownRoute {
            url: "/v1/products/prod_abcdefghijklmn/parts".into()
        }]
    );
    let keys: Vec<String> = client
        .snapshot()
        .limits
        .iter()
        .map(|l| l.key.as_str().to_owned())
        .filter(|k| k.contains("/parts"))
        .collect();
    assert_eq!(keys, ["endpoint:platform:/v1/products/{id}/parts"]);
}

#[tokio::test(start_paused = true)]
async fn a_sub_list_page_that_does_not_move_forward_is_an_invalid_response() {
    let api = Scripted::new(|r| {
        if r.path.starts_with("/v1/invoices/in_1/lines") {
            // Each page gives the same last item and says that more items follow.
            ok(list("/v1/invoices/in_1/lines", lines(1, 0), true))
        } else {
            let mut inv = obj("invoice", "in_1");
            inv["lines"] = list("/v1/invoices/in_1/lines", lines(1, 0), true);
            ok(inv)
        }
    });
    let client = client(api.clone(), &Events::default());
    let r = client
        .scope(fetch())
        .retrieve(Resource::Invoice, "in_1")
        .await;
    match r {
        Err(ClientError::InvalidResponse { route, reason }) => {
            assert_eq!(route, "/v1/invoices/{id}/lines");
            assert!(reason.contains("/v1/invoices/in_1/lines"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    // The first page, and the second page that gives the same last item.
    assert_eq!(api.sent().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_sub_list_url_that_is_not_a_v1_path_is_an_invalid_response() {
    for url in [
        "https://evil.example/v1/x",
        "//evil.example/v1/x",
        "v1/x",
        "",
    ] {
        let u = url.to_owned();
        let api = Scripted::new(move |_| {
            let mut p = obj("product", "prod_1");
            p["parts"] = list(&u, vec![], true);
            ok(p)
        });
        let client = client(api.clone(), &Events::default());
        let r = client
            .scope(fetch())
            .retrieve(Resource::Product, "prod_1")
            .await;
        assert!(
            matches!(r, Err(ClientError::InvalidResponse { .. })),
            "{url}: {r:?}"
        );
        assert_eq!(api.sent().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_400_or_404_on_a_sub_list_fails_the_call_with_no_backoff() {
    let cases = [
        (404, Some("resource_missing"), Some("id")),
        (400, Some("resource_missing"), Some("invoice")),
        (400, None, Some("starting_after")),
    ];
    for (status, code, param) in cases {
        let api = Scripted::new(move |r| {
            if r.path.starts_with("/v1/invoice_payments") {
                error(status, code, param)
            } else {
                let mut inv = obj("invoice", "in_1");
                inv["payments"] = list("/v1/invoice_payments?invoice=in_1", vec![], true);
                ok(list("/v1/invoices", vec![inv], false))
            }
        });
        let client = client(api.clone(), &Events::default());
        let scope = Scope::new(Work::Sweep(Resource::Invoice));
        let r = client
            .scope(scope.clone())
            .list(Resource::Invoice, &ListParams::new().after("in_0"))
            .await;
        assert!(
            matches!(r, Err(ClientError::Api { attempts: 1, .. })),
            "{status} {param:?}: {r:?}"
        );
        assert_eq!(api.sent().len(), 2);
        let snap = client.snapshot();
        assert!(
            snap.node(scope.path().as_str())
                .unwrap()
                .backoff_until
                .is_none()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_deleted_stub_is_returned_with_no_completion() {
    let api =
        Scripted::new(|_| ok(json!({ "id": "cus_1", "object": "customer", "deleted": true })));
    let client = client(api.clone(), &Events::default());
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await
        .unwrap();
    match r {
        Fetched::Deleted(o) => {
            assert_eq!(o.id, "cus_1");
            assert_eq!(o.object, "customer");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_body_that_is_not_the_expected_json_is_an_invalid_response() {
    let bodies = [
        json!([1, 2]),
        json!({ "object": "customer" }),
        json!({ "id": "cus_1", "object": "product" }),
        json!({ "id": 5, "object": "customer" }),
    ];
    for body in bodies {
        let b = body.clone();
        let api = Scripted::new(move |_| ok(b.clone()));
        let client = client(api, &Events::default());
        let r = client
            .scope(fetch())
            .retrieve(Resource::Customer, "cus_1")
            .await;
        assert!(
            matches!(r, Err(ClientError::InvalidResponse { .. })),
            "{body}: {r:?}"
        );
    }
    let pages = [
        json!({ "object": "list", "data": {}, "has_more": false }),
        json!({ "object": "list", "data": [ { "id": "x" } ], "has_more": false }),
        json!({ "object": "list", "data": [], "has_more": true }),
        json!({ "object": "customer", "id": "cus_1" }),
    ];
    for body in pages {
        let b = body.clone();
        let api = Scripted::new(move |_| ok(b.clone()));
        let client = client(api, &Events::default());
        let r = client
            .scope(fetch())
            .list(Resource::Customer, &ListParams::new())
            .await;
        assert!(
            matches!(r, Err(ClientError::InvalidResponse { .. })),
            "{body}: {r:?}"
        );
    }
    // A body that is not JSON.
    let api = Scripted::new(|_| {
        Reply::Response(ductkit_stripe_client::StripeResponse {
            status: ductkit_stripe_client::http::StatusCode::OK,
            headers: Default::default(),
            body: ductkit_stripe_client::Bytes::from_static(b"<html>"),
        })
    });
    let client = client(api, &Events::default());
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(
        matches!(
            r,
            Err(ClientError::InvalidResponse {
                route: "/v1/customers/{id}",
                ..
            })
        ),
        "{r:?}"
    );
}

/// Each value of a query key of a path.
fn query_values(path: &str, key: &str) -> Vec<String> {
    query(path)
        .into_iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v)
        .collect()
}

/// A Stripe that answers each list with one object of the resource, and each retrieve with
/// an object, all with no lists.
fn plain() -> Arc<Scripted> {
    Scripted::new(|r| {
        let path = r.path.split('?').next().unwrap();
        let resource = Resource::ALL
            .into_iter()
            .find(|res| {
                res.spec().list == Some(path)
                    || res
                        .spec()
                        .retrieve
                        .is_some_and(|rt| path.starts_with(rt.trim_end_matches("{id}")))
            })
            .unwrap_or_else(|| panic!("no resource for {path}"));
        let o = obj(resource.spec().object, "x_1");
        if resource.spec().list == Some(path) {
            ok(list(path, vec![o], false))
        } else {
            ok(o)
        }
    })
}

#[tokio::test(start_paused = true)]
async fn the_client_expands_exactly_the_expand_lists_of_the_version() {
    use ApiVersion::*;
    let cases: &[(Resource, ApiVersion, &[&str])] = &[
        // Customer: tax_ids only; sources and subscriptions are Skip.
        (Resource::Customer, Acacia, &["tax_ids"]),
        (Resource::Customer, Endive, &["tax_ids"]),
        (Resource::Invoice, Acacia, &[]),
        (Resource::Invoice, Dahlia, &["payments"]),
        (Resource::Invoice, Endive, &["payments"]),
        (Resource::PaymentIntent, Acacia, &[]),
        (
            Resource::PaymentIntent,
            Endive,
            &["amount_details.line_items"],
        ),
        (Resource::Charge, Endive, &["refunds"]),
        (Resource::CheckoutSession, Endive, &["line_items"]),
        (Resource::Subscription, Endive, &[]),
        (Resource::Product, Endive, &[]),
        (Resource::Event, Endive, &[]),
    ];
    for &(resource, v, want) in cases {
        let api = plain();
        let client = client_at(api.clone(), &Events::default(), v);
        let s = client.scope(fetch());
        s.retrieve(resource, "x_1").await.unwrap();
        s.list(resource, &ListParams::new()).await.unwrap();
        let paths = api.paths();
        assert_eq!(
            query_values(&paths[0], "expand%5B%5D"),
            want,
            "{resource:?} at {v:?}"
        );
        let data: Vec<String> = want.iter().map(|p| format!("data.{p}")).collect();
        assert_eq!(
            query_values(&paths[1], "expand%5B%5D"),
            data,
            "{resource:?} list at {v:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn each_request_of_a_completion_is_a_get() {
    let api = invoice_api(250);
    let client = client(api.clone(), &Events::default());
    let s = client.scope(fetch());
    s.retrieve(Resource::Invoice, "in_1").await.unwrap();
    s.list(Resource::Invoice, &ListParams::new()).await.unwrap();
    let sent = api.sent();
    assert!(sent.len() > 2);
    for r in sent {
        assert_eq!(
            r.request.method,
            ductkit_stripe_client::http::Method::GET,
            "{}",
            r.request.path
        );
        assert!(r.request.body.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn an_unknown_sub_list_that_cannot_be_completed_names_the_route_of_the_parent() {
    let api = Scripted::new(|r| {
        if r.path.starts_with("/v1/widgets") {
            // More items, but none.
            ok(list("/v1/widgets/wd_1A/parts", vec![], true))
        } else {
            let mut p = obj("product", "prod_1");
            p["parts"] = list("/v1/widgets/wd_1A/parts", vec![obj("part", "pt_1")], true);
            ok(p)
        }
    });
    let client = client(api.clone(), &Events::default());
    let r = client
        .scope(fetch())
        .retrieve(Resource::Product, "prod_1")
        .await;
    match r {
        Err(ClientError::InvalidResponse { route, reason }) => {
            assert_eq!(route, "/v1/products/{id}");
            assert!(reason.contains("/v1/widgets/wd_1A/parts"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_sub_list_whose_cursors_come_back_is_an_invalid_response() {
    // The pages alternate: after A comes B, after B comes A again.
    let api = Scripted::new(|r| {
        if r.path.starts_with("/v1/invoices/in_1/lines") {
            let last = match query_value(&r.path, "starting_after").as_deref() {
                None | Some("il_b") => "il_a",
                Some(_) => "il_b",
            };
            ok(list(
                "/v1/invoices/in_1/lines",
                vec![obj("line_item", last)],
                true,
            ))
        } else {
            let mut inv = obj("invoice", "in_1");
            inv["lines"] = list("/v1/invoices/in_1/lines", vec![], true);
            ok(inv)
        }
    });
    let client = client(api.clone(), &Events::default());
    let r = client
        .scope(fetch())
        .retrieve(Resource::Invoice, "in_1")
        .await;
    assert!(
        matches!(r, Err(ClientError::InvalidResponse { .. })),
        "{r:?}"
    );
    // The retrieve, then A, B and A again.
    assert_eq!(api.sent().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_deleted_stub_with_a_list_gets_no_completion() {
    let api = Scripted::new(|_| {
        let mut c = json!({ "id": "cus_1", "object": "customer", "deleted": true });
        c["tax_ids"] = list("/v1/customers/cus_1/tax_ids", vec![], true);
        ok(c)
    });
    let client = client(api.clone(), &Events::default());
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await
        .unwrap();
    assert!(matches!(r, Fetched::Deleted(_)), "{r:?}");
    assert_eq!(api.sent().len(), 1);
}

/// The limit key of the first sub-list request for `url`, and true if an `UnknownRoute`
/// event went out.
async fn route_of(parent: &'static str, url: &'static str) -> (String, bool) {
    let api = Scripted::new(move |r| {
        let encoded = parent.replace(':', "%3A");
        if r.path.split('?').next() == Some(&format!("/v1/products/{encoded}")) {
            let mut p = obj("product", parent);
            p["parts"] = list(url, vec![], true);
            ok(p)
        } else {
            ok(list(url, vec![], false))
        }
    });
    let events = Events::default();
    let client = client(api.clone(), &events);
    client
        .scope(fetch())
        .retrieve(Resource::Product, parent)
        .await
        .unwrap();
    let snap = client.snapshot();
    let keys: Vec<String> = snap
        .limits
        .iter()
        .map(|l| l.key.as_str().to_owned())
        .filter(|k| k.starts_with("endpoint:") && k != "endpoint:platform:/v1/products/{id}")
        .collect();
    assert_eq!(keys.len(), 1, "{keys:?}");
    let unknown = events
        .own()
        .await
        .iter()
        .any(|e| matches!(e, ClientEvent::UnknownRoute { .. }));
    (keys[0].clone(), unknown)
}

#[tokio::test(start_paused = true)]
async fn the_route_of_a_sub_list_url_names_ids_and_query_values() {
    let cases = [
        // Known routes: no event.
        (
            "prod_1",
            "/v1/invoices/in_1/lines",
            "/v1/invoices/{id}/lines",
            false,
        ),
        (
            "prod_1",
            "/v1/subscription_items?subscription=sub_1",
            "/v1/subscription_items",
            false,
        ),
        (
            "prod_1",
            "/v1/invoice_payments?invoice=in_1",
            "/v1/invoice_payments",
            false,
        ),
        // The same path with other query keys is not the known route.
        (
            "prod_1",
            "/v1/subscription_items?price=price_1",
            "/v1/subscription_items",
            true,
        ),
        // A segment that is the ID of the object above the list is `{id}`.
        (
            "prod_1",
            "/v1/products/prod_1/parts?kind=big",
            "/v1/products/{id}/parts",
            true,
        ),
        (
            "prod_abcdefghijklmn",
            "/v1/products/prod_abcdefghijklmn/parts",
            "/v1/products/{id}/parts",
            true,
        ),
        // A custom ID that the old guess from the letters did not find.
        (
            "gold-plan",
            "/v1/products/gold-plan/parts",
            "/v1/products/{id}/parts",
            true,
        ),
        // An ID that the url holds percent-encoded.
        (
            "prod:1",
            "/v1/products/prod%3A1/parts",
            "/v1/products/{id}/parts",
            true,
        ),
        // Lower-case escapes match too.
        (
            "prod:1",
            "/v1/products/prod%3a1/parts",
            "/v1/products/{id}/parts",
            true,
        ),
        // The client does not guess: other segments stay as they are.
        (
            "prod_1",
            "/v1/widgets/wd_1A2/parts",
            "/v1/widgets/wd_1A2/parts",
            true,
        ),
        (
            "prod_1",
            "/v1/widgets/tax_ids/parts",
            "/v1/widgets/tax_ids/parts",
            true,
        ),
        (
            "prod_1",
            "/v1/things/gold-plan/x",
            "/v1/things/gold-plan/x",
            true,
        ),
    ];
    for (parent, url, path, unknown) in cases {
        let (key, event) = route_of(parent, url).await;
        assert_eq!(key, format!("endpoint:platform:{path}"), "{url}");
        assert_eq!(event, unknown, "{url}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_route_of_a_sub_list_uses_the_ids_of_the_objects_above_the_list_only() {
    let api = Scripted::new(|r| {
        let path = r.path.split('?').next().unwrap();
        if path == "/v1/products/prod_1" {
            let mut p = obj("product", "prod_1");
            // A nested object with an ID, and a list in it.
            let mut price = obj("price", "price_x");
            price["tiers"] = list("/v1/prices/price_x/tiers", vec![], true);
            // A url with the IDs of two objects above the list.
            price["levels"] = list("/v1/products/prod_1/prices/price_x/levels", vec![], true);
            p["default_price"] = price;
            // A nested object beside the list: its ID is not above the list.
            p["meta"] = obj("meta", "meta_1");
            p["parts"] = list("/v1/products/prod_1/meta_1/parts", vec![], true);
            ok(p)
        } else {
            ok(list(path, vec![], false))
        }
    });
    let events = Events::default();
    let client = client(api.clone(), &events);
    client
        .scope(fetch())
        .retrieve(Resource::Product, "prod_1")
        .await
        .unwrap();
    let mut keys: Vec<String> = client
        .snapshot()
        .limits
        .iter()
        .map(|l| l.key.as_str().to_owned())
        .filter(|k| k.starts_with("endpoint:") && k != "endpoint:platform:/v1/products/{id}")
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "endpoint:platform:/v1/prices/{id}/tiers",
            "endpoint:platform:/v1/products/{id}/meta_1/parts",
            "endpoint:platform:/v1/products/{id}/prices/{id}/levels",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn invoice_payments_are_completed_through_their_url_with_its_query() {
    let api = Scripted::new(|r| {
        if r.path.starts_with("/v1/invoice_payments") {
            let data = vec![
                obj("invoice_payment", "inpay_1"),
                obj("invoice_payment", "inpay_2"),
            ];
            ok(list("/v1/invoice_payments?invoice=in_1", data, false))
        } else {
            let mut inv = obj("invoice", "in_1");
            inv["payments"] = list(
                "/v1/invoice_payments?invoice=in_1",
                vec![obj("invoice_payment", "inpay_1")],
                true,
            );
            ok(inv)
        }
    });
    let client = client_at(api.clone(), &Events::default(), ApiVersion::Dahlia);
    let Fetched::Found(o) = client
        .scope(fetch())
        .retrieve(Resource::Invoice, "in_1")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(ids(&o.json["payments"]), ["inpay_1", "inpay_2"]);
    assert_eq!(
        api.paths()[1],
        "/v1/invoice_payments?invoice=in_1&limit=100"
    );
    assert!(
        client
            .snapshot()
            .limit("endpoint:platform:/v1/invoice_payments")
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn the_client_sends_unknown_route_for_at_most_1000_routes() {
    // Each product names a sub-list with a segment that is not the ID of an object above the
    // list, so each url is a new unknown route.
    let api = Scripted::new(|r| {
        let path = r.path.split('?').next().unwrap();
        if let Some(id) = path.strip_prefix("/v1/products/") {
            let mut p = obj("product", id);
            p["parts"] = list(&format!("/v1/widgets/w{id}/parts"), vec![], true);
            ok(p)
        } else {
            ok(list(path, vec![], false))
        }
    });
    let events = Events::default();
    let client = client(api.clone(), &events);
    for i in 0..1001 {
        client
            .scope(fetch())
            .retrieve(Resource::Product, &format!("prod_{i}"))
            .await
            .unwrap();
    }
    let unknown = events
        .own()
        .await
        .iter()
        .filter(|e| matches!(e, ClientEvent::UnknownRoute { .. }))
        .count();
    assert_eq!(unknown, 1000);
}
