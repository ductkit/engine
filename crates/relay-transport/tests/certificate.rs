//! Tests for `ServerCertificate`: the certificate of the listener can change while it runs.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]
#![cfg(feature = "tcp")]

mod suite;

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ductkit_relay_proto::{Listener as _, Transport};
use ductkit_relay_transport::{
    ServerCertificate, TcpConnection, TcpListener, TcpListenerConfig, TcpTransport,
    TcpTransportConfig,
};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};

use suite::{connect, round_trip, within};

/// The host of the test relay. The test certificates name it.
const RELAY_HOST: &str = "127.0.0.1";

/// A test certificate authority.
struct TestCa {
    pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl TestCa {
    fn new() -> Self {
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        TestCa {
            pem: cert.pem(),
            issuer: Issuer::new(params, key),
        }
    }

    /// Returns the PEM of a certificate chain for `RELAY_HOST` and of its private key.
    fn server_cert(&self) -> (Vec<u8>, Vec<u8>) {
        let params = CertificateParams::new(vec![RELAY_HOST.to_string()]).unwrap();
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        (cert.pem().into_bytes(), key.serialize_pem().into_bytes())
    }

    /// Returns a transport to `port` that trusts only this CA.
    fn transport(&self, port: u16) -> TcpTransport {
        let mut config = TcpTransportConfig::new(RELAY_HOST, port);
        config.root_certificate_pem = Some(self.pem.clone().into_bytes());
        TcpTransport::new(config).unwrap()
    }
}

fn any_port() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

async fn listener_with(certificate: &ServerCertificate) -> TcpListener {
    TcpListener::bind(TcpListenerConfig::with_certificate(
        any_port(),
        certificate.clone(),
    ))
    .await
    .expect("bind")
}

/// Connects with `transport`, and gives the result of the dialing side.
async fn dial(transport: &TcpTransport) -> io::Result<TcpConnection> {
    within("connect", transport.connect()).await
}

/// A new empty directory for the files of one test.
fn temp_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "ductkit-certificate-test-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_files(dir: &Path, (chain, key): &(Vec<u8>, Vec<u8>)) {
    std::fs::write(dir.join("cert.pem"), chain).unwrap();
    std::fs::write(dir.join("key.pem"), key).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_certificate_is_used_for_new_connections() {
    let (first, second) = (TestCa::new(), TestCa::new());
    let (chain, key) = first.server_cert();
    let certificate = ServerCertificate::from_pem(&chain, &key).unwrap();
    let mut listener = listener_with(&certificate).await;
    let port = listener.local_addr().port();
    let (old_dialer, old_accepted) = connect(&first.transport(port), &mut listener).await;

    let (chain, key) = second.server_cert();
    certificate.replace(&chain, &key).unwrap();

    // A new client that trusts only the second CA connects.
    let (dialer, accepted) = connect(&second.transport(port), &mut listener).await;
    round_trip(&dialer, &accepted, b"with the new certificate").await;
    // A new client that trusts only the first CA fails.
    assert!(dial(&first.transport(port)).await.is_err());
    // The connection that was open before the swap still works.
    round_trip(&old_dialer, &old_accepted, b"with the old session").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_replacement_is_an_error_and_keeps_the_old_certificate() {
    let (first, second) = (TestCa::new(), TestCa::new());
    let (chain, key) = first.server_cert();
    let certificate = ServerCertificate::from_pem(&chain, &key).unwrap();
    let mut listener = listener_with(&certificate).await;
    let port = listener.local_addr().port();

    let error = certificate.replace(b"not pem", b"not pem").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
    // A chain and a key that do not match.
    let (new_chain, _) = second.server_cert();
    let (_, other_key) = second.server_cert();
    let error = certificate.replace(&new_chain, &other_key).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");

    let (dialer, accepted) = connect(&first.transport(port), &mut listener).await;
    round_trip(&dialer, &accepted, b"with the old certificate").await;
}

#[test]
fn a_key_that_does_not_match_the_certificate_is_an_error() {
    let ca = TestCa::new();
    let (chain, _) = ca.server_cert();
    let (_, other_key) = ca.server_cert();
    let error = ServerCertificate::from_pem(&chain, &other_key).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
}

#[test]
fn the_debug_text_does_not_show_the_key() {
    let ca = TestCa::new();
    let (chain, key) = ca.server_cert();
    let certificate = ServerCertificate::from_pem(&chain, &key).unwrap();
    let text = format!("{certificate:?}");
    assert!(!text.contains("PRIVATE"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_of_the_files_replaces_the_certificate_when_they_change() {
    const INTERVAL: Duration = Duration::from_millis(50);
    let (first, second) = (TestCa::new(), TestCa::new());
    let dir = temp_dir();
    let (chain_path, key_path) = (dir.join("cert.pem"), dir.join("key.pem"));
    write_files(&dir, &first.server_cert());
    let certificate = ServerCertificate::from_files(&chain_path, &key_path).unwrap();
    let watch = tokio::spawn(certificate.watch_files(chain_path, key_path, INTERVAL));
    let mut listener = listener_with(&certificate).await;
    let port = listener.local_addr().port();

    // The files change. Between the two writes, the chain and the key do not match.
    write_files(&dir, &second.server_cert());
    let dialer = within("the new certificate", async {
        loop {
            match dial(&second.transport(port)).await {
                Ok(dialer) => return dialer,
                Err(_) => tokio::time::sleep(INTERVAL).await,
            }
        }
    })
    .await;
    // The listener has this connection in its queue.
    let accepted = within("accept", listener.accept()).await.unwrap();
    round_trip(&dialer, &accepted, b"with the new certificate").await;
    drop((dialer, accepted));

    // Files that are not valid do not replace the certificate.
    std::fs::write(dir.join("cert.pem"), b"not pem").unwrap();
    tokio::time::sleep(INTERVAL * 6).await;
    let (dialer, accepted) = connect(&second.transport(port), &mut listener).await;
    round_trip(&dialer, &accepted, b"after files that are not valid").await;
    drop((dialer, accepted));

    // The watch continues after files that are not valid, and uses the next valid files.
    let third = TestCa::new();
    write_files(&dir, &third.server_cert());
    let dialer = within("the third certificate", async {
        loop {
            match dial(&third.transport(port)).await {
                Ok(dialer) => return dialer,
                Err(_) => tokio::time::sleep(INTERVAL).await,
            }
        }
    })
    .await;
    let accepted = within("accept", listener.accept()).await.unwrap();
    round_trip(&dialer, &accepted, b"with the third certificate").await;

    // The watch ends when the certificate and each user of it are dropped.
    drop((dialer, accepted, listener, certificate));
    within("the end of the watch", watch).await.unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_sees_files_that_changed_before_it_started() {
    const INTERVAL: Duration = Duration::from_millis(50);
    let (first, second) = (TestCa::new(), TestCa::new());
    let dir = temp_dir();
    let (chain_path, key_path) = (dir.join("cert.pem"), dir.join("key.pem"));
    write_files(&dir, &first.server_cert());
    let certificate = ServerCertificate::from_files(&chain_path, &key_path).unwrap();
    let mut listener = listener_with(&certificate).await;
    let port = listener.local_addr().port();
    // A renewal writes new files after the read, and before the watch starts.
    write_files(&dir, &second.server_cert());
    let watch = tokio::spawn(certificate.watch_files(chain_path, key_path, INTERVAL));
    let dialer = within("the new certificate", async {
        loop {
            match dial(&second.transport(port)).await {
                Ok(dialer) => return dialer,
                Err(_) => tokio::time::sleep(INTERVAL).await,
            }
        }
    })
    .await;
    let accepted = within("accept", listener.accept()).await.unwrap();
    round_trip(&dialer, &accepted, b"with the new certificate").await;
    drop((dialer, accepted, listener, certificate));
    within("the end of the watch", watch).await.unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_file_is_an_error_that_names_the_path() {
    let dir = temp_dir();
    let error =
        ServerCertificate::from_files(dir.join("cert.pem"), dir.join("key.pem")).unwrap_err();
    assert!(error.to_string().contains("cert.pem"), "{error}");
}
