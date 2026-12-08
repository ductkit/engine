//! The transport suite against the TCP transport, and the tests of TLS, the
//! HTTP proxy and the keep-alive (design sections 5.1 and 13).

#![cfg(feature = "tcp")]

mod suite;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ductkit_relay_proto::{Connection, Listener as _, Transport};
use ductkit_relay_transport::{
    ALPN, MuxStream, TcpConnection, TcpListener, TcpListenerConfig, TcpTransport,
    TcpTransportConfig,
};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener as RawListener, TcpStream};
use tokio::sync::watch;

use suite::{assert_closed, assert_closed_within, connect, round_trip, within};

// ---------------------------------------------------------------- helpers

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

    /// Returns the PEM of a certificate chain and of its private key, for `name`.
    fn server_cert(&self, name: &str) -> (Vec<u8>, Vec<u8>) {
        let params = CertificateParams::new(vec![name.to_string()]).unwrap();
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        (cert.pem().into_bytes(), key.serialize_pem().into_bytes())
    }
}

/// The host name of the test relay. The test certificates name it.
/// An IP address avoids a slow fallback from `::1` when the name is `localhost`.
const RELAY_HOST: &str = "127.0.0.1";

fn any_port() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

/// Binds a listener with a certificate for `RELAY_HOST` from `ca`.
async fn listener_for(ca: &TestCa) -> TcpListener {
    let (chain, key) = ca.server_cert(RELAY_HOST);
    TcpListener::bind(TcpListenerConfig::new(any_port(), chain, key))
        .await
        .expect("bind")
}

/// A transport config that trusts `ca` and dials `RELAY_HOST:port`.
fn config_for(ca: &TestCa, port: u16) -> TcpTransportConfig {
    let mut config = TcpTransportConfig::new(RELAY_HOST, port);
    config.root_certificate_pem = Some(ca.pem.clone().into_bytes());
    config
}

async fn tcp_pair() -> (TcpTransport, TcpListener) {
    let ca = TestCa::new();
    let listener = listener_for(&ca).await;
    let transport = TcpTransport::new(config_for(&ca, listener.local_addr().port())).unwrap();
    (transport, listener)
}

/// A tiny HTTP proxy. It sends the first request line on `requests`.
/// It answers `CONNECT` with `answer`. After a `200`, it copies bytes.
async fn start_proxy(
    answer: &'static str,
) -> (SocketAddr, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let raw = RawListener::bind(any_port()).await.unwrap();
    let addr = raw.local_addr().unwrap();
    let (requests, rx) = tokio::sync::mpsc::unbounded_channel();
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
                client.write_all(answer.as_bytes()).await.unwrap();
                if !answer.starts_with("HTTP/1.1 200") {
                    return;
                }
                let target = line.split(' ').nth(1).unwrap().to_string();
                let mut server = TcpStream::connect(target).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    (addr, rx)
}

/// A TCP relay in the middle that can stop forwarding and keep its sockets open.
/// Send `true` on the returned sender to stop it.
async fn start_forwarder(target: SocketAddr) -> (SocketAddr, watch::Sender<bool>) {
    let raw = RawListener::bind(any_port()).await.unwrap();
    let addr = raw.local_addr().unwrap();
    let (stop, stopped) = watch::channel(false);
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = raw.accept().await else {
                return;
            };
            let server = TcpStream::connect(target).await.unwrap();
            let (cr, cw) = client.into_split();
            let (sr, sw) = server.into_split();
            tokio::spawn(forward(cr, sw, stopped.clone()));
            tokio::spawn(forward(sr, cw, stopped.clone()));
        }
    });
    (addr, stop)
}

async fn forward(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    mut stopped: watch::Receiver<bool>,
) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        tokio::select! {
            _ = async { stopped.wait_for(|s| *s).await.map(|_| ()) } => {
                // Keep both sockets open, but move no more bytes.
                std::future::pending::<()>().await;
            }
            n = from.read(&mut buf) => match n {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if to.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            },
        }
    }
}

// ---------------------------------------------------------------- the suite

