//! `expand[]` on retrieve and on lists (spec 9.2).

mod common;

use common::{get, json, mock};
use ductkit_stripe_mock::{ApiVersion, Config, Flow, MockStripe};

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
    let m = mock(config()).await;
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
    // Any other retrieve parameter is still unknown.
    let r = get(&m, &format!("/v1/prices/{price}?foo=1")).await;
    assert_eq!(r.status(), 400);
    assert_eq!(json(r).await["error"]["code"], "parameter_unknown");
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
