//! Snapshot events, rendered when served, and `GET /v1/events` (spec 8.2, 9.3).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use common::{get, get_with, json, mock, page_all};
use ductkit_stripe_mock::{
    ApiVersion, ChangeKind, Config, EventInfo, Flow, InvoiceOutcome, MockStripe, ObjectKey,
    ObjectType, TruthEntry, TruthState,
};
use ductkit_stripe_world::CustomerChange;
use serde_json::{Map, Value, json};

// The one-off payment is two requests, a create and a confirm, so `payment_intent.created`
// shows the intent as its create step left it: `requires_payment_method` (A.13).

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

/// A config whose generator creates, updates, archives and deletes customers, products and
/// prices, pays, refunds and detaches cards, and bills invoices and invoice items.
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
    c
}

fn create_customer(m: &MockStripe) -> String {
    let run = m
        .run(
            &m.platform(),
            Flow::CreateCustomer {
                email: Some("a@example.com".into()),
                name: None,
            },
        )
        .expect("customer created");
    run.created[0].id.clone()
}

fn change_customer(m: &MockStripe, id: &str, change: CustomerChange) {
    m.run(
        &m.platform(),
        Flow::UpdateCustomer {
            id: id.to_string(),
            change,
        },
    )
    .expect("customer updated");
}

