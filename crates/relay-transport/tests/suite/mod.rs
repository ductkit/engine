//! One set of transport tests (design section 13, test item 5).
//!
//! Each test is a generic function over `Transport` and `Listener`. Each
//! transport runs all of them.

#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ductkit_relay_proto::{Connection, Listener, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

/// The time limit of one step. A bug fails the test and does not hang it.
pub const STEP: Duration = Duration::from_secs(30);

/// Runs a future with the time limit of one step.
pub async fn within<F: Future>(what: &str, future: F) -> F::Output {
    timeout(STEP, future)
        .await
        .unwrap_or_else(|_| panic!("{what} took longer than {STEP:?}"))
}

/// Makes one connection on each side.
pub async fn connect<T: Transport, L: Listener>(
    transport: &T,
    listener: &mut L,
) -> (T::Connection, L::Connection) {
    let (dialer, accepted) = within("connect", async {
        tokio::join!(transport.connect(), listener.accept())
    })
    .await;
    (
        dialer.expect("the dialer connects"),
        accepted.expect("the listener accepts"),
    )
}

/// Opens a stream on `opener`, accepts it on `acceptor`, and sends bytes both ways.
pub async fn round_trip<A: Connection, B: Connection>(opener: &A, acceptor: &B, text: &[u8]) {
    within("round trip", async {
        let mut a = opener.open().await.expect("open");
        // Some transports announce a stream only with its first bytes.
        a.write_all(text).await.unwrap();
        a.flush().await.unwrap();
        let mut b = acceptor.accept().await.expect("accept");
        let mut got = vec![0u8; text.len()];
        b.read_exact(&mut got).await.unwrap();
        assert_eq!(got, text);
        b.write_all(b"back").await.unwrap();
        b.flush().await.unwrap();
        let mut back = [0u8; 4];
        a.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"back");
    })
    .await;
}

/// The dialer opens a stream, and the listener side opens a stream.
pub async fn streams_go_in_both_directions<T: Transport, L: Listener>(
    transport: T,
    mut listener: L,
) {
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    round_trip(&dialer, &accepted, b"from the dialer").await;
    round_trip(&accepted, &dialer, b"from the listener").await;
    round_trip(&dialer, &accepted, b"from the dialer again").await;
}

/// Many streams on one connection, all at the same time.
pub async fn many_streams_at_once<T: Transport, L: Listener>(transport: T, mut listener: L) {
    const COUNT: usize = 100;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    within("many streams", async {
        let mut opened = Vec::new();
        for i in 0..COUNT {
            let mut s = dialer.open().await.expect("open");
            s.write_all(&(i as u32).to_be_bytes()).await.unwrap();
            s.flush().await.unwrap();
            opened.push(s);
        }
        let mut seen = [false; COUNT];
        let mut echoes = Vec::new();
        for _ in 0..COUNT {
            let mut s = accepted.accept().await.expect("accept");
            let i = s.read_u32().await.unwrap() as usize;
            assert!(!seen[i], "stream {i} arrives two times");
            seen[i] = true;
            echoes.push(tokio::spawn(async move {
                let mut text = vec![0u8; 1000];
                s.read_exact(&mut text).await.unwrap();
                s.write_all(&text).await.unwrap();
                s.flush().await.unwrap();
                s
            }));
        }
        let mut writers = Vec::new();
        for (i, mut s) in opened.into_iter().enumerate() {
            writers.push(tokio::spawn(async move {
                let text = vec![i as u8; 1000];
                s.write_all(&text).await.unwrap();
                s.flush().await.unwrap();
                let mut back = vec![0u8; 1000];
                s.read_exact(&mut back).await.unwrap();
                assert_eq!(back, text);
            }));
        }
        for w in writers {
            w.await.unwrap();
        }
        for e in echoes {
            e.await.unwrap();
        }
    })
    .await;
}

/// One stream carries a large transfer without loss.
pub async fn large_transfer<T: Transport, L: Listener>(transport: T, mut listener: L) {
    const TOTAL: usize = 64 * 1024 * 1024;
    const CHUNK: usize = 64 * 1024;
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    timeout(Duration::from_secs(120), async {
        let mut a = dialer.open().await.expect("open");
        let writer = tokio::spawn(async move {
            let mut chunk = vec![0u8; CHUNK];
            let mut sent = 0usize;
            while sent < TOTAL {
                for (j, byte) in chunk.iter_mut().enumerate() {
                    *byte = ((sent + j) % 251) as u8;
                }
                a.write_all(&chunk).await.unwrap();
                sent += CHUNK;
            }
            a.shutdown().await.unwrap();
            a
        });
        let mut b = accepted.accept().await.expect("accept");
        let mut received = 0usize;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = b.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            for (j, byte) in buf[..n].iter().enumerate() {
                assert_eq!(*byte, ((received + j) % 251) as u8, "byte {}", received + j);
            }
            received += n;
        }
        assert_eq!(received, TOTAL);
        writer.await.unwrap();
    })
    .await
    .expect("64 MiB arrive in 120 s");
}

