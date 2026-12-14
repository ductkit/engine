//! Tests of the listening side against a raw HTTP/2 client: the spare requests
//! that let the listening side open streams, and a hostile client.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]
#![cfg(feature = "tcp")]

mod suite;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ductkit_relay_proto::{Connection, Listener as _};
use ductkit_relay_transport::{
    ALPN, TcpConnection, TcpListener, TcpListenerConfig, TcpTransport, TcpTransportConfig,
};
use h2::client::{ResponseFuture, SendRequest};
use h2::{Reason, SendStream};
use http::{Method, Request, StatusCode};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use suite::{connect, round_trip, within};

/// The number of spare requests that the listening side holds.
const SPARES: usize = 4;
/// The maximum number of open streams in each direction.
const MAX_OPEN_STREAMS: usize = 224;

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
}

const RELAY_HOST: &str = "127.0.0.1";

/// A listener with a certificate from a new CA, and a transport that trusts that CA.
async fn tcp_pair() -> (TestCa, TcpTransport, TcpListener) {
    let ca = TestCa::new();
    let params = CertificateParams::new(vec![RELAY_HOST.to_string()]).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &ca.issuer).unwrap();
    let any_port: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let listener = TcpListener::bind(TcpListenerConfig::new(
        any_port,
        cert.pem().into_bytes(),
        key.serialize_pem().into_bytes(),
    ))
    .await
    .expect("bind");
    let mut config = TcpTransportConfig::new(RELAY_HOST, listener.local_addr().port());
    config.root_certificate_pem = Some(ca.pem.clone().into_bytes());
    let transport = TcpTransport::new(config).unwrap();
    (ca, transport, listener)
}

/// A raw HTTP/2 client on a TLS connection to the listener.
struct RawPeer {
    requests: SendRequest<Bytes>,
    /// The task that drives the HTTP/2 connection of the client.
    driver: JoinHandle<()>,
}