fn set_metadata(m: &MockStripe, id: &str, pairs: &[(&str, &str)]) {
    let metadata = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    change_customer(
        m,
        id,
        CustomerChange {
            metadata: Some(metadata),
            ..CustomerChange::default()
        },
    );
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

/// Every event `/v1/events` lists, newest first, paged 100 at a time.
async fn all_events(m: &MockStripe) -> Vec<Value> {
    page_all(m, "/v1/events?limit=100").await
}

/// `previous_attributes` laid over `object`, one level deep for objects; `null` means the
/// key was absent (or `null`) before.
fn overlay(object: &Value, previous: &Value) -> Value {
    let mut out = object.as_object().expect("an object").clone();
    for (k, pv) in previous
        .as_object()
        .expect("previous_attributes is an object")
    {
        match (pv, out.get_mut(k)) {
            (Value::Object(inner), Some(Value::Object(cur))) => {
                for (ik, iv) in inner {
                    if iv.is_null() {
                        cur.remove(ik);
                    } else {
                        cur.insert(ik.clone(), iv.clone());
                    }
                }
            }
            (Value::Null, _) => {
                out.remove(k);
            }
            _ => {
                out.insert(k.clone(), pv.clone());
            }
        }
    }
    Value::Object(out)
}

/// The object with its `null` values dropped, at the top level and one level down: the
/// overlay cannot tell a key that was `null` from one that was absent.
fn strip_nulls(v: &Value) -> Value {
    let strip = |m: &Map<String, Value>| -> Map<String, Value> {
        m.iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    let mut out = strip(v.as_object().expect("an object"));
    for v in out.values_mut() {
        if let Value::Object(inner) = v {
            *inner = strip(inner);
        }
    }
    Value::Object(out)
}

fn live(state: &TruthState) -> &Value {
    match state {
        TruthState::Live(v) => v,
        TruthState::Deleted => panic!("expected a live state"),
    }
}

/// A step: its flow, run and step number.
type StepId = (&'static str, u64, u32);

fn step_of(e: &TruthEntry) -> StepId {
    (e.cause.flow, e.cause.run, e.cause.step)
}

/// For every `*.updated` event, `data.object` is the subject at the end of the event's step,
/// and laying `previous_attributes` over it gives the subject before the step. A step may
/// write several objects, and an invoice's amounts and lines are other objects, so the
/// states compared are the subject's last entry by the event's `seq` and its last entry
/// before the step's first write. Each entry is rendered as of its own `seq`; at endive that
/// equals the render at the end of the entry's step, because every step writes an invoice
/// after its lines, and nothing written after it in a step (a payment intent, an invoice
/// payment) shows in an endive invoice by default.
#[tokio::test]
async fn previous_attributes_reconstruct_the_previous_version() {
    let m = mock(busy_config()).await;
    // Metadata changes, so nested diffs are covered too: added, changed, removed keys.
    let id = create_customer(&m);
    set_metadata(&m, &id, &[("a", "1"), ("b", "2")]);
    set_metadata(&m, &id, &[("a", "1"), ("b", "3"), ("c", "4")]);
    set_metadata(&m, &id, &[("c", "4")]);
    m.step(Duration::from_secs(6 * 3600)).await.unwrap();

    let log = m.truth_log(ApiVersion::Endive, 0..u64::MAX);
    let mut by_event: HashMap<&str, &TruthEntry> = HashMap::new();
    let mut by_key: HashMap<&ObjectKey, Vec<&TruthEntry>> = HashMap::new();
    let mut step_start: HashMap<StepId, u64> = HashMap::new();
    for e in &log {
        for id in &e.events {
            by_event.insert(id, e);
        }
        by_key.entry(&e.key).or_default().push(e);
        step_start.entry(step_of(e)).or_insert(e.seq);
    }
    let seq_of: HashMap<String, u64> = m
        .event_timeline()
        .into_iter()
        .map(|e| (e.id, e.seq))
        .collect();
    // The key's last entry at or before `seq`.
    let as_of = |key: &ObjectKey, seq: u64| -> &TruthEntry {
        by_key[key]
            .iter()
            .rev()
            .find(|e| e.seq <= seq)
            .copied()
            .unwrap_or_else(|| panic!("{key:?} has no entry by {seq}"))
    };
    let mut checked = BTreeMap::<String, usize>::new();
    let mut several_writes = 0;
    for ev in all_events(&m).await {
        let ty = ev["type"].as_str().unwrap();
        if !ty.ends_with(".updated") {
            continue;
        }
        let id = ev["id"].as_str().unwrap();
        let entry = by_event[id];
        assert_eq!(entry.kind, ChangeKind::Updated, "{id}");
        let end = as_of(&entry.key, seq_of[id]);
        assert_eq!(&ev["data"]["object"], live(&end.state), "{ty} {id}");
        let start = step_start[&step_of(entry)];
        let before = live(&as_of(&entry.key, start - 1).state);
        let rebuilt = overlay(&ev["data"]["object"], &ev["data"]["previous_attributes"]);
        assert_eq!(
            strip_nulls(&rebuilt),
            strip_nulls(before),
            "{ty} {id}: previous_attributes {}",
            ev["data"]["previous_attributes"]
        );
        if entry.seq != start {
            several_writes += 1;
        }
        *checked.entry(ty.to_string()).or_default() += 1;
    }
    for ty in [
        "customer.updated",
        "product.updated",
        "price.updated",
        "invoice.updated",
        "charge.updated",
    ] {
        assert!(
            checked.get(ty).is_some_and(|&n| n > 0),
            "no {ty}: {checked:?}"
        );
    }
    // Invoice traffic has steps that write several objects before the subject.
    assert!(several_writes > 0, "{checked:?}");
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// Runs a one-off invoice of `lines` (unit amount, quantity) for a new customer; returns the
/// invoice's ID and the run's created keys.
fn one_off_invoice(
    m: &MockStripe,
    lines: &[(i64, u32)],
    outcome: InvoiceOutcome,
) -> (String, Vec<ObjectKey>) {
    let customer = create_customer(m);
    let product = create_product(m, "Billed");
    let lines = lines
        .iter()
        .map(|&(unit_amount, quantity)| {
            let run = m
                .run(
                    &m.platform(),
                    Flow::CreatePrice {
                        product: product.clone(),
                        unit_amount,
                        currency: "usd".into(),
                        recurring: None,
                    },
                )
                .unwrap();
            (run.created[0].id.clone(), quantity)
        })
        .collect();
    let run = m
        .run(
            &m.platform(),
            Flow::OneOffInvoice {
                customer,
                lines,
                outcome: Some(outcome),
            },
        )
        .unwrap();
    let invoice = run
        .created
        .iter()
        .find(|k| k.ty == ObjectType::Invoice)
        .unwrap()
        .id
        .clone();
    (invoice, run.created)
}

/// The invoice's events of type `ty`, oldest first.
async fn invoice_events(m: &MockStripe, ty: &str, invoice: &str) -> Vec<Value> {
    let mut events: Vec<Value> = page_all(m, &format!("/v1/events?type={ty}&limit=100"))
        .await
        .into_iter()
        .filter(|e| e["data"]["object"]["id"] == invoice)
        .collect();
    events.reverse();
    events
}

#[tokio::test]
async fn invoice_updated_after_an_item_shows_the_previous_amounts() {
    let m = mock(config()).await;
    let (invoice, _) = one_off_invoice(&m, &[(500, 2), (1200, 1)], InvoiceOutcome::Paid);
    let updates = invoice_events(&m, "invoice.updated", &invoice).await;
    // One per item, then finalize and pay.
    assert_eq!(updates.len(), 4);
    for (ev, (before, after)) in updates[..2].iter().zip([(0, 1000), (1000, 2200)]) {
        let object = &ev["data"]["object"];
        let previous = &ev["data"]["previous_attributes"];
        for field in ["subtotal", "total", "amount_due", "amount_remaining"] {
            assert_eq!(object[field], after, "{field}: {ev}");
            assert_eq!(previous[field], before, "{field}: {previous}");
        }
        assert_eq!(object["status"], "draft");
        assert!(previous.get("status").is_none(), "{previous}");
    }
    // The second item's line is new in the list's first page.
    let lines = &updates[1]["data"]["previous_attributes"]["lines"]["data"];
    assert_eq!(lines.as_array().map(Vec::len), Some(1), "{lines}");
}

#[tokio::test]
async fn invoice_updated_when_paid_shows_the_previous_status() {
    let m = mock(config()).await;
    let (invoice, _) = one_off_invoice(&m, &[(700, 1)], InvoiceOutcome::Paid);
    let updates = invoice_events(&m, "invoice.updated", &invoice).await;
    let finalized = &updates[updates.len() - 2]["data"];
    assert_eq!(finalized["object"]["status"], "open");
    assert_eq!(finalized["previous_attributes"]["status"], "draft");
    let paid = &updates[updates.len() - 1]["data"];
    assert_eq!(paid["object"]["status"], "paid");
    assert_eq!(paid["previous_attributes"]["status"], "open");
    assert_eq!(paid["previous_attributes"]["amount_paid"], 0);
    assert_eq!(paid["previous_attributes"]["amount_remaining"], 700);
    assert_eq!(paid["object"]["amount_remaining"], 0);
    let transitions = &paid["previous_attributes"]["status_transitions"];
    assert_eq!(transitions["paid_at"], Value::Null, "{transitions}");
}

/// An event shows its subject as its whole step left it (D.2), even where the step changed
/// the subject after the write that emitted the event: finalizing writes the invoice, then
/// creates its payment intent, which an acacia invoice names.
#[tokio::test]
async fn data_object_shows_the_end_of_step_state() {
    let m = mock(Config::new(7, ApiVersion::Acacia)).await;
    let (invoice, created) = one_off_invoice(&m, &[(900, 1)], InvoiceOutcome::Uncollectible);
    let intent = created
        .iter()
        .find(|k| k.ty == ObjectType::PaymentIntent)
        .unwrap()
        .id
        .clone();
    let finalized = invoice_events(&m, "invoice.finalized", &invoice).await;
    assert_eq!(finalized.len(), 1);
    let ev = &finalized[0];
    assert_eq!(ev["data"]["object"]["status"], "open");
    assert_eq!(ev["data"]["object"]["payment_intent"], intent.as_str());
    // The write that emitted it is before the intent's: as of that write, the invoice had
    // no intent.
    let id = ev["id"].as_str().unwrap();
    let log = m.truth_log(ApiVersion::Acacia, 0..u64::MAX);
    let write = log
        .iter()
        .find(|e| e.events.iter().any(|e| e == id))
        .unwrap();
    assert_eq!(live(&write.state)["payment_intent"], Value::Null);
    let pi = log
        .iter()
        .find(|e| e.key.id == intent && e.kind == ChangeKind::Created)
        .unwrap();
    assert!(pi.seq > write.seq);
    assert_eq!(step_of(pi), step_of(write));
    // `invoice.updated` of the same step shows the same end-of-step invoice.
    let updated = invoice_events(&m, "invoice.updated", &invoice).await;
    let same_step = updated
        .iter()
        .find(|e| e["data"]["object"]["status"] == "open")
        .unwrap();
    assert_eq!(same_step["data"]["object"], ev["data"]["object"]);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// The newest `customer.updated` event.
async fn last_customer_update(m: &MockStripe) -> Value {
    let page = json(get(m, "/v1/events?type=customer.updated&limit=1").await).await;
    page["data"][0].clone()
}

#[tokio::test]
async fn removed_key_appears_in_previous_attributes() {
    let m = mock(config()).await;
    let id = create_customer(&m);
    set_metadata(&m, &id, &[("gone", "v"), ("keep", "x")]);
    set_metadata(&m, &id, &[("keep", "x")]);
    let ev = last_customer_update(&m).await;
    assert_eq!(ev["data"]["object"]["metadata"], json!({"keep": "x"}));
    assert_eq!(
        ev["data"]["previous_attributes"],
        json!({"metadata": {"gone": "v"}})
    );
    // An added key is `null` in the previous version; a changed top-level field is its old
    // value.
    set_metadata(&m, &id, &[("keep", "x"), ("new", "n")]);
    let ev = last_customer_update(&m).await;
    assert_eq!(
        ev["data"]["previous_attributes"],
        json!({"metadata": {"new": null}})
    );
    change_customer(
        &m,
        &id,
        CustomerChange {
            email: Some(None),
            ..CustomerChange::default()
        },
    );
    let ev = last_customer_update(&m).await;
    assert_eq!(
        ev["data"]["previous_attributes"],
        json!({"email": "a@example.com"})
    );
}

#[tokio::test]
async fn created_and_deleted_events_have_no_previous_attributes() {
    let m = mock(config()).await;
    let cus = create_customer(&m);
    set_metadata(&m, &cus, &[("k", "v")]);
    m.run(&m.platform(), Flow::DeleteCustomer { id: cus.clone() })
        .unwrap();
    let product = create_product(&m, "Gone");
    m.run(&m.platform(), Flow::DeleteProduct { id: product })
        .unwrap();
    let kept = create_product(&m, "Kept");
    m.run(
        &m.platform(),
        Flow::CreatePrice {
            product: kept,
            unit_amount: 500,
            currency: "eur".into(),
            recurring: None,
        },
    )
    .unwrap();
    let events = all_events(&m).await;
    let types: BTreeSet<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        BTreeSet::from([
            "customer.created",
            "customer.updated",
            "customer.deleted",
            "product.created",
            "product.deleted",
            "price.created"
        ])
    );
    for ev in &events {
        let ty = ev["type"].as_str().unwrap();
        let data = ev["data"].as_object().unwrap();
        assert_eq!(
            data.contains_key("previous_attributes"),
            ty.ends_with(".updated"),
            "{ev}"
        );
    }
    // `customer.deleted` shows the last live customer, with no `deleted` flag (D.1).
    let deleted = events
        .iter()
        .find(|e| e["type"] == "customer.deleted")
        .unwrap();
    let object = &deleted["data"]["object"];
    assert_eq!(object["id"], cus.as_str());
    assert_eq!(object["object"], "customer");
    assert_eq!(object["metadata"], json!({"k": "v"}));
    assert!(object.get("deleted").is_none(), "{object}");
    let log = m.truth_log(ApiVersion::Endive, 0..u64::MAX);
    let last_live = log
        .iter()
        .rev()
        .find(|e| e.key.id == cus && e.kind != ChangeKind::Deleted)
        .unwrap();
    assert_eq!(object, live(&last_live.state));
}

/// The timeline in list order: newest first by `created` in whole seconds, ties by
/// timeline position, later first.
fn list_order(timeline: &[EventInfo]) -> Vec<String> {
    let mut indexed: Vec<(usize, &EventInfo)> = timeline.iter().enumerate().collect();
    indexed.sort_by(|(ia, a), (ib, b)| {
        b.created
            .unix_seconds()
            .cmp(&a.created.unix_seconds())
            .then(ib.cmp(ia))
    });
    indexed.into_iter().map(|(_, e)| e.id.clone()).collect()
}

fn ids(page: &Value) -> Vec<String> {
    page["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn listed_newest_first_and_paged_once_each() {
    let m = mock(busy_config()).await;
    // Several events in one second, then hours of churn.
    for _ in 0..3 {
        create_customer(&m);
    }
    m.step(Duration::from_secs(2 * 3600)).await.unwrap();
    let timeline = m.event_timeline();
    assert!(timeline.len() > 30, "{} events", timeline.len());
    let want = list_order(&timeline);

    let listed: Vec<String> = page_all(&m, "/v1/events?limit=7")
        .await
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(listed, want);
    let unique: BTreeSet<&String> = listed.iter().collect();
    assert_eq!(unique.len(), listed.len(), "an event was listed twice");

    // The default page is the newest ten.
    let page = json(get(&m, "/v1/events").await).await;
    assert_eq!(page["object"], "list");
    assert_eq!(page["url"], "/v1/events");
    assert_eq!(page["has_more"], true);
    assert_eq!(ids(&page), want[..10]);

    // `ending_before` gives the page just newer than the cursor, newest first.
    let cursor = &want[20];
    let page = json(get(&m, &format!("/v1/events?ending_before={cursor}&limit=3")).await).await;
    assert_eq!(ids(&page), want[17..20]);
    assert_eq!(page["has_more"], true);
    let page = json(get(&m, &format!("/v1/events?starting_after={cursor}&limit=3")).await).await;
    assert_eq!(ids(&page), want[21..24]);

    // `created` filters by the event's whole seconds.
    let mid = timeline[timeline.len() / 2].created.unix_seconds();
    let page = page_all(&m, &format!("/v1/events?limit=100&created[gte]={mid}")).await;
    let want_created: Vec<String> = want
        .iter()
        .filter(|id| {
            timeline
                .iter()
                .find(|e| &&e.id == id)
                .unwrap()
                .created
                .unix_seconds()
                >= mid
        })
        .cloned()
        .collect();
    let got: Vec<String> = page
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(got, want_created);

    // Each listed event retrieves as listed.
    let listed = all_events(&m).await;
    for ev in listed.iter().take(5) {
        let id = ev["id"].as_str().unwrap();
        let one = json(get(&m, &format!("/v1/events/{id}")).await).await;
        assert_eq!(&one, ev);
    }

    // The timeline names each event's subject, `seq` and thin twin; nothing is hidden yet.
    for e in &timeline {
        assert_eq!(e.scope, m.platform());
        assert_eq!(e.visible_at, e.created);
        assert!(e.thin_id.is_some(), "{} has a thin twin", e.ty);
        assert!(e.object.is_some());
        assert!(e.seq > 0);
    }
}

#[tokio::test]
async fn type_with_types_is_400() {
    let m = mock(config()).await;
    create_customer(&m);
    let r = get(
        &m,
        "/v1/events?type=customer.created&types[]=customer.updated",
    )
    .await;
    assert_eq!(r.status(), 400);
    let body = json(r).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    // At most 20 types.
    let many: String = (0..21)
        .map(|i| format!("types[]=customer.t{i}"))
        .collect::<Vec<_>>()
        .join("&");
    let r = get(&m, &format!("/v1/events?{many}")).await;
    assert_eq!(r.status(), 400);
    let twenty: String = (0..20)
        .map(|i| format!("types[{i}]=customer.t{i}"))
        .collect::<Vec<_>>()
        .join("&");
    let r = get(&m, &format!("/v1/events?{twenty}")).await;
    assert_eq!(r.status(), 200);
    // `delivery_success` is a boolean. With no webhook destination, no delivery is pending:
    // every webhook was delivered, vacuously (the delivery tests cover the rest).
    let r = get(&m, "/v1/events?delivery_success=maybe").await;
    assert_eq!(r.status(), 400);
    let all = ids(&json(get(&m, "/v1/events?delivery_success=true").await).await);
    assert_eq!(all.len(), 1);
    let none = ids(&json(get(&m, "/v1/events?delivery_success=false").await).await);
    assert!(none.is_empty());
    // Malformed patterns are refused, naming the parameter.
    for (query, param) in [
        ("type=", "type"),
        ("types[]=", "types"),
        ("type=*.created", "type"),
        (
            "types[]=customer.created&types[]=cus*tomer.created",
            "types",
        ),
        ("type=customer.created&type=customer.updated", "type"),
    ] {
        let r = get(&m, &format!("/v1/events?{query}")).await;
        assert_eq!(r.status(), 400, "{query}");
        let body = json(r).await;
        assert_eq!(body["error"]["type"], "invalid_request_error", "{query}");
        assert_eq!(body["error"]["param"], param, "{query}");
    }
    // `*` alone matches every type.
    let all = ids(&json(get(&m, "/v1/events?type=*").await).await);
    assert_eq!(all.len(), 1);
    // Unknown parameters are refused.
    let r = get(&m, "/v1/events?object=customer").await;
    assert_eq!(r.status(), 400);
    assert_eq!(json(r).await["error"]["code"], "parameter_unknown");
}

#[tokio::test]
async fn wildcard_types_match_prefix() {
    let m = mock(config()).await;
    let cus = create_customer(&m);
    set_metadata(&m, &cus, &[("k", "v")]);
    let product = create_product(&m, "P");
    m.run(
        &m.platform(),
        Flow::CreatePrice {
            product,
            unit_amount: 100,
            currency: "eur".into(),
            recurring: None,
        },
    )
    .unwrap();
    let types_of = |events: Vec<Value>| -> Vec<String> {
        events
            .iter()
            .map(|e| e["type"].as_str().unwrap().to_string())
            .collect()
    };
    let got = types_of(page_all(&m, "/v1/events?types[]=customer.*").await);
    assert_eq!(got, ["customer.updated", "customer.created"]);
    let got = types_of(page_all(&m, "/v1/events?type=customer.*").await);
    assert_eq!(got, ["customer.updated", "customer.created"]);
    let got = types_of(
        page_all(
            &m,
            "/v1/events?types[]=customer.created&types[]=pr*&types[]=nothing.*",
        )
        .await,
    );
    assert_eq!(
        got,
        ["price.created", "product.created", "customer.created"]
    );
    let got = types_of(page_all(&m, "/v1/events?type=customer.updated").await);
    assert_eq!(got, ["customer.updated"]);
    // An exact name does not match a longer one.
    let got = types_of(page_all(&m, "/v1/events?type=customer").await);
    assert!(got.is_empty());
}

#[tokio::test]
async fn cursor_must_name_a_listed_event() {
    let m = mock(config()).await;
    let cus = create_customer(&m);
    for param in ["starting_after", "ending_before"] {
        for id in ["evt_nothing", cus.as_str()] {
            let r = get(&m, &format!("/v1/events?{param}={id}")).await;
            // 400, not 404 (calibration T.25).
            assert_eq!(r.status(), 400, "{param}={id}");
            let body = json(r).await;
            assert_eq!(body["error"]["code"], "resource_missing");
            assert_eq!(body["error"]["type"], "invalid_request_error");
            assert_eq!(
                body["error"]["message"],
                format!("No such notification: '{id}'")
            );
            assert_eq!(body["error"]["param"], param);
        }
    }
    let r = get(&m, "/v1/events/evt_nothing").await;
    assert_eq!(r.status(), 404);
    let body = json(r).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "resource_missing");
    assert_eq!(
        body["error"]["message"],
        "No such notification: 'evt_nothing'"
    );
    assert_eq!(body["error"]["param"], "id");
    // A listed event is a cursor.
    let first = m.event_timeline()[0].id.clone();
    let r = get(&m, &format!("/v1/events?ending_before={first}")).await;
    assert_eq!(r.status(), 200);
    assert!(ids(&json(r).await).is_empty());
}

#[tokio::test]
async fn events_render_at_the_account_default_whatever_the_request_names() {
    let m = mock(Config::new(7, ApiVersion::Dahlia)).await;
    let cus = create_customer(&m);
    let id = m.event_timeline()[0].id.clone();
    let key = m.event_timeline()[0].object.clone().unwrap();
    let want = m.object(ApiVersion::Dahlia, &key).unwrap();
    let mut bodies = Vec::new();
    for v in [None, Some(ApiVersion::Acacia), Some(ApiVersion::Endive)] {
        let headers: Vec<(&str, &str)> = v.iter().map(|v| ("Stripe-Version", v.as_str())).collect();
        for path in ["/v1/events".to_string(), format!("/v1/events/{id}")] {
            let r = get_with(&m, &path, &headers).await;
            assert_eq!(r.status(), 200, "{path} at {v:?}");
            let body = json(r).await;
            let ev = if path == "/v1/events" {
                body["data"][0].clone()
            } else {
                body
            };
            assert_eq!(ev["api_version"], ApiVersion::Dahlia.as_str());
            assert_eq!(ev["data"]["object"]["id"], cus.as_str());
            assert_eq!(TruthState::Live(ev["data"]["object"].clone()), want);
            bodies.push(ev);
        }
    }
    assert!(bodies.windows(2).all(|w| w[0] == w[1]));
    // An unsupported version is still refused by the gate.
    let r = get_with(&m, "/v1/events", &[("Stripe-Version", "2020-01-01")]).await;
    assert_eq!(r.status(), 400);
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn platform_event_carries_context_and_no_account() {
    let m = mock(config()).await;
    let cus = create_customer(&m);
    set_metadata(&m, &cus, &[("k", "v")]);
    let events = all_events(&m).await;
    assert_eq!(events.len(), 2);
    let platform = m.platform();
    for ev in &events {
        let obj = ev.as_object().unwrap();
        assert_eq!(ev["object"], "event");
        assert_eq!(ev["context"], platform.as_str());
        assert!(!obj.contains_key("account"), "{ev}");
        assert_eq!(ev["livemode"], false);
        assert_eq!(ev["pending_webhooks"], 0);
        assert_eq!(ev["api_version"], ApiVersion::Endive.as_str());
        let id = ev["id"].as_str().unwrap();
        assert!(id.starts_with("evt_") && id.len() == 28, "{id}");
        // Both runs are requests: each has its own request ID.
        let request = ev["request"].as_object().unwrap();
        let rid = request["id"].as_str().unwrap();
        assert!(
            rid.starts_with("req_")
                && rid.len() == 18
                && rid[4..].bytes().all(|b| b.is_ascii_alphanumeric()),
            "{rid}"
        );
        assert_eq!(request["idempotency_key"], Value::Null);
        let info = m.event_timeline().into_iter().find(|e| e.id == id).unwrap();
        assert_eq!(ev["created"], info.created.unix_seconds());
        assert_eq!(ev["type"], info.ty.as_str());
    }
    assert_ne!(events[0]["request"]["id"], events[1]["request"]["id"]);
    // A re-read renders the same body.
    assert_eq!(all_events(&m).await, events);
}

#[tokio::test]
async fn every_event_validates() {
    for v in ApiVersion::ALL {
        let mut c = busy_config();
        c.api_version = v;
        let m = mock(c).await;
        m.step(Duration::from_secs(3 * 3600)).await.unwrap();
        let events = all_events(&m).await;
        assert!(
            events.len() > 20,
            "{} events at {}",
            events.len(),
            v.as_str()
        );
        let types: BTreeSet<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert!(types.len() >= 6, "{types:?}");
        for ev in events.iter().step_by(7) {
            let id = ev["id"].as_str().unwrap();
            let r = get(&m, &format!("/v1/events/{id}")).await;
            assert_eq!(r.status(), 200);
        }
        assert_eq!(m.validation_failures(), Vec::<String>::new());
    }
}
