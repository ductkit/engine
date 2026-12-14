//! Invoices, invoice items, their lines and invoice payments over HTTP, made by the invoice
//! flows: sub-lists and embedded lists, filters, expansion, deletion, and what acacia lacks.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::time::Duration;

use common::{Receiver, get_with, json, mock, page_all};
use ductkit_stripe_mock::{
    ApiVersion, Config, DestinationConfig, Flow, InvoiceOutcome, MockStripe, ObjectKey, ObjectType,
    PayloadFormat, thin_event_types,
};
use serde_json::Value;

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

fn assert_valid(m: &MockStripe) {
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

fn customer(m: &MockStripe) -> String {
    let run = m
        .run(
            &m.platform(),
            Flow::CreateCustomer {
                email: Some("billed@example.com".into()),
                name: Some("Billed".into()),
            },
        )
        .unwrap();
    run.created[0].id.clone()
}

/// A one-time price of `unit_amount` usd, of a new product.
fn price(m: &MockStripe, unit_amount: i64) -> String {
    let product = m
        .run(
            &m.platform(),
            Flow::CreateProduct {
                name: "Hours".into(),
            },
        )
        .unwrap()
        .created[0]
        .id
        .clone();
    let run = m
        .run(
            &m.platform(),
            Flow::CreatePrice {
                product,
                unit_amount,
                currency: "usd".into(),
                recurring: None,
            },
        )
        .unwrap();
    run.created[0].id.clone()
}

/// The IDs of the keys of type `ty`, in creation order.
fn all_of(created: &[ObjectKey], ty: ObjectType) -> Vec<String> {
    created
        .iter()
        .filter(|k| k.ty == ty)
        .map(|k| k.id.clone())
        .collect()
}

/// Runs a one-off invoice of `lines` of `price` (quantities 1, 2, ...) for `customer`;
/// returns the run's created keys.
fn invoice(
    m: &MockStripe,
    customer: &str,
    price: &str,
    lines: u32,
    outcome: InvoiceOutcome,
) -> Vec<ObjectKey> {
    m.run(
        &m.platform(),
        Flow::OneOffInvoice {
            customer: customer.to_owned(),
            lines: (1..=lines).map(|q| (price.to_owned(), q)).collect(),
            outcome: Some(outcome),
        },
    )
    .unwrap()
    .created
}

fn one(created: &[ObjectKey], ty: ObjectType) -> String {
    let ids = all_of(created, ty);
    assert_eq!(ids.len(), 1, "{ty:?}");
    ids[0].clone()
}

fn item(m: &MockStripe, customer: &str, price: &str) -> String {
    let run = m
        .run(
            &m.platform(),
            Flow::CreateInvoiceItem {
                customer: customer.to_owned(),
                price: price.to_owned(),
                quantity: 1,
            },
        )
        .unwrap();
    one(&run.created, ObjectType::InvoiceItem)
}

async fn get_at(m: &MockStripe, path: &str, v: ApiVersion) -> (u16, Value) {
    let r = get_with(m, path, &[("Stripe-Version", v.as_str())]).await;
    let status = r.status().as_u16();
    (status, json(r).await)
}

async fn ok_at(m: &MockStripe, path: &str, v: ApiVersion) -> Value {
    let (status, body) = get_at(m, path, v).await;
    assert_eq!(status, 200, "GET {path} at {}: {body}", v.as_str());
    body
}

fn ids(items: &Value) -> Vec<String> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap().to_owned())
        .collect()
}

