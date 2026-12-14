#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ductkit_relay_proto::{
    AgentId, ChannelKey, Duplex, MAX_PLAINTEXT_LEN, MAX_RECORD_LEN, SecureStream, Token,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};

const BUFFER: usize = 256 * 1024;

fn agent() -> AgentId {
    AgentId("agt_0123456789abcdef0123456789abcdef".into())
}

fn key() -> ChannelKey {
    ChannelKey::from_bytes([42u8; 32])
}

fn data(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// Does the two handshakes at the same time over `engine_end` and `agent_end`.
async fn handshake(
    engine_end: Box<dyn Duplex>,
    engine_key: &ChannelKey,
    engine_agent: &AgentId,
    agent_end: Box<dyn Duplex>,
    agent_key: &ChannelKey,
    agent_agent: &AgentId,
) -> (io::Result<SecureStream>, io::Result<SecureStream>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            SecureStream::connect(engine_end, engine_key, engine_agent),
            SecureStream::accept(agent_end, agent_key, agent_agent),
        )
    })
    .await
    .expect("the handshakes finish")
}

async fn secure_pair() -> (SecureStream, SecureStream) {
    let (e, a) = tokio::io::duplex(BUFFER);
    let (engine, agent_side) =
        handshake(Box::new(e), &key(), &agent(), Box::new(a), &key(), &agent()).await;
    (engine.unwrap(), agent_side.unwrap())
}

/// What the relay in the middle does to the bytes from the engine to the agent.
#[derive(Default, Clone)]
struct Middle {
    /// Flip the bits of the byte at this offset.
    flip_at: Option<u64>,
    /// Forward only this many bytes, then close.
    cut_at: Option<u64>,
    /// Keep a copy of each byte.
    record: Option<Arc<Mutex<Vec<u8>>>>,
}

async fn pump(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin, middle: Middle) {
    let mut offset = 0u64;
    let mut buf = vec![0u8; 8192];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let mut chunk = buf[..n].to_vec();
        if let Some(at) = middle.flip_at
            && at >= offset
            && at < offset + n as u64
        {
            chunk[(at - offset) as usize] ^= 0xff;
        }
        if let Some(cut) = middle.cut_at
            && offset + n as u64 >= cut
        {
            let keep = (cut - offset) as usize;
            let _ = to.write_all(&chunk[..keep]).await;
            break;
        }
        if let Some(record) = &middle.record {
            record.lock().unwrap().extend_from_slice(&chunk);
        }
        offset += n as u64;
        if to.write_all(&chunk).await.is_err() {
            break;
        }
    }
    let _ = to.shutdown().await;
}

/// Returns the engine end and the agent end of a stream through a relay.
fn through_relay(middle: Middle) -> (DuplexStream, DuplexStream) {
    through_relay_both(middle, Middle::default())
}

/// Returns the engine end and the agent end of a stream through a relay.
/// The relay changes the bytes in each direction as its `Middle` says.
fn through_relay_both(to_agent: Middle, to_engine: Middle) -> (DuplexStream, DuplexStream) {
    let (engine_end, relay_engine) = tokio::io::duplex(BUFFER);
    let (relay_agent, agent_end) = tokio::io::duplex(BUFFER);
    let (re_read, re_write) = tokio::io::split(relay_engine);
    let (ra_read, ra_write) = tokio::io::split(relay_agent);
    tokio::spawn(pump(re_read, ra_write, to_agent));
    tokio::spawn(pump(ra_read, re_write, to_engine));
    (engine_end, agent_end)
}

async fn send_and_receive(from: &mut SecureStream, to: &mut SecureStream, payload: &[u8]) {
    let expected = payload.to_vec();
    let write = async {
        from.write_all(payload).await.unwrap();
        from.flush().await.unwrap();
    };
    let read = async {
        let mut got = vec![0u8; expected.len()];
        to.read_exact(&mut got).await.unwrap();
        assert!(got == expected, "the data is different");
    };
    tokio::join!(write, read);
}

#[tokio::test]
async fn small_data_goes_in_both_directions() {
    let (mut engine, mut agent_side) = secure_pair().await;
    send_and_receive(&mut engine, &mut agent_side, b"hello agent").await;
    send_and_receive(&mut agent_side, &mut engine, b"hello engine").await;
    send_and_receive(&mut engine, &mut agent_side, b"x").await;
}

