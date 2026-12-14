//! Tests for the config of the relay binary.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::net::SocketAddr;
use std::path::PathBuf;

use ductkit_relay::{ConfigError, ProjectId, RelayConfig, TokenRecord, TokenStore};
use ductkit_relay_proto::Token;

fn hex32(bytes: [u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn config_text(token: &Token) -> String {
    format!(
        r#"
listen = "0.0.0.0:443"
cert_path = "/etc/relay/cert.pem"
key_path = "/etc/relay/key.pem"

[[tokens]]
token_id = "{id}"
project = "proj_a"
agent_auth_hash = "{agent}"
engine_auth_hash = "{engine}"
"#,
        id = token.id(),
        agent = hex32(token.agent_auth_key().hash()),
        engine = hex32(token.engine_auth_key().hash()),
    )
}

#[test]
fn reads_the_listen_address_and_the_paths() {
    let token = Token::generate();
    let config = RelayConfig::from_toml(&config_text(&token)).unwrap();
    assert_eq!(config.listen, "0.0.0.0:443".parse::<SocketAddr>().unwrap());
    assert_eq!(config.cert_path, PathBuf::from("/etc/relay/cert.pem"));
    assert_eq!(config.key_path, PathBuf::from("/etc/relay/key.pem"));
    assert_eq!(config.tokens.len(), 1);
    assert_eq!(config.tokens[0].token_id, token.id());
    assert_eq!(config.tokens[0].project, "proj_a");
}

#[tokio::test]
async fn the_static_tokens_hold_the_records_of_the_config() {
    let token = Token::generate();
    let config = RelayConfig::from_toml(&config_text(&token)).unwrap();
    let store = config.static_tokens().unwrap();
    let record = store.lookup(token.id()).await.unwrap().unwrap();
    assert_eq!(
        record,
        TokenRecord {
            project: ProjectId("proj_a".into()),
            agent_auth_hash: token.agent_auth_key().hash(),
            engine_auth_hash: token.engine_auth_key().hash(),
        }
    );
    assert!(store.lookup("0000000000000000").await.unwrap().is_none());
}

#[test]
fn a_config_with_no_tokens_is_correct() {
    let config = RelayConfig::from_toml(
        r#"
listen = "127.0.0.1:8443"
cert_path = "c.pem"
key_path = "k.pem"
"#,
    )
    .unwrap();
    assert!(config.tokens.is_empty());
}

#[test]
fn a_hash_that_is_not_64_lowercase_hex_characters_is_an_error() {
    let token = Token::generate();
    let good = hex32(token.agent_auth_key().hash());
    for bad in [
        good[..62].to_string(),
        good.to_uppercase(),
        format!("{}zz", &good[..62]),
    ] {
        let text = config_text(&token).replace(&good, &bad);
        let error = RelayConfig::from_toml(&text).unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigError::BadHash {
                    field: "agent_auth_hash",
                    ..
                }
            ),
            "{error:?}"
        );
    }
}

#[test]
fn two_records_with_one_token_id_are_an_error() {
    let token = Token::generate();
    let text = config_text(&token);
    let tokens_part = &text[text.find("[[tokens]]").unwrap()..];
    let doubled = format!("{text}\n{tokens_part}");
    let error = RelayConfig::from_toml(&doubled).unwrap_err();
    assert!(matches!(error, ConfigError::DuplicateToken(id) if id == token.id()));
}

#[test]
fn a_missing_field_is_an_error() {
    let error =
        RelayConfig::from_toml("listen = \"127.0.0.1:1\"\ncert_path = \"c\"\n").unwrap_err();
    assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
}

#[test]
fn a_bad_listen_address_is_an_error() {
    let token = Token::generate();
    let text = config_text(&token).replace("0.0.0.0:443", "not an address");
    assert!(matches!(
        RelayConfig::from_toml(&text).unwrap_err(),
        ConfigError::Toml(_)
    ));
}

#[test]
fn the_certificate_check_interval_is_five_minutes_by_default() {
    let token = Token::generate();
    let config = RelayConfig::from_toml(&config_text(&token)).unwrap();
    assert_eq!(config.cert_check_interval_secs, 300);
}

#[test]
fn the_config_can_set_the_certificate_check_interval() {
    let token = Token::generate();
    let text =
        config_text(&token).replacen("key_path", "cert_check_interval_secs = 60\nkey_path", 1);
    let config = RelayConfig::from_toml(&text).unwrap();
    assert_eq!(config.cert_check_interval_secs, 60);
}

#[test]
fn a_certificate_check_interval_of_zero_is_an_error() {
    let token = Token::generate();
    let text =
        config_text(&token).replacen("key_path", "cert_check_interval_secs = 0\nkey_path", 1);
    let error = RelayConfig::from_toml(&text).unwrap_err();
    assert!(
        matches!(error, ConfigError::ZeroCertCheckInterval),
        "{error}"
    );
}
