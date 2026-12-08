//! One stream of a TCP transport connection: an HTTP/2 request and its response.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes};
use h2::client::ResponseFuture;
use h2::{RecvStream, SendStream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

/// The largest piece of one write that a stream gives to `h2` at a time.
const MAX_WRITE: usize = 64 * 1024;

/// The read side of a stream.
pub(crate) enum Recv {
    /// A stream that this side opened: the response of the other side has not come yet.
    Response(ResponseFuture),
    /// The bytes that the other side sends.
    Body(RecvStream),
    /// The response was not a stream. Each read fails.
    Failed,
}

/// What each stream of one connection shares.
#[derive(Clone)]
pub(crate) struct StreamContext {
    /// Cancelled when the driver of the connection has stopped: after the connection
    /// handle is dropped, or when the connection has ended.
    pub ended: CancellationToken,
    /// Takes the halves of a dropped stream that must not be reset yet. See [`Linger`].
    pub linger: mpsc::UnboundedSender<Linger>,
}

/// The `h2` halves of a dropped stream that the driver holds for a short time.
///
/// When the last half of a stream that is not closed in both directions is dropped,
/// `h2` resets the stream. The driver delays this reset for two reasons:
///
/// - A `CANCEL` reset discards the bytes that wait to be sent, and the `END_STREAM`.
///   So a stream that is shut down waits until `h2` has written everything that waits,
///   or until the other side has ended its side too. Then the stream is closed in both
///   directions, and `h2` does not reset it. Until then, the driver reads the bytes of
///   the other side, discards them and releases their window.
/// - A stream that this side opened waits until the other side has answered it. So the
///   other side never gets a stream that is already reset before it takes it from `h2`.
///   `h2` reads all frames that are there before it gives the requests, and it closes
///   the connection when too many of them are reset.
///
/// While the driver holds the halves, `h2` counts the stream as open. So the stream also
/// keeps its place in the limit of 224 streams until the driver drops it. This limits
/// the number of streams that the driver holds.
///
/// A stream that is closed in both directions frees its place at once, but `h2` counts it
/// until it has written the last frames of the stream. So while the socket is full, the
/// HTTP/2 streams can reach the limit that the listening side announces. Then an `open`
/// on the dialing side waits until `h2` has written those frames.
pub(crate) struct Linger {
    _send: Option<SendStream<Bytes>>,
    /// The response that has not come yet, the body that the driver reads, or nothing.
    recv: Recv,
    /// The place in the stream limit.
    _permit: Option<OwnedSemaphorePermit>,
    /// True if the stream must wait until `h2` has written its last frames.
    pub(crate) needs_flush: bool,
    /// True when the read side has ended. A stream that is shut down is then closed.
    recv_ended: bool,
}

/// What a poll of a [`Linger`] found.
pub(crate) enum Settled {
    /// The answer has not come yet.
    Unanswered,
    /// The stream must wait until `h2` has written its last frames.
    NeedsFlush,
    /// The driver can drop the halves now.
    Done,
}

impl Linger {
    /// Polls the answer and the read side. Registers the wake-up of each that is not ready.
    pub(crate) fn poll_settled(&mut self, cx: &mut Context<'_>) -> Settled {
        loop {
            match &mut self.recv {
                Recv::Response(response) => match Pin::new(response).poll(cx) {
                    Poll::Pending => return Settled::Unanswered,
                    Poll::Ready(Ok(response))
                        if self.needs_flush && response.status() == http::StatusCode::OK =>
                    {
                        self.recv = Recv::Body(response.into_body());
                    }
                    Poll::Ready(result) => {
                        // A reset ends the read side.
                        self.recv_ended |= result.is_err();
                        // Dropping the answer does not reset the stream while the write side is held.
                        self.recv = Recv::Failed;
                    }
                },
                Recv::Body(body) => match body.poll_data(cx) {
                    Poll::Ready(Some(Ok(data))) => {
                        let _ = body.flow_control().release_capacity(data.len());
                    }
                    Poll::Ready(Some(Err(_)) | None) => {
                        self.recv_ended = true;
                        self.recv = Recv::Failed;
                    }
                    Poll::Pending => break,
                },
                Recv::Failed => break,
            }
        }
        if self.needs_flush && !self.recv_ended {
            Settled::NeedsFlush
        } else {
            Settled::Done
        }
    }
}

/// One stream of a [`TcpConnection`](super::TcpConnection).
///
/// The stream holds its place in the stream limit of the connection. Drop it to free the place.
/// If the stream is not closed in both directions, the drop resets it, and the other side reads an error.
///
/// Two kinds of dropped stream keep their place for a short time:
///
/// - A stream that this side opened and that has no answer yet keeps its place until the
///   answer comes. The answer comes about one round trip after the open.
/// - A stream that is shut down, and whose read side has not ended, keeps its place until
///   the other side ends its side too, or until the connection has written the bytes that
///   wait to be sent. These include the bytes of the other streams, so during a large
///   transfer only the end of the other side frees the place soon.
pub struct MuxStream {
    /// The write side. It is `None` if the other side reset the stream before this side accepted it.
    send: Option<SendStream<Bytes>>,
    recv: Recv,
    /// Bytes of a `DATA` frame that the user has not read yet. Their window is not released yet.
    chunk: Bytes,
    /// True after `poll_shutdown` sent `END_STREAM`.
    shut_down: bool,
    /// True after the read side has ended: with `END_STREAM`, a reset or an error.
    recv_ended: bool,
    /// Ends when the connection handle is dropped or the connection has ended.
    ended: Pin<Box<WaitForCancellationFutureOwned>>,
    linger: mpsc::UnboundedSender<Linger>,
    /// The place of the stream in the limit. Dropping it frees the place.
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        // The answer can be there already, although the user has not read it.
        // Then the stream is answered, and the drop can free its place at once.
        if let Recv::Response(response) = &mut self.recv
            && let Poll::Ready(result) =
                Pin::new(response).poll(&mut Context::from_waker(std::task::Waker::noop()))
        {
            self.recv = match result {
                // Keep the body: the driver reads it to see the end of the other side.
                Ok(response) if response.status() == http::StatusCode::OK => {
                    Recv::Body(response.into_body())
                }
                Ok(_) => Recv::Failed,
                // A reset ends the read side.
                Err(_) => {
                    self.recv_ended = true;
                    Recv::Failed
                }
            };
        }
        let unanswered = matches!(self.recv, Recv::Response(_));
        // A stream that is shut down and whose read side has ended is closed in both
        // directions. `h2` does not reset it when it is dropped, and it still sends the
        // frames that wait. So it needs no linger, and it frees its place at once.
        let needs_flush = self.shut_down && !self.recv_ended;
        if needs_flush || unanswered {
            let linger = Linger {
                _send: self.send.take(),
                recv: std::mem::replace(&mut self.recv, Recv::Failed),
                _permit: self.permit.take(),
                needs_flush,
                recv_ended: false,
            };
            // If the driver has stopped, the halves are dropped here. Nothing waits then.
            let _ = self.linger.send(linger);
        }
    }
}

