#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::time::Duration;

use ductkit_relay_proto::memory::{self, MemoryConnection};
use ductkit_relay_proto::{Connection, Listener, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn connected() -> (MemoryConnection, MemoryConnection, memory::MemoryListener) {
    let (transport, mut listener) = memory::pair();
    let dialer = transport.connect().await.unwrap();
    let accepted = listener.accept().await.unwrap();
    (dialer, accepted, listener)
}

async fn round_trip<C: Connection>(opener: &C, acceptor: &C, text: &[u8]) {
    let mut a = opener.open().await.unwrap();
    let mut b = acceptor.accept().await.unwrap();
    a.write_all(text).await.unwrap();
    let mut got = vec![0u8; text.len()];
    b.read_exact(&mut got).await.unwrap();
    assert_eq!(got, text);
    b.write_all(b"back").await.unwrap();
    let mut back = [0u8; 4];
    a.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"back");
}

#[tokio::test]
async fn streams_go_in_both_directions() {
    let (dialer, accepted, _listener) = connected().await;
    round_trip(&dialer, &accepted, b"from the dialer").await;
    round_trip(&accepted, &dialer, b"from the listener").await;
}

#[tokio::test]
async fn one_connection_carries_many_streams() {
    let (dialer, accepted, _listener) = connected().await;
    let mut opened = Vec::new();
    for _ in 0..20 {
        opened.push(dialer.open().await.unwrap());
    }
    let mut accepted_streams = Vec::new();
    for _ in 0..20 {
        accepted_streams.push(accepted.accept().await.unwrap());
    }
    for (i, s) in opened.iter_mut().enumerate() {
        s.write_all(&[i as u8]).await.unwrap();
    }
    for (i, s) in accepted_streams.iter_mut().enumerate() {
        assert_eq!(s.read_u8().await.unwrap(), i as u8);
    }
}

#[tokio::test]
async fn many_connections_are_independent() {
    let (transport, mut listener) = memory::pair();
    let other = transport.clone();
    let c1 = transport.connect().await.unwrap();
    let c2 = other.connect().await.unwrap();
    let a1 = listener.accept().await.unwrap();
    let a2 = listener.accept().await.unwrap();
    let mut s1 = c1.open().await.unwrap();
    let mut s2 = c2.open().await.unwrap();
    s1.write_all(b"1").await.unwrap();
    s2.write_all(b"2").await.unwrap();
    assert_eq!(a1.accept().await.unwrap().read_u8().await.unwrap(), b'1');
    assert_eq!(a2.accept().await.unwrap().read_u8().await.unwrap(), b'2');
}

#[tokio::test]
async fn dropping_one_side_fails_open_and_accept_on_the_other_side() {
    let (dialer, accepted, _listener) = connected().await;
    drop(accepted);
    assert!(dialer.open().await.is_err());
    assert!(dialer.accept().await.is_err());

    let (dialer, accepted, _listener) = connected().await;
    drop(dialer);
    assert!(accepted.open().await.is_err());
    assert!(accepted.accept().await.is_err());
}

#[tokio::test]
async fn dropping_a_side_wakes_a_waiting_accept() {
    let (dialer, accepted, _listener) = connected().await;
    let waiting = tokio::spawn(async move { accepted.accept().await.map(|_| ()) });
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(dialer);
    let result = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("accept returns")
        .unwrap();
    assert!(result.is_err());
}

#[tokio::test]
async fn open_streams_stay_usable_after_the_connection_is_dropped() {
    let (dialer, accepted, _listener) = connected().await;
    let mut a = dialer.open().await.unwrap();
    let mut b = accepted.accept().await.unwrap();
    drop(dialer);
    drop(accepted);
    a.write_all(b"still").await.unwrap();
    let mut got = [0u8; 5];
    b.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"still");
}

#[tokio::test]
async fn a_dropped_stream_end_gives_eof() {
    let (dialer, accepted, _listener) = connected().await;
    let a = dialer.open().await.unwrap();
    let mut b = accepted.accept().await.unwrap();
    drop(a);
    let mut rest = Vec::new();
    assert_eq!(b.read_to_end(&mut rest).await.unwrap(), 0);
}

#[tokio::test]
async fn connect_fails_when_the_listener_is_dropped() {
    let (transport, listener) = memory::pair();
    drop(listener);
    assert!(transport.connect().await.is_err());
}

#[tokio::test]
async fn listener_accept_fails_when_all_transports_are_dropped() {
    let (transport, mut listener) = memory::pair();
    drop(transport);
    assert!(listener.accept().await.is_err());
}
