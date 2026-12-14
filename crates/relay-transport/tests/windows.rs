//! The tests of the flow control windows of the TCP transport (design section 5.1).
//!
//! These tests fill up to 224 MiB of windows. They are in their own test binary, so they
//! do not run at the same time as the tests with short time limits in `tests/tcp.rs`.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]
#![cfg(feature = "tcp")]

mod suite;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ductkit_relay_proto::Connection;
use ductkit_relay_transport::{
    MuxStream, TcpConnection, TcpListener, TcpListenerConfig, TcpTransport, TcpTransportConfig,
};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use suite::{connect, round_trip, within};

/// The host of the test relay. The test certificate names it.
const RELAY_HOST: &str = "127.0.0.1";

/// Makes a listener with a certificate from a new test CA, and a transport that trusts that CA.
async fn tcp_pair() -> (TcpTransport, TcpListener) {
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca_pem = params.self_signed(&ca_key).unwrap().pem();
    let issuer = Issuer::new(params, ca_key);
    let server = CertificateParams::new(vec![RELAY_HOST.to_string()]).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = server.signed_by(&key, &issuer).unwrap();
    let any_port: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let listener = TcpListener::bind(TcpListenerConfig::new(
        any_port,
        cert.pem().into_bytes(),
        key.serialize_pem().into_bytes(),
    ))
    .await
    .expect("bind");
    let mut config = TcpTransportConfig::new(RELAY_HOST, listener.local_addr().port());
    config.root_certificate_pem = Some(ca_pem.into_bytes());
    (TcpTransport::new(config).unwrap(), listener)
}

/// The size of one write in the flow control tests.
const CHUNK: usize = 16 * 1024;
/// The receive window of one stream (design section 5.1).
const STREAM_WINDOW: usize = 1024 * 1024;
/// The receive window of one connection.
const CONNECTION_WINDOW: usize = 224 * STREAM_WINDOW;

/// Writes chunks on `stream` until a write fails. Adds the size of each finished write to `written`.
fn spawn_writer(mut stream: MuxStream, written: Arc<AtomicUsize>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let chunk = vec![5u8; CHUNK];
        while stream.write_all(&chunk).await.is_ok() {
            written.fetch_add(CHUNK, Ordering::SeqCst);
        }
    })
}

/// Waits until the writers make no progress for 500 ms. Returns the bytes of each writer.
async fn wait_until_still(counters: &[Arc<AtomicUsize>]) -> Vec<usize> {
    within("the writers stop", async {
        let mut last = Vec::new();
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let now: Vec<usize> = counters.iter().map(|c| c.load(Ordering::SeqCst)).collect();
            if now == last {
                return now;
            }
            last = now;
        }
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn unread_bytes_of_one_stream_stop_at_the_stream_window() {
    let (transport, mut listener) = tcp_pair().await;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    for (opener, acceptor) in [(&dialer, &accepted), (&accepted, &dialer)] {
        let stream = within("open", opener.open()).await.expect("open");
        let written = Arc::new(AtomicUsize::new(0));
        let writer = spawn_writer(stream, written.clone());
        // The peer holds the stream, but does not read it.
        let mut peer = within("accept", acceptor.accept()).await.expect("accept");
        let total = wait_until_still(std::slice::from_ref(&written)).await[0];
        assert!(
            (STREAM_WINDOW - CHUNK..=STREAM_WINDOW).contains(&total),
            "the writer stops at the stream window, after {total} bytes"
        );
        // Bytes that the peer reads open the window again.
        const READ: usize = 768 * 1024;
        let mut got = vec![0u8; READ];
        within("read", peer.read_exact(&mut got)).await.unwrap();
        let after = wait_until_still(std::slice::from_ref(&written)).await[0];
        assert!(after > total, "the writer goes on after the peer reads");
        assert!(
            after - READ <= STREAM_WINDOW,
            "the unread bytes stay in the window: {} bytes",
            after - READ
        );
        writer.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unread_bytes_of_one_connection_stop_at_the_connection_window() {
    // The streams of one direction cannot fill the connection window, so the dialer
    // writes on the streams of both directions: 300 streams of 1 MiB.
    const OPENED: usize = 150;
    const STREAMS: usize = 2 * OPENED;
    let (transport, mut listener) = tcp_pair().await;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    let mut counters = Vec::new();
    let mut writers = Vec::new();
    let mut peers = Vec::new();
    for _ in 0..OPENED {
        // A stream that the dialer opens.
        let stream = within("open", dialer.open()).await.expect("open");
        let written = Arc::new(AtomicUsize::new(0));
        writers.push(spawn_writer(stream, written.clone()));
        counters.push(written);
        // The listener side holds each stream, but does not read it.
        peers.push(within("accept", accepted.accept()).await.expect("accept"));
        // A stream that the listener side opens.
        peers.push(within("open", accepted.open()).await.expect("open"));
        let stream = within("accept", dialer.accept()).await.expect("accept");
        let written = Arc::new(AtomicUsize::new(0));
        writers.push(spawn_writer(stream, written.clone()));
        counters.push(written);
    }
    let each = wait_until_still(&counters).await;
    let total: usize = each.iter().sum();
    assert!(
        (CONNECTION_WINDOW - STREAMS * CHUNK..=CONNECTION_WINDOW).contains(&total),
        "the writers stop at the connection window, after {total} bytes"
    );
    for bytes in each {
        assert!(bytes <= STREAM_WINDOW, "one stream took {bytes} bytes");
    }
    for writer in writers {
        writer.abort();
    }
}

/// `opener` opens 223 streams and writes on each without stop. `acceptor` holds them, but
/// does not read them. Then a new stream that `opener` opens still makes a round trip.
async fn slow_streams_do_not_stop_a_new_stream(opener: &TcpConnection, acceptor: &TcpConnection) {
    // Each stream that one side can open, except one, is full and not read.
    const SLOW: usize = 223;
    let mut counters = Vec::new();
    let mut writers = Vec::new();
    let mut peers = Vec::new();
    for _ in 0..SLOW {
        let stream = within("open", opener.open()).await.expect("open");
        let written = Arc::new(AtomicUsize::new(0));
        writers.push(spawn_writer(stream, written.clone()));
        counters.push(written);
        peers.push(within("accept", acceptor.accept()).await.expect("accept"));
    }
    let each = wait_until_still(&counters).await;
    for bytes in each {
        assert!(
            bytes >= STREAM_WINDOW - CHUNK,
            "each slow stream fills its window, but one took only {bytes} bytes"
        );
    }
    // A new session still moves bytes in both directions.
    round_trip(opener, acceptor, b"a new session").await;
    for writer in writers {
        writer.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_whose_reader_is_slow_do_not_stop_a_new_stream() {
    let (transport, mut listener) = tcp_pair().await;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    // The listener side receives.
    slow_streams_do_not_stop_a_new_stream(&dialer, &accepted).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_whose_reader_is_slow_do_not_stop_a_new_stream_to_the_dialer() {
    let (transport, mut listener) = tcp_pair().await;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    // The dialer receives.
    slow_streams_do_not_stop_a_new_stream(&accepted, &dialer).await;
}
