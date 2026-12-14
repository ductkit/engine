//! The HTTP/2 layer of the TCP transport: the driver tasks, the connection handle and the keep-alive.
//!
//! The dialing side is the HTTP/2 client, and the listening side is the HTTP/2 server.
//!
//! - A stream that the dialing side opens is a `POST /s` request. The listening side
//!   accepts it and answers `200`. Neither message ends the stream.
//! - Only a client can open an HTTP/2 stream. So the dialing side keeps a few spare
//!   `POST /r` requests open, which the listening side does not answer yet. To open a
//!   stream, the listening side answers one spare with `200`. The dialing side then
//!   accepts that stream, and sends a new spare.

use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::io;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use ductkit_relay_proto::Connection;
use h2::client::{ResponseFuture, SendRequest};
use h2::server::SendResponse;
use h2::{Ping, PingPong, Reason, RecvStream, SendStream};
use http::{Method, Request, Response, StatusCode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::{Instant, Sleep, sleep, timeout, timeout_at};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::socket::SharedIo;
use super::stream::{Linger, MuxStream, Settled, StreamContext, closed, to_io};

/// The receive window of each stream, in bytes (design section 5.1).
const STREAM_WINDOW: u32 = 1024 * 1024;

/// The receive window of each connection, in bytes: room for the full window of each
/// stream that one side can open. So streams whose reader is slow do not stop the others,
/// if one side opened all of them. The window is for the streams of both directions, so
/// slow streams of both sides together can fill it.
const CONNECTION_WINDOW: u32 = MAX_OPEN_STREAMS as u32 * STREAM_WINDOW;

/// The maximum number of open streams in each direction.
const MAX_OPEN_STREAMS: usize = 224;

/// The number of spare requests that the dialing side keeps open.
/// The listening side holds at most this number, and refuses more.
const SPARES: usize = 4;

/// The HTTP/2 stream limit that the listening side announces: the streams of
/// both directions and the spares.
const MAX_CONCURRENT_STREAMS: u32 = (2 * MAX_OPEN_STREAMS + SPARES) as u32;

/// The maximum size of the header list of one request or response.
const MAX_HEADER_LIST_SIZE: u32 = 16 * 1024;

/// The maximum number of bytes that `h2` buffers for one stream before it sends them.
const MAX_SEND_BUFFER_SIZE: usize = 256 * 1024;

/// The maximum number of streams that this side reset and still remembers.
/// `h2` remembers them so that it can ignore the frames that are on the way.
/// A frame for a stream that `h2` no longer remembers counts toward
/// [`MAX_LOCAL_ERROR_RESET_STREAMS`].
const MAX_RESET_STREAMS: usize = 8192;

/// The time that `h2` remembers a reset stream, after the keep-alive limit.
/// See [`reset_stream_duration`].
const RESET_STREAM_MARGIN: Duration = Duration::from_secs(5);

/// The maximum number of streams that the other side reset before this side took them from `h2`.
/// `h2` reads all frames that are there before it gives the requests, so one read can hold
/// many of them. An honest dialing side resets no stream before it has the answer.
/// See [`super::stream::Linger`].
const MAX_PENDING_ACCEPT_RESET_STREAMS: usize = MAX_CONCURRENT_STREAMS as usize;

/// The maximum number of resets that the errors of the other side cause, in the life of a connection.
const MAX_LOCAL_ERROR_RESET_STREAMS: usize = 1024;

/// The time limit to close a connection cleanly after its handle is dropped.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The path of a stream that the dialing side opens.
const STREAM_PATH: &str = "/s";

/// The path of a spare request: a stream that the listening side can open.
const SPARE_PATH: &str = "/r";

/// Returns the time that `h2` remembers a stream that this side reset.
///
/// The frames of the other side for that stream can wait in a network that stalls.
/// The keep-alive does not end the connection during a stall that is shorter than the
/// keep-alive interval plus its time limit. If `h2` has forgotten the stream when its frames
/// arrive, each frame counts as an error of the other side, and many errors close the connection.
/// So `h2` remembers the stream for longer than such a stall.
fn reset_stream_duration(keep_alive: KeepAlive) -> Duration {
    keep_alive
        .interval
        .saturating_add(keep_alive.timeout)
        .saturating_add(RESET_STREAM_MARGIN)
}

/// The keep-alive times of a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeepAlive {
    /// The time between two `PING` frames.
    pub interval: Duration,
    /// The time that a `PING` can wait for its `PONG`.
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

/// One TCP transport connection. It carries many streams with HTTP/2.
///
/// Drop it to close the connection. The driver task then sends the frames that
/// the streams already wrote, and closes the connection cleanly. It has at most
/// 5 s for this. After the drop, each stream of the connection gives the bytes
/// that it has already received, and then fails.
pub struct TcpConnection {
    role: Role,
    outbound_limit: Arc<Semaphore>,
    inbound: tokio::sync::Mutex<mpsc::UnboundedReceiver<Inbound>>,
    /// The number of inbound streams that wait for `accept`.
    queued: Arc<AtomicUsize>,
    context: StreamContext,
    /// Cancelled when the driver has stopped. After the handle is dropped, the driver
    /// stops at once, or after at most 5 s if the socket is full.
    ended: CancellationToken,
    /// Cancelled when the driver has stopped and the socket is closed.
    done: CancellationToken,
    _dropped: DropGuard,
}

/// The part of the handle that depends on the side.
enum Role {
    Dialer {
        requests: tokio::sync::Mutex<SendRequest<Bytes>>,
    },
    Listener {
        spares: Arc<SparePool>,
    },
}

/// An inbound stream that waits for `accept`.
enum Inbound {
    /// A stream that the listening side opened. It is ready.
    Ready(MuxStream),
    /// A request of the dialing side. The driver has answered it. The write side is
    /// `None` if the dialing side reset the stream before the answer.
    Request(RecvStream, Option<SendStream<Bytes>>, OwnedSemaphorePermit),
}

/// The spare requests that the listening side holds.
struct SparePool {
    spares: Mutex<VecDeque<(RecvStream, SendResponse<Bytes>)>>,
    added: Notify,
}

impl SparePool {
    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<(RecvStream, SendResponse<Bytes>)>> {
        self.spares.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl TcpConnection {
    /// Returns a future that ends when the driver task has stopped and the socket is closed.
    /// Only tests use this.
    #[doc(hidden)]
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static {
        self.done.clone().cancelled_owned()
    }

    /// Returns the number of requests of the other side that this side holds and has not
    /// answered: the spares, and the streams that wait for `accept`. Only tests use this.
    #[doc(hidden)]
    pub fn held_requests(&self) -> usize {
        let spares = match &self.role {
            Role::Dialer { .. } => 0,
            Role::Listener { spares } => spares.lock().len(),
        };
        spares + self.queued.load(Ordering::SeqCst)
    }

    fn outbound_permit(&self) -> io::Result<OwnedSemaphorePermit> {
        self.outbound_limit.clone().try_acquire_owned().map_err(|_| {
            io::Error::other(format!(
                "the connection already has {MAX_OPEN_STREAMS} open streams that this side opened"
            ))
        })
    }

    /// Sends a `POST /s` request. The stream is ready before the answer comes.
    async fn open_request(
        &self,
        requests: &tokio::sync::Mutex<SendRequest<Bytes>>,
        permit: OwnedSemaphorePermit,
    ) -> io::Result<MuxStream> {
        let mut requests = requests.lock().await;
        poll_fn(|cx| requests.poll_ready(cx)).await.map_err(to_io)?;
        let (response, send) = requests
            .send_request(request(STREAM_PATH), false)
            .map_err(to_io)?;
        // Make the stream now. If this future is dropped during the wait below, the stream
        // goes to the driver and waits for its answer, like each dropped stream.
        let stream = MuxStream::opened(send, response, &self.context, permit);
        // At the HTTP/2 stream limit, `h2` keeps the new stream in a local queue. While it is
        // there, a later `poll_ready` replaces the waker of a write on the stream. So wait until
        // `h2` has sent the request. This wait is local: it does not wait for the answer.
        poll_fn(|cx| requests.poll_ready(cx)).await.map_err(to_io)?;
        Ok(stream)
    }

    /// Answers a spare request, and so opens a stream. Waits until a spare is there.
    async fn claim_spare(
        &self,
        spares: &SparePool,
        permit: OwnedSemaphorePermit,
    ) -> io::Result<MuxStream> {
        // `open` stops this wait when the connection ends.
        loop {
            let mut added = pin!(spares.added.notified());
            added.as_mut().enable();
            let spare = spares.lock().pop_front();
            match spare {
                Some((body, mut respond)) => match respond.send_response(ok(), false) {
                    Ok(send) => {
                        return Ok(MuxStream::from_parts(
                            Some(send),
                            body,
                            &self.context,
                            permit,
                        ));
                    }
                    // The dialing side reset this spare. Take the next one.
                    Err(error) => tracing::debug!(%error, "a spare request is gone"),
                },
                None => added.await,
            }
        }
    }
}

impl std::fmt::Debug for TcpConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpConnection").finish_non_exhaustive()
    }
}

#[async_trait]
impl Connection for TcpConnection {
    type Stream = MuxStream;

    /// Opens a new stream to the other side.
    ///
    /// A connection has at most 224 open streams that it opened, and at most 224 that the
    /// other side opened. An `open` above the limit fails at once with an error. The
    /// connection and its other streams continue to work. A stream that is dropped frees its place,
    /// at once or a short time later (see [`MuxStream`]).
    ///
    /// On the listening side, `open` waits until the dialing side has a spare request ready.
    async fn open(&self) -> io::Result<MuxStream> {
        if self.ended.is_cancelled() {
            return Err(closed());
        }
        let permit = self.outbound_permit()?;
        let open = async {
            match &self.role {
                Role::Dialer { requests } => self.open_request(requests, permit).await,
                Role::Listener { spares } => self.claim_spare(spares, permit).await,
            }
        };
        tokio::select! {
            _ = self.ended.cancelled() => Err(closed()),
            result = open => result,
        }
    }

    async fn accept(&self) -> io::Result<MuxStream> {
        let inbound = self.inbound.lock().await.recv().await.ok_or_else(closed)?;
        self.queued.fetch_sub(1, Ordering::SeqCst);
        match inbound {
            Inbound::Ready(stream) => Ok(stream),
            // If the dialing side reset the stream, the stream has no write side.
            // Its reads still give the bytes that came, and then an error.
            Inbound::Request(body, send, permit) => {
                Ok(MuxStream::from_parts(send, body, &self.context, permit))
            }
        }
    }
}

/// Makes a request with no body end.
fn request(path: &str) -> Request<()> {
    Request::builder()
        .method(Method::POST)
        .uri(format!("https://relay{path}"))
        .body(())
        .expect("the request is valid")
}

/// Makes a `200` response.
fn ok() -> Response<()> {
    Response::builder()
        .status(StatusCode::OK)
        .body(())
        .expect("the response is valid")
}

/// The tokens of one connection.
#[derive(Clone)]
struct Tokens {
    /// Ends the connection at once, for example when the keep-alive fails.
    stop: CancellationToken,
    /// The handle is dropped: close the connection cleanly.
    dropped: CancellationToken,
    /// The handle is dropped or the driver has stopped.
    ended: CancellationToken,
    /// The driver has stopped and the socket is closed.
    done: CancellationToken,
}

impl Tokens {
    fn new() -> Self {
        Tokens {
            stop: CancellationToken::new(),
            dropped: CancellationToken::new(),
            ended: CancellationToken::new(),
            done: CancellationToken::new(),
        }
    }
}

/// Starts the HTTP/2 client on an encrypted byte stream. Spawns the driver task and the keep-alive task.
pub(crate) async fn start_dialer<S>(io: S, keep_alive: KeepAlive) -> io::Result<TcpConnection>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let shared = SharedIo::new(io, false);
    let (requests, mut connection) = h2::client::Builder::new()
        .enable_push(false)
        .initial_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .max_header_list_size(MAX_HEADER_LIST_SIZE)
        .max_send_buffer_size(MAX_SEND_BUFFER_SIZE)
        .max_concurrent_reset_streams(MAX_RESET_STREAMS)
        .reset_stream_duration(reset_stream_duration(keep_alive))
        .max_pending_accept_reset_streams(MAX_PENDING_ACCEPT_RESET_STREAMS)
        .max_local_error_reset_streams(Some(MAX_LOCAL_ERROR_RESET_STREAMS))
        .handshake::<_, Bytes>(shared.clone())
        .await
        .map_err(to_io)?;
    let ping_pong = connection
        .ping_pong()
        .expect("the first call gives the ping handle");
    let tokens = Tokens::new();
    let (inbound_tx, inbound) = mpsc::unbounded_channel();
    let (linger, lingering) = mpsc::unbounded_channel();
    let context = StreamContext {
        ended: tokens.ended.clone(),
        linger,
    };
    let queued = Arc::new(AtomicUsize::new(0));
    let driver = ClientDriver {
        connection,
        requests: requests.clone(),
        spares: VecDeque::new(),
        inbound: inbound_tx,
        inbound_limit: Arc::new(Semaphore::new(MAX_OPEN_STREAMS)),
        queued: queued.clone(),
        context: context.clone(),
    };
    spawn_driver(driver, shared, lingering, tokens.clone());
    #[expect(
        clippy::disallowed_methods,
        reason = "not in the supervision tree yet: a connection or a listener of the transport owns this task"
    )]
    tokio::spawn(run_keep_alive(ping_pong, keep_alive, tokens.clone()));
    Ok(TcpConnection {
        role: Role::Dialer {
            requests: tokio::sync::Mutex::new(requests),
        },
        outbound_limit: Arc::new(Semaphore::new(MAX_OPEN_STREAMS)),
        inbound: tokio::sync::Mutex::new(inbound),
        queued,
        context,
        ended: tokens.ended,
        done: tokens.done,
        _dropped: tokens.dropped.drop_guard(),
    })
}

