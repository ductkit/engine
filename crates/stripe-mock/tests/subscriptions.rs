//! Subscriptions over HTTP, with real objects made by the subscription flows: the list's
//! default and `status` filters, the item list and its cursors, the embedded items, the
//! period fields per version, expansion, and the `invoice.upcoming` payload.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::{get, get_with, json, mock, page_all};
use ductkit_stripe_mock::{ApiVersion, Config, Flow, MockStripe, ObjectType, SimTime};
use ductkit_stripe_world::{Interval, Recurring};
use serde_json::Value;

const HOUR: Duration = Duration::from_secs(3600);

fn created(m: &MockStripe, flow: Flow, ty: ObjectType) -> String {
    m.run(&m.platform(), flow)
        .expect("the flow runs")
        .created
        .iter()
        .find(|k| k.ty == ty)
        .unwrap_or_else(|| panic!("no {ty:?} created"))
        .id
        .clone()
}

fn customer(m: &MockStripe) -> String {
    created(
        m,
        Flow::CreateCustomer {
            email: Some("jo@example.com".into()),
            name: Some("Jo".into()),
        },
        ObjectType::Customer,
    )
}

fn monthly(m: &MockStripe, unit_amount: i64) -> String {
    let product = created(
        m,
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    created(
        m,
        Flow::CreatePrice {
            product,
            unit_amount,
            currency: "usd".into(),
            recurring: Some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
        ObjectType::Price,
    )
}

/// A subscription of `items`, its payment as named.
fn start(m: &MockStripe, customer: &str, items: &[(&str, u32)], fail: bool) -> String {
    created(
        m,
        Flow::StartSubscription {
            customer: customer.to_owned(),
            items: items.iter().map(|(p, q)| ((*p).to_owned(), *q)).collect(),
            fail: Some(fail),
        },
        ObjectType::Subscription,
    )
}

fn ids(list: &[Value]) -> Vec<String> {
    list.iter()
        .map(|o| o["id"].as_str().unwrap().to_owned())
        .collect()
}

fn set(list: &[Value]) -> BTreeSet<String> {
    ids(list).into_iter().collect()
}

#[tokio::test]
async fn subscriptions_list_hides_canceled_by_default_and_supports_all_and_ended() {
    let m = mock(Config::new(7, ApiVersion::Endive)).await;
    let cus = customer(&m);
    let price = monthly(&m, 1000);
    let active = start(&m, &cus, &[(&price, 1)], false);
    let incomplete = start(&m, &cus, &[(&price, 1)], true);
    let canceled = start(&m, &cus, &[(&price, 1)], false);
    m.run(
        &m.platform(),
        Flow::CancelSubscription {
            id: canceled.clone(),
            at_period_end: false,
        },
    )
    .unwrap();
    let expired = start(&m, &cus, &[(&price, 1)], true);
    // The two incomplete ones expire after 23 hours: one is kept incomplete by starting
    // it later.
    m.step(23 * HOUR).await.unwrap();
    let late = start(&m, &cus, &[(&price, 1)], true);
    let of = |s: &[&String]| s.iter().map(|x| (*x).clone()).collect::<BTreeSet<String>>();

    let default = page_all(&m, "/v1/subscriptions").await;
    assert_eq!(
        set(&default),
        of(&[&active, &incomplete, &expired, &late]),
        "canceled hidden; incomplete_expired shown"
    );
    let all = page_all(&m, "/v1/subscriptions?status=all").await;
    assert_eq!(
        set(&all),
        of(&[&active, &incomplete, &canceled, &expired, &late])
    );
    let ended = page_all(&m, "/v1/subscriptions?status=ended").await;
    assert_eq!(set(&ended), of(&[&incomplete, &canceled, &expired]));
    let only = |status: &'static str| {
        let m = &m;
        async move { set(&page_all(m, &format!("/v1/subscriptions?status={status}")).await) }
    };
    assert_eq!(only("canceled").await, of(&[&canceled]));
    assert_eq!(only("active").await, of(&[&active]));
    assert_eq!(only("incomplete").await, of(&[&late]));
    assert_eq!(
        only("incomplete_expired").await,
        of(&[&incomplete, &expired])
    );
    let by_customer = page_all(&m, &format!("/v1/subscriptions?customer={cus}&status=all")).await;
    assert_eq!(by_customer.len(), 5);
    let by_price = page_all(&m, &format!("/v1/subscriptions?price={price}")).await;
    assert_eq!(by_price.len(), 4);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn subscription_items_list_in_creation_order_under_its_parent() {
    let m = mock(Config::new(7, ApiVersion::Endive)).await;
    let cus = customer(&m);
    let (a, b) = (monthly(&m, 1000), monthly(&m, 250));
    let sub = start(&m, &cus, &[(&a, 1), (&b, 2)], false);
    let other = start(&m, &cus, &[(&a, 1), (&b, 1)], false);

    let r = get(&m, "/v1/subscription_items").await;
    assert_eq!(r.status(), 400, "the parent is required");
    let items = page_all(&m, &format!("/v1/subscription_items?subscription={sub}")).await;
    assert_eq!(items.len(), 2);
    let prices: Vec<&str> = items
        .iter()
        .map(|i| i["price"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(prices, [a.as_str(), b.as_str()], "creation ascending");
    assert!(items.iter().all(|i| i["subscription"] == sub.as_str()));
    assert_eq!(items[1]["quantity"], 2);
    // Pages of one keep the order.
    let first = json(
        get(
            &m,
            &format!("/v1/subscription_items?subscription={sub}&limit=1"),
        )
        .await,
    )
    .await;
    assert_eq!(first["has_more"], true);
    assert_eq!(first["data"][0]["id"], items[0]["id"]);
    let own = items[0]["id"].as_str().unwrap();
    let next = format!("/v1/subscription_items?subscription={sub}&starting_after={own}");
    let page = json(get(&m, &next).await).await;
    assert_eq!(
        ids(page["data"].as_array().unwrap()),
        [items[1]["id"].as_str().unwrap()]
    );
    // A cursor from another subscription's items, or naming nothing, is refused: 400 with
    // no `code` (calibration T.19).
    let theirs = page_all(&m, &format!("/v1/subscription_items?subscription={other}")).await;
    let foreign = theirs[0]["id"].as_str().unwrap();
    for param in ["starting_after", "ending_before"] {
        for id in [foreign, "si_x"] {
            let path = format!("/v1/subscription_items?subscription={sub}&{param}={id}");
            let r = get(&m, &path).await;
            assert_eq!(r.status(), 400, "{path}");
            let error = &json(r).await["error"];
            assert_eq!(error["type"], "invalid_request_error", "{path}");
            assert_eq!(error["code"], Value::Null, "{path}");
            assert_eq!(error["param"], param, "{path}");
            assert_eq!(
                error["message"],
                format!("Subscription {sub} does not have a subscription item with ID {id}"),
                "{path}"
            );
        }
    }
    // Each item retrieves as listed.
    for item in &items {
        let id = item["id"].as_str().unwrap();
        let got = json(get(&m, &format!("/v1/subscription_items/{id}")).await).await;
        assert_eq!(&got, item);
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// Checks the subscription's embedded items against their list and its period fields at
/// every version; the one period they all show.
async fn periods(m: &MockStripe, sub: &str) -> (i64, i64) {
    let mut periods = Vec::new();
    for v in ApiVersion::ALL {
        let h = [("Stripe-Version", v.as_str())];
        let body = json(get_with(m, &format!("/v1/subscriptions/{sub}"), &h).await).await;
        let embedded = &body["items"];
        let url = embedded["url"].as_str().unwrap();
        assert_eq!(url, format!("/v1/subscription_items?subscription={sub}"));
        let listed = json(get_with(m, url, &h).await).await;
        assert_eq!(embedded["data"], listed["data"], "at {}", v.as_str());
        assert_eq!(embedded["has_more"], listed["has_more"]);
        if v == ApiVersion::Acacia {
            periods.push((
                body["current_period_start"].as_i64().unwrap(),
                body["current_period_end"].as_i64().unwrap(),
            ));
            assert!(embedded["data"][0].get("current_period_start").is_none());
        } else {
            assert!(body.get("current_period_end").is_none(), "{}", v.as_str());
            for item in embedded["data"].as_array().unwrap() {
                periods.push((
                    item["current_period_start"].as_i64().unwrap(),
                    item["current_period_end"].as_i64().unwrap(),
                ));
            }
        }
    }
    let distinct: BTreeSet<(i64, i64)> = periods.iter().copied().collect();
    assert_eq!(distinct.len(), 1, "{periods:?}");
    *distinct.iter().next().unwrap()
}

/// The embedded `items` equal the list at its `url`, at every version; acacia shows the
/// period on the subscription, the newer versions on each item, the same after a renewal.
#[tokio::test]
async fn embedded_items_and_periods_follow_the_items_at_every_version() {
    let m = mock(Config::new(7, ApiVersion::Endive)).await;
    let cus = customer(&m);
    let (a, b) = (monthly(&m, 1000), monthly(&m, 250));
    let sub = start(&m, &cus, &[(&a, 1), (&b, 3)], false);
    let (start_s, end_s) = periods(&m, &sub).await;
    assert_eq!(start_s, m.now().unix_seconds());
    m.advance_to(SimTime(end_s * 1000)).await.unwrap();
    let (renewed_start, renewed_end) = periods(&m, &sub).await;
    assert_eq!(renewed_start, end_s);
    assert!(renewed_end > end_s);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// `subscription.items` embeds every item, past `nested_list_page_size`, at every version:
/// in a retrieve, in `customer.subscription.created` and in the renewal's
/// `customer.subscription.updated`, whose `previous_attributes.items.data` holds the earlier
/// items (calibration T.16).
#[tokio::test]
async fn embedded_items_are_not_cut_at_the_page_size() {
    for v in ApiVersion::ALL {
        let mut c = Config::new(7, v);
        c.payloads.nested_list_page_size = 2;
        let m = mock(c).await;
        let cus = customer(&m);
        let prices: Vec<String> = (1..=3).map(|n| monthly(&m, 100 * n)).collect();
        let items: Vec<(&str, u32)> = prices.iter().map(|p| (p.as_str(), 1)).collect();
        let sub = start(&m, &cus, &items, false);
        let listed = page_all(&m, &format!("/v1/subscription_items?subscription={sub}")).await;
        assert_eq!(listed.len(), 3);
        let check = |embedded: &Value, what: &str| {
            assert_eq!(
                embedded["data"].as_array().unwrap(),
                &listed,
                "{what} at {}",
                v.as_str()
            );
            assert_eq!(embedded["has_more"], false, "{what} at {}", v.as_str());
            assert_eq!(embedded["total_count"], 3, "{what} at {}", v.as_str());
        };
        let body = json(get(&m, &format!("/v1/subscriptions/{sub}")).await).await;
        check(&body["items"], "the retrieve");
        let created = json(get(&m, "/v1/events?type=customer.subscription.created").await).await;
        check(
            &created["data"][0]["data"]["object"]["items"],
            "customer.subscription.created",
        );
        // The renewal's update shows every item; from dahlia, where the period is on each
        // item, the earlier items are in `previous_attributes`.
        let end = SimTime(body["billing_cycle_anchor"].as_i64().unwrap() * 1000);
        let before = listed.clone();
        m.advance_to(end.plus(Duration::from_secs(32 * 24 * 3600)))
            .await
            .unwrap();
        let listed = page_all(&m, &format!("/v1/subscription_items?subscription={sub}")).await;
        let updated = page_all(&m, "/v1/events?type=customer.subscription.updated").await;
        let renewal = updated
            .iter()
            .find(|e| {
                e["data"]["previous_attributes"]
                    .as_object()
                    .is_some_and(|p| p.contains_key("latest_invoice"))
            })
            .expect("a renewal's update");
        let items = &renewal["data"]["object"]["items"];
        assert_eq!(
            items["data"].as_array().unwrap().len(),
            3,
            "at {}",
            v.as_str()
        );
        assert_eq!(items["has_more"], false);
        assert_eq!(items["total_count"], 3);
        assert_eq!(
            items["data"].as_array().unwrap(),
            &listed,
            "at {}",
            v.as_str()
        );
        let previous = &renewal["data"]["previous_attributes"];
        if v == ApiVersion::Acacia {
            assert!(previous.get("items").is_none(), "{previous}");
        } else {
            assert_ne!(before, listed, "the items' period moved");
            assert_eq!(
                previous["items"]["data"].as_array().unwrap(),
                &before,
                "at {}",
                v.as_str()
            );
        }
        assert_eq!(m.validation_failures(), Vec::<String>::new());
    }
}

/// An invoice's `lines` stay cut at `nested_list_page_size`, with `has_more` true and
/// `total_count` the full count, in a retrieve and in `invoice.created` (calibration T.17):
/// a line past the page is in neither, only in the lines list.
#[tokio::test]
async fn invoice_lines_are_cut_at_the_page_in_a_retrieve_and_in_events() {
    for v in ApiVersion::ALL {
        let mut c = Config::new(7, v);
        c.payloads.nested_list_page_size = 2;
        let m = mock(c).await;
        let cus = customer(&m);
        let prices: Vec<String> = (1..=3).map(|n| monthly(&m, 100 * n)).collect();
        let items: Vec<(&str, u32)> = prices.iter().map(|p| (p.as_str(), 1)).collect();
        let sub = start(&m, &cus, &items, false);
        let body = json(get(&m, &format!("/v1/subscriptions/{sub}")).await).await;
        let inv = body["latest_invoice"].as_str().unwrap().to_owned();
        let all = page_all(&m, &format!("/v1/invoices/{inv}/lines")).await;
        assert_eq!(all.len(), 3);
        let check = |lines: &Value, what: &str| {
            assert_eq!(
                lines["data"].as_array().unwrap(),
                &all[..2],
                "{what} at {}",
                v.as_str()
            );
            assert_eq!(lines["has_more"], true, "{what} at {}", v.as_str());
            assert_eq!(lines["total_count"], 3, "{what} at {}", v.as_str());
        };
        check(
            &json(get(&m, &format!("/v1/invoices/{inv}")).await).await["lines"],
            "the retrieve",
        );
        let created = json(get(&m, "/v1/events?type=invoice.created").await).await;
        check(
            &created["data"][0]["data"]["object"]["lines"],
            "invoice.created",
        );
        assert_eq!(m.validation_failures(), Vec::<String>::new());
    }
}

#[tokio::test]
async fn subscription_links_expand() {
    let m = mock(Config::new(7, ApiVersion::Endive)).await;
    let cus = customer(&m);
    let price = monthly(&m, 1000);
    let sub = start(&m, &cus, &[(&price, 1)], false);
    let plain = json(get(&m, &format!("/v1/subscriptions/{sub}")).await).await;
    assert_eq!(plain["customer"], cus.as_str());
    let invoice = plain["latest_invoice"].as_str().unwrap().to_owned();
    assert_eq!(plain["default_payment_method"], Value::Null);
    let path = format!(
        "/v1/subscriptions/{sub}?expand[]=customer&expand[]=latest_invoice&expand[]=default_payment_method"
    );
    let body = json(get(&m, &path).await).await;
    assert_eq!(body["customer"]["id"], cus.as_str());
    assert_eq!(body["customer"]["object"], "customer");
    assert_eq!(body["latest_invoice"]["id"], invoice.as_str());
    assert_eq!(body["latest_invoice"]["status"], "paid");
    assert_eq!(
        body["latest_invoice"]["billing_reason"],
        "subscription_create"
    );
    assert_eq!(body["default_payment_method"], Value::Null);
    // The same through the list.
    let listed = json(get(&m, "/v1/subscriptions?expand[]=data.customer").await).await;
    assert_eq!(listed["data"][0]["customer"]["id"], cus.as_str());
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// `invoice.upcoming` at each default version: its `data.object` is an invoice without an
/// `id`, which the spec's validation allows for it alone, and it previews the renewal.
#[tokio::test]
async fn invoice_upcoming_renders_a_preview_without_an_id_at_every_version() {
    for v in ApiVersion::ALL {
        let m = mock(Config::new(7, v)).await;
        let cus = customer(&m);
        let price = monthly(&m, 1000);
        let sub = start(&m, &cus, &[(&price, 2)], false);
        let r = get_with(
            &m,
            &format!("/v1/subscriptions/{sub}"),
            &[("Stripe-Version", ApiVersion::Acacia.as_str())],
        )
        .await;
        let end = json(r).await["current_period_end"].as_i64().unwrap();
        m.advance_to(SimTime(end * 1000)).await.unwrap();
        let events = page_all(&m, "/v1/events?type=invoice.upcoming").await;
        assert_eq!(events.len(), 1, "at {}", v.as_str());
        let e = &events[0];
        assert_eq!(e["api_version"], v.as_str());
        assert!(e["data"].get("previous_attributes").is_none());
        let preview = &e["data"]["object"];
        assert_eq!(preview["object"], "invoice");
        assert!(preview.get("id").is_none(), "{preview}");
        assert_eq!(preview["status"], "draft");
        assert_eq!(preview["customer"], cus.as_str());
        assert_eq!(preview["total"], 2000);
        assert_eq!(preview["billing_reason"], "subscription_cycle");
        // It names no invoice, not even the renewal draft it previews.
        let draft =
            json(get(&m, &format!("/v1/subscriptions/{sub}")).await).await["latest_invoice"]
                .as_str()
                .unwrap()
                .to_owned();
        assert!(!preview.to_string().contains(&draft), "{preview}");
        assert_eq!(
            preview["lines"]["url"],
            format!("/v1/invoices/upcoming/lines?subscription={sub}")
        );
        // By ID too.
        let id = e["id"].as_str().unwrap();
        let one = json(get(&m, &format!("/v1/events/{id}")).await).await;
        assert_eq!(&one, e);
        assert_eq!(
            m.validation_failures(),
            Vec::<String>::new(),
            "{}",
            v.as_str()
        );
    }
}

/// `cancel_at` (calibration T.14): null on a new subscription; set to the current period's
/// end, at every version, when it is set to cancel at its period end, and named in that
/// `customer.subscription.updated`'s `previous_attributes`.
#[tokio::test]
async fn cancel_at_is_the_period_end_once_set_to_cancel() {
    let m = mock(Config::new(7, ApiVersion::Endive)).await;
    let cus = customer(&m);
    let price = monthly(&m, 1000);
    let sub = start(&m, &cus, &[(&price, 1)], false);
    let path = format!("/v1/subscriptions/{sub}");
    for v in ApiVersion::ALL {
        let body = json(get_with(&m, &path, &[("Stripe-Version", v.as_str())]).await).await;
        assert_eq!(body["cancel_at"], Value::Null, "{v:?}");
    }
    m.step(HOUR).await.unwrap();
    m.run(
        &m.platform(),
        Flow::CancelSubscription {
            id: sub.clone(),
            at_period_end: true,
        },
    )
    .unwrap();
    let now = m.now().unix_seconds();
    let end = json(get(&m, &path).await).await["items"]["data"][0]["current_period_end"]
        .as_i64()
        .unwrap();
    for v in ApiVersion::ALL {
        let body = json(get_with(&m, &path, &[("Stripe-Version", v.as_str())]).await).await;
        assert_eq!(body["cancel_at"], end, "{v:?}");
        assert_eq!(body["canceled_at"], now, "{v:?}");
        assert_eq!(body["cancel_at_period_end"], true, "{v:?}");
    }
    let events = json(get(&m, "/v1/events?type=customer.subscription.updated").await).await;
    let prev = &events["data"][0]["data"]["previous_attributes"];
    assert_eq!(prev["cancel_at"], Value::Null, "{prev}");
    assert!(
        prev.as_object().unwrap().contains_key("cancel_at"),
        "{prev}"
    );
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// A draft that leaves `draft` without being finalized freezes its customer copies too: the
/// customer-delete cascade marks a renewal's draft uncollectible (A.3), and the invoice keeps
/// the customer's last name and email; its `invoice.updated` does not list them.
#[tokio::test]
async fn a_draft_marked_uncollectible_keeps_its_customer_copies() {
    let m = mock(Config::new(7, ApiVersion::Endive)).await;
    let cus = customer(&m);
    let price = monthly(&m, 1000);
    let sub = start(&m, &cus, &[(&price, 1)], false);
    let end = json(get(&m, &format!("/v1/subscriptions/{sub}")).await).await["items"]["data"][0]
        ["current_period_end"]
        .as_i64()
        .unwrap();
    let wait = (end - m.now().unix_seconds()) as u64 + 1;
    m.step(Duration::from_secs(wait)).await.unwrap();
    let drafts =
        json(get(&m, &format!("/v1/invoices?subscription={sub}&status=draft")).await).await;
    let draft = drafts["data"][0]["id"]
        .as_str()
        .expect("a renewal draft")
        .to_owned();
    m.run(&m.platform(), Flow::DeleteCustomer { id: cus.clone() })
        .unwrap();
    for v in ApiVersion::ALL {
        let body = json(
            get_with(
                &m,
                &format!("/v1/invoices/{draft}"),
                &[("Stripe-Version", v.as_str())],
            )
            .await,
        )
        .await;
        assert_eq!(body["status"], "uncollectible", "{v:?}");
        assert_eq!(body["customer_name"], "Jo", "{v:?}");
        assert_eq!(body["customer_email"], "jo@example.com", "{v:?}");
    }
    let events = json(get(&m, "/v1/events?type=invoice.updated&limit=100").await).await;
    let update = events["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["data"]["object"]["id"] == draft.as_str())
        .expect("the draft's invoice.updated");
    let prev = update["data"]["previous_attributes"].as_object().unwrap();
    assert_eq!(prev.get("status"), Some(&Value::from("draft")), "{prev:?}");
    assert!(!prev.contains_key("customer_name"), "{prev:?}");
    assert!(!prev.contains_key("customer_email"), "{prev:?}");
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}
