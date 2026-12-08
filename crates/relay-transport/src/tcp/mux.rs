//! The yamux layer of the TCP transport: the driver task, the connection
//! handle, the stream type and the keep-alive.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use async_trait::async_trait;
use ductkit_relay_proto::Connection;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::time::{Instant, Sleep, sleep, sleep_until, timeout};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use tokio_util::sync::{CancellationToken, DropGuard, WaitForCancellationFutureOwned};

use super::frames::{Fins, FrameWatch, StreamEnd, lock};

/// The receive window that each stream can get, on average, in bytes (design section 5.1).
const STREAM_WINDOW: usize = 4 * 1024 * 1024;

/// The maximum number of streams on one connection. This is the yamux default.
const MAX_STREAMS: usize = 512;

/// The maximum number of open streams in each direction, without the keep-alive stream.
///
/// yamux closes the whole connection when its count of streams reaches `MAX_STREAMS`.
/// The count holds the streams of both directions and the keep-alive stream. It also
/// holds, for a short time, the streams that are dropped but not yet removed.
/// So each direction gets a limit well below half of `MAX_STREAMS`.
/// This limit is also below the yamux limit of 256 outbound streams without an ACK.
const MAX_OPEN_STREAMS: usize = 224;

/// The time limit to close a connection cleanly after its handle is dropped.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The yamux ID of the keep-alive stream. The dialing side opens it first.
const KEEP_ALIVE_STREAM_ID: u32 = 1;

/// A keep-alive request.
const PING: u8 = 1;
/// The answer to a keep-alive request.
const PONG: u8 = 2;

/// The keep-alive times of a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeepAlive {
    /// The time between two keep-alive requests.
    pub interval: Duration,
    /// The time that a request can wait for its answer.
    pub timeout: Duration,
}

impl Default for KeepAlive {
    fn default() -> Self {
        KeepAlive {
            interval: Duration::from_secs(15),
            timeout: Duration::from_secs(30),
        }
    }
}

/// The side of the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    /// The side that dials. It opens the keep-alive stream.
    Dialer,
    /// The side that listens. It accepts the keep-alive stream.
    Listener,
}

type OpenReply = oneshot::Sender<io::Result<yamux::Stream>>;

/// An inbound stream and its place in the limit of inbound streams.
type Inbound = (yamux::Stream, OwnedSemaphorePermit);

/// One TCP transport connection. It carries many streams with yamux.
///
/// Drop it to close the connection. The driver task then sends the frames that
/// the streams already wrote, and closes the connection cleanly. It has at most
/// 5 s for this. After that, each stream of the connection stops.
pub struct TcpConnection {
    opens: mpsc::UnboundedSender<OpenReply>,
    outbound_limit: Arc<Semaphore>,
    inbound: Mutex<mpsc::UnboundedReceiver<Inbound>>,
    done: CancellationToken,
    fins: Fins,
    _dropped: DropGuard,
}

impl TcpConnection {
    /// Returns the number of entries in the FIN table of the connection. Only tests use this.
    #[doc(hidden)]
    pub fn stream_table_len(&self) -> usize {
        lock(&self.fins).len()
    }

    /// Returns a future that ends when the driver task has stopped and the socket is closed.
    /// Only tests use this.
    #[doc(hidden)]
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static {
        self.done.clone().cancelled_owned()
    }
}

impl std::fmt::Debug for TcpConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpConnection").finish_non_exhaustive()
    }
}

/// One stream of a [`TcpConnection`].
///
/// The stream holds its place in the stream limit of the connection. Drop it to free the place.
pub struct MuxStream {
    inner: Compat<yamux::Stream>,
    /// The place of the stream in the limit. Dropping it frees the place.
    _permit: OwnedSemaphorePermit,
    /// Ends when the driver task has stopped. yamux does not always wake a stream
    /// that waits when its connection closes, so the stream watches this too.
    done: Pin<Box<WaitForCancellationFutureOwned>>,
    /// The yamux ID of the stream.
    id: u32,
    /// The FIN table of the connection.
    fins: Fins,
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        lock(&self.fins).remove(&self.id);
    }
}