/// Starts the HTTP/2 server on an encrypted byte stream. Waits for the preface of the client.
/// Spawns the driver task and the keep-alive task.
pub(crate) async fn start_listener<S>(io: S, keep_alive: KeepAlive) -> io::Result<TcpConnection>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let shared = SharedIo::new(io, true);
    let mut connection = h2::server::Builder::new()
        .initial_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .max_concurrent_streams(MAX_CONCURRENT_STREAMS)
        .max_header_list_size(MAX_HEADER_LIST_SIZE)
        .max_send_buffer_size(MAX_SEND_BUFFER_SIZE)
        .max_concurrent_reset_streams(MAX_RESET_STREAMS)
        .reset_stream_duration(reset_stream_duration(keep_alive))
        .max_pending_accept_reset_streams(MAX_PENDING_ACCEPT_RESET_STREAMS)
        .max_local_error_reset_streams(Some(MAX_LOCAL_ERROR_RESET_STREAMS))
        .handshake::<_, Bytes>(shared.clone())
        .await
        .map_err(to_io)?;
    let ping_pong = connection
        .ping_pong()
        .expect("the first call gives the ping handle");
    let tokens = Tokens::new();
    let (inbound_tx, inbound) = mpsc::unbounded_channel();
    let (linger, lingering) = mpsc::unbounded_channel();
    let context = StreamContext {
        ended: tokens.ended.clone(),
        linger,
    };
    let queued = Arc::new(AtomicUsize::new(0));
    let spares = Arc::new(SparePool {
        spares: Mutex::new(VecDeque::new()),
        added: Notify::new(),
    });
    let driver = ServerDriver {
        connection,
        io: shared.clone(),
        spares: spares.clone(),
        inbound: inbound_tx,
        inbound_limit: Arc::new(Semaphore::new(MAX_OPEN_STREAMS)),
        queued: queued.clone(),
        last_stream_id: 0,
        closing: false,
    };
    spawn_driver(driver, shared, lingering, tokens.clone());
    #[expect(
        clippy::disallowed_methods,
        reason = "not in the supervision tree yet: a connection or a listener of the transport owns this task"
    )]
    tokio::spawn(run_keep_alive(ping_pong, keep_alive, tokens.clone()));
    Ok(TcpConnection {
        role: Role::Listener { spares },
        outbound_limit: Arc::new(Semaphore::new(MAX_OPEN_STREAMS)),
        inbound: tokio::sync::Mutex::new(inbound),
        queued,
        context,
        ended: tokens.ended,
        done: tokens.done,
        _dropped: tokens.dropped.drop_guard(),
    })
}

