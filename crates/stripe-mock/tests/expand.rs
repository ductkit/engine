//! `expand[]` on retrieve and on lists (spec 9.2).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use common::{get, json, mock};
use ductkit_stripe_mock::{ApiVersion, Config, Flow, MockStripe, ObjectType};
use serde_json::{Value, json};

fn config() -> Config {
    Config::new(7, ApiVersion::Endive)
}

/// A product and a price on it; returns `(product ID, price ID)`.
fn product_with_price(m: &MockStripe) -> (String, String) {
    let product = m
        .run(
            &m.platform(),
            Flow::CreateProduct {
                name: "Gadget".to_string(),
            },
        )
        .expect("product created")
        .created[0]
        .id
        .clone();
    let price = m
        .run(
            &m.platform(),
            Flow::CreatePrice {
                product: product.clone(),
                unit_amount: 500,
                currency: "usd".to_string(),
                recurring: None,
            },
        )
        .expect("price created")
        .created[0]
        .id
        .clone();
    (product, price)
}

#[tokio::test]
async fn price_product_expands_on_retrieve_and_list() {
    for version in ApiVersion::ALL {
        price_product_expands_at(version).await;
    }
}

async fn price_product_expands_at(version: ApiVersion) {
    let m = mock(Config::new(7, version)).await;
    let (product, price) = product_with_price(&m);

    // Without `expand` the product is its ID.
    let body = json(get(&m, &format!("/v1/prices/{price}")).await).await;
    assert_eq!(body["product"], product.as_str());

    // Every accepted spelling of the parameter.
    for query in [
        "expand[]=product",
        "expand%5B%5D=product",
        "expand[0]=product",
        "expand%5B0%5D=product",
        // Duplicates behave like one path.
        "expand[]=product&expand[]=product",
    ] {
        let r = get(&m, &format!("/v1/prices/{price}?{query}")).await;
        assert_eq!(r.status(), 200, "{query}");
        let body = json(r).await;
        assert_eq!(body["product"]["object"], "product", "{query}");
        assert_eq!(body["product"]["id"], product.as_str(), "{query}");
        assert_eq!(body["product"]["name"], "Gadget", "{query}");
    }

    // On a list the paths come after `data.`.
    let list = json(get(&m, "/v1/prices?expand[]=data.product").await).await;
    let item = &list["data"][0];
    assert_eq!(item["id"], price.as_str());
    assert_eq!(item["product"]["object"], "product");
    assert_eq!(item["product"]["name"], "Gadget");
    let list = json(get(&m, "/v1/prices?expand[0]=data.product").await).await;
    assert_eq!(list["data"][0]["product"]["name"], "Gadget");
    let list = json(get(&m, "/v1/prices?expand[]=data.product&expand[]=data.product").await).await;
    assert_eq!(list["data"][0]["product"]["name"], "Gadget");
    let plain = json(get(&m, "/v1/prices").await).await;
    assert_eq!(plain["data"][0]["product"], product.as_str());
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn unknown_expand_path_is_400() {
    let m = mock(config()).await;
    let (_, price) = product_with_price(&m);
    let customer = m
        .run(
            &m.platform(),
            Flow::CreateCustomer {
                email: None,
                name: None,
            },
        )
        .unwrap()
        .created[0]
        .id
        .clone();
    for (path, query, param) in [
        (format!("/v1/prices/{price}"), "expand[]=nope", "expand"),
        // A field that is not expandable at all.
        (format!("/v1/prices/{price}"), "expand[]=currency", "expand"),
        (
            format!("/v1/customers/{customer}"),
            "expand[]=sources",
            "expand",
        ),
        // A list path must start with `data.`.
        ("/v1/prices".to_string(), "expand[]=product", "expand"),
        ("/v1/prices".to_string(), "expand[]=data.nope", "expand"),
        // An empty path, and a non-numeric index.
        (format!("/v1/prices/{price}"), "expand[]=", "expand"),
        (format!("/v1/prices/{price}"), "expand[x]=product", "expand"),
        ("/v1/prices".to_string(), "expand[x]=data.product", "expand"),
        // `data.` belongs to lists only.
        (
            format!("/v1/prices/{price}"),
            "expand[]=data.product",
            "expand",
        ),
        // A bare `expand` is not the array form.
        (format!("/v1/prices/{price}"), "expand=product", "expand"),
    ] {
        let r = get(&m, &format!("{path}?{query}")).await;
        assert_eq!(r.status(), 400, "{path}?{query}");
        let body = json(r).await;
        let error = &body["error"];
        assert_eq!(error["type"], "invalid_request_error", "{path}?{query}");
        assert_eq!(error["param"], param, "{path}?{query}");
        assert!(error["message"].is_string());
    }
    // The message names the path.
    let body = json(get(&m, &format!("/v1/prices/{price}?expand[]=nope")).await).await;
    assert!(body["error"]["message"].as_str().unwrap().contains("nope"));
    let body = json(get(&m, "/v1/prices?expand[]=product").await).await;
    assert!(body["error"]["message"].as_str().unwrap().contains("data."));
    // Any other retrieve parameter is still unknown.
    let r = get(&m, &format!("/v1/prices/{price}?foo=1")).await;
    assert_eq!(r.status(), 400);
    assert_eq!(json(r).await["error"]["code"], "parameter_unknown");
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

#[tokio::test]
async fn five_levels_is_400() {
    let m = mock(config()).await;
    let (_, price) = product_with_price(&m);
    let r = get(&m, &format!("/v1/prices/{price}?expand[]=a.b.c.d.e")).await;
    assert_eq!(r.status(), 400);
    let body = json(r).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], "expand");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("a.b.c.d.e")
    );
    let r = get(&m, "/v1/prices?expand[]=data.a.b.c.d.e").await;
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn expanding_a_field_the_mock_never_sets_is_a_no_op() {
    let m = mock(config()).await;
    let (product, _) = product_with_price(&m);
    let customer = m
        .run(
            &m.platform(),
            Flow::CreateCustomer {
                email: None,
                name: None,
            },
        )
        .unwrap()
        .created[0]
        .id
        .clone();
    let list = json(get(&m, "/v1/products?expand[]=data.default_price").await).await;
    assert_eq!(list["data"][0]["id"], product.as_str());
    assert!(list["data"][0]["default_price"].is_null());
    let r = get(&m, &format!("/v1/customers/{customer}?expand[]=test_clock")).await;
    assert_eq!(r.status(), 200);
    assert!(json(r).await["test_clock"].is_null());
    for path in [
        format!("/v1/customers/{customer}?expand[]=default_source&expand[]=test_clock.x.y"),
        format!("/v1/products/{product}?expand[]=tax_code&expand[]=default_price"),
    ] {
        assert_eq!(get(&m, &path).await.status(), 200, "{path}");
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// A charge's `balance_transaction` is a `txn_` ID once its fill-in has run, and no endpoint
/// serves balance transactions: expanding it is refused with the standard expand 400 (spec
/// 5.1), nested paths under it too, on retrieve and on the list.
#[tokio::test]
async fn expanding_a_charge_balance_transaction_is_400() {
    let m = mock(config()).await;
    let charge = m
        .run(
            &m.platform(),
            Flow::OneOffPayment {
                customer: None,
                amount: 500,
                currency: "usd".into(),
                fail: Some(false),
            },
        )
        .expect("payment runs")
        .created
        .iter()
        .find(|k| k.ty == ductkit_stripe_mock::ObjectType::Charge)
        .expect("a charge")
        .id
        .clone();
    m.step(std::time::Duration::from_secs(60)).await.unwrap();
    let body = json(get(&m, &format!("/v1/charges/{charge}")).await).await;
    assert!(
        body["balance_transaction"]
            .as_str()
            .is_some_and(|t| t.starts_with("txn_")),
        "the fill-in has not run: {body}"
    );
    for path in [
        format!("/v1/charges/{charge}?expand[]=balance_transaction"),
        format!("/v1/charges/{charge}?expand[]=balance_transaction.source"),
        "/v1/charges?expand[]=data.balance_transaction".to_owned(),
        "/v1/charges?expand[]=data.balance_transaction.source".to_owned(),
        "/v1/charges?expand[]=balance_transaction".to_owned(),
    ] {
        let r = get(&m, &path).await;
        assert_eq!(r.status(), 400, "{path}");
        let body = json(r).await;
        assert_eq!(body["error"]["type"], "invalid_request_error", "{path}");
        assert_eq!(body["error"]["param"], "expand", "{path}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("Invalid expand path: "),
            "{path}: {body}"
        );
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// The mock always leaves some arrays of references empty or null: `discounts` (on
/// invoices, subscriptions, their items and lines, and invoice items) and an invoice's
/// `account_tax_ids`. To expand them is a no-op, on retrieve and on lists. Calibration T.12
/// tried an invoice retrieve only; the other types and the lists are assumed.
#[tokio::test]
async fn expanding_an_always_empty_reference_array_is_a_no_op() {
    use ductkit_stripe_mock::{Interval, Recurring};
    let m = mock(config()).await;
    let p = m.platform();
    let first = |flow, ty| {
        m.run(&p, flow)
            .unwrap()
            .created
            .into_iter()
            .find(|k: &ductkit_stripe_mock::ObjectKey| k.ty == ty)
            .unwrap()
            .id
    };
    let product = first(
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    let price = first(
        Flow::CreatePrice {
            product,
            unit_amount: 1000,
            currency: "usd".into(),
            recurring: Some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
        ObjectType::Price,
    );
    let customer = first(
        Flow::CreateCustomer {
            email: None,
            name: None,
        },
        ObjectType::Customer,
    );
    let one_time = first(
        Flow::CreatePrice {
            product: first(
                Flow::CreateProduct {
                    name: "Setup".into(),
                },
                ObjectType::Product,
            ),
            unit_amount: 500,
            currency: "usd".into(),
            recurring: None,
        },
        ObjectType::Price,
    );
    let item = first(
        Flow::CreateInvoiceItem {
            customer: customer.clone(),
            price: one_time,
            quantity: 1,
        },
        ObjectType::InvoiceItem,
    );
    let sub = first(
        Flow::StartSubscription {
            customer,
            items: vec![(price, 1)],
            fail: Some(false),
        },
        ObjectType::Subscription,
    );
    let invoice = json(get(&m, &format!("/v1/subscriptions/{sub}")).await).await["latest_invoice"]
        .as_str()
        .unwrap()
        .to_string();
    for path in [
        format!("/v1/invoices/{invoice}?expand[]=discounts"),
        format!("/v1/invoices/{invoice}?expand[]=account_tax_ids"),
        format!("/v1/subscriptions/{sub}?expand[]=discounts"),
        "/v1/invoices?expand[]=data.discounts".to_string(),
        "/v1/subscriptions?expand[]=data.discounts".to_string(),
        format!("/v1/subscription_items?subscription={sub}&expand[]=data.discounts"),
        format!("/v1/invoices/{invoice}/lines?expand[]=data.discounts"),
        format!("/v1/invoiceitems/{item}?expand[]=discounts"),
        "/v1/invoiceitems?expand[]=data.discounts".to_string(),
    ] {
        let r = get(&m, &path).await;
        assert_eq!(r.status(), 200, "{path}");
        let body = json(r).await;
        let obj = if body["object"] == "list" {
            body["data"][0].clone()
        } else {
            body
        };
        assert_eq!(obj["discounts"], json!([]), "{path}");
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}

/// A customer's `tax_ids` and, from dahlia, a payment intent's `amount_details.line_items`
/// are includable lists (Stripe client design, section 6.2). The mock has no tax IDs and no
/// line items, so an expanded list is empty. A list that is not expanded is absent. At
/// acacia the payment intent path is accepted, but the field does not exist.
#[tokio::test]
async fn tax_ids_and_amount_details_line_items_expand_to_empty_lists() {
    for version in ApiVersion::ALL {
        tax_ids_and_line_items_at(version).await;
    }
}

async fn tax_ids_and_line_items_at(version: ApiVersion) {
    let m = mock(Config::new(7, version)).await;
    let p = m.platform();
    let customer = m
        .run(
            &p,
            Flow::CreateCustomer {
                email: None,
                name: None,
            },
        )
        .unwrap()
        .created[0]
        .id
        .clone();
    let intent = m
        .run(
            &p,
            Flow::OneOffPayment {
                customer: Some(customer.clone()),
                amount: 500,
                currency: "usd".into(),
                fail: Some(false),
            },
        )
        .expect("payment runs")
        .created
        .into_iter()
        .find(|k| k.ty == ObjectType::PaymentIntent)
        .expect("a payment intent")
        .id;
    let empty = |url: String| {
        json!({
            "object": "list",
            "data": [],
            "has_more": false,
            "total_count": 0,
            "url": url,
        })
    };
    let tax_ids = empty(format!("/v1/customers/{customer}/tax_ids"));
    let line_items = empty(format!(
        "/v1/payment_intents/{intent}/amount_details_line_items"
    ));
    // The item of a list body with the ID `id`.
    let item = |list: &Value, id: &str| {
        list["data"]
            .as_array()
            .expect("a list")
            .iter()
            .find(|o| o["id"] == id)
            .unwrap_or_else(|| panic!("{id} is not in {list}"))
            .clone()
    };
    let ok = async |path: String| {
        let r = get(&m, &path).await;
        assert_eq!(r.status(), 200, "{version:?} {path}");
        json(r).await
    };

    // The customer, on retrieve and on the list.
    let plain = ok(format!("/v1/customers/{customer}")).await;
    assert!(plain.get("tax_ids").is_none(), "{version:?}: {plain}");
    let plain = item(&ok("/v1/customers".into()).await, &customer);
    assert!(plain.get("tax_ids").is_none(), "{version:?}: {plain}");
    let body = ok(format!("/v1/customers/{customer}?expand[]=tax_ids")).await;
    assert_eq!(body["tax_ids"], tax_ids, "{version:?}");
    let list = ok("/v1/customers?expand[]=data.tax_ids".into()).await;
    assert_eq!(item(&list, &customer)["tax_ids"], tax_ids, "{version:?}");

    // The payment intent, on retrieve and on the list.
    let has_field = version != ApiVersion::Acacia;
    let plain = ok(format!("/v1/payment_intents/{intent}")).await;
    assert!(plain["amount_details"].is_object(), "{version:?}: {plain}");
    assert!(
        plain["amount_details"].get("line_items").is_none(),
        "{version:?}: {plain}"
    );
    let plain = item(&ok("/v1/payment_intents".into()).await, &intent);
    assert!(
        plain["amount_details"].get("line_items").is_none(),
        "{version:?}: {plain}"
    );
    let expanded = [
        ok(format!(
            "/v1/payment_intents/{intent}?expand[]=amount_details.line_items"
        ))
        .await,
        item(
            &ok("/v1/payment_intents?expand[]=data.amount_details.line_items".into()).await,
            &intent,
        ),
    ];
    for body in expanded {
        let details = &body["amount_details"];
        assert!(details.is_object(), "{version:?}: {body}");
        if has_field {
            assert_eq!(details["line_items"], line_items, "{version:?}");
        } else {
            assert!(details.get("line_items").is_none(), "{version:?}: {body}");
        }
    }
    assert_eq!(m.validation_failures(), Vec::<String>::new(), "{version:?}");
}

/// The customer's `tax_ids` also expands below a link: `expand[]=customer.tax_ids` on an
/// invoice renders the expanded customer with its empty `tax_ids` list.
#[tokio::test]
async fn tax_ids_expand_below_an_invoice_customer() {
    use ductkit_stripe_mock::{Interval, Recurring};
    let m = mock(config()).await;
    let p = m.platform();
    let first = |flow, ty| {
        m.run(&p, flow)
            .unwrap()
            .created
            .into_iter()
            .find(|k: &ductkit_stripe_mock::ObjectKey| k.ty == ty)
            .unwrap()
            .id
    };
    let product = first(
        Flow::CreateProduct {
            name: "Plan".into(),
        },
        ObjectType::Product,
    );
    let price = first(
        Flow::CreatePrice {
            product,
            unit_amount: 1000,
            currency: "usd".into(),
            recurring: Some(Recurring {
                interval: Interval::Month,
                interval_count: 1,
            }),
        },
        ObjectType::Price,
    );
    let customer = first(
        Flow::CreateCustomer {
            email: None,
            name: None,
        },
        ObjectType::Customer,
    );
    let sub = first(
        Flow::StartSubscription {
            customer: customer.clone(),
            items: vec![(price, 1)],
            fail: Some(false),
        },
        ObjectType::Subscription,
    );
    let invoice = json(get(&m, &format!("/v1/subscriptions/{sub}")).await).await["latest_invoice"]
        .as_str()
        .unwrap()
        .to_string();
    let r = get(
        &m,
        &format!("/v1/invoices/{invoice}?expand[]=customer.tax_ids"),
    )
    .await;
    assert_eq!(r.status(), 200);
    let body: Value = json(r).await;
    assert_eq!(body["customer"]["id"], customer.as_str(), "{body}");
    assert_eq!(
        body["customer"]["tax_ids"],
        json!({
            "object": "list",
            "data": [],
            "has_more": false,
            "total_count": 0,
            "url": format!("/v1/customers/{customer}/tax_ids"),
        })
    );
    assert_eq!(m.validation_failures(), Vec::<String>::new());
}
