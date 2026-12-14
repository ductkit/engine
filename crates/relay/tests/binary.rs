//! Tests for the relay with a config file on the TCP transport, and for the binary `ductkit-relay`.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use ductkit_relay::{RelayConfig, bind, load_config};
use ductkit_relay_proto::frame::{Frame, Hello, Role, read_frame, write_frame};
use ductkit_relay_proto::{AgentId, Connection, Token, Transport};
use ductkit_relay_transport::{TcpTransport, TcpTransportConfig};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::time::timeout;

/// The longest wait for one step of a test.
const STEP: Duration = Duration::from_secs(20);

/// A new empty directory for the files of one test.
fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ductkit-relay-test-{}", AgentId::generate().0));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn hex32(bytes: [u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Writes a test CA and a certificate for `localhost` to `dir`. Returns the PEM of the CA.
fn write_certificates(dir: &Path) -> String {
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca_pem = ca_params.self_signed(&ca_key).unwrap().pem();
    let issuer = Issuer::new(ca_params, ca_key);

    let params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &issuer).unwrap();
    std::fs::write(dir.join("cert.pem"), cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), key.serialize_pem()).unwrap();
    ca_pem
}

/// The text of a config file with the files of `dir` and one token.
fn config_text(dir: &Path, listen: &str, token: &Token) -> String {
    format!(
        r#"
listen = "{listen}"
cert_path = '{cert}'
key_path = '{key}'

[[tokens]]
token_id = "{id}"
project = "proj_a"
agent_auth_hash = "{agent}"
engine_auth_hash = "{engine}"
"#,
        cert = dir.join("cert.pem").display(),
        key = dir.join("key.pem").display(),
        id = token.id(),
        agent = hex32(token.agent_auth_key().hash()),
        engine = hex32(token.engine_auth_key().hash()),
    )
}

#[tokio::test]
async fn the_relay_of_a_config_file_welcomes_an_agent_over_tcp() {
    let dir = temp_dir();
    let ca_pem = write_certificates(&dir);
    let token = Token::generate();
    let path = dir.join("relay.toml");
    std::fs::write(&path, config_text(&dir, "127.0.0.1:0", &token)).unwrap();

    let config = load_config(&path).unwrap();
    let (server, listener) = bind(&config).await.unwrap();
    let port = listener.local_addr().port();
    let serve = tokio::spawn(async move { server.serve(listener).await });

    let mut transport_config = TcpTransportConfig::new("localhost", port);
    transport_config.root_certificate_pem = Some(ca_pem.into_bytes());
    let transport = TcpTransport::new(transport_config).unwrap();
    let conn = timeout(STEP, transport.connect()).await.unwrap().unwrap();
    let mut control = timeout(STEP, conn.open()).await.unwrap().unwrap();
    let hello = Hello {
        role: Role::Agent,
        token_id: token.id().to_string(),
        auth_key: token.agent_auth_key().to_hex(),
    };
    write_frame(&mut control, &hello.encode()).await.unwrap();
    let body = timeout(STEP, read_frame(&mut control))
        .await
        .unwrap()
        .unwrap();
    match Frame::decode(&body).unwrap() {
        Frame::Welcome {
            agent_id: Some(agent_id),
        } => assert!(agent_id.0.starts_with("agt_"), "{agent_id:?}"),
        other => panic!("the relay answers {other:?}, not a welcome with an agent ID"),
    }
    serve.abort();
}

#[tokio::test]
async fn the_relay_uses_new_certificate_files_without_a_restart() {
    let dir = temp_dir();
    let old_ca = write_certificates(&dir);
    let token = Token::generate();
    let text = config_text(&dir, "127.0.0.1:0", &token).replacen(
        "key_path",
        "cert_check_interval_secs = 1\nkey_path",
        1,
    );
    let config = RelayConfig::from_toml(&text).unwrap();
    let (server, listener) = bind(&config).await.unwrap();
    let port = listener.local_addr().port();
    let serve = tokio::spawn(async move { server.serve(listener).await });
    let transport = |ca: &str| {
        let mut config = TcpTransportConfig::new("localhost", port);
        config.root_certificate_pem = Some(ca.as_bytes().to_vec());
        TcpTransport::new(config).unwrap()
    };
    assert!(
        timeout(STEP, transport(&old_ca).connect())
            .await
            .unwrap()
            .is_ok()
    );

    // A renewal writes a certificate from a new CA.
    let new_ca = write_certificates(&dir);
    let new_transport = transport(&new_ca);
    timeout(STEP, async {
        while new_transport.connect().await.is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the relay uses the new certificate");
    assert!(
        timeout(STEP, transport(&old_ca).connect())
            .await
            .unwrap()
            .is_err()
    );
    serve.abort();
}

#[test]
fn a_missing_config_file_is_an_error_that_names_the_path() {
    let path = temp_dir().join("missing.toml");
    let error = load_config(&path).unwrap_err();
    assert!(
        error.to_string().contains("missing.toml"),
        "the error does not name the path: {error}"
    );
}

#[test]
fn a_config_file_that_is_not_correct_is_an_error() {
    let path = temp_dir().join("bad.toml");
    std::fs::write(&path, "listen = \"not an address\"\n").unwrap();
    let error = load_config(&path).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("bad.toml"), "{error}");
}

#[tokio::test]
async fn a_missing_certificate_file_is_an_error() {
    let dir = temp_dir();
    let token = Token::generate();
    let config = RelayConfig::from_toml(&config_text(&dir, "127.0.0.1:0", &token)).unwrap();
    let error = bind(&config).await.err().expect("bind fails");
    assert!(error.to_string().contains("cert.pem"), "{error}");
}

#[test]
fn the_binary_exits_with_an_error_for_a_bad_config_file() {
    let path = temp_dir().join("bad.toml");
    std::fs::write(&path, "this is not toml").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ductkit-relay"))
        .arg(&path)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("bad.toml"), "stderr: {stderr}");
}

#[test]
fn the_binary_without_an_argument_prints_the_usage() {
    let output = Command::new(env!("CARGO_BIN_EXE_ductkit-relay"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("usage: ductkit-relay <config.toml>"),
        "stderr: {stderr}"
    );
}