/// The part of a driver that depends on the side.
trait Drive: Send + 'static {
    /// Polls the HTTP/2 connection and does the work of the side.
    /// Returns `Ready` when the connection has ended.
    fn poll_drive(&mut self, cx: &mut Context<'_>) -> Poll<()>;

    /// Polls the HTTP/2 connection after the handle is dropped. Takes no new streams.
    /// Returns `Ready` when the connection has ended.
    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<()>;

    /// Returns the ID of the last stream of the other side that this side took.
    fn last_stream_id(&self) -> u32;

    /// Runs after the connection has ended, before the HTTP/2 connection is dropped.
    fn finish(&mut self, cx: &mut Context<'_>);
}

/// How a driver ended.
enum End {
    /// The connection ended by itself, or it failed.
    Ended,
    /// The handle is dropped, and each frame is sent. Close the socket cleanly.
    Drained,
    /// Stop at once.
    Abrupt,
}

/// Spawns the driver task. When the connection ends, it drops the HTTP/2 connection and the socket.
fn spawn_driver<D: Drive, S>(
    mut driver: D,
    io: SharedIo<S>,
    mut lingering: mpsc::UnboundedReceiver<Linger>,
    tokens: Tokens,
) where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    #[expect(
        clippy::disallowed_methods,
        reason = "not in the supervision tree yet: a connection or a listener of the transport owns this task"
    )]
    tokio::spawn(async move {
        // Dropped streams that wait for their answer, or until `h2` has written their last frames.
        // The flag is true when `h2` has written their last frames.
        let mut waiting: Vec<(Linger, bool)> = Vec::new();
        let mut stop = pin!(tokens.stop.cancelled());
        let mut dropped = pin!(tokens.dropped.cancelled());
        // The time limit of the clean close. It starts when the handle is dropped.
        let mut deadline: Option<Pin<Box<Sleep>>> = None;
        let end = poll_fn(|cx| {
            if stop.as_mut().poll(cx).is_ready() {
                tracing::debug!("the connection is stopped");
                return Poll::Ready(End::Abrupt);
            }
            if deadline.is_none() && dropped.as_mut().poll(cx).is_ready() {
                deadline = Some(Box::pin(sleep(CLOSE_TIMEOUT)));
            }
            let Some(limit) = deadline.as_mut() else {
                // Take the streams that were dropped before this poll of the connection.
                while let Poll::Ready(Some(linger)) = lingering.poll_recv(cx) {
                    let flushed = !linger.needs_flush;
                    waiting.push((linger, flushed));
                }
                // This also registers the wake-up for each answer and read side that is not ready.
                let settled: Vec<Settled> = waiting
                    .iter_mut()
                    .map(|(linger, _)| linger.poll_settled(cx))
                    .collect();
                if driver.poll_drive(cx).is_ready() {
                    return Poll::Ready(End::Ended);
                }
                if !io.write_blocked() {
                    // `h2` has written each frame that it can send now. This includes the
                    // last frames of the waiting streams.
                    for (_, flushed) in &mut waiting {
                        *flushed = true;
                    }
                }
                // Dropping the halves of a stream lets `h2` reset it, if it is not closed.
                let mut settled = settled.into_iter();
                waiting.retain(|(_, flushed)| match settled.next() {
                    Some(Settled::Done) => false,
                    Some(Settled::NeedsFlush) => !*flushed,
                    Some(Settled::Unanswered) | None => true,
                });
                return Poll::Pending;
            };
            if limit.as_mut().poll(cx).is_ready() {
                tracing::debug!("the clean close took too long; the connection stops");
                return Poll::Ready(End::Abrupt);
            }
            if driver.poll_close(cx).is_ready() {
                return Poll::Ready(End::Ended);
            }
            // `h2` has nothing more that it can write now. Each frame that the streams
            // gave it before the drop is in the socket, unless the socket is full.
            if io.write_blocked() {
                Poll::Pending
            } else {
                Poll::Ready(End::Drained)
            }
        })
        .await;
        poll_fn(|cx| {
            driver.finish(cx);
            Poll::Ready(())
        })
        .await;
        let last_stream_id = driver.last_stream_id();
        // Dropping the HTTP/2 connection ends each stream that is still open.
        drop(waiting);
        drop(lingering);
        drop(driver);
        tokens.ended.cancel();
        if let End::Drained = end
            && let Some(socket) = io.take_socket()
        {
            let limit = deadline
                .as_ref()
                .map_or_else(Instant::now, |limit| limit.deadline());
            if timeout_at(limit, close_cleanly(socket, last_stream_id))
                .await
                .is_err()
            {
                tracing::debug!("the clean close took too long; the connection stops");
            }
        }
        // The socket is dropped here, if it is not dropped yet.
        drop(io);
        tokens.stop.cancel();
        tokens.done.cancel();
    });
}