#[tokio::test]
async fn large_data_goes_in_both_directions_at_the_same_time() {
    let (engine, agent_side) = secure_pair().await;
    let (mut e_read, mut e_write) = tokio::io::split(engine);
    let (mut a_read, mut a_write) = tokio::io::split(agent_side);
    let to_agent = data(1 << 20, 1);
    let to_engine = data((1 << 20) + 12345, 2);
    let (sent_a, sent_e) = (to_agent.clone(), to_engine.clone());
    let w1 = tokio::spawn(async move {
        e_write.write_all(&sent_a).await.unwrap();
        e_write.shutdown().await.unwrap();
    });
    let w2 = tokio::spawn(async move {
        a_write.write_all(&sent_e).await.unwrap();
        a_write.shutdown().await.unwrap();
    });
    let r1 = tokio::spawn(async move {
        let mut got = Vec::new();
        a_read.read_to_end(&mut got).await.unwrap();
        got
    });
    let r2 = tokio::spawn(async move {
        let mut got = Vec::new();
        e_read.read_to_end(&mut got).await.unwrap();
        got
    });
    w1.await.unwrap();
    w2.await.unwrap();
    assert!(r1.await.unwrap() == to_agent);
    assert!(r2.await.unwrap() == to_engine);
}

#[tokio::test]
async fn small_reads_get_each_byte() {
    let (mut engine, mut agent_side) = secure_pair().await;
    let payload = data(MAX_PLAINTEXT_LEN * 2 + 77, 3);
    let expected = payload.clone();
    let writer = tokio::spawn(async move {
        engine.write_all(&payload).await.unwrap();
        engine.shutdown().await.unwrap();
        engine
    });
    let mut got = Vec::new();
    let mut small = [0u8; 7];
    loop {
        let n = agent_side.read(&mut small).await.unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&small[..n]);
    }
    assert!(got == expected);
    writer.await.unwrap();
}

#[tokio::test]
async fn records_split_across_one_byte_reads_of_the_inner_stream() {
    let (e, a) = tokio::io::duplex(1);
    let (engine, agent_side) =
        handshake(Box::new(e), &key(), &agent(), Box::new(a), &key(), &agent()).await;
    let (mut engine, mut agent_side) = (engine.unwrap(), agent_side.unwrap());
    send_and_receive(&mut engine, &mut agent_side, &data(70_000, 4)).await;
    send_and_receive(&mut agent_side, &mut engine, &data(300, 5)).await;
}

#[tokio::test]
async fn flush_sends_the_data_without_shutdown() {
    let (mut engine, mut agent_side) = secure_pair().await;
    engine.write_all(b"ping").await.unwrap();
    engine.flush().await.unwrap();
    let mut got = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(5), agent_side.read_exact(&mut got))
        .await
        .expect("the data arrives")
        .unwrap();
    assert_eq!(&got, b"ping");
}

#[tokio::test]
async fn shutdown_gives_eof_to_the_peer() {
    let (mut engine, mut agent_side) = secure_pair().await;
    engine.write_all(b"last words").await.unwrap();
    engine.shutdown().await.unwrap();
    let mut got = Vec::new();
    agent_side.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, b"last words");
    assert_eq!(agent_side.read(&mut [0u8; 8]).await.unwrap(), 0);
    // The other direction still works.
    send_and_receive(&mut agent_side, &mut engine, b"answer").await;
}

#[tokio::test]
async fn dropping_the_peer_gives_eof() {
    let (engine, mut agent_side) = secure_pair().await;
    drop(engine);
    let mut got = Vec::new();
    assert_eq!(agent_side.read_to_end(&mut got).await.unwrap(), 0);
}

#[tokio::test]
async fn a_wrong_key_fails_the_handshake() {
    let (e, a) = tokio::io::duplex(BUFFER);
    let other = ChannelKey::from_bytes([43u8; 32]);
    let (engine, agent_side) =
        handshake(Box::new(e), &key(), &agent(), Box::new(a), &other, &agent()).await;
    assert!(engine.is_err());
    assert!(agent_side.is_err());
}

#[tokio::test]
async fn keys_of_two_tokens_do_not_match() {
    let (e, a) = tokio::io::duplex(BUFFER);
    let (engine, agent_side) = handshake(
        Box::new(e),
        &Token::generate().channel_key(),
        &agent(),
        Box::new(a),
        &Token::generate().channel_key(),
        &agent(),
    )
    .await;
    assert!(engine.is_err());
    assert!(agent_side.is_err());
}

#[tokio::test]
async fn a_wrong_agent_id_fails_the_handshake() {
    let (e, a) = tokio::io::duplex(BUFFER);
    let other = AgentId::generate();
    let (engine, agent_side) =
        handshake(Box::new(e), &key(), &agent(), Box::new(a), &key(), &other).await;
    assert!(engine.is_err());
    assert!(agent_side.is_err());
}

