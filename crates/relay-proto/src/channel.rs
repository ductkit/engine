//! The secure channel between the engine and the agent (section 7.2 of the design).
//!
//! The channel uses the Noise protocol `Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s`.
//! The pre-shared key is the channel key. The prologue holds the agent ID.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::{AgentId, ChannelKey, Duplex};

/// The Noise protocol of the secure channel.
const NOISE_PARAMS: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
/// The first part of the prologue. A zero byte and the agent ID follow it.
const PROLOGUE_PREFIX: &[u8] = b"ductkit-relay/1";
/// The largest ciphertext in one record, in bytes.
pub const MAX_RECORD_LEN: usize = 65535;
/// The size of the authentication tag in each record, in bytes.
const TAG_LEN: usize = 16;
/// The largest plaintext in one record, in bytes.
pub const MAX_PLAINTEXT_LEN: usize = MAX_RECORD_LEN - TAG_LEN;
/// The largest handshake message that this side accepts, in bytes. Each message is 48 bytes.
const HANDSHAKE_BUFFER: usize = 1024;

/// The byte counts of one secure stream.
///
/// Each clone shows the same counts. The counts stay readable after the stream is dropped.
#[derive(Debug, Clone, Default)]
pub struct SessionStats {
    counts: Arc<Counts>,
}

/// The counters that the clones of a `SessionStats` share.
#[derive(Debug, Default)]
struct Counts {
    sent: AtomicU64,
    received: AtomicU64,
}

impl SessionStats {
    /// Returns the number of plaintext bytes that the stream sent.
    pub fn bytes_sent(&self) -> u64 {
        self.counts.sent.load(Ordering::Relaxed)
    }

    /// Returns the number of plaintext bytes that the stream received.
    pub fn bytes_received(&self) -> u64 {
        self.counts.received.load(Ordering::Relaxed)
    }
}

/// A byte stream that the secure channel encrypts and authenticates.
///
/// It implements `AsyncRead` and `AsyncWrite` for plaintext. Each record on the
/// inner stream is a 2-byte big-endian length, then at most [`MAX_RECORD_LEN`]
/// bytes of ciphertext.
pub struct SecureStream {
    inner: Box<dyn Duplex>,
    noise: snow::TransportState,
    stats: SessionStats,
    /// Ciphertext from the inner stream: the start of the next records.
    read_buf: Box<[u8]>,
    /// The number of bytes in `read_buf`.
    read_len: usize,
    /// Plaintext of the last record. The bytes from `plain_start` to `plain_end` are not read yet.
    plain: Box<[u8]>,
    plain_start: usize,
    plain_end: usize,
    /// True after a read error. Each later read then fails.
    read_failed: bool,
    /// One record for the inner stream. The bytes from `write_start` to `write_end` are not written yet.
    write_buf: Box<[u8]>,
    write_start: usize,
    write_end: usize,
}

impl std::fmt::Debug for SecureStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecureStream")
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl SecureStream {
    /// Does the handshake as the initiator (the engine), then returns the secure stream.
    ///
    /// A failed handshake is an error. The caller sets the time limit.
    pub async fn connect(
        mut stream: Box<dyn Duplex>,
        key: &ChannelKey,
        agent: &AgentId,
    ) -> io::Result<SecureStream> {
        let mut handshake = handshake_state(key, agent, Side::Initiator)?;
        write_handshake_message(&mut stream, &mut handshake).await?;
        read_handshake_message(&mut stream, &mut handshake).await?;
        SecureStream::new(stream, handshake)
    }

    /// Does the handshake as the responder (the agent), then returns the secure stream.
    ///
    /// A failed handshake is an error. The caller sets the time limit.
    pub async fn accept(
        mut stream: Box<dyn Duplex>,
        key: &ChannelKey,
        agent: &AgentId,
    ) -> io::Result<SecureStream> {
        let mut handshake = handshake_state(key, agent, Side::Responder)?;
        read_handshake_message(&mut stream, &mut handshake).await?;
        write_handshake_message(&mut stream, &mut handshake).await?;
        SecureStream::new(stream, handshake)
    }

    /// Returns a handle to the byte counts of this stream.
    pub fn stats(&self) -> SessionStats {
        self.stats.clone()
    }

    /// Makes the stream after a complete handshake.
    fn new(inner: Box<dyn Duplex>, handshake: snow::HandshakeState) -> io::Result<SecureStream> {
        let noise = handshake.into_transport_mode().map_err(noise_error)?;
        Ok(SecureStream {
            inner,
            noise,
            stats: SessionStats::default(),
            read_buf: vec![0u8; 2 + MAX_RECORD_LEN].into_boxed_slice(),
            read_len: 0,
            plain: vec![0u8; MAX_RECORD_LEN].into_boxed_slice(),
            plain_start: 0,
            plain_end: 0,
            read_failed: false,
            write_buf: vec![0u8; 2 + MAX_RECORD_LEN].into_boxed_slice(),
            write_start: 0,
            write_end: 0,
        })
    }

    /// Decrypts the first record in `read_buf` if it is complete.
    ///
    /// Returns `false` if the record is not complete.
    fn decrypt_record(&mut self) -> io::Result<bool> {
        if self.read_len < 2 {
            return Ok(false);
        }
        let len = u16::from_be_bytes([self.read_buf[0], self.read_buf[1]]) as usize;
        if self.read_len < 2 + len {
            return Ok(false);
        }
        let n = self
            .noise
            .read_message(&self.read_buf[2..2 + len], &mut self.plain)
            .map_err(noise_error)?;
        self.plain_start = 0;
        self.plain_end = n;
        self.read_buf.copy_within(2 + len..self.read_len, 0);
        self.read_len -= 2 + len;
        Ok(true)
    }

    /// Writes the pending record to the inner stream.
    fn poll_write_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.write_start < self.write_end {
            let n = ready!(
                Pin::new(&mut self.inner)
                    .poll_write(cx, &self.write_buf[self.write_start..self.write_end])
            )?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.write_start += n;
        }
        self.write_start = 0;
        self.write_end = 0;
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for SecureStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if this.plain_start < this.plain_end {
                let n = buf.remaining().min(this.plain_end - this.plain_start);
                buf.put_slice(&this.plain[this.plain_start..this.plain_start + n]);
                this.plain_start += n;
                this.stats
                    .counts
                    .received
                    .fetch_add(n as u64, Ordering::Relaxed);
                return Poll::Ready(Ok(()));
            }
            if this.read_failed {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the secure stream failed before",
                )));
            }
            match this.decrypt_record() {
                // A record can have no plaintext. Then the loop continues.
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    this.read_failed = true;
                    return Poll::Ready(Err(error));
                }
            }
            let mut inner_buf = ReadBuf::new(&mut this.read_buf[this.read_len..]);
            ready!(Pin::new(&mut this.inner).poll_read(cx, &mut inner_buf))?;
            let n = inner_buf.filled().len();
            if n == 0 {
                if this.read_len == 0 {
                    // A clean end at a record boundary.
                    return Poll::Ready(Ok(()));
                }
                this.read_failed = true;
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the stream ends in the middle of a record",
                )));
            }
            this.read_len += n;
        }
    }
}

