mod common;

use common::{assert_conforms, get, get_as, get_ctx, get_with, mock_with};
use ductkit_stripe_mock::{AccountApi, Config};
use serde_json::Value;

const CONNECT: &str = "[accounts]\nconnect = true\n";

async fn json_of(r: reqwest::Response) -> (u16, Value) {
    let s = r.status().as_u16();
    (s, r.json().await.unwrap())
}

#[tokio::test]
async fn the_platform_account_is_served() {
    let m = mock_with("").await;
    let (s, v) = json_of(get(&m, "/v1/account").await).await;
    assert_eq!(s, 200);
    assert_eq!(v["id"], "acct_1PlatformMock000");
    assert_eq!(v["object"], "account");
    assert_conforms(&v);
    // Deterministic: a second read is identical.
    let (_, again) = json_of(get(&m, "/v1/account").await).await;
    assert_eq!(v, again);
}

#[tokio::test]
async fn the_platform_account_id_is_configurable() {
    let m = mock_with("[api]\nplatform_account = \"acct_ABCDEFGHIJKLMNOP\"").await;
    let (s, v) = json_of(get(&m, "/v1/account").await).await;
    assert_eq!((s, v["id"].as_str()), (200, Some("acct_ABCDEFGHIJKLMNOP")));
}

#[tokio::test]
async fn a_malformed_platform_account_is_a_config_error() {
    for bad in [
        "acct_short",
        "acct_ABCDEFGHIJKLMNO!",
        "xxxx_ABCDEFGHIJKLMNOP",
        "acct_ABCDEFGHIJKLMNOPQ",
    ] {
        let err = Config::from_toml_str(&format!("[api]\nplatform_account = \"{bad}\""))
            .expect_err(bad)
            .to_string();
        assert!(err.contains("api.platform_account"), "{err}");
    }
}

#[tokio::test]
async fn a_connected_header_returns_that_account() {
    let m = mock_with(CONNECT).await;
    let a = m.connect_account(AccountApi::V1).unwrap();
    let (s, via_get) = json_of(get(&m, &format!("/v1/accounts/{a}")).await).await;
    assert_eq!(s, 200);
    for resp in [
        get_ctx(&m, "/v1/account", &a).await,
        get_as(&m, "/v1/account", &a).await,
    ] {
        let (s, v) = json_of(resp).await;
        assert_eq!(s, 200, "{v}");
        assert_eq!(v, via_get);
    }
    assert_ne!(via_get["id"], "acct_1PlatformMock000");
}

#[tokio::test]
async fn a_disconnected_account_is_account_invalid() {
    let m = mock_with(CONNECT).await;
    let a = m.connect_account(AccountApi::V1).unwrap();
    m.disconnect_account(&a).unwrap();
    let (s, v) = json_of(get_ctx(&m, "/v1/account", &a).await).await;
    assert_eq!(s, 403);
    assert_eq!(v["error"]["code"], "account_invalid");
}

#[tokio::test]
async fn an_unknown_key_is_401() {
    let m = mock_with("").await;
    let r = reqwest::Client::new()
        .get(format!("{}/v1/account", m.api_url()))
        .bearer_auth("sk_test_nope")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 401);
    let r = get_with(&m, "/v1/account", &[]).await;
    assert_eq!(r.status().as_u16(), 200);
}
