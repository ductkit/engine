//! Tests for the parts of the agent binary: the `[relay]` table, the proxy
//! address from the environment, and the agent on the TCP transport.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use common::{STEP, config};
use ductkit_agent::{
    Agent, AgentConfig, ConfigError, RelaySettings, proxy_from_env, tcp_transport,
};
use ductkit_relay::{ProjectId, RelayServer, StaticTokens, TokenRecord};
use ductkit_relay_proto::{AgentId, Token};
use ductkit_relay_transport::{TcpListener, TcpListenerConfig};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener as RawListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

// ---------------------------------------------------------------- helpers

/// Returns a lookup function that reads from a fixed map.
fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let map: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name| map.get(name).cloned()
}

/// A config file with no `[relay]` table.
const BASE: &str = r#"
token_env = "DUCTKIT_AGENT_TOKEN"

[postgres]
host = "db.internal"
user = "ductkit_sync"
password_env = "DUCTKIT_PG_PASSWORD"
sslmode = "disable"

[rules]
databases = ["app"]
"#;

fn with_relay(table: &str) -> String {
    format!("{BASE}\n[relay]\n{table}\n")
}

fn secrets(token: &Token) -> impl Fn(&str) -> Option<String> + use<> {
    let text = token.to_string();
    env(&[
        ("DUCTKIT_AGENT_TOKEN", text.as_str()),
        ("DUCTKIT_PG_PASSWORD", "pw"),
    ])
}

/// A new empty directory for the files of one test. Dropping it removes the directory.
struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir() -> TempDir {
    let dir = std::env::temp_dir().join(format!("ductkit-agent-test-{}", AgentId::generate().0));
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

/// A relay on the TCP transport, with a private certificate for `localhost` and one token.
struct TcpRelay {
    server: RelayServer,
    port: u16,
    /// The path of the PEM file of the test CA.
    ca_path: PathBuf,
    _serve: tokio::task::JoinHandle<()>,
}

impl Drop for TcpRelay {
    fn drop(&mut self) {
        self._serve.abort();
    }
}

async fn start_relay(token: &Token, dir: &Path) -> TcpRelay {
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca_pem = ca_params.self_signed(&ca_key).unwrap().pem();
    let issuer = Issuer::new(ca_params, ca_key);
    let params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &issuer).unwrap();
    let ca_path = dir.join("ca.pem");
    std::fs::write(&ca_path, ca_pem).unwrap();

    let listener = TcpListener::bind(TcpListenerConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        cert.pem().into_bytes(),
        key.serialize_pem().into_bytes(),
    ))
    .await
    .unwrap();
    let port = listener.local_addr().port();
    let tokens = StaticTokens::new([(
        token.id().to_string(),
        TokenRecord {
            project: ProjectId("proj_a".into()),
            agent_auth_hash: token.agent_auth_key().hash(),
            engine_auth_hash: token.engine_auth_key().hash(),
        },
    )]);
    let server = RelayServer::new(Arc::new(tokens));
    let serving = server.clone();
    let serve = tokio::spawn(async move { serving.serve(listener).await });
    TcpRelay {
        server,
        port,
        ca_path,
        _serve: serve,
    }
}