/// The embedded `lines` are the sub-list's first page: newest first, with the sub-list's
/// path as `url`; the sub-list pages through every line once, either way.
#[tokio::test]
async fn embedded_lines_are_the_first_page_of_the_lines_sub_list() {
    let m = mock(config()).await;
    let (cus, p) = (customer(&m), price(&m, 100));
    let created = invoice(&m, &cus, &p, 12, InvoiceOutcome::Paid);
    let inv = one(&created, ObjectType::Invoice);
    let mut newest_first = all_of(&created, ObjectType::InvoiceLineItem);
    newest_first.reverse();
    assert_eq!(newest_first.len(), 12);
    for v in ApiVersion::ALL {
        let body = ok_at(&m, &format!("/v1/invoices/{inv}"), v).await;
        let embedded = &body["lines"];
        let url = format!("/v1/invoices/{inv}/lines");
        assert_eq!(embedded["object"], "list");
        assert_eq!(embedded["url"], url.as_str());
        assert_eq!(embedded["has_more"], true);
        assert_eq!(embedded["total_count"], 12);
        assert_eq!(ids(&embedded["data"]), newest_first[..10]);
        let page = ok_at(&m, &url, v).await;
        assert_eq!(page["url"], url.as_str());
        assert_eq!(
            page["data"].as_array().unwrap()[..10],
            embedded["data"].as_array().unwrap()[..]
        );
        // Paged forward five at a time, then back from the last.
        let mut seen = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let path = match &after {
                Some(id) => format!("{url}?limit=5&starting_after={id}"),
                None => format!("{url}?limit=5"),
            };
            let page = ok_at(&m, &path, v).await;
            seen.extend(ids(&page["data"]));
            after = seen.last().cloned();
            if page["has_more"] != true {
                break;
            }
        }
        assert_eq!(seen, newest_first);
        let before = ok_at(
            &m,
            &format!("{url}?limit=3&ending_before={}", newest_first[11]),
            v,
        )
        .await;
        assert_eq!(ids(&before["data"]), newest_first[8..11]);
    }
    assert_valid(&m);
}