impl std::fmt::Debug for MuxStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MuxStream")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl MuxStream {
    fn new(
        stream: yamux::Stream,
        permit: OwnedSemaphorePermit,
        done: &CancellationToken,
        fins: &Fins,
    ) -> Self {
        let id = stream.id().val();
        // An inbound stream is in the table since its SYN. An outbound stream enters it
        // here: yamux sends its SYN only with its first frame, after this, so no FIN
        // for it can arrive before.
        lock(fins).entry(id).or_insert(StreamEnd::Open);
        MuxStream {
            id,
            inner: stream.compat(),
            _permit: permit,
            done: Box::pin(done.clone().cancelled_owned()),
            fins: fins.clone(),
        }
    }

    /// Returns true if the other side has shut down its side of the stream.
    fn fin_received(&self) -> bool {
        lock(&self.fins).get(&self.id) == Some(&StreamEnd::Fin)
    }

    /// Returns an error if the driver task has stopped.
    fn poll_done(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        self.done.as_mut().poll(cx).map(|()| closed())
    }
}

impl AsyncRead for MuxStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // Bytes that arrived before the end can still be read.
        let before = buf.filled().len();
        let result = match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(result) => result,
            Poll::Pending => {
                let Poll::Ready(error) = self.poll_done(cx) else {
                    return Poll::Pending;
                };
                // The driver has stopped, so the state of the yamux stream is final now.
                // The driver can apply the last bytes and a FIN after the first poll
                // above, so ask the stream again before the error.
                match Pin::new(&mut self.inner).poll_read(cx, buf) {
                    Poll::Ready(result) => result,
                    Poll::Pending => return Poll::Ready(Err(error)),
                }
            }
        };
        result?;
        let end = buf.filled().len() == before && buf.remaining() > 0;
        if end && !self.fin_received() {
            // yamux gives a clean end for a stream that was reset, or whose
            // connection ended. Only a FIN from the other side is a clean end.
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "the stream was cut before the other side shut it down",
            )));
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for MuxStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Poll::Ready(error) = self.poll_done(cx) {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Poll::Ready(error) = self.poll_done(cx) {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Poll::Ready(error) = self.poll_done(cx) {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[async_trait]
impl Connection for TcpConnection {
    type Stream = MuxStream;

    /// Opens a new stream to the other side.
    ///
    /// A connection has at most 224 open streams that it opened, and at most 224 that the
    /// other side opened. An `open` above the limit fails at once with an error. The
    /// connection and its other streams continue to work. A stream that is dropped frees its place.
    ///
    /// yamux makes `open` wait while 256 opened streams have no ACK from the other side.
    /// The other side sends the ACK with its first frame on the stream. The limit of 224 is
    /// below 256, so `open` does not wait for this reason. If yamux changes, a wait of this
    /// kind is backpressure, not a deadlock: it ends when the other side answers a stream.
    async fn open(&self) -> io::Result<MuxStream> {
        let permit = self.outbound_limit.clone().try_acquire_owned().map_err(|_| {
            io::Error::other(format!(
                "the connection already has {MAX_OPEN_STREAMS} open streams that this side opened"
            ))
        })?;
        let (reply, answer) = oneshot::channel();
        self.opens.send(reply).map_err(|_| closed())?;
        let stream = answer.await.map_err(|_| closed())??;
        Ok(MuxStream::new(stream, permit, &self.done, &self.fins))
    }

    async fn accept(&self) -> io::Result<MuxStream> {
        let (stream, permit) = self.inbound.lock().await.recv().await.ok_or_else(closed)?;
        Ok(MuxStream::new(stream, permit, &self.done, &self.fins))
    }
}

/// The error for a connection that is closed.
fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionReset, "the connection is closed")
}

/// Starts yamux on an encrypted byte stream. Spawns the driver task and the keep-alive task.
pub(crate) fn start<S>(io: S, side: Side, keep_alive: KeepAlive) -> TcpConnection
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let mut config = yamux::Config::default();
    config.set_max_num_streams(MAX_STREAMS);
    config.set_max_connection_receive_window(Some(MAX_STREAMS * STREAM_WINDOW));
    let mode = match side {
        Side::Dialer => yamux::Mode::Client,
        Side::Listener => yamux::Mode::Server,
    };
    let fins = Fins::default();
    let connection = yamux::Connection::new(
        DrainOnClose::new(io, fins.clone(), side).compat(),
        config,
        mode,
    );

    // `stop` ends the connection at once, for example when the keep-alive fails.
    // `dropped` closes it cleanly: the handle is dropped. `done` tells that the driver has stopped.
    let stop = CancellationToken::new();
    let dropped = CancellationToken::new();
    let done = CancellationToken::new();
    let (opens, opens_rx) = mpsc::unbounded_channel();
    let (inbound_tx, inbound) = mpsc::unbounded_channel();
    let (keep_alive_tx, keep_alive_rx) = oneshot::channel::<io::Result<yamux::Stream>>();

    let mut pending = VecDeque::new();
    let mut keep_alive_inbound = None;
    match side {
        // The first stream of the dialer gets the ID 1. It is the keep-alive stream.
        Side::Dialer => pending.push_back(keep_alive_tx),
        Side::Listener => keep_alive_inbound = Some(keep_alive_tx),
    }

    let driver = Driver {
        connection,
        opens: opens_rx,
        pending,
        inbound: inbound_tx,
        inbound_limit: Arc::new(Semaphore::new(MAX_OPEN_STREAMS)),
        keep_alive_inbound,
        stop: Box::pin(stop.clone().cancelled_owned()),
        dropped: Box::pin(dropped.clone().cancelled_owned()),
        closing: None,
        fins: fins.clone(),
    };
    let driver_stop = stop.clone();
    let driver_done = done.clone();
    tokio::spawn(async move {
        // The driver, its yamux connection and its socket are dropped at the end of `await`.
        driver.await;
        // The keep-alive task stops too.
        driver_stop.cancel();
        driver_done.cancel();
    });
    tokio::spawn(run_keep_alive(
        keep_alive_rx,
        keep_alive,
        stop.clone(),
        dropped.clone(),
    ));

    TcpConnection {
        opens,
        outbound_limit: Arc::new(Semaphore::new(MAX_OPEN_STREAMS)),
        inbound: Mutex::new(inbound),
        done,
        fins,
        _dropped: dropped.drop_guard(),
    }
}