/// Sends `GOAWAY`, shuts the socket down and waits for the other side to close it.
///
/// A socket that is dropped while it has unread bytes sends a TCP reset. The reset can
/// make the other side lose bytes that it has received but not yet read. So this
/// function reads and discards bytes until the other side closes.
async fn close_cleanly<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: S,
    last_stream_id: u32,
) -> io::Result<()> {
    let mut goaway = [0u8; 17];
    // The frame header: length 8, type GOAWAY (7), no flags, stream 0.
    goaway[2] = 8;
    goaway[3] = 7;
    goaway[9..13].copy_from_slice(&(last_stream_id & 0x7fff_ffff).to_be_bytes());
    // The error code stays 0: NO_ERROR.
    socket.write_all(&goaway).await?;
    socket.flush().await?;
    socket.shutdown().await?;
    let mut scratch = [0u8; 8192];
    loop {
        match socket.read(&mut scratch).await {
            Ok(0) | Err(_) => return Ok(()),
            Ok(_) => {}
        }
    }
}

/// A spare request of the dialing side.
struct Spare {
    response: ResponseFuture,
    send: SendStream<Bytes>,
}

/// The driver of the dialing side.
struct ClientDriver<S: AsyncRead + AsyncWrite + Unpin> {
    connection: h2::client::Connection<SharedIo<S>, Bytes>,
    requests: SendRequest<Bytes>,
    /// The spare requests, in the order of their requests.
    spares: VecDeque<Spare>,
    inbound: mpsc::UnboundedSender<Inbound>,
    inbound_limit: Arc<Semaphore>,
    queued: Arc<AtomicUsize>,
    context: StreamContext,
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin + 'static> ClientDriver<S> {
    /// Gives each spare that the listening side answered to `accept`.
    fn poll_claimed(&mut self, cx: &mut Context<'_>) {
        let mut i = 0;
        while i < self.spares.len() {
            match Pin::new(&mut self.spares[i].response).poll(cx) {
                Poll::Pending => i += 1,
                Poll::Ready(result) => {
                    let Some(Spare { mut send, .. }) = self.spares.remove(i) else {
                        break;
                    };
                    match result {
                        Ok(response) if response.status() == StatusCode::OK => {
                            match self.inbound_limit.clone().try_acquire_owned() {
                                Ok(permit) => {
                                    let stream = MuxStream::from_parts(
                                        Some(send),
                                        response.into_body(),
                                        &self.context,
                                        permit,
                                    );
                                    self.queued.fetch_add(1, Ordering::SeqCst);
                                    let _ = self.inbound.send(Inbound::Ready(stream));
                                }
                                Err(_) => {
                                    tracing::debug!(
                                        "refused an inbound stream: {MAX_OPEN_STREAMS} inbound streams are open"
                                    );
                                    send.send_reset(Reason::REFUSED_STREAM);
                                }
                            }
                        }
                        Ok(response) => {
                            tracing::debug!(status = %response.status(), "a spare got a wrong answer");
                            send.send_reset(Reason::PROTOCOL_ERROR);
                        }
                        Err(error) => tracing::debug!(%error, "a spare request failed"),
                    }
                }
            }
        }
    }