#[tokio::test]
async fn a_changed_byte_in_the_handshake_fails() {
    // A changed length makes a side wait for more bytes, and the time limit of the
    // caller ends the wait. So these flips hit the message, not its length.
    for at in [2u64, 20, 33, 49] {
        let (e, a) = through_relay(Middle {
            flip_at: Some(at),
            ..Middle::default()
        });
        let (engine, agent_side) =
            handshake(Box::new(e), &key(), &agent(), Box::new(a), &key(), &agent()).await;
        assert!(engine.is_err(), "flip at {at}");
        assert!(agent_side.is_err(), "flip at {at}");
    }
}

#[tokio::test]
async fn a_changed_byte_in_a_record_fails_the_read() {
    // The first handshake message is 2 + 48 bytes. The flips hit a record header and a record body.
    for at in [50u64, 51, 52, 60, 50 + 2 + 99] {
        let (e, a) = through_relay(Middle {
            flip_at: Some(at),
            ..Middle::default()
        });
        let (engine, agent_side) =
            handshake(Box::new(e), &key(), &agent(), Box::new(a), &key(), &agent()).await;
        let (mut engine, mut agent_side) = (engine.unwrap(), agent_side.unwrap());
        engine.write_all(&data(100, 6)).await.unwrap();
        engine.shutdown().await.unwrap();
        let mut got = Vec::new();
        let result = tokio::time::timeout(Duration::from_secs(5), agent_side.read_to_end(&mut got))
            .await
            .expect("the read ends");
        assert!(result.is_err(), "flip at {at}");
        assert!(got.is_empty(), "flip at {at}: no changed data is accepted");
    }
}

#[tokio::test]
async fn a_changed_byte_in_the_answer_of_the_agent_fails_the_handshake() {
    // The second handshake message goes from the agent to the engine. It is 2 + 48 bytes.
    for at in [2u64, 20, 33, 49] {
        let (e, a) = through_relay_both(
            Middle::default(),
            Middle {
                flip_at: Some(at),
                ..Middle::default()
            },
        );
        let (engine, _agent_side) =
            handshake(Box::new(e), &key(), &agent(), Box::new(a), &key(), &agent()).await;
        assert!(engine.is_err(), "flip at {at}");
    }
}

#[tokio::test]
async fn a_changed_byte_in_a_record_from_the_agent_fails_the_read() {
    // The second handshake message is 2 + 48 bytes. The flips hit a record header and a record body.
    for at in [50u64, 51, 52, 60, 50 + 2 + 99] {
        let (e, a) = through_relay_both(
            Middle::default(),
            Middle {
                flip_at: Some(at),
                ..Middle::default()
            },
        );
        let (engine, agent_side) =
            handshake(Box::new(e), &key(), &agent(), Box::new(a), &key(), &agent()).await;
        let (mut engine, mut agent_side) = (engine.unwrap(), agent_side.unwrap());
        agent_side.write_all(&data(100, 7)).await.unwrap();
        agent_side.shutdown().await.unwrap();
        let mut got = Vec::new();
        let result = tokio::time::timeout(Duration::from_secs(5), engine.read_to_end(&mut got))
            .await
            .expect("the read ends");
        assert!(result.is_err(), "flip at {at}");
        assert!(got.is_empty(), "flip at {at}: no changed data is accepted");
    }
}

#[tokio::test]
async fn a_truncated_record_is_an_error() {
    // Stop in the middle of the first record (2 + 100 + 16 bytes after the 50 handshake bytes).
    for cut in [51u64, 52, 60, 50 + 117] {
        let (e, a) = through_relay(Middle {
            cut_at: Some(cut),
            ..Middle::default()
        });
        let (engine, agent_side) =
            handshake(Box::new(e), &key(), &agent(), Box::new(a), &key(), &agent()).await;
        let (mut engine, mut agent_side) = (engine.unwrap(), agent_side.unwrap());
        engine.write_all(&data(100, 7)).await.unwrap();
        engine.flush().await.unwrap();
        let mut got = Vec::new();
        let error = agent_side.read_to_end(&mut got).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "cut at {cut}");
        assert!(got.is_empty());
    }
}