/// A socket whose shutdown waits for the other side to close.
///
/// A socket that is dropped while it has unread bytes sends a TCP reset. The reset can
/// make the other side lose bytes that it has received but not yet read. So, after the
/// write side is shut down, this type reads and discards bytes until the other side
/// closes. The driver limits the time of this wait.
///
/// It also gives each byte that yamux reads to a [`FrameWatch`].
struct DrainOnClose<S> {
    inner: S,
    write_closed: bool,
    watch: FrameWatch,
}

impl<S> DrainOnClose<S> {
    fn new(inner: S, fins: Fins, side: Side) -> Self {
        DrainOnClose {
            inner,
            write_closed: false,
            watch: FrameWatch::new(fins, side == Side::Listener),
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for DrainOnClose<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let this = &mut *self;
        ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        // An error here fails the connection, as yamux also does on such frames.
        this.watch.feed(&buf.filled()[before..])?;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for DrainOnClose<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.write_closed {
            ready!(Pin::new(&mut self.inner).poll_shutdown(cx))?;
            self.write_closed = true;
        }
        let mut scratch = [0u8; 8192];
        loop {
            let mut buf = ReadBuf::new(&mut scratch);
            match ready!(Pin::new(&mut self.inner).poll_read(cx, &mut buf)) {
                Ok(()) if buf.filled().is_empty() => return Poll::Ready(Ok(())),
                Ok(()) => continue,
                // A reset or a TLS error from the other side also ends the wait.
                Err(_) => return Poll::Ready(Ok(())),
            }
        }
    }
}

/// Polls the yamux connection. It ends at once when the connection closes, fails or is stopped.
/// When the handle is dropped, it first closes the yamux connection cleanly, with a time limit.
/// The yamux connection and its socket are dropped with it.
struct Driver<S> {
    connection: yamux::Connection<Compat<DrainOnClose<S>>>,
    opens: mpsc::UnboundedReceiver<OpenReply>,
    pending: VecDeque<OpenReply>,
    inbound: mpsc::UnboundedSender<Inbound>,
    inbound_limit: Arc<Semaphore>,
    keep_alive_inbound: Option<OpenReply>,
    stop: Pin<Box<WaitForCancellationFutureOwned>>,
    dropped: Pin<Box<WaitForCancellationFutureOwned>>,
    /// The time limit of the clean close. It is set when the handle is dropped.
    closing: Option<Pin<Box<Sleep>>>,
    fins: Fins,
}

impl<S> Future for Driver<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        if this.stop.as_mut().poll(cx).is_ready() {
            tracing::debug!("the connection is stopped");
            return Poll::Ready(());
        }