impl std::fmt::Debug for MuxStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = self.send.as_ref().map(|send| send.stream_id());
        f.debug_struct("MuxStream")
            .field("stream_id", &id)
            .finish_non_exhaustive()
    }
}

impl MuxStream {
    /// Makes a stream that this side opened as a client. The first read waits for the response.
    pub(crate) fn opened(
        send: SendStream<Bytes>,
        response: ResponseFuture,
        context: &StreamContext,
        permit: OwnedSemaphorePermit,
    ) -> Self {
        Self::new(Some(send), Recv::Response(response), context, permit)
    }

    /// Makes a stream from its two halves.
    pub(crate) fn from_parts(
        send: Option<SendStream<Bytes>>,
        body: RecvStream,
        context: &StreamContext,
        permit: OwnedSemaphorePermit,
    ) -> Self {
        Self::new(send, Recv::Body(body), context, permit)
    }

    fn new(
        send: Option<SendStream<Bytes>>,
        recv: Recv,
        context: &StreamContext,
        permit: OwnedSemaphorePermit,
    ) -> Self {
        MuxStream {
            send,
            recv,
            chunk: Bytes::new(),
            shut_down: false,
            recv_ended: false,
            ended: Box::pin(context.ended.clone().cancelled_owned()),
            linger: context.linger.clone(),
            permit: Some(permit),
        }
    }

    /// Returns an error if the connection handle is dropped or the connection has ended.
    fn poll_ended(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        self.ended.as_mut().poll(cx).map(|()| closed())
    }

    /// Returns the write side, or an error if the stream cannot write.
    fn writer(&mut self) -> io::Result<&mut SendStream<Bytes>> {
        if self.shut_down {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the stream is shut down",
            ));
        }
        self.send.as_mut().ok_or_else(reset)
    }
}