/// A stream whose reader does not read does not stop a different stream.
pub async fn slow_stream_does_not_stop_others<T: Transport, L: Listener>(
    transport: T,
    mut listener: L,
) {
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    let mut slow = within("open", dialer.open()).await.expect("open");
    slow.write_all(b"s").await.unwrap();
    slow.flush().await.unwrap();
    // The listener side holds the slow stream, but never reads it.
    let slow_peer = within("accept", accepted.accept()).await.expect("accept");
    // Fill the slow stream far beyond each buffer and window.
    let written = Arc::new(AtomicUsize::new(0));
    let filler = tokio::spawn({
        let written = written.clone();
        async move {
            let chunk = vec![7u8; 16 * 1024];
            while slow.write_all(&chunk).await.is_ok() {
                written.fetch_add(chunk.len(), Ordering::SeqCst);
            }
        }
    });
    // Wait until the slow stream is full: its writer makes no more progress.
    within("the slow stream is full", async {
        let mut last = usize::MAX;
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let now = written.load(Ordering::SeqCst);
            if now == last {
                break;
            }
            last = now;
        }
    })
    .await;
    assert!(!filler.is_finished(), "the writer of the slow stream waits");
    for i in 0..5 {
        round_trip(&dialer, &accepted, format!("fast {i}").as_bytes()).await;
        round_trip(&accepted, &dialer, format!("fast back {i}").as_bytes()).await;
    }
    filler.abort();
    drop(slow_peer);
}

/// Dropping the dialer side fails `open` and `accept` on the listener side.
pub async fn dropping_the_dialer_fails_the_listener_side<T: Transport, L: Listener>(
    transport: T,
    mut listener: L,
) {
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    round_trip(&dialer, &accepted, b"before").await;
    drop(dialer);
    assert_closed(&accepted).await;
}

/// Dropping the listener side fails `open` and `accept` on the dialer side.
pub async fn dropping_the_listener_side_fails_the_dialer<T: Transport, L: Listener>(
    transport: T,
    mut listener: L,
) {
    let (dialer, accepted) = connect(&transport, &mut listener).await;
    round_trip(&accepted, &dialer, b"before").await;
    drop(accepted);
    assert_closed(&dialer).await;
}

/// Waits until `accept` fails, then checks that `open` fails too.
pub async fn assert_closed<C: Connection>(connection: &C) {
    assert_closed_within(connection, STEP).await;
}

/// Waits at most `limit` until `accept` fails, then checks that `open` fails too.
pub async fn assert_closed_within<C: Connection>(connection: &C, limit: Duration) {
    timeout(limit, async {
        assert!(connection.accept().await.is_err(), "accept fails");
    })
    .await
    .unwrap_or_else(|_| panic!("accept still works after {limit:?}"));
    within("open fails", async {
        assert!(connection.open().await.is_err(), "open fails");
    })
    .await;
}

/// Many connections to one listener, each with its own streams.
pub async fn many_connections_to_one_listener<T: Transport, L: Listener>(
    transport: T,
    mut listener: L,
) {
    const COUNT: usize = 10;
    let mut pairs = Vec::new();
    for _ in 0..COUNT {
        pairs.push(connect(&transport, &mut listener).await);
    }
    for (i, (dialer, accepted)) in pairs.iter().enumerate() {
        round_trip(dialer, accepted, format!("connection {i}").as_bytes()).await;
    }
    // The streams of one connection stay on that connection.
    for (i, (dialer, accepted)) in pairs.iter().enumerate().rev() {
        round_trip(accepted, dialer, format!("back on {i}").as_bytes()).await;
    }
}

/// Bytes that a side writes, flushes and shuts down just before it drops the
/// connection arrive, and then the end of the stream arrives. The test repeats
/// this many times, because a bug here is a race.
pub async fn data_before_a_drop_arrives<T: Transport, L: Listener>(transport: T, mut listener: L) {
    for i in 0..50u32 {
        let (dialer, accepted) = connect(&transport, &mut listener).await;
        let frame: Vec<u8> = (0..4096u32).map(|j| ((i + j) % 251) as u8).collect();
        let from_dialer = i % 2 == 0;
        let got = within("the frame before the drop", async {
            if from_dialer {
                write_and_drop(dialer, &frame).await;
                read_all(
                    accepted
                        .accept()
                        .await
                        .unwrap_or_else(|e| panic!("try {i}: accept: {e}")),
                )
                .await
            } else {
                write_and_drop(accepted, &frame).await;
                read_all(
                    dialer
                        .accept()
                        .await
                        .unwrap_or_else(|e| panic!("try {i}: accept: {e}")),
                )
                .await
            }
        })
        .await;
        assert_eq!(got.len(), frame.len(), "try {i}: the whole frame arrives");
        assert_eq!(got, frame, "try {i}");
    }
}

/// Opens a stream, writes `frame`, flushes, shuts the stream down and drops the connection at once.
async fn write_and_drop<C: Connection>(connection: C, frame: &[u8]) {
    let mut stream = connection.open().await.expect("open");
    stream.write_all(frame).await.unwrap();
    stream.flush().await.unwrap();
    stream.shutdown().await.unwrap();
    drop(connection);
    drop(stream);
}

/// Reads a stream to its end. An error before the end fails the test.
async fn read_all<S: tokio::io::AsyncRead + Unpin>(mut stream: S) -> Vec<u8> {
    let mut got = Vec::new();
    stream
        .read_to_end(&mut got)
        .await
        .unwrap_or_else(|error| panic!("after {} bytes: {error}", got.len()));
    got
}