        if this.closing.is_none() && this.dropped.as_mut().poll(cx).is_ready() {
            // The handle is dropped. No one can open or accept a stream now.
            this.pending.clear();
            this.closing = Some(Box::pin(sleep(CLOSE_TIMEOUT)));
        }
        if let Some(limit) = this.closing.as_mut() {
            if limit.as_mut().poll(cx).is_ready() {
                tracing::debug!("the clean close took too long; the connection stops");
                return Poll::Ready(());
            }
            // Send the frames that the streams wrote, then a GoAway, then close the socket.
            return match this.connection.poll_close(cx) {
                Poll::Ready(result) => {
                    if let Err(error) = result {
                        tracing::debug!(%error, "the clean close failed");
                    }
                    Poll::Ready(())
                }
                Poll::Pending => Poll::Pending,
            };
        }

        // Collect the requests to open a stream.
        loop {
            match this.opens.poll_recv(cx) {
                Poll::Ready(Some(reply)) => this.pending.push_back(reply),
                // The handle is dropped. Its drop guard starts the clean close.
                Poll::Ready(None) => break,
                Poll::Pending => break,
            }
        }

        // Open the streams in the order of the requests.
        while let Some(reply) = this.pending.front() {
            if reply.is_closed() {
                this.pending.pop_front();
                continue;
            }
            match this.connection.poll_new_outbound(cx) {
                Poll::Ready(Ok(stream)) => {
                    let reply = this.pending.pop_front().expect("a request is waiting");
                    let _ = reply.send(Ok(stream));
                }
                Poll::Ready(Err(error)) => {
                    tracing::debug!(%error, "cannot open a stream");
                    for reply in this.pending.drain(..) {
                        let _ = reply.send(Err(io::Error::other(error.to_string())));
                    }
                    return Poll::Ready(());
                }
                Poll::Pending => break,
            }
        }

        // Drive the I/O, and give each inbound stream to `accept`.
        loop {
            match ready!(this.connection.poll_next_inbound(cx)) {
                Some(Ok(stream)) => {
                    if stream.id().val() == KEEP_ALIVE_STREAM_ID
                        && let Some(reply) = this.keep_alive_inbound.take()
                    {
                        // The keep-alive stream is not a stream of the user.
                        lock(&this.fins).remove(&KEEP_ALIVE_STREAM_ID);
                        let _ = reply.send(Ok(stream));
                        continue;
                    }
                    match this.inbound_limit.clone().try_acquire_owned() {
                        Ok(permit) => {
                            let _ = this.inbound.send((stream, permit));
                        }
                        Err(_) => {
                            // Drop the stream. yamux resets it, and the connection stays open.
                            lock(&this.fins).remove(&stream.id().val());
                            tracing::debug!(
                                "refused an inbound stream: {MAX_OPEN_STREAMS} inbound streams are open"
                            );
                        }
                    }
                }
                Some(Err(error)) => {
                    tracing::debug!(%error, "the connection failed");
                    return Poll::Ready(());
                }
                None => {
                    tracing::debug!("the connection is closed");
                    return Poll::Ready(());
                }
            }
        }
    }
}

