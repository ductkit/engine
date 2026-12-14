//! Tests of an honest connection through a network that stalls for a short time:
//! streams that are cancelled during a stall, and bursts of streams that are opened and dropped.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]
#![cfg(feature = "tcp")]

mod suite;

use std::net::SocketAddr;
use std::time::Duration;

use ductkit_relay_proto::{Connection, Listener as _, Transport};
use ductkit_relay_transport::{
    TcpConnection, TcpListener, TcpListenerConfig, TcpTransport, TcpTransportConfig,
};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener as RawListener, TcpStream};
use tokio::sync::watch;

use suite::{round_trip, within};

const HOST: &str = "127.0.0.1";

/// The keep-alive of these tests: a ping each second, and 10 s for its answer.
/// A stall of 6 s does not end the connection.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(1);
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);

/// One connection through a forwarder that can pause.
struct Paused {
    dialer: TcpConnection,
    accepted: TcpConnection,
    /// Send `true` to stop moving bytes, and `false` to move them again.
    pause: watch::Sender<bool>,
    _listener: TcpListener,
}

async fn connect_through_pauser() -> Paused {
    connect_through(None).await
}

/// Connects through a forwarder that waits for `delay` after each 16 KiB from the dialer to
/// the listener, if `delay` is given. So the network limits the speed in that direction.
async fn connect_through(delay: Option<Duration>) -> Paused {
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(params, ca_key);
    let server = CertificateParams::new(vec![HOST.to_string()]).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = server.signed_by(&key, &issuer).unwrap();
    let mut listener_config = TcpListenerConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        cert.pem().into_bytes(),
        key.serialize_pem().into_bytes(),
    );
    listener_config.set_keep_alive(KEEP_ALIVE_INTERVAL, KEEP_ALIVE_TIMEOUT);
    let mut listener = TcpListener::bind(listener_config).await.unwrap();
    let (forwarder, pause) = start_pauser(listener.local_addr(), delay).await;
    let mut config = TcpTransportConfig::new(HOST, forwarder.port());
    config.root_certificate_pem = Some(ca_cert.pem().into_bytes());
    config.set_keep_alive(KEEP_ALIVE_INTERVAL, KEEP_ALIVE_TIMEOUT);
    let transport = TcpTransport::new(config).unwrap();
    let (dialer, accepted) = within("connect", async {
        tokio::join!(transport.connect(), listener.accept())
    })
    .await;
    Paused {
        dialer: dialer.unwrap(),
        accepted: accepted.unwrap(),
        pause,
        _listener: listener,
    }
}

/// A TCP forwarder that keeps its sockets open while it is paused.
async fn start_pauser(
    target: SocketAddr,
    delay: Option<Duration>,
) -> (SocketAddr, watch::Sender<bool>) {
    let raw = RawListener::bind("127.0.0.1:0").await.unwrap();
    let addr = raw.local_addr().unwrap();
    let (pause, paused) = watch::channel(false);
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = raw.accept().await else {
                return;
            };
            let server = TcpStream::connect(target).await.unwrap();
            let (cr, cw) = client.into_split();
            let (sr, sw) = server.into_split();
            tokio::spawn(forward(cr, sw, paused.clone(), delay));
            tokio::spawn(forward(sr, cw, paused.clone(), None));
        }
    });
    (addr, pause)
}