impl AsyncRead for MuxStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if !this.chunk.is_empty() {
                let n = this.chunk.len().min(buf.remaining());
                buf.put_slice(&this.chunk[..n]);
                this.chunk.advance(n);
                // The user has read these bytes, so the other side can send more.
                if let Recv::Body(body) = &mut this.recv {
                    let _ = body.flow_control().release_capacity(n);
                }
                return Poll::Ready(Ok(()));
            }
            match &mut this.recv {
                Recv::Failed => return Poll::Ready(Err(reset())),
                Recv::Response(response) => match Pin::new(response).poll(cx) {
                    Poll::Ready(result) => match result {
                        Ok(response) if response.status() == http::StatusCode::OK => {
                            this.recv = Recv::Body(response.into_body());
                            continue;
                        }
                        Ok(response) => {
                            this.recv = Recv::Failed;
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::ConnectionRefused,
                                format!(
                                    "the other side answered the stream with {}",
                                    response.status()
                                ),
                            )));
                        }
                        Err(error) => {
                            this.recv = Recv::Failed;
                            this.recv_ended = true;
                            return Poll::Ready(Err(to_io(error)));
                        }
                    },
                    Poll::Pending => {}
                },
                Recv::Body(body) => match body.poll_data(cx) {
                    Poll::Ready(Some(Ok(data))) => {
                        this.chunk = data;
                        continue;
                    }
                    Poll::Ready(Some(Err(error))) => {
                        this.recv_ended = true;
                        return Poll::Ready(Err(to_io(error)));
                    }
                    // `END_STREAM`: a clean end.
                    Poll::Ready(None) => {
                        this.recv_ended = true;
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Pending => {}
                },
            }
            // No bytes are buffered. After a local drop of the connection, no more come.
            return match this.poll_ended(cx) {
                Poll::Ready(error) => Poll::Ready(Err(error)),
                Poll::Pending => Poll::Pending,
            };
        }
    }
}

impl AsyncWrite for MuxStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if let Poll::Ready(error) = this.poll_ended(cx) {
            return Poll::Ready(Err(error));
        }
        let send = match this.writer() {
            Ok(send) => send,
            Err(error) => return Poll::Ready(Err(error)),
        };
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        loop {
            // Send only the bytes that the window of the other side has room for.
            // So `h2` sends them at once, and does not buffer without a limit.
            let capacity = send.capacity();
            if capacity > 0 {
                let n = capacity.min(buf.len());
                return Poll::Ready(
                    send.send_data(Bytes::copy_from_slice(&buf[..n]), false)
                        .map(|()| n)
                        .map_err(to_io),
                );
            }
            send.reserve_capacity(buf.len().min(MAX_WRITE));
            match send.poll_capacity(cx) {
                Poll::Ready(Some(Ok(_))) => continue,
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(to_io(error))),
                // The stream can send no more: the other side reset it.
                Poll::Ready(None) => return Poll::Ready(Err(reset())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    /// Returns when the bytes are given to `h2`, which is at once.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.poll_ended(cx) {
            Poll::Ready(error) => Poll::Ready(Err(error)),
            Poll::Pending => Poll::Ready(Ok(())),
        }
    }

    /// Sends `END_STREAM`. The other side then reads a clean end after the bytes.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.shut_down {
            return Poll::Ready(Ok(()));
        }
        if let Poll::Ready(error) = this.poll_ended(cx) {
            return Poll::Ready(Err(error));
        }
        let send = match this.writer() {
            Ok(send) => send,
            Err(error) => return Poll::Ready(Err(error)),
        };
        // Give back the window that the stream reserved but did not use.
        send.reserve_capacity(0);
        let result = send.send_data(Bytes::new(), true).map_err(to_io);
        this.shut_down = true;
        Poll::Ready(result)
    }
}

/// The error for a connection that is closed, or whose handle is dropped.
pub(crate) fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionReset, "the connection is closed")
}

/// The error for a stream that the other side reset.
fn reset() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionReset,
        "the other side reset the stream",
    )
}

/// Converts an `h2` error. Each error that is not an I/O error is a reset of the stream or of the connection.
pub(crate) fn to_io(error: h2::Error) -> io::Error {
    if error.is_io() {
        error.into_io().unwrap_or_else(closed)
    } else {
        io::Error::new(io::ErrorKind::ConnectionReset, error)
    }
}