/// A tiny HTTP proxy. It sends the first request line on the channel,
/// answers `CONNECT` with `200`, and then copies bytes.
async fn start_proxy() -> (SocketAddr, mpsc::UnboundedReceiver<String>) {
    let raw = RawListener::bind("127.0.0.1:0").await.unwrap();
    let addr = raw.local_addr().unwrap();
    let (requests, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = raw.accept().await else {
                return;
            };
            let requests = requests.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0u8; 1];
                    if client.read_exact(&mut byte).await.is_err() {
                        return;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap();
                let line = head.lines().next().unwrap().to_string();
                let _ = requests.send(line.clone());
                let target = line.split(' ').nth(1).unwrap().to_string();
                let Ok(mut server) = TcpStream::connect(target).await else {
                    return;
                };
                client
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    (addr, rx)
}

/// Waits until the relay lists one agent of `proj_a`.
async fn wait_for_agent(server: &RelayServer) {
    let mut agents = server.agents(&ProjectId("proj_a".into()));
    timeout(STEP, agents.wait_for(|list| list.len() == 1))
        .await
        .expect("the agent appears in the list of the relay")
        .unwrap();
}

// ---------------------------------------------------------------- the [relay] table

#[test]
fn the_relay_table_has_defaults_for_the_port_and_the_root_certificate() {
    let settings = RelaySettings::from_toml(&with_relay(r#"host = "relay.example.com""#)).unwrap();
    assert_eq!(
        settings,
        RelaySettings {
            host: "relay.example.com".into(),
            port: 443,
            root_certificate: None,
        }
    );
}

#[test]
fn the_relay_table_reads_each_field() {
    let settings = RelaySettings::from_toml(&with_relay(
        r#"
host = "relay.internal"
port = 8443
root_certificate = "/etc/ductkit/relay-ca.pem"
"#,
    ))
    .unwrap();
    assert_eq!(
        settings,
        RelaySettings {
            host: "relay.internal".into(),
            port: 8443,
            root_certificate: Some(PathBuf::from("/etc/ductkit/relay-ca.pem")),
        }
    );
}

#[test]
fn a_relay_table_without_a_host_is_an_error() {
    let error = RelaySettings::from_toml(&with_relay("port = 443")).unwrap_err();
    assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
    assert!(error.to_string().contains("host"), "{error}");
}

#[test]
fn an_unknown_field_in_the_relay_table_is_an_error() {
    let error = RelaySettings::from_toml(&with_relay(
        "host = \"relay.example.com\"\nproxy = \"proxy:3128\"",
    ))
    .unwrap_err();
    assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
    assert!(error.to_string().contains("proxy"), "{error}");
}

#[test]
fn a_config_without_a_relay_table_has_no_relay_settings() {
    let error = RelaySettings::from_toml(BASE).unwrap_err();
    assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
    assert!(error.to_string().contains("relay"), "{error}");
}

#[test]
fn the_agent_config_ignores_the_relay_table() {
    let token = Token::generate();
    let text = with_relay(r#"host = "relay.example.com""#);
    let config = AgentConfig::from_toml(&text, secrets(&token)).unwrap();
    assert_eq!(config.token.id(), token.id());
    assert_eq!(config.postgres.host, "db.internal");
}

#[test]
fn the_agent_config_works_without_a_relay_table() {
    let token = Token::generate();
    let config = AgentConfig::from_toml(BASE, secrets(&token)).unwrap();
    assert_eq!(config.token.id(), token.id());
}

#[test]
fn the_agent_config_still_refuses_an_unknown_top_level_field() {
    let token = Token::generate();
    let text = format!("relay_host = \"relay.example.com\"\n{BASE}");
    let error = AgentConfig::from_toml(&text, secrets(&token)).unwrap_err();
    assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
}

#[test]
fn a_relay_table_error_does_not_show_the_line_of_the_file() {
    for line in ["password = \"hunter2\"", "password = \"hunter2"] {
        let text = with_relay(&format!(
            "host = \"relay.example.com\"
{line}"
        ));
        let error = RelaySettings::from_toml(&text).unwrap_err();
        assert!(matches!(error, ConfigError::Toml(_)), "{error:?}");
        let texts = format!("{error} {error:?}");
        assert!(!texts.contains("hunter2"), "{texts}");
        assert!(texts.contains("line"), "{texts}");
    }
}

// ---------------------------------------------------------------- the proxy address

#[test]
fn the_proxy_comes_from_https_proxy() {
    let proxy = proxy_from_env(env(&[
        ("HTTPS_PROXY", "http://proxy.internal:3128"),
        ("https_proxy", "http://other:3128"),
    ]));
    assert_eq!(proxy.as_deref(), Some("http://proxy.internal:3128"));
}

#[test]
fn the_proxy_comes_from_lower_case_https_proxy_if_https_proxy_is_not_set() {
    let proxy = proxy_from_env(env(&[("https_proxy", "proxy.internal:3128")]));
    assert_eq!(proxy.as_deref(), Some("proxy.internal:3128"));
}

#[test]
fn no_proxy_variable_means_no_proxy() {
    assert_eq!(proxy_from_env(env(&[])), None);
    assert_eq!(proxy_from_env(env(&[("HTTPS_PROXY", "")])), None);
}

// ---------------------------------------------------------------- the TCP transport

#[test]
fn a_missing_root_certificate_file_is_an_error_that_names_the_path() {
    let dir = temp_dir();
    let settings = RelaySettings {
        host: "relay.example.com".into(),
        port: 443,
        root_certificate: Some(dir.join("missing-ca.pem")),
    };
    let error = tcp_transport(&settings, None).unwrap_err();
    assert!(error.to_string().contains("missing-ca.pem"), "{error}");
}

#[test]
fn a_proxy_address_that_is_not_valid_is_an_error() {
    let settings = RelaySettings {
        host: "relay.example.com".into(),
        port: 443,
        root_certificate: None,
    };
    assert!(tcp_transport(&settings, Some("https://proxy:3128".into())).is_err());
}

#[tokio::test]
async fn an_agent_on_the_tcp_transport_connects_to_the_relay() {
    let token = Token::generate();
    let dir = temp_dir();
    let relay = start_relay(&token, &dir).await;
    let settings = RelaySettings {
        host: "localhost".into(),
        port: relay.port,
        root_certificate: Some(relay.ca_path.clone()),
    };
    let transport = tcp_transport(&settings, None).unwrap();
    let agent = tokio::spawn(async move {
        Agent::new(config(&token, "127.0.0.1", 1), transport)
            .start()
            .await
    });
    wait_for_agent(&relay.server).await;
    agent.abort();
}

#[tokio::test]
async fn an_agent_on_the_tcp_transport_connects_through_the_proxy() {
    let token = Token::generate();
    let dir = temp_dir();
    let relay = start_relay(&token, &dir).await;
    let (proxy, mut requests) = start_proxy().await;
    let settings = RelaySettings {
        host: "localhost".into(),
        port: relay.port,
        root_certificate: Some(relay.ca_path.clone()),
    };
    let transport = tcp_transport(&settings, Some(format!("http://{proxy}"))).unwrap();
    let agent = tokio::spawn(async move {
        Agent::new(config(&token, "127.0.0.1", 1), transport)
            .start()
            .await
    });
    wait_for_agent(&relay.server).await;
    let line = timeout(STEP, requests.recv()).await.unwrap().unwrap();
    assert_eq!(line, format!("CONNECT localhost:{} HTTP/1.1", relay.port));
    agent.abort();
}

#[test]
fn a_proxy_with_a_password_is_an_error_that_does_not_show_it() {
    let settings = RelaySettings {
        host: "relay.example.com".into(),
        port: 443,
        root_certificate: None,
    };
    let error = tcp_transport(
        &settings,
        Some("http://alice:S3cretPass@proxy.corp:3128".into()),
    )
    .unwrap_err()
    .to_string();
    assert!(!error.contains("S3cretPass"), "{error}");
    assert!(!error.contains("alice"), "{error}");
    assert!(error.contains("HTTPS_PROXY"), "{error}");
    assert!(error.contains("user name or password"), "{error}");
}

// ---------------------------------------------------------------- the binary

#[test]
fn the_binary_does_not_show_a_proxy_password() {
    let dir = temp_dir();
    let path = dir.join("agent.toml");
    std::fs::write(&path, with_relay(r#"host = "relay.example.com""#)).unwrap();
    let token = Token::generate();
    let output = Command::new(env!("CARGO_BIN_EXE_ductkit-agent"))
        .arg(&path)
        .env("DUCTKIT_AGENT_TOKEN", token.to_string())
        .env("DUCTKIT_PG_PASSWORD", "pw")
        .env("HTTPS_PROXY", "http://alice:S3cretPass@proxy.corp:3128")
        .env("https_proxy", "http://alice:S3cretPass@proxy.corp:3128")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("S3cretPass"), "stderr: {stderr}");
    assert!(stderr.contains("HTTPS_PROXY"), "stderr: {stderr}");
}

#[test]
fn the_binary_exits_with_an_error_for_a_missing_secret() {
    let dir = temp_dir();
    let path = dir.join("agent.toml");
    std::fs::write(&path, with_relay(r#"host = "relay.example.com""#)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ductkit-agent"))
        .arg(&path)
        .env_remove("DUCTKIT_AGENT_TOKEN")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The error names the field, not the variable, because the field can hold a secret.
    assert!(stderr.contains("token_env"), "stderr: {stderr}");
}

#[test]
fn the_binary_exits_with_an_error_for_a_missing_relay_table() {
    let dir = temp_dir();
    let path = dir.join("agent.toml");
    std::fs::write(&path, BASE).unwrap();
    let token = Token::generate();
    let output = Command::new(env!("CARGO_BIN_EXE_ductkit-agent"))
        .arg(&path)
        .env("DUCTKIT_AGENT_TOKEN", token.to_string())
        .env("DUCTKIT_PG_PASSWORD", "pw")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("`relay`"), "stderr: {stderr}");
}

#[test]
fn the_binary_without_an_argument_prints_the_usage() {
    let output = Command::new(env!("CARGO_BIN_EXE_ductkit-agent"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("usage: ductkit-agent <config.toml>"),
        "stderr: {stderr}"
    );
}