/// `expand[]=payments` embeds the invoice's payments: the list at its `url`, oldest first.
#[tokio::test]
async fn expanded_payments_are_the_invoice_payments_list() {
    let m = mock(config()).await;
    let (cus, p) = (customer(&m), price(&m, 400));
    let paid = invoice(&m, &cus, &p, 1, InvoiceOutcome::Paid);
    let inv = one(&paid, ObjectType::Invoice);
    let inpay = one(&paid, ObjectType::InvoicePayment);
    let pi = one(&paid, ObjectType::PaymentIntent);
    invoice(&m, &cus, &p, 1, InvoiceOutcome::FailedThenVoid);
    for v in [ApiVersion::Dahlia, ApiVersion::Endive] {
        let plain = ok_at(&m, &format!("/v1/invoices/{inv}"), v).await;
        assert!(plain.get("payments").is_none(), "{plain}");
        let body = ok_at(&m, &format!("/v1/invoices/{inv}?expand[]=payments"), v).await;
        let payments = &body["payments"];
        let url = format!("/v1/invoice_payments?invoice={inv}");
        assert_eq!(payments["url"], url.as_str());
        assert_eq!(ids(&payments["data"]), [inpay.as_str()]);
        let listed = ok_at(&m, &url, v).await;
        assert_eq!(listed["data"], payments["data"]);
        let p = &payments["data"][0];
        assert_eq!(p["status"], "paid");
        assert_eq!(p["payment"]["payment_intent"], pi.as_str());
        assert_eq!(p["amount_paid"], 400);
        // Filtered by its intent.
        let by_pi = ok_at(
            &m,
            &format!(
                "/v1/invoice_payments?payment[type]=payment_intent&payment[payment_intent]={pi}"
            ),
            v,
        )
        .await;
        assert_eq!(ids(&by_pi["data"]), [inpay.as_str()]);
    }
    // Two invoices, two payments: the voided invoice's stays open.
    let all = ok_at(&m, "/v1/invoice_payments", ApiVersion::Endive).await;
    let statuses: Vec<&str> = all["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["open", "paid"]);
    assert_valid(&m);
}

/// The invoice list filters, with invoices of several statuses and customers present.
#[tokio::test]
async fn invoice_list_filters_select_objects() {
    let m = mock(config()).await;
    let (a, b, p) = (customer(&m), customer(&m), price(&m, 300));
    let paid = one(
        &invoice(&m, &a, &p, 1, InvoiceOutcome::Paid),
        ObjectType::Invoice,
    );
    m.step(Duration::from_secs(10)).await.unwrap();
    let void = one(
        &invoice(&m, &a, &p, 1, InvoiceOutcome::FailedThenVoid),
        ObjectType::Invoice,
    );
    m.step(Duration::from_secs(10)).await.unwrap();
    let uncollectible = one(
        &invoice(&m, &b, &p, 1, InvoiceOutcome::Uncollectible),
        ObjectType::Invoice,
    );
    let deleted = one(
        &invoice(&m, &b, &p, 1, InvoiceOutcome::DeletedDraft),
        ObjectType::Invoice,
    );
    let listed = |page: &Value| ids(&page["data"]);
    let m = &m;
    let at = async move |path: &str| ok_at(m, path, ApiVersion::Endive).await;
    // Newest first; the deleted draft is gone.
    let all = at("/v1/invoices").await;
    assert_eq!(
        listed(&all),
        [uncollectible.clone(), void.clone(), paid.clone()]
    );
    assert!(!listed(&all).contains(&deleted));
    for (query, want) in [
        ("status=paid", vec![paid.clone()]),
        ("status=void", vec![void.clone()]),
        ("status=uncollectible", vec![uncollectible.clone()]),
        ("status=open", vec![]),
        ("status=draft", vec![]),
        (
            &format!("customer={a}") as &str,
            vec![void.clone(), paid.clone()],
        ),
        (
            &format!("customer={b}&status=uncollectible"),
            vec![uncollectible.clone()],
        ),
    ] {
        assert_eq!(
            listed(&at(&format!("/v1/invoices?{query}")).await),
            want,
            "{query}"
        );
    }
    let t = all["data"][1]["created"].as_i64().unwrap();
    assert_eq!(
        listed(&at(&format!("/v1/invoices?created[gte]={t}")).await),
        [uncollectible.clone(), void.clone()]
    );
    assert_eq!(
        listed(&at(&format!("/v1/invoices?created[lt]={t}")).await),
        [paid]
    );
    assert_valid(m);
}

/// The invoice item list's `created` bounds read the items' `date`, and its other filters
/// select pending and billed items.
#[tokio::test]
async fn invoiceitems_created_filter_reads_date() {
    let m = mock(config()).await;
    let (a, b, p) = (customer(&m), customer(&m), price(&m, 250));
    let early = item(&m, &a, &p);
    m.step(Duration::from_secs(60)).await.unwrap();
    let late = item(&m, &b, &p);
    let billed = invoice(&m, &b, &p, 1, InvoiceOutcome::Uncollectible);
    let (inv, own) = (
        one(&billed, ObjectType::Invoice),
        one(&billed, ObjectType::InvoiceItem),
    );
    let m = &m;
    let at = async move |path: String| ok_at(m, &path, ApiVersion::Endive).await;
    let all = at("/v1/invoiceitems".into()).await;
    // Both pending items stay pending: a one-off invoice takes up none (T.9).
    assert_eq!(
        ids(&all["data"]),
        [own.clone(), late.clone(), early.clone()]
    );
    let date = |i: usize| all["data"][i]["date"].as_i64().unwrap();
    assert_eq!(date(1) - date(2), 60);
    assert!(all["data"][0].get("created").is_none());
    let gt = at(format!("/v1/invoiceitems?created[gt]={}", date(2))).await;
    assert_eq!(ids(&gt["data"]), [own.clone(), late.clone()]);
    let lte = at(format!("/v1/invoiceitems?created[lte]={}", date(2))).await;
    assert_eq!(ids(&lte["data"]), [early.as_str()]);
    let exact = at(format!("/v1/invoiceitems?created={}", date(1))).await;
    assert_eq!(ids(&exact["data"]), [own.clone(), late.clone()]);
    for (query, want) in [
        (
            "pending=true".to_string(),
            vec![late.clone(), early.clone()],
        ),
        ("pending=false".to_string(), vec![own.clone()]),
        (format!("invoice={inv}"), vec![own.clone()]),
        (format!("customer={a}"), vec![early.clone()]),
    ] {
        let page = at(format!("/v1/invoiceitems?{query}")).await;
        assert_eq!(ids(&page["data"]), want, "{query}");
    }
    assert_valid(m);
}

/// The invoice links expand over HTTP: the invoice's customer, an item's invoice, a line's
/// invoice item, and an acacia invoice's intent and charge.
#[tokio::test]
async fn invoice_links_expand() {
    let m = mock(config()).await;
    let (cus, p) = (customer(&m), price(&m, 800));
    let created = invoice(&m, &cus, &p, 2, InvoiceOutcome::Paid);
    let inv = one(&created, ObjectType::Invoice);
    let items = all_of(&created, ObjectType::InvoiceItem);
    let (pi, ch) = (
        one(&created, ObjectType::PaymentIntent),
        one(&created, ObjectType::Charge),
    );
    for v in ApiVersion::ALL {
        let body = ok_at(&m, &format!("/v1/invoices/{inv}?expand[]=customer"), v).await;
        assert_eq!(body["customer"]["id"], cus.as_str());
        assert_eq!(body["customer"]["object"], "customer");
        let body = ok_at(
            &m,
            &format!("/v1/invoiceitems/{}?expand[]=invoice", items[0]),
            v,
        )
        .await;
        assert_eq!(body["invoice"]["id"], inv.as_str());
        assert_eq!(body["invoice"]["object"], "invoice");
        let list = ok_at(&m, "/v1/invoiceitems?expand[]=data.invoice", v).await;
        assert!(
            list["data"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["invoice"]["id"] == inv.as_str())
        );
    }
    // A line's `invoice_item` is expandable at acacia only: from dahlia it is a plain ID
    // under `parent`.
    let lines = ok_at(
        &m,
        &format!("/v1/invoices/{inv}/lines?expand[]=data.invoice_item"),
        ApiVersion::Acacia,
    )
    .await;
    let expanded: Vec<&Value> = lines["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| &l["invoice_item"])
        .collect();
    assert_eq!(expanded.len(), 2);
    for (e, id) in expanded.iter().zip(items.iter().rev()) {
        assert_eq!(e["id"], id.as_str(), "{e}");
        assert_eq!(e["object"], "invoiceitem");
    }
    for v in [ApiVersion::Dahlia, ApiVersion::Endive] {
        let lines = ok_at(&m, &format!("/v1/invoices/{inv}/lines"), v).await;
        for (l, id) in lines["data"]
            .as_array()
            .unwrap()
            .iter()
            .zip(items.iter().rev())
        {
            assert_eq!(
                l["parent"]["invoice_item_details"]["invoice_item"],
                id.as_str()
            );
        }
    }
    let acacia = ok_at(&m, &format!("/v1/invoices/{inv}"), ApiVersion::Acacia).await;
    assert_eq!(acacia["payment_intent"], pi.as_str());
    assert_eq!(acacia["charge"], ch.as_str());
    let acacia = ok_at(
        &m,
        &format!("/v1/invoices/{inv}?expand[]=payment_intent&expand[]=charge"),
        ApiVersion::Acacia,
    )
    .await;
    assert_eq!(acacia["payment_intent"]["id"], pi.as_str());
    assert_eq!(acacia["payment_intent"]["status"], "succeeded");
    assert_eq!(acacia["charge"]["id"], ch.as_str());
    assert_eq!(acacia["charge"]["invoice"], inv.as_str());
    assert_valid(&m);
}

/// A deleted draft and a deleted invoice item are 404 (I.2), and so is a deleted invoice's
/// lines sub-list; neither is listed.
#[tokio::test]
async fn deleted_drafts_items_and_their_lines_are_404() {
    let m = mock(config()).await;
    let (cus, p) = (customer(&m), price(&m, 100));
    let pending = item(&m, &cus, &p);
    m.run(
        &m.platform(),
        Flow::DeleteInvoiceItem {
            id: pending.clone(),
        },
    )
    .unwrap();
    let created = invoice(&m, &cus, &p, 2, InvoiceOutcome::DeletedDraft);
    let inv = one(&created, ObjectType::Invoice);
    let mut items = all_of(&created, ObjectType::InvoiceItem);
    items.push(pending);
    for v in ApiVersion::ALL {
        let mut paths = vec![
            (format!("/v1/invoices/{inv}"), "invoice", inv.clone()),
            (format!("/v1/invoices/{inv}/lines"), "invoice", inv.clone()),
        ];
        for id in &items {
            paths.push((format!("/v1/invoiceitems/{id}"), "invoiceitem", id.clone()));
        }
        for (path, object, id) in paths {
            let (status, body) = get_at(&m, &path, v).await;
            assert_eq!(status, 404, "{path} at {}", v.as_str());
            assert_eq!(body["error"]["code"], "resource_missing");
            assert_eq!(
                body["error"]["message"],
                format!("No such {object}: '{id}'")
            );
        }
        assert_eq!(
            ok_at(&m, "/v1/invoices", v).await["data"],
            Value::Array(vec![])
        );
        assert_eq!(
            ok_at(&m, "/v1/invoiceitems", v).await["data"],
            Value::Array(vec![])
        );
    }
    assert_valid(&m);
}

/// Invoice payments exist from dahlia (spec 5.3). At acacia no snapshot shows one: not its
/// routes, nor an invoice's `payments`, nor `/v1/events` of an acacia account, nor a
/// delivery to an acacia destination, nor the truth reads. The acacia invoice names its
/// intent and charge instead. The mock lists and delivers thin events whatever the
/// account's version (assumed), so the payment's thin twin still is.
#[tokio::test]
async fn invoice_payments_are_absent_at_acacia_everywhere() {
    let rx = Receiver::ok().await;
    let m = mock(Config::new(7, ApiVersion::Acacia)).await;
    let snapshot = |name: &str, v: Option<ApiVersion>, payload| DestinationConfig {
        name: name.into(),
        url: rx.url(&format!("/{name}")),
        payload,
        enabled_events: match payload {
            PayloadFormat::Snapshot => vec!["*".into()],
            PayloadFormat::Thin => thin_event_types(),
        },
        secret: "whsec_test_one".into(),
        api_version: v,
        connect: false,
        events_from: Vec::new(),
    };
    m.add_destination(snapshot("acacia", None, PayloadFormat::Snapshot))
        .unwrap();
    m.add_destination(snapshot(
        "dahlia",
        Some(ApiVersion::Dahlia),
        PayloadFormat::Snapshot,
    ))
    .unwrap();
    m.add_destination(snapshot("thin", None, PayloadFormat::Thin))
        .unwrap();
    let (cus, p) = (customer(&m), price(&m, 600));
    let created = invoice(&m, &cus, &p, 1, InvoiceOutcome::Paid);
    let inv = one(&created, ObjectType::Invoice);
    let inpay = one(&created, ObjectType::InvoicePayment);
    let (pi, ch) = (
        one(&created, ObjectType::PaymentIntent),
        one(&created, ObjectType::Charge),
    );
    m.step(Duration::from_secs(10)).await.unwrap();
    let acacia = ApiVersion::Acacia;

    for path in [
        "/v1/invoice_payments".to_string(),
        format!("/v1/invoice_payments/{inpay}"),
        format!("/v1/invoice_payments?invoice={inv}"),
    ] {
        assert_eq!(get_at(&m, &path, acacia).await.0, 404, "{path}");
    }
    let body = ok_at(&m, &format!("/v1/invoices/{inv}"), acacia).await;
    assert!(body.get("payments").is_none(), "{body}");
    assert_eq!(body["payment_intent"], pi.as_str());
    assert_eq!(body["charge"], ch.as_str());
    assert_eq!(body["paid"], true);
    // The expand paths are not versioned (see the report): naming `payments` at acacia is
    // accepted, and still shows no payment.
    let body = ok_at(&m, &format!("/v1/invoices/{inv}?expand[]=payments"), acacia).await;
    assert!(body.get("payments").is_none(), "{body}");
    // From dahlia, the same invoice has its payment.
    let dahlia = ok_at(
        &m,
        &format!("/v1/invoices/{inv}?expand[]=payments"),
        ApiVersion::Dahlia,
    )
    .await;
    assert_eq!(ids(&dahlia["payments"]["data"]), [inpay.as_str()]);

    // Events: the acacia account lists and delivers `invoice.paid`, but no invoice
    // payment's event; a dahlia destination of the same account gets it.
    let events = page_all(&m, "/v1/events?limit=100").await;
    let types: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert!(types.contains(&"invoice.paid"), "{types:?}");
    assert!(!types.contains(&"invoice_payment.paid"), "{types:?}");
    let timeline = m.event_timeline();
    let inpay_event = timeline
        .iter()
        .find(|e| e.ty == "invoice_payment.paid")
        .expect("the world recorded it");
    let (status, _) = get_at(&m, &format!("/v1/events/{}", inpay_event.id), acacia).await;
    assert_eq!(status, 404);
    let got = rx.requests();
    let delivered = |path: &str| -> Vec<String> {
        got.iter()
            .filter(|r| r.path == path)
            .map(|r| r.json()["type"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(delivered("/acacia").contains(&"invoice.paid".to_owned()));
    assert!(!delivered("/acacia").contains(&"invoice_payment.paid".to_owned()));
    assert!(delivered("/dahlia").contains(&"invoice_payment.paid".to_owned()));
    // Thin events carry no object, and the mock lists and delivers them whatever the
    // account's version (an assumed claim, not observed), so the payment's thin twin is
    // listed and delivered even here; its related object is served from dahlia only.
    let thin = page_all(&m, "/v2/core/events").await;
    let twin = thin
        .iter()
        .find(|e| e["type"] == "v1.invoice_payment.paid")
        .expect("the thin twin is listed");
    assert_eq!(
        Some(twin["id"].as_str().unwrap()),
        inpay_event.thin_id.as_deref()
    );
    let url = twin["related_object"]["url"].as_str().unwrap();
    assert_eq!(url, format!("/v1/invoice_payments/{inpay}"));
    assert_eq!(get_at(&m, url, acacia).await.0, 404);
    assert_eq!(
        ok_at(&m, url, ApiVersion::Dahlia).await["id"],
        inpay.as_str()
    );
    assert!(delivered("/thin").contains(&"v1.invoice.paid".to_owned()));
    assert!(delivered("/thin").contains(&"v1.invoice_payment.paid".to_owned()));
    // Truth reads at acacia hold no invoice payment.
    assert!(
        m.state(acacia)
            .keys()
            .all(|k| k.ty != ObjectType::InvoicePayment)
    );
    assert!(
        m.truth_log(acacia, 0..u64::MAX)
            .iter()
            .all(|e| e.key.ty != ObjectType::InvoicePayment)
    );
    assert_valid(&m);
}

/// Voiding an invoice cancels its intent with `cancellation_reason: void_invoice` (A.11), as
/// `payment_intent.canceled`'s `data.object` shows on every version's account.
#[tokio::test]
async fn payment_intent_canceled_by_a_void_shows_void_invoice() {
    for v in ApiVersion::ALL {
        let m = mock(Config::new(7, v)).await;
        let (cus, p) = (customer(&m), price(&m, 500));
        let created = invoice(&m, &cus, &p, 1, InvoiceOutcome::FailedThenVoid);
        let pi = one(&created, ObjectType::PaymentIntent);
        let events = page_all(&m, "/v1/events?type=payment_intent.canceled").await;
        assert_eq!(events.len(), 1, "at {}", v.as_str());
        let object = &events[0]["data"]["object"];
        assert_eq!(object["id"], pi.as_str());
        assert_eq!(object["status"], "canceled");
        assert_eq!(object["cancellation_reason"], "void_invoice");
        // An intent that was not canceled has none.
        let paid = invoice(&m, &cus, &p, 1, InvoiceOutcome::Paid);
        let paid_pi = one(&paid, ObjectType::PaymentIntent);
        let body = ok_at(&m, &format!("/v1/payment_intents/{paid_pi}"), v).await;
        assert_eq!(body["cancellation_reason"], Value::Null);
        assert_valid(&m);
    }
}