impl AsyncWrite for SecureStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        ready!(this.poll_write_pending(cx))?;
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let n = buf.len().min(MAX_PLAINTEXT_LEN);
        let len = this
            .noise
            .write_message(&buf[..n], &mut this.write_buf[2..])
            .map_err(noise_error)?;
        // The length fits in 2 bytes, because the plaintext is at most MAX_PLAINTEXT_LEN.
        this.write_buf[..2].copy_from_slice(&(len as u16).to_be_bytes());
        this.write_start = 0;
        this.write_end = 2 + len;
        this.stats
            .counts
            .sent
            .fetch_add(n as u64, Ordering::Relaxed);
        // Start to send the record now. If the inner stream is not ready, a later
        // write or flush sends it.
        if let Poll::Ready(Err(error)) = this.poll_write_pending(cx) {
            return Poll::Ready(Err(error));
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_write_pending(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_write_pending(cx))?;
        ready!(Pin::new(&mut this.inner).poll_flush(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// Which side of the handshake to make.
#[derive(Clone, Copy)]
enum Side {
    /// The engine. It sends the first message.
    Initiator,
    /// The agent.
    Responder,
}

/// Makes the handshake state with the channel key and the prologue for `agent`.
fn handshake_state(
    key: &ChannelKey,
    agent: &AgentId,
    side: Side,
) -> io::Result<snow::HandshakeState> {
    let mut prologue = Vec::with_capacity(PROLOGUE_PREFIX.len() + 1 + agent.0.len());
    prologue.extend_from_slice(PROLOGUE_PREFIX);
    prologue.push(0);
    prologue.extend_from_slice(agent.0.as_bytes());
    let params = NOISE_PARAMS.parse().map_err(noise_error)?;
    let builder = snow::Builder::new(params)
        .psk(0, key.as_bytes())
        .map_err(noise_error)?
        .prologue(&prologue)
        .map_err(noise_error)?;
    match side {
        Side::Initiator => builder.build_initiator(),
        Side::Responder => builder.build_responder(),
    }
    .map_err(noise_error)
}

/// Converts an error of the Noise protocol to an I/O error.
fn noise_error(error: snow::Error) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the secure channel failed: {error}"),
    )
}

/// Makes the next handshake message with an empty payload, and writes it with its length.
async fn write_handshake_message(
    stream: &mut Box<dyn Duplex>,
    handshake: &mut snow::HandshakeState,
) -> io::Result<()> {
    let mut message = [0u8; HANDSHAKE_BUFFER];
    let len = handshake
        .write_message(&[], &mut message)
        .map_err(noise_error)?;
    let mut framed = Vec::with_capacity(2 + len);
    framed.extend_from_slice(&(len as u16).to_be_bytes());
    framed.extend_from_slice(&message[..len]);
    stream.write_all(&framed).await?;
    stream.flush().await
}

/// Reads the next handshake message with its length. Its payload must be empty.
async fn read_handshake_message(
    stream: &mut Box<dyn Duplex>,
    handshake: &mut snow::HandshakeState,
) -> io::Result<()> {
    let len = stream.read_u16().await? as usize;
    if len > HANDSHAKE_BUFFER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the handshake message is too large",
        ));
    }
    let mut message = vec![0u8; len];
    stream.read_exact(&mut message).await?;
    let mut payload = [0u8; HANDSHAKE_BUFFER];
    let n = handshake
        .read_message(&message, &mut payload)
        .map_err(noise_error)?;
    if n != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the handshake message has a payload",
        ));
    }
    Ok(())
}