/// Connects a raw HTTP/2 client. Returns it and the connection that the listener accepted.
async fn raw_peer(ca: &TestCa, listener: &mut TcpListener) -> (RawPeer, TcpConnection) {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut ca.pem.as_bytes()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![ALPN.to_vec()];
    let tcp = TcpStream::connect(listener.local_addr()).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from(RELAY_HOST).unwrap();
    let tls = within(
        "handshake",
        tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .unwrap();
    let (requests, connection) = within("HTTP/2 handshake", h2::client::handshake(tls))
        .await
        .unwrap();
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let accepted = within("accept", listener.accept()).await.unwrap();
    (RawPeer { requests, driver }, accepted)
}

impl RawPeer {
    /// Sends a request with no body end.
    async fn send(&self, method: Method, path: &str) -> (ResponseFuture, SendStream<Bytes>) {
        let request = Request::builder()
            .method(method)
            .uri(format!("https://relay{path}"))
            .body(())
            .unwrap();
        let mut requests = within("ready", self.requests.clone().ready())
            .await
            .expect("the client can send a request");
        requests
            .send_request(request, false)
            .expect("send a request")
    }

    /// Sends a request that the listener refuses, and waits for the refusal. The listener
    /// handles frames in order, so after this it has handled each request that came before.
    async fn sync(&self) {
        let (response, _send) = self.send(Method::GET, "/sync").await;
        let error = within("the refusal", response)
            .await
            .expect_err("the listener refuses the request");
        assert_eq!(error.reason(), Some(Reason::REFUSED_STREAM), "{error}");
    }
}

/// Waits until `f` is true. Checks it each 10 ms.
async fn wait_until(what: &str, f: impl Fn() -> bool) {
    within(what, async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

// ---------------------------------------------------------------- the spare requests

#[tokio::test(flavor = "multi_thread")]
async fn a_listener_open_waits_for_a_spare_and_then_succeeds() {
    let (ca, _transport, mut listener) = tcp_pair().await;
    let (peer, accepted) = raw_peer(&ca, &mut listener).await;
    let accepted = Arc::new(accepted);
    // The raw client sends no spare request yet, so `open` waits.
    let mut opener = tokio::spawn({
        let accepted = accepted.clone();
        async move { accepted.open().await }
    });
    assert!(
        timeout(Duration::from_millis(300), &mut opener)
            .await
            .is_err(),
        "open waits for a spare request"
    );
    let (response, mut send) = peer.send(Method::POST, "/r").await;
    let mut stream = within("open", opener)
        .await
        .unwrap()
        .expect("open takes the spare");
    let response = within("the answer", response).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    stream.write_all(b"hello").await.unwrap();
    stream.flush().await.unwrap();
    let data = within("data", body.data()).await.unwrap().unwrap();
    assert_eq!(&data[..], b"hello");
    send.send_data(Bytes::from_static(b"back"), false).unwrap();
    let mut back = [0u8; 4];
    within("read", stream.read_exact(&mut back)).await.unwrap();
    assert_eq!(&back, b"back");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listener_open_fails_when_the_connection_ends_while_it_waits() {
    let (ca, _transport, mut listener) = tcp_pair().await;
    let (peer, accepted) = raw_peer(&ca, &mut listener).await;
    let accepted = Arc::new(accepted);
    let mut opener = tokio::spawn({
        let accepted = accepted.clone();
        async move { accepted.open().await }
    });
    assert!(
        timeout(Duration::from_millis(300), &mut opener)
            .await
            .is_err()
    );
    // The client goes away: its connection and its socket are dropped.
    peer.driver.abort();
    drop(peer.requests);
    let result = within("open", opener).await.unwrap();
    assert!(result.is_err(), "open fails when the connection ends");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spare_does_not_reach_accept() {
    let (ca, _transport, mut listener) = tcp_pair().await;
    let (peer, accepted) = raw_peer(&ca, &mut listener).await;
    let (_response, _send) = peer.send(Method::POST, "/r").await;
    peer.sync().await;
    assert_eq!(accepted.held_requests(), 1, "the listener holds the spare");
    assert!(
        timeout(Duration::from_millis(500), accepted.accept())
            .await
            .is_err(),
        "accept does not take a spare"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_dialer_does_not_accept_a_spare_before_the_listener_takes_it() {
    let (_ca, transport, mut listener) = tcp_pair().await;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    wait_until("the spares arrive", || accepted.held_requests() == SPARES).await;
    assert!(
        timeout(Duration::from_millis(500), dialer.accept())
            .await
            .is_err(),
        "the dialer accepts no stream that the listener did not open"
    );
    // The spares do not count as open streams: the dialer can still open 224 streams.
    let mut opened = Vec::new();
    for _ in 0..MAX_OPEN_STREAMS {
        opened.push(within("open", dialer.open()).await.expect("open"));
    }
    assert!(dialer.open().await.is_err(), "the limit is 224 streams");
    round_trip(&accepted, &dialer, b"still works").await;
}

// ---------------------------------------------------------------- a hostile client

#[tokio::test(flavor = "multi_thread")]
async fn the_listener_announces_its_stream_limit() {
    let (ca, _transport, mut listener) = tcp_pair().await;
    let (peer, _accepted) = raw_peer(&ca, &mut listener).await;
    peer.sync().await;
    assert_eq!(
        peer.requests.current_max_send_streams(),
        2 * MAX_OPEN_STREAMS + SPARES,
        "the streams of both directions and the spares"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn many_requests_do_not_grow_what_the_listener_holds() {
    let (ca, transport, mut listener) = tcp_pair().await;
    let (peer, accepted) = raw_peer(&ca, &mut listener).await;
    // The client keeps each request open. The listener accepts none.
    let mut kept = Vec::new();
    for _ in 0..1000 {
        kept.push(peer.send(Method::POST, "/s").await);
    }
    peer.sync().await;
    assert_eq!(
        accepted.held_requests(),
        MAX_OPEN_STREAMS,
        "the listener holds at most 224 requests"
    );
    // An honest connection to the same listener works.
    let (dialer, honest) = connect(&transport, &mut listener).await;
    round_trip(&dialer, &honest, b"honest").await;
    round_trip(&honest, &dialer, b"honest back").await;
    // The hostile connection still works too: an accepted request is a stream.
    let mut stream = within("accept", accepted.accept()).await.expect("accept");
    stream.write_all(b"ok").await.unwrap();
    stream.flush().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn many_spares_do_not_grow_what_the_listener_holds() {
    let (ca, transport, mut listener) = tcp_pair().await;
    let (peer, accepted) = raw_peer(&ca, &mut listener).await;
    let mut kept = Vec::new();
    for _ in 0..100 {
        kept.push(peer.send(Method::POST, "/r").await);
    }
    peer.sync().await;
    assert_eq!(
        accepted.held_requests(),
        SPARES,
        "the listener holds at most 4 spares"
    );
    let mut refused = 0;
    for (response, _send) in kept {
        if let Ok(Err(error)) = timeout(Duration::from_millis(10), response).await {
            assert_eq!(error.reason(), Some(Reason::REFUSED_STREAM));
            refused += 1;
        }
    }
    assert_eq!(refused, 100 - SPARES);
    let (dialer, honest) = connect(&transport, &mut listener).await;
    round_trip(&honest, &dialer, b"honest").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_requests_are_refused() {
    let (ca, _transport, mut listener) = tcp_pair().await;
    let (peer, accepted) = raw_peer(&ca, &mut listener).await;
    let mut kept = Vec::new();
    for i in 0..100 {
        let (method, path) = match i % 3 {
            0 => (Method::GET, "/s"),
            1 => (Method::POST, "/other"),
            _ => (Method::PUT, "/r"),
        };
        kept.push(peer.send(method, path).await);
    }
    for (response, _send) in kept {
        let error = within("the refusal", response)
            .await
            .expect_err("the listener refuses the request");
        assert_eq!(error.reason(), Some(Reason::REFUSED_STREAM));
    }
    assert_eq!(accepted.held_requests(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_reset_requests_do_not_break_honest_connections() {
    let (ca, transport, mut listener) = tcp_pair().await;
    let (peer, accepted) = raw_peer(&ca, &mut listener).await;
    let mut closed = false;
    for i in 0..3000 {
        let path = if i % 2 == 0 { "/s" } else { "/r" };
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("https://relay{path}"))
            .body(())
            .unwrap();
        // The listener can close the hostile connection. Then the client cannot send.
        let Ok(mut requests) = within("ready", peer.requests.clone().ready()).await else {
            closed = true;
            break;
        };
        let Ok((response, mut send)) = requests.send_request(request, false) else {
            closed = true;
            break;
        };
        let _ = send.send_data(Bytes::from_static(b"data"), false);
        // Dropping both halves resets the stream.
        drop(response);
        drop(send);
    }
    if !closed {
        // Wait until the listener has handled each request, or has closed the connection.
        let _ = timeout(Duration::from_secs(5), async {
            let mut requests = peer.requests.clone().ready().await?;
            let request = Request::builder()
                .method(Method::GET)
                .uri("https://relay/sync")
                .body(())
                .unwrap();
            let (response, _send) = requests.send_request(request, false)?;
            response.await.map(|_| ())
        })
        .await;
    }
    assert!(
        accepted.held_requests() <= MAX_OPEN_STREAMS + SPARES,
        "the listener holds {} requests",
        accepted.held_requests()
    );
    let (dialer, honest) = connect(&transport, &mut listener).await;
    round_trip(&dialer, &honest, b"honest").await;
    round_trip(&honest, &dialer, b"honest back").await;
}