#[tokio::test]
async fn a_closed_stream_fails_the_handshake() {
    let (e, a) = tokio::io::duplex(BUFFER);
    drop(a);
    assert!(
        SecureStream::connect(Box::new(e), &key(), &agent())
            .await
            .is_err()
    );
    let (e, a) = tokio::io::duplex(BUFFER);
    drop(e);
    assert!(
        SecureStream::accept(Box::new(a), &key(), &agent())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn records_on_the_wire_have_the_exact_format() {
    let record = Arc::new(Mutex::new(Vec::new()));
    let (e, a) = through_relay(Middle {
        record: Some(record.clone()),
        ..Middle::default()
    });
    let (engine, agent_side) =
        handshake(Box::new(e), &key(), &agent(), Box::new(a), &key(), &agent()).await;
    let (mut engine, mut agent_side) = (engine.unwrap(), agent_side.unwrap());
    let payload = data(200_000, 8);
    send_and_receive(&mut engine, &mut agent_side, &payload).await;

    let wire = record.lock().unwrap().clone();
    // The first handshake message: a 2-byte big-endian length, then the message.
    let first = u16::from_be_bytes([wire[0], wire[1]]) as usize;
    assert_eq!(
        first, 48,
        "an ephemeral key and the tag of the empty payload"
    );
    let mut rest = &wire[2 + first..];
    let mut plaintext = 0;
    while !rest.is_empty() {
        let len = u16::from_be_bytes([rest[0], rest[1]]) as usize;
        assert!(len > 16 && len <= MAX_RECORD_LEN);
        plaintext += len - 16;
        rest = &rest[2 + len..];
    }
    assert_eq!(plaintext, payload.len());
    assert_eq!(MAX_PLAINTEXT_LEN, 65519);
}

#[tokio::test]
async fn the_channel_matches_a_peer_made_with_snow_directly() {
    let (e, mut a) = tokio::io::duplex(BUFFER);
    let peer = async {
        let mut prologue = b"ductkit-relay/1\0".to_vec();
        prologue.extend_from_slice(agent().0.as_bytes());
        let psk = *key().as_bytes();
        let mut hs = snow::Builder::new("Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s".parse().unwrap())
            .psk(0, &psk)
            .unwrap()
            .prologue(&prologue)
            .unwrap()
            .build_responder()
            .unwrap();
        let mut payload = [0u8; 1024];
        let mut message = [0u8; 1024];
        let len = a.read_u16().await.unwrap() as usize;
        let mut first = vec![0u8; len];
        a.read_exact(&mut first).await.unwrap();
        assert_eq!(hs.read_message(&first, &mut payload).unwrap(), 0);
        let len = hs.write_message(&[], &mut message).unwrap();
        a.write_u16(len as u16).await.unwrap();
        a.write_all(&message[..len]).await.unwrap();
        let mut transport = hs.into_transport_mode().unwrap();
        // Read one record from the engine.
        let len = a.read_u16().await.unwrap() as usize;
        let mut record = vec![0u8; len];
        a.read_exact(&mut record).await.unwrap();
        let n = transport.read_message(&record, &mut payload).unwrap();
        assert_eq!(&payload[..n], b"select 1");
        // Send one record to the engine.
        let len = transport.write_message(b"one row", &mut message).unwrap();
        a.write_u16(len as u16).await.unwrap();
        a.write_all(&message[..len]).await.unwrap();
        a.flush().await.unwrap();
        a
    };
    let engine = async {
        let mut engine = SecureStream::connect(Box::new(e), &key(), &agent())
            .await
            .unwrap();
        engine.write_all(b"select 1").await.unwrap();
        engine.flush().await.unwrap();
        let mut got = [0u8; 7];
        engine.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"one row");
        engine
    };
    let (_a, _engine) = tokio::join!(peer, engine);
}

#[tokio::test]
async fn stats_count_the_plaintext_bytes() {
    let (mut engine, mut agent_side) = secure_pair().await;
    let engine_stats = engine.stats();
    let agent_stats = agent_side.stats();
    send_and_receive(&mut engine, &mut agent_side, &data(100_000, 9)).await;
    send_and_receive(&mut agent_side, &mut engine, &data(321, 10)).await;
    drop(engine);
    drop(agent_side);
    assert_eq!(engine_stats.bytes_sent(), 100_000);
    assert_eq!(engine_stats.bytes_received(), 321);
    assert_eq!(agent_stats.bytes_sent(), 321);
    assert_eq!(agent_stats.bytes_received(), 100_000);
    assert_eq!(engine_stats.clone().bytes_sent(), 100_000);
}

#[test]
fn secure_stream_is_a_duplex() {
    fn is_duplex<T: Duplex>() {}
    is_duplex::<SecureStream>();
}