    /// Sends spare requests until there are enough.
    fn poll_refill(&mut self, cx: &mut Context<'_>) {
        while self.spares.len() < SPARES {
            match self.requests.poll_ready(cx) {
                Poll::Ready(Ok(())) => match self.requests.send_request(request(SPARE_PATH), false)
                {
                    Ok((response, send)) => self.spares.push_back(Spare { response, send }),
                    Err(error) => {
                        tracing::debug!(%error, "cannot send a spare request");
                        return;
                    }
                },
                Poll::Ready(Err(error)) => {
                    tracing::debug!(%error, "cannot send a spare request");
                    return;
                }
                Poll::Pending => return,
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin + 'static> Drive for ClientDriver<S> {
    fn poll_drive(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        // Spares that `poll_claimed` frees make `h2` write. So poll the connection after them.
        self.poll_claimed(cx);
        self.poll_refill(cx);
        self.poll_close(cx)
    }

    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        match Pin::new(&mut self.connection).poll(cx) {
            Poll::Ready(Ok(())) => {
                tracing::debug!("the connection is closed");
                Poll::Ready(())
            }
            Poll::Ready(Err(error)) => {
                tracing::debug!(%error, "the connection failed");
                Poll::Ready(())
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn last_stream_id(&self) -> u32 {
        // The listening side opens no HTTP/2 streams.
        0
    }

    fn finish(&mut self, cx: &mut Context<'_>) {
        // An answer that came before the end is still a stream that the listening side opened.
        self.poll_claimed(cx);
    }
}

/// The driver of the listening side.
struct ServerDriver<S: AsyncRead + AsyncWrite + Unpin> {
    connection: h2::server::Connection<SharedIo<S>, Bytes>,
    io: SharedIo<S>,
    spares: Arc<SparePool>,
    inbound: mpsc::UnboundedSender<Inbound>,
    inbound_limit: Arc<Semaphore>,
    queued: Arc<AtomicUsize>,
    last_stream_id: u32,
    /// True after the handle is dropped. New requests are refused.
    closing: bool,
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin + 'static> ServerDriver<S> {
    /// Takes each request from `h2`. Returns `Ready` when the connection has ended.
    fn poll_requests(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        loop {
            match self.connection.poll_accept(cx) {
                Poll::Ready(Some(Ok((request, respond)))) => self.route(request, respond),
                Poll::Ready(Some(Err(error))) => {
                    tracing::debug!(%error, "the connection failed");
                    return Poll::Ready(());
                }
                Poll::Ready(None) => {
                    tracing::debug!("the connection is closed");
                    return Poll::Ready(());
                }
                Poll::Pending => {
                    // `h2` gives no more requests after its shutdown. Each request is taken
                    // now, so the shutdown can go on.
                    if self.io.allow_held_shutdown() {
                        continue;
                    }
                    return Poll::Pending;
                }
            }
        }
    }

    fn route(&mut self, request: Request<RecvStream>, mut respond: SendResponse<Bytes>) {
        self.last_stream_id = self.last_stream_id.max(respond.stream_id().as_u32());
        if self.closing {
            respond.send_reset(Reason::REFUSED_STREAM);
            return;
        }
        let (head, body) = request.into_parts();
        if head.method != Method::POST {
            respond.send_reset(Reason::REFUSED_STREAM);
            return;
        }
        match head.uri.path() {
            STREAM_PATH => match self.inbound_limit.clone().try_acquire_owned() {
                Ok(permit) => {
                    // Answer at once, so that the dialing side knows that the stream arrived.
                    let send = match respond.send_response(ok(), false) {
                        Ok(send) => Some(send),
                        Err(error) => {
                            tracing::debug!(%error, "cannot answer an inbound stream");
                            None
                        }
                    };
                    self.queued.fetch_add(1, Ordering::SeqCst);
                    let _ = self.inbound.send(Inbound::Request(body, send, permit));
                }
                Err(_) => {
                    tracing::debug!(
                        "refused an inbound stream: {MAX_OPEN_STREAMS} inbound streams are open"
                    );
                    respond.send_reset(Reason::REFUSED_STREAM);
                }
            },
            SPARE_PATH => {
                let mut spares = self.spares.lock();
                if spares.len() < SPARES {
                    spares.push_back((body, respond));
                    drop(spares);
                    self.spares.added.notify_waiters();
                } else {
                    tracing::debug!("refused a spare request: {SPARES} spares are open");
                    respond.send_reset(Reason::REFUSED_STREAM);
                }
            }
            path => {
                tracing::debug!(path, "refused a request with an unknown path");
                respond.send_reset(Reason::REFUSED_STREAM);
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin + 'static> Drive for ServerDriver<S> {
    fn poll_drive(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.poll_requests(cx)
    }

    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.closing = true;
        self.poll_requests(cx)
    }

    fn last_stream_id(&self) -> u32 {
        self.last_stream_id
    }

    fn finish(&mut self, _cx: &mut Context<'_>) {
        // The spares die with the connection. A waiting `open` sees the end.
        self.spares.lock().clear();
    }
}

/// Sends a `PING` at each interval. If its `PONG` does not come in time, it stops the connection.
/// `h2` answers the pings of the other side by itself.
async fn run_keep_alive(mut ping_pong: PingPong, keep_alive: KeepAlive, tokens: Tokens) {
    let result = tokio::select! {
        _ = tokens.ended.cancelled() => return,
        result = keep_alive_loop(&mut ping_pong, keep_alive) => result,
    };
    if tokens.ended.is_cancelled() {
        return;
    }
    tracing::warn!(error = %result, "the keep-alive failed; the connection closes");
    tokens.stop.cancel();
}

/// Returns the error that ends the keep-alive.
async fn keep_alive_loop(ping_pong: &mut PingPong, keep_alive: KeepAlive) -> io::Error {
    loop {
        sleep(keep_alive.interval).await;
        if let Err(error) = ping_pong.send_ping(Ping::opaque()) {
            return to_io(error);
        }
        match timeout(keep_alive.timeout, poll_fn(|cx| ping_pong.poll_pong(cx))).await {
            Ok(Ok(_pong)) => {}
            Ok(Err(error)) => return to_io(error),
            Err(_) => {
                return io::Error::new(io::ErrorKind::TimedOut, "no answer to the keep-alive ping");
            }
        }
    }
}