async fn forward(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    mut paused: watch::Receiver<bool>,
    delay: Option<Duration>,
) {
    let mut buf = vec![
        0u8;
        if delay.is_some() {
            16 * 1024
        } else {
            64 * 1024
        }
    ];
    loop {
        if *paused.borrow() && paused.wait_for(|p| !*p).await.is_err() {
            return;
        }
        let n = tokio::select! {
            _ = async { paused.wait_for(|p| *p).await.map(|_| ()) } => continue,
            n = from.read(&mut buf) => n,
        };
        match n {
            Ok(0) | Err(_) => {
                let _ = to.shutdown().await;
                return;
            }
            Ok(n) => {
                // Bytes that were read after a pause wait until the resume.
                if *paused.borrow() && paused.wait_for(|p| !*p).await.is_err() {
                    return;
                }
                if to.write_all(&buf[..n]).await.is_err() {
                    return;
                }
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
}

/// The side that cancels its streams during the stalls.
#[derive(Clone, Copy, Debug)]
enum Canceller {
    Dialer,
    Listener,
}

/// Opens 200 streams on which the other side sends data, stalls the network for 6 s,
/// and cancels the streams on the given side during the stall. After the stall, the
/// frames for the cancelled streams arrive. Seven rounds pass the 1024 resets of h2's error limit.
async fn cancel_during_stalls(canceller: Canceller) {
    const ROUNDS: usize = 7;
    const STREAMS: usize = 200;
    let p = connect_through_pauser().await;
    for round in 0..ROUNDS {
        let mut readers = Vec::new();
        let mut writers = Vec::new();
        for _ in 0..STREAMS {
            let mut opened = within("open", p.dialer.open()).await.expect("open");
            opened.write_all(b"x").await.unwrap();
            opened.flush().await.unwrap();
            let accepted = within("accept", p.accepted.accept()).await.expect("accept");
            let (mut reader, mut writer) = match canceller {
                Canceller::Dialer => (opened, accepted),
                Canceller::Listener => (accepted, opened),
            };
            // The other side sends a query result.
            writers.push(tokio::spawn(async move {
                let chunk = vec![7u8; 1024];
                while writer.write_all(&chunk).await.is_ok() {}
            }));
            readers.push(tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(n) = reader.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                }
            }));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        // The network stalls for 6 s: longer than h2's default time to remember a reset
        // stream, and shorter than the keep-alive limit.
        p.pause.send(true).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        // The user cancels its sessions: the streams are dropped without a shutdown.
        for reader in &readers {
            reader.abort();
        }
        for reader in readers {
            let _ = reader.await;
        }
        tokio::time::sleep(Duration::from_secs(6)).await;
        p.pause.send(false).unwrap();
        // Each writer fails when the reset of its stream arrives.
        for writer in writers {
            within("the writer ends", writer).await.unwrap();
        }
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            round_trip(&p.dialer, &p.accepted, b"after the stall").await;
        })
        .await;
        assert!(
            result.is_ok(),
            "the connection works after round {round} ({canceller:?} cancels)"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_that_the_dialer_cancels_during_short_stalls_do_not_close_the_connection() {
    cancel_during_stalls(Canceller::Dialer).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_that_the_listener_cancels_during_short_stalls_do_not_close_the_connection() {
    cancel_during_stalls(Canceller::Listener).await;
}

/// Accepts and drops each stream that waits, until none comes for 300 ms.
async fn drain(connection: &TcpConnection) {
    while let Ok(Ok(stream)) =
        tokio::time::timeout(Duration::from_millis(300), connection.accept()).await
    {
        drop(stream);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_streams_opened_and_dropped_does_not_close_the_connection() {
    let p = connect_through_pauser().await;
    // The burst reaches the listener side in one read: pause, burst, resume.
    p.pause.send(true).unwrap();
    // A dropped stream keeps its place in the limit of 224 until the listener side has
    // answered it. So the opens above the limit fail at once.
    let mut opened = 0;
    within("the burst", async {
        while opened < 1000 {
            match p.dialer.open().await {
                Ok(stream) => drop(stream),
                Err(_) => break,
            }
            opened += 1;
        }
    })
    .await;
    assert_eq!(opened, 224, "the streams that open during the stall");
    p.pause.send(false).unwrap();
    // The answers free the places again.
    let stream = within("an open after the stall", async {
        loop {
            if let Ok(stream) = p.dialer.open().await {
                return stream;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    drop(stream);
    // Each stream of the burst is reset after its answer, so the listener side reads an error.
    within("the streams of the burst", async {
        for _ in 0..224 {
            let mut stream = p.accepted.accept().await.expect("accept");
            let mut buf = [0u8; 16];
            assert!(stream.read(&mut buf).await.is_err(), "the stream is reset");
        }
    })
    .await;
    drain(&p.accepted).await;
    round_trip(&p.dialer, &p.accepted, b"after the burst").await;
    round_trip(&p.accepted, &p.dialer, b"after the burst, back").await;
}

/// How the short sessions of [`sessions_during_a_slow_transfer`] end.
#[derive(Clone, Copy, Debug)]
enum Ending {
    /// The dialer side reads to the end, then shuts down and drops its stream.
    /// The stream is closed in both directions at the drop.
    ListenerFirst,
    /// The dialer side shuts down and drops its stream at once. The listener side
    /// reads to the end, and only then shuts down.
    DialerFirst,
    /// Like `DialerFirst`, but the answer of the listener side is there before the
    /// dialer side shuts down and drops its stream. The dialer side does not read it.
    DialerFirstAfterTheAnswer,
}

/// Runs three rounds of 100 short sessions during a large transfer that fills the socket
/// of the dialer: more than 224 sessions in all. Each session ends cleanly on both sides,
/// so each one frees its place, although the socket stays full.
async fn sessions_during_a_slow_transfer(ending: Ending) {
    // About 4 MiB/s from the dialer to the listener.
    let p = connect_through(Some(Duration::from_millis(4))).await;
    // Eight large transfers: their windows hold much more than the socket buffers.
    let mut bulk_tasks = Vec::new();
    for _ in 0..8 {
        let mut bulk = within("open", p.dialer.open()).await.expect("open");
        let mut bulk_peer = within("accept", p.accepted.accept()).await.expect("accept");
        bulk_tasks.push(tokio::spawn(async move {
            let chunk = vec![7u8; 64 * 1024];
            while bulk.write_all(&chunk).await.is_ok() {}
        }));
        bulk_tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            while matches!(bulk_peer.read(&mut buf).await, Ok(n) if n > 0) {}
        }));
    }
    for round in 0..3 {
        if let Ending::DialerFirstAfterTheAnswer = ending {
            after_the_answer(&p, round).await;
            continue;
        }
        let mut sessions = Vec::new();
        for _ in 0..100 {
            let mut stream = p
                .dialer
                .open()
                .await
                .unwrap_or_else(|e| panic!("open in round {round} ({ending:?}): {e}"));
            sessions.push(tokio::spawn(async move {
                if let Ending::ListenerFirst = ending {
                    let mut request = Vec::new();
                    stream.read_to_end(&mut request).await.unwrap();
                    assert_eq!(request, b"request");
                }
                // The drop comes while the bytes still wait in the full socket. They must arrive.
                stream.write_all(b"result").await.unwrap();
                stream.shutdown().await.unwrap();
            }));
        }
        let accepted = &p.accepted;
        within("the sessions of a round", async move {
            for _ in 0..100 {
                let mut peer = accepted.accept().await.expect("accept");
                sessions.push(tokio::spawn(async move {
                    if let Ending::ListenerFirst = ending {
                        peer.write_all(b"request").await.unwrap();
                        peer.shutdown().await.unwrap();
                    }
                    let mut result = Vec::new();
                    peer.read_to_end(&mut result).await.unwrap();
                    assert_eq!(result, b"result");
                    if let Ending::DialerFirst = ending {
                        peer.shutdown().await.unwrap();
                    }
                }));
            }
            for session in sessions {
                session.await.unwrap();
            }
        })
        .await;
    }
    for task in bulk_tasks {
        task.abort();
    }
}

/// One round of [`Ending::DialerFirstAfterTheAnswer`].
async fn after_the_answer(p: &Paused, round: usize) {
    let mut streams = Vec::new();
    for _ in 0..100 {
        let stream =
            p.dialer.open().await.unwrap_or_else(|e| {
                panic!("open in round {round} (DialerFirstAfterTheAnswer): {e}")
            });
        streams.push(stream);
    }
    within("the sessions of a round", async {
        let mut sessions = Vec::new();
        for _ in 0..100 {
            let mut peer = p.accepted.accept().await.expect("accept");
            sessions.push(tokio::spawn(async move {
                let mut result = Vec::new();
                peer.read_to_end(&mut result).await.unwrap();
                assert_eq!(result, b"result");
                peer.shutdown().await.unwrap();
            }));
        }
        // The listener side answered each stream when it took it. This round trip comes
        // after those answers, so each answer is at the dialer side now.
        round_trip(&p.accepted, &p.dialer, b"after the answers").await;
        for mut stream in streams {
            sessions.push(tokio::spawn(async move {
                stream.write_all(b"result").await.unwrap();
                stream.shutdown().await.unwrap();
            }));
        }
        for session in sessions {
            session.await.unwrap();
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_that_end_cleanly_during_a_slow_transfer_free_their_places() {
    sessions_during_a_slow_transfer(Ending::ListenerFirst).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_that_the_dialer_ends_first_during_a_slow_transfer_free_their_places() {
    sessions_during_a_slow_transfer(Ending::DialerFirst).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_that_the_dialer_ends_first_after_the_answer_free_their_places() {
    sessions_during_a_slow_transfer(Ending::DialerFirstAfterTheAnswer).await;
}