#[tokio::test(flavor = "multi_thread")]
async fn streams_go_in_both_directions() {
    let (t, l) = tcp_pair().await;
    suite::streams_go_in_both_directions(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_streams_at_once() {
    let (t, l) = tcp_pair().await;
    suite::many_streams_at_once(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn large_transfer() {
    let (t, l) = tcp_pair().await;
    suite::large_transfer(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_stream_does_not_stop_others() {
    let (t, l) = tcp_pair().await;
    suite::slow_stream_does_not_stop_others(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_dialer_fails_the_listener_side() {
    let (t, l) = tcp_pair().await;
    suite::dropping_the_dialer_fails_the_listener_side(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_listener_side_fails_the_dialer() {
    let (t, l) = tcp_pair().await;
    suite::dropping_the_listener_side_fails_the_dialer(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn data_before_a_drop_arrives() {
    let (t, l) = tcp_pair().await;
    suite::data_before_a_drop_arrives(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_connections_to_one_listener() {
    let (t, l) = tcp_pair().await;
    suite::many_connections_to_one_listener(t, l).await;
}

// ---------------------------------------------------------------- TLS

#[tokio::test(flavor = "multi_thread")]
async fn the_public_web_roots_do_not_trust_a_private_certificate() {
    let ca = TestCa::new();
    let listener = listener_for(&ca).await;
    let port = listener.local_addr().port();
    // No root certificate: the dialer uses the public web roots.
    let transport = TcpTransport::new(TcpTransportConfig::new(RELAY_HOST, port)).unwrap();
    let result = within("connect", transport.connect()).await;
    assert!(result.is_err(), "the dialer refuses the certificate");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_different_root_certificate_does_not_trust_the_relay() {
    let ca = TestCa::new();
    let other = TestCa::new();
    let listener = listener_for(&ca).await;
    let transport = TcpTransport::new(config_for(&other, listener.local_addr().port())).unwrap();
    assert!(within("connect", transport.connect()).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_host_name_fails() {
    let ca = TestCa::new();
    let (chain, key) = ca.server_cert("relay.example");
    let listener = TcpListener::bind(TcpListenerConfig::new(any_port(), chain, key))
        .await
        .unwrap();
    let transport = TcpTransport::new(config_for(&ca, listener.local_addr().port())).unwrap();
    assert!(within("connect", transport.connect()).await.is_err());
}

/// Makes a plain rustls client that trusts `ca` and offers `alpn`.
fn raw_client(ca: &TestCa, alpn: &[u8]) -> tokio_rustls::TlsConnector {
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
    config.alpn_protocols = vec![alpn.to_vec()];
    tokio_rustls::TlsConnector::from(Arc::new(config))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_listener_speaks_tls_1_3_with_the_relay_alpn() {
    assert_eq!(ALPN, b"ductkit-relay/1");
    let ca = TestCa::new();
    let listener = listener_for(&ca).await;
    let tcp = TcpStream::connect(listener.local_addr()).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from(RELAY_HOST).unwrap();
    let tls = within("handshake", raw_client(&ca, ALPN).connect(name, tcp))
        .await
        .expect("the handshake passes");
    let (_, session) = tls.get_ref();
    assert_eq!(session.alpn_protocol(), Some(ALPN));
    assert_eq!(
        session.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dialer_with_a_different_alpn_fails() {
    let ca = TestCa::new();
    let listener = listener_for(&ca).await;
    let tcp = TcpStream::connect(listener.local_addr()).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from(RELAY_HOST).unwrap();
    let result = within("handshake", raw_client(&ca, b"other/1").connect(name, tcp)).await;
    assert!(result.is_err(), "the listener refuses a different ALPN");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_client_does_not_stop_the_listener() {
    let (transport, mut listener) = tcp_pair().await;
    let mut garbage = TcpStream::connect(listener.local_addr()).await.unwrap();
    garbage.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    // A client that connects and sends nothing.
    let _silent = TcpStream::connect(listener.local_addr()).await.unwrap();
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    round_trip(&dialer, &accepted, b"after the bad clients").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_root_certificate_without_a_certificate_is_an_error() {
    let mut config = TcpTransportConfig::new("localhost", 443);
    config.root_certificate_pem = Some(b"not a certificate".to_vec());
    assert!(TcpTransport::new(config).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listener_without_a_key_is_an_error() {
    let ca = TestCa::new();
    let (chain, _) = ca.server_cert(RELAY_HOST);
    let result = TcpListener::bind(TcpListenerConfig::new(any_port(), chain, Vec::new())).await;
    assert!(result.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_listener_reads_its_certificate_and_key_from_files() {
    let ca = TestCa::new();
    let (chain, key) = ca.server_cert(RELAY_HOST);
    let dir = std::env::temp_dir().join(format!("ductkit-relay-transport-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let chain_path = dir.join("chain.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&chain_path, chain).unwrap();
    std::fs::write(&key_path, key).unwrap();
    let config = TcpListenerConfig::from_files(any_port(), &chain_path, &key_path).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let mut listener = TcpListener::bind(config).await.unwrap();
    let transport = TcpTransport::new(config_for(&ca, listener.local_addr().port())).unwrap();
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    round_trip(&dialer, &accepted, b"from files").await;
}

// ---------------------------------------------------------------- proxy

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_goes_through_an_http_proxy() {
    let ca = TestCa::new();
    let mut listener = listener_for(&ca).await;
    let port = listener.local_addr().port();
    let (proxy, mut requests) = start_proxy("HTTP/1.1 200 Connection established\r\n\r\n").await;
    let mut config = config_for(&ca, port);
    config.proxy = Some(proxy.to_string());
    let transport = TcpTransport::new(config).unwrap();
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    round_trip(&dialer, &accepted, b"through the proxy").await;
    round_trip(&accepted, &dialer, b"back through the proxy").await;
    assert_eq!(
        requests.recv().await.unwrap(),
        format!("CONNECT {RELAY_HOST}:{port} HTTP/1.1")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_proxy_address_can_have_an_http_scheme() {
    let ca = TestCa::new();
    let mut listener = listener_for(&ca).await;
    let (proxy, _requests) = start_proxy("HTTP/1.1 200 OK\r\n\r\n").await;
    let mut config = config_for(&ca, listener.local_addr().port());
    config.proxy = Some(format!("http://{proxy}/"));
    let transport = TcpTransport::new(config).unwrap();
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    round_trip(&dialer, &accepted, b"scheme").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proxy_that_refuses_fails_the_connection() {
    let ca = TestCa::new();
    let listener = listener_for(&ca).await;
    let (proxy, mut requests) =
        start_proxy("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await;
    let mut config = config_for(&ca, listener.local_addr().port());
    config.proxy = Some(proxy.to_string());
    let transport = TcpTransport::new(config).unwrap();
    let error = within("connect", transport.connect())
        .await
        .expect_err("the connection fails");
    assert!(error.to_string().contains("403"), "{error}");
    assert!(requests.recv().await.unwrap().starts_with("CONNECT "));
}

// ---------------------------------------------------------------- keep-alive

/// Connects through a forwarder, with a short keep-alive on both sides.
async fn through_forwarder(
    interval: Duration,
    limit: Duration,
) -> (
    TcpConnection,
    TcpConnection,
    watch::Sender<bool>,
    TcpListener,
) {
    let ca = TestCa::new();
    let (chain, key) = ca.server_cert(RELAY_HOST);
    let mut listener_config = TcpListenerConfig::new(any_port(), chain, key);
    listener_config.set_keep_alive(interval, limit);
    let mut listener = TcpListener::bind(listener_config).await.unwrap();
    let (forwarder, stop) = start_forwarder(listener.local_addr()).await;
    let mut config = config_for(&ca, forwarder.port());
    config.set_keep_alive(interval, limit);
    let transport = TcpTransport::new(config).unwrap();
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    round_trip(&dialer, &accepted, b"alive").await;
    (dialer, accepted, stop, listener)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_peer_is_found_with_a_short_keep_alive() {
    let limit = Duration::from_secs(1);
    let (dialer, accepted, stop, _listener) =
        through_forwarder(Duration::from_millis(200), limit).await;
    let interval = Duration::from_millis(200);
    let started = Instant::now();
    stop.send(true).unwrap();
    tokio::join!(assert_closed(&dialer), assert_closed(&accepted));
    let took = started.elapsed();
    assert!(
        took >= limit - interval,
        "the keep-alive waits for its limit, took {took:?}"
    );
    assert!(
        took < limit * 4,
        "the dead peer is found in time, took {took:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_connection_stays_open_with_a_short_keep_alive() {
    let limit = Duration::from_millis(500);
    let (dialer, accepted, _stop, _listener) =
        through_forwarder(Duration::from_millis(100), limit).await;
    tokio::time::sleep(limit * 5).await;
    round_trip(&dialer, &accepted, b"still alive").await;
    round_trip(&accepted, &dialer, b"still alive back").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "waits for the real keep-alive limit of 30 s"]
async fn a_dead_peer_is_found_with_the_default_keep_alive() {
    let ca = TestCa::new();
    let mut listener = listener_for(&ca).await;
    let (forwarder, stop) = start_forwarder(listener.local_addr()).await;
    let transport = TcpTransport::new(config_for(&ca, forwarder.port())).unwrap();
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    round_trip(&dialer, &accepted, b"alive").await;
    stop.send(true).unwrap();
    let started = Instant::now();
    // A ping goes out at most 15 s after the stop. Its answer has 30 s.
    let limit = Duration::from_secs(50);
    tokio::join!(
        assert_closed_within(&dialer, limit),
        assert_closed_within(&accepted, limit)
    );
    assert!(started.elapsed() >= Duration::from_secs(29));
}

// ---------------------------------------------------------------- stream limits

#[tokio::test(flavor = "multi_thread")]
async fn an_open_above_the_limit_fails_alone() {
    let (transport, mut listener) = tcp_pair().await;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    let mut opened = Vec::new();
    let mut refused = None;
    within("open until the limit", async {
        for i in 0u32..1000 {
            match dialer.open().await {
                Ok(mut stream) => {
                    stream.write_all(&i.to_be_bytes()).await.unwrap();
                    stream.flush().await.unwrap();
                    opened.push(stream);
                }
                Err(error) => {
                    refused = Some(error);
                    break;
                }
            }
        }
    })
    .await;
    assert!(refused.is_some(), "an open above the limit fails");
    assert_eq!(opened.len(), 224, "the limit is 224 streams");

    // The connection and the old streams still work.
    within("an old stream", async {
        let mut peer = accepted.accept().await.expect("accept");
        let i = peer.read_u32().await.unwrap() as usize;
        opened[i].write_all(b"more").await.unwrap();
        opened[i].flush().await.unwrap();
        let mut more = [0u8; 4];
        peer.read_exact(&mut more).await.unwrap();
        assert_eq!(&more, b"more");
        peer.write_all(b"ok").await.unwrap();
        peer.flush().await.unwrap();
        let mut ok = [0u8; 2];
        opened[i].read_exact(&mut ok).await.unwrap();
        assert_eq!(&ok, b"ok");
    })
    .await;
    round_trip(&accepted, &dialer, b"the other direction").await;

    // When a stream closes, a new open works again.
    opened.pop();
    let mut again = within("open again", dialer.open())
        .await
        .expect("an open works after a stream closes");
    again.write_all(b"again").await.unwrap();
    again.flush().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn inbound_streams_above_the_limit_do_not_close_the_connection() {
    let (transport, mut listener) = tcp_pair().await;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    // The dialer opens and drops many streams. The listener side accepts none
    // yet, so it holds each stream that it can take.
    within("the flood", async {
        for _ in 0..3 {
            let mut round = Vec::new();
            for _ in 0..200 {
                let mut stream = dialer.open().await.expect("open");
                stream.write_all(b"x").await.unwrap();
                stream.flush().await.unwrap();
                round.push(stream);
            }
            drop(round);
        }
    })
    .await;
    // The listener side opens a stream, and the dialer answers on it. The answer
    // comes after each frame of the flood, so the listener side has seen the whole flood.
    round_trip(&accepted, &dialer, b"after the flood").await;
    // Accept each queued stream of the flood, and hold it. No more streams of the flood come.
    let mut held = Vec::new();
    while let Ok(stream) = tokio::time::timeout(Duration::from_secs(1), accepted.accept()).await {
        held.push(stream.expect("the connection stays open"));
    }
    assert_eq!(
        held.len(),
        224,
        "the listener side holds at most 224 inbound streams"
    );
    // One more stream from the dialer: the listener side refuses it, because it holds 224.
    let mut extra = within("open", dialer.open()).await.expect("open");
    extra.write_all(b"extra").await.unwrap();
    extra.flush().await.unwrap();
    // This round trip comes after the extra stream on the wire.
    round_trip(&accepted, &dialer, b"after the extra stream").await;
    assert!(
        tokio::time::timeout(Duration::from_secs(1), accepted.accept())
            .await
            .is_err(),
        "the listener side does not take a 225th inbound stream"
    );
    // When the held streams close, the listener side accepts new streams again.
    drop(held);
    round_trip(&dialer, &accepted, b"after the drain").await;
    round_trip(&accepted, &dialer, b"after the drain, back").await;
}

// ---------------------------------------------------------------- TLS versions and ALPN

/// Makes a plain rustls client that trusts `ca`, offers the relay ALPN and speaks only TLS 1.2.
fn tls12_client(ca: &TestCa) -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut ca.pem.as_bytes()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS12])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![ALPN.to_vec()];
    tokio_rustls::TlsConnector::from(Arc::new(config))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_listener_refuses_a_tls_1_2_client() {
    let ca = TestCa::new();
    let listener = listener_for(&ca).await;
    let tcp = TcpStream::connect(listener.local_addr()).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from(RELAY_HOST).unwrap();
    let result = within("handshake", tls12_client(&ca).connect(name, tcp)).await;
    assert!(result.is_err(), "the listener refuses TLS 1.2");
}

/// Starts a plain rustls server for `RELAY_HOST` with the given versions and ALPN protocols.
/// It accepts connections and does the handshake, and nothing more.
async fn start_raw_server(
    ca: &TestCa,
    versions: &[&'static rustls::SupportedProtocolVersion],
    alpn: Vec<Vec<u8>>,
) -> SocketAddr {
    let (chain, key) = ca.server_cert(RELAY_HOST);
    let chain = rustls_pemfile::certs(&mut &chain[..])
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = rustls_pemfile::private_key(&mut &key[..]).unwrap().unwrap();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(versions)
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(chain, key)
    .unwrap();
    config.alpn_protocols = alpn;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let raw = RawListener::bind(any_port()).await.unwrap();
    let addr = raw.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = raw.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    // Hold the connection open until the dialer closes it.
                    let mut buf = [0u8; 1024];
                    while matches!(tls.read(&mut buf).await, Ok(n) if n > 0) {}
                }
            });
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn the_dialer_refuses_a_tls_1_2_server() {
    let ca = TestCa::new();
    let addr = start_raw_server(&ca, &[&rustls::version::TLS12], vec![ALPN.to_vec()]).await;
    let transport = TcpTransport::new(config_for(&ca, addr.port())).unwrap();
    assert!(within("connect", transport.connect()).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_dialer_refuses_a_server_that_chooses_no_alpn() {
    let ca = TestCa::new();
    let addr = start_raw_server(&ca, &[&rustls::version::TLS13], Vec::new()).await;
    let transport = TcpTransport::new(config_for(&ca, addr.port())).unwrap();
    assert!(within("connect", transport.connect()).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_dialer_refuses_a_server_with_a_different_alpn() {
    let ca = TestCa::new();
    let addr = start_raw_server(&ca, &[&rustls::version::TLS13], vec![b"other/1".to_vec()]).await;
    let transport = TcpTransport::new(config_for(&ca, addr.port())).unwrap();
    assert!(within("connect", transport.connect()).await.is_err());
}

// ---------------------------------------------------------------- busy keep-alive

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_connection_stays_open_with_a_short_keep_alive() {
    let limit = Duration::from_millis(500);
    let (dialer, accepted, _stop, _listener) =
        through_forwarder(Duration::from_millis(100), limit).await;
    // One stream is full: its reader does not read.
    let mut slow = within("open", dialer.open()).await.expect("open");
    slow.write_all(b"s").await.unwrap();
    let _slow_peer = within("accept", accepted.accept()).await.expect("accept");
    let filler = tokio::spawn(async move {
        let chunk = vec![7u8; 64 * 1024];
        while slow.write_all(&chunk).await.is_ok() {}
    });
    // A different stream is busy for many keep-alive limits.
    let mut a = within("open", dialer.open()).await.expect("open");
    a.write_all(b"b").await.unwrap();
    a.flush().await.unwrap();
    let mut b = within("accept", accepted.accept()).await.expect("accept");
    let mut first = [0u8; 1];
    b.read_exact(&mut first).await.unwrap();
    let started = Instant::now();
    let chunk = vec![3u8; 256 * 1024];
    let mut back = vec![0u8; chunk.len()];
    while started.elapsed() < limit * 6 {
        within("busy round trip", async {
            let (w, r) = tokio::join!(a.write_all(&chunk), b.read_exact(&mut back));
            w.unwrap();
            r.unwrap();
        })
        .await;
    }
    filler.abort();
    round_trip(&dialer, &accepted, b"still alive").await;
}

// ---------------------------------------------------------------- proxy address

#[tokio::test(flavor = "multi_thread")]
async fn a_proxy_address_without_a_port_is_an_error() {
    for proxy in [
        "proxy.example",
        "http://proxy.example",
        "http://proxy.example/",
        "proxy.example:",
        "proxy.example:http",
        ":8080",
    ] {
        let mut config = TcpTransportConfig::new("localhost", 443);
        config.proxy = Some(proxy.to_string());
        assert!(TcpTransport::new(config).is_err(), "{proxy:?} is refused");
    }
    for proxy in [
        "proxy.example:3128",
        "http://proxy.example:3128/",
        "[::1]:3128",
    ] {
        let mut config = TcpTransportConfig::new("localhost", 443);
        config.proxy = Some(proxy.to_string());
        assert!(TcpTransport::new(config).is_ok(), "{proxy:?} is accepted");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proxy_error_does_not_show_a_password() {
    for proxy in [
        "http://alice:S3cretPass@proxy.corp:3128",
        "alice:S3cretPass@proxy.corp:3128",
        "https://alice:S3cretPass@proxy.corp:3128",
        "alice:S3cretPass@proxy.corp://x",
        "http://alice:S3cretPass@proxy.corp",
    ] {
        let mut config = TcpTransportConfig::new("localhost", 443);
        config.proxy = Some(proxy.to_string());
        let error = TcpTransport::new(config).unwrap_err().to_string();
        assert!(
            !error.contains("S3cretPass") && !error.contains("alice"),
            "the error for {proxy:?} shows the user information: {error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proxy_address_with_user_information_is_an_error_that_says_so() {
    let mut config = TcpTransportConfig::new("localhost", 443);
    config.proxy = Some("http://alice:S3cretPass@proxy.corp:3128".to_string());
    let error = TcpTransport::new(config).unwrap_err().to_string();
    assert!(
        error.contains("user name or password"),
        "the error does not say why: {error}"
    );
}

// ---------------------------------------------------------------- close on drop

#[tokio::test(flavor = "multi_thread")]
async fn a_drop_with_a_peer_that_does_not_read_ends_in_time() {
    // The default keep-alive does not act in the time of this test.
    let (dialer, _accepted, stop, _listener) =
        through_forwarder(Duration::from_secs(15), Duration::from_secs(30)).await;
    stop.send(true).unwrap();
    // Fill the socket buffers: the forwarder reads no more bytes.
    let mut writers = Vec::new();
    for _ in 0..32 {
        let mut stream = within("open", dialer.open()).await.expect("open");
        writers.push(tokio::spawn(async move {
            let chunk = vec![1u8; 64 * 1024];
            while stream.write_all(&chunk).await.is_ok() {}
        }));
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let closed = dialer.closed();
    let started = Instant::now();
    drop(dialer);
    // The clean close has a limit of 5 s.
    tokio::time::timeout(Duration::from_secs(8), closed)
        .await
        .expect("the connection closes in the time limit");
    // The setup blocks the clean close, so the close waits for its limit.
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(4),
        "the close took only {took:?}"
    );
    // The streams of the connection fail and do not hang.
    for writer in writers {
        within("the writers end", writer).await.unwrap();
    }
}

// ---------------------------------------------------------------- a cut stream is an error

/// Reads until the end or an error. Returns the bytes and the error, if one came.
async fn read_until_error<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
) -> (Vec<u8>, Option<std::io::Error>) {
    let mut got = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => return (got, None),
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(error) => return (got, Some(error)),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_without_a_shutdown_is_an_error_when_the_peer_drops_the_connection() {
    let (transport, mut listener) = tcp_pair().await;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    let mut stream = within("open", dialer.open()).await.expect("open");
    stream.write_all(b"partial").await.unwrap();
    stream.flush().await.unwrap();
    // No shutdown: the dialer drops the connection in the middle of the stream.
    drop(dialer);
    let mut peer = within("accept", accepted.accept()).await.expect("accept");
    let (got, error) = within("read", read_until_error(&mut peer)).await;
    assert_eq!(got, b"partial", "the buffered bytes arrive");
    assert!(
        error.is_some(),
        "a cut stream ends with an error, not a clean end"
    );
    drop(stream);
}

#[tokio::test(flavor = "multi_thread")]
async fn open_streams_fail_with_an_error_when_the_keep_alive_fails() {
    let (dialer, accepted, stop, _listener) =
        through_forwarder(Duration::from_millis(200), Duration::from_secs(1)).await;
    let mut a = within("open", dialer.open()).await.expect("open");
    a.write_all(b"a").await.unwrap();
    a.flush().await.unwrap();
    let mut b = within("accept", accepted.accept()).await.expect("accept");
    assert_eq!(b.read_u8().await.unwrap(), b'a');
    // Bytes that each side has received but not yet read.
    a.write_all(b"to the listener").await.unwrap();
    a.flush().await.unwrap();
    b.write_all(b"to the dialer").await.unwrap();
    b.flush().await.unwrap();
    round_trip(&dialer, &accepted, b"sync").await;
    round_trip(&accepted, &dialer, b"sync back").await;
    stop.send(true).unwrap();
    // Read only after both sides have found the dead connection.
    tokio::join!(assert_closed(&dialer), assert_closed(&accepted));
    let ((a_got, a_error), (b_got, b_error)) = within("reads end", async {
        tokio::join!(read_until_error(&mut a), read_until_error(&mut b))
    })
    .await;
    assert_eq!(a_got, b"to the dialer", "the buffered bytes come first");
    assert_eq!(b_got, b"to the listener", "the buffered bytes come first");
    assert!(a_error.is_some(), "the dialer side gets an error");
    assert!(b_error.is_some(), "the listener side gets an error");
}

// ---------------------------------------------------------------- raw yamux frames

/// Encodes a yamux frame header: version 0, type, flags, stream ID and length.
fn yamux_header(kind: u8, flags: u16, id: u32, length: u32) -> [u8; 12] {
    let mut h = [0u8; 12];
    h[1] = kind;
    h[2..4].copy_from_slice(&flags.to_be_bytes());
    h[4..8].copy_from_slice(&id.to_be_bytes());
    h[8..12].copy_from_slice(&length.to_be_bytes());
    h
}

const DATA: u8 = 0;
const WINDOW_UPDATE: u8 = 1;
const PING: u8 = 2;
const SYN: u16 = 1;
const ACK: u16 = 2;
const FIN: u16 = 4;
const RST: u16 = 8;

/// Connects a raw TLS client to `listener`. Returns the client and the accepted connection.
async fn raw_peer(
    ca: &TestCa,
    listener: &mut TcpListener,
) -> (tokio_rustls::client::TlsStream<TcpStream>, TcpConnection) {
    let tcp = TcpStream::connect(listener.local_addr()).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from(RELAY_HOST).unwrap();
    let tls = within("handshake", raw_client(ca, ALPN).connect(name, tcp))
        .await
        .unwrap();
    let accepted = within("accept", listener.accept()).await.unwrap();
    (tls, accepted)
}

/// Sends a yamux ping and waits for its answer. After the answer, the other side
/// has read each frame that was sent before the ping.
async fn ping_sync(tls: &mut tokio_rustls::client::TlsStream<TcpStream>, opaque: u32) {
    tls.write_all(&yamux_header(PING, SYN, 0, opaque))
        .await
        .unwrap();
    tls.flush().await.unwrap();
    within("the ping answer", async {
        loop {
            let mut h = [0u8; 12];
            tls.read_exact(&mut h).await.unwrap();
            let length = u32::from_be_bytes([h[8], h[9], h[10], h[11]]);
            if h[1] == DATA {
                let mut body = vec![0u8; length as usize];
                tls.read_exact(&mut body).await.unwrap();
            }
            let flags = u16::from_be_bytes([h[2], h[3]]);
            if h[1] == PING && flags & ACK != 0 && length == opaque {
                return;
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_that_open_no_stream_do_not_grow_the_stream_table() {
    let ca = TestCa::new();
    let mut listener = listener_for(&ca).await;
    let (mut tls, accepted) = raw_peer(&ca, &mut listener).await;
    // Client stream IDs are odd. None of these frames makes a yamux stream.
    let mut bytes = Vec::new();
    for i in 0..20_000u32 {
        let id = 2 * i + 101;
        bytes.extend_from_slice(&yamux_header(DATA, SYN | RST, id, 0));
        bytes.extend_from_slice(&yamux_header(WINDOW_UPDATE, SYN | RST, id, 0));
        bytes.extend_from_slice(&yamux_header(PING, SYN, id, 0));
    }
    tls.write_all(&bytes).await.unwrap();
    ping_sync(&mut tls, 7).await;
    assert_eq!(accepted.stream_table_len(), 0, "no frame made an entry");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_with_a_fin_is_an_error_and_not_a_clean_end() {
    let ca = TestCa::new();
    let mut listener = listener_for(&ca).await;
    let (mut tls, accepted) = raw_peer(&ca, &mut listener).await;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&yamux_header(DATA, SYN, 3, 1));
    bytes.push(b'x');
    bytes.extend_from_slice(&yamux_header(DATA, RST | FIN, 3, 0));
    tls.write_all(&bytes).await.unwrap();
    ping_sync(&mut tls, 8).await;
    let mut stream = within("accept", accepted.accept()).await.expect("accept");
    let (got, error) = within("read", read_until_error(&mut stream)).await;
    assert_eq!(got, b"x");
    assert!(error.is_some(), "a reset stream ends with an error");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_drop_of_the_connection_fails_a_held_stream() {
    let (transport, mut listener) = tcp_pair().await;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    let mut stream = within("open", dialer.open()).await.expect("open");
    stream.write_all(b"s").await.unwrap();
    stream.flush().await.unwrap();
    let _peer = within("accept", accepted.accept()).await.expect("accept");
    drop(dialer);
    // The peer answers, so the clean close is fast. Then the held stream fails at once.
    // The read runs in its own task: only a real wake polls it again, not the timer.
    let limit = Duration::from_secs(3);
    let reader = tokio::spawn(async move {
        let result = read_until_error(&mut stream).await;
        (stream, result)
    });
    let (mut stream, (got, error)) = tokio::time::timeout(limit, reader)
        .await
        .expect("the read ends in time")
        .unwrap();
    assert!(got.is_empty());
    assert!(error.is_some(), "the held stream fails");
    let writer = tokio::spawn(async move {
        loop {
            if stream.write_all(&[0u8; 1024]).await.is_err() {
                return;
            }
        }
    });
    tokio::time::timeout(limit, writer)
        .await
        .expect("a write fails in time")
        .unwrap();
}

/// A TCP relay in the middle that can stop forwarding (`true` on the first sender),
/// or cut the TCP connection (`true` on the second sender).
async fn start_cutter(
    target: SocketAddr,
) -> (SocketAddr, watch::Sender<bool>, watch::Sender<bool>) {
    let raw = RawListener::bind(any_port()).await.unwrap();
    let addr = raw.local_addr().unwrap();
    let (stop, stopped) = watch::channel(false);
    let (cut, cutted) = watch::channel(false);
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = raw.accept().await else {
                return;
            };
            let server = TcpStream::connect(target).await.unwrap();
            let (cr, cw) = client.into_split();
            let (sr, sw) = server.into_split();
            for (from, to) in [(cr, sw), (sr, cw)] {
                let stopped = stopped.clone();
                let mut cutted = cutted.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = forward(from, to, stopped) => {}
                        // Dropping both halves closes the TCP connection.
                        _ = async { cutted.wait_for(|c| *c).await.map(|_| ()) } => {}
                    }
                });
            }
        }
    });
    (addr, stop, cut)
}

/// Connects through a cutter. Returns the two sides, the stop and cut senders, and the listener.
async fn through_cutter(
    interval: Duration,
    limit: Duration,
) -> (
    TcpConnection,
    TcpConnection,
    watch::Sender<bool>,
    watch::Sender<bool>,
    TcpListener,
) {
    let ca = TestCa::new();
    let (chain, key) = ca.server_cert(RELAY_HOST);
    let mut listener_config = TcpListenerConfig::new(any_port(), chain, key);
    listener_config.set_keep_alive(interval, limit);
    let mut listener = TcpListener::bind(listener_config).await.unwrap();
    let (cutter, stop, cut) = start_cutter(listener.local_addr()).await;
    let mut config = config_for(&ca, cutter.port());
    config.set_keep_alive(interval, limit);
    let transport = TcpTransport::new(config).unwrap();
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    (dialer, accepted, stop, cut, listener)
}

/// The dialer writes `text` and shuts the stream down. A round trip after it makes
/// sure that the listener side has the FIN. Returns the listener side of the stream.
async fn fin_then_sync(dialer: &TcpConnection, accepted: &TcpConnection, text: &[u8]) -> MuxStream {
    let mut stream = within("open", dialer.open()).await.expect("open");
    stream.write_all(text).await.unwrap();
    stream.shutdown().await.unwrap();
    let peer = within("accept", accepted.accept()).await.expect("accept");
    round_trip(dialer, accepted, b"sync").await;
    drop(stream);
    peer
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fin_then_a_keep_alive_failure_is_a_clean_end() {
    let (dialer, accepted, stop, _cut, _listener) =
        through_cutter(Duration::from_millis(200), Duration::from_secs(1)).await;
    let mut peer = fin_then_sync(&dialer, &accepted, b"finished").await;
    stop.send(true).unwrap();
    assert_closed(&accepted).await;
    let (got, error) = within("read", read_until_error(&mut peer)).await;
    assert_eq!(got, b"finished");
    assert!(
        error.is_none(),
        "a FIN before the failure is a clean end: {error:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fin_then_a_cut_tcp_connection_is_a_clean_end() {
    let (dialer, accepted, _stop, cut, _listener) =
        through_cutter(Duration::from_secs(15), Duration::from_secs(30)).await;
    let mut peer = fin_then_sync(&dialer, &accepted, b"finished").await;
    // A different stream without a FIN.
    let mut open = within("open", dialer.open()).await.expect("open");
    open.write_all(b"open").await.unwrap();
    open.flush().await.unwrap();
    let mut open_peer = within("accept", accepted.accept()).await.expect("accept");
    round_trip(&dialer, &accepted, b"sync").await;
    cut.send(true).unwrap();
    assert_closed(&accepted).await;
    let (got, error) = within("read", read_until_error(&mut peer)).await;
    assert_eq!(got, b"finished");
    assert!(
        error.is_none(),
        "a FIN before the cut is a clean end: {error:?}"
    );
    let (got, error) = within("read", read_until_error(&mut open_peer)).await;
    assert_eq!(got, b"open");
    assert!(error.is_some(), "a stream without a FIN fails");
}