/// Sends a keep-alive request at each interval, and answers each request of the
/// other side. If an answer does not come in time, it stops the connection.
async fn run_keep_alive(
    stream: oneshot::Receiver<io::Result<yamux::Stream>>,
    keep_alive: KeepAlive,
    stop: CancellationToken,
    dropped: CancellationToken,
) {
    // The loop holds the keep-alive stream. When the handle is dropped, the loop stops
    // its work but keeps the stream until the driver stops. A dropped stream makes
    // yamux send a reset. The other side can see the reset before the last frames of
    // the other streams, and then it can close the connection before it reads them.
    let result = tokio::select! {
        _ = stop.cancelled() => return,
        result = keep_alive_loop(stream, keep_alive, &dropped) => result,
    };
    if dropped.is_cancelled() {
        // The handle is dropped. The driver closes the connection cleanly, and `stop` must not end that close.
        return;
    }
    if let Err(error) = result {
        tracing::warn!(%error, "the keep-alive failed; the connection closes");
    }
    stop.cancel();
}

async fn keep_alive_loop(
    stream: oneshot::Receiver<io::Result<yamux::Stream>>,
    keep_alive: KeepAlive,
    dropped: &CancellationToken,
) -> io::Result<()> {
    // The other side must open its keep-alive stream in time, too.
    let stream = match timeout(keep_alive.timeout, stream).await {
        Ok(Ok(stream)) => stream?,
        Ok(Err(_)) => return Err(closed()),
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the keep-alive stream did not arrive",
            ));
        }
    };
    let (mut reader, mut writer) = tokio::io::split(stream.compat());
    let result = exchange(&mut reader, &mut writer, keep_alive, dropped).await;
    if dropped.is_cancelled() {
        // After the drop, an error comes from the clean close. Hold the stream.
        // The driver stops this task when it ends.
        std::future::pending::<()>().await;
    }
    result
}

/// Sends and answers the keep-alive requests on the keep-alive stream.
async fn exchange<R, W>(
    reader: &mut R,
    writer: &mut W,
    keep_alive: KeepAlive,
    dropped: &CancellationToken,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut ticks = tokio::time::interval(keep_alive.interval);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The time of the oldest request that has no answer.
    let mut waiting_since: Option<Instant> = None;
    let mut buf = [0u8; 64];
    loop {
        let mut answers = 0usize;
        tokio::select! {
            _ = dropped.cancelled() => {
                // Hold the stream. The driver stops this task when it ends.
                std::future::pending::<()>().await;
            }
            _ = ticks.tick() => {
                waiting_since.get_or_insert_with(Instant::now);
                send(writer, &[PING], keep_alive).await?;
            }
            _ = sleep_until(waiting_since.unwrap_or_else(Instant::now) + keep_alive.timeout),
                if waiting_since.is_some() => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no answer to the keep-alive request",
                ));
            }
            read = reader.read(&mut buf) => {
                let n = read?;
                if n == 0 {
                    return Err(closed());
                }
                for &byte in &buf[..n] {
                    match byte {
                        PING => answers += 1,
                        PONG => waiting_since = None,
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "an unknown keep-alive byte",
                            ));
                        }
                    }
                }
            }
        }
        if answers > 0 {
            send(writer, &vec![PONG; answers], keep_alive).await?;
        }
    }
}

/// Writes keep-alive bytes. A write that waits longer than the time limit fails.
async fn send<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
    keep_alive: KeepAlive,
) -> io::Result<()> {
    timeout(keep_alive.timeout, async {
        writer.write_all(bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "the keep-alive write waits too long",
        )
    })?
}
