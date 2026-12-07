//! Transport faults (spec 10): rate limits, 500 and 503, timeouts, resets and latency. The
//! gate takes the request's `Ticket` (`Faults::ticket`) once its checks pass, then calls
//! `apply`.
//!
//! - **Ordinal.** The ticket is taken first of all: a request a storm or the bucket refuses
//!   has one too, so a rate limit never shifts which later requests draw errors.
//! - **Order:** a forced storm, the rate-limit bucket, a drawn error, latency, the handler.
//!   A 429, 500 or 503 answers instead of the handler, after the latency; a dropped
//!   connection ends the request with no latency.
//! - **Storm and bucket** run on real time, so which requests they refuse is not
//!   reproducible. The storm refuses every scope's requests; the bucket is per scope, full
//!   at the scope's first request, refilled at `requests_per_second` up to `burst`. A
//!   refused request takes no token. A 429 carries `Retry-After: 1`.
//! - **Drawn errors.** Reset, timeout, 503 and 500 each have their own draw (`Faults::fires`
//!   under the names `reset`, `timeout`, `error503`, `error500`). When several fire for one
//!   request the first of that order applies, so raising one probability never changes
//!   which requests another's draw hits. 429, 500 and 503 carry `Stripe-Should-Retry: true`.
//! - **Timeout and reset** drop the connection without a response: a timeout after holding
//!   it `timeout_hold` of real time, a reset at once. The connection's `Conn` makes its
//!   stream fail, so the server closes the socket (a FIN once the request is read) without
//!   writing; the client's other connections are untouched.
//! - **Latency** sleeps a duration drawn from the request's `latency` stream, before every
//!   response sent after the gate's checks: the handler's and a fault's 429, 500 or 503.
//!   Its own stream, so it changes no other draw.
//!
//! Nothing here holds the world lock while it decides or sleeps: a held request blocks no
//! other request, no `step` and no delivery. Each firing is logged with the request's
//! `Request-Id` (`Faults::record`); reading the simulated time for it may wait for the world
//! lock's holder, such as a `step` moving the world, but never does world work itself.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::extract::connect_info::Connected;
use axum::serve::IncomingStream;
use ductkit_stripe_world::AccountId;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

use crate::api::error::ApiError;
use crate::faults::{FaultKind, RateLimit, Ticket};
use crate::handle::Shared;

/// The transport faults' state.
#[derive(Default)]
pub(crate) struct State {
    /// Each scope's bucket, made full at its first request.
    buckets: HashMap<AccountId, Bucket>,
    /// The forced storm, if one was ever forced.
    storm: Option<Storm>,
}

/// Until when every request is 429 (`MockStripe::force_rate_limit`).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Storm {
    Until(Instant),
    /// A storm too long for an `Instant`.
    Forever,
}

impl State {
    /// Takes a token from `scope`'s bucket under `limit`; false if it has none.
    fn take(&mut self, scope: &AccountId, limit: RateLimit) -> bool {
        let now = Instant::now();
        let burst = f64::from(limit.burst);
        let bucket = self.buckets.entry(scope.clone()).or_insert(Bucket {
            tokens: burst,
            at: now,
        });
        let refill = now.duration_since(bucket.at).as_secs_f64() * limit.requests_per_second;
        bucket.tokens = (bucket.tokens + refill).min(burst);
        bucket.at = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Whether a forced storm is on now.
    fn storming(&self) -> bool {
        match self.storm {
            None => false,
            Some(Storm::Forever) => true,
            Some(Storm::Until(until)) => Instant::now() < until,
        }
    }

    /// Empties the bucket map: every scope starts full again under new settings.
    pub(crate) fn reset_buckets(&mut self) {
        self.buckets.clear();
    }
}

/// A token bucket.
struct Bucket {
    tokens: f64,
    at: Instant,
}

/// What the gate does with a request.
pub(crate) enum Verdict {
    /// Runs the handler.
    Pass,
    /// Answers with the fault's error.
    Refuse(FaultError),
    /// Drops the connection without a response.
    Drop,
}

/// An error a fault answers with, and the headers that go with it.
pub(crate) struct FaultError {
    pub(crate) error: ApiError,
    /// `Retry-After: 1` (a 429).
    pub(crate) retry_after: bool,
}

/// Decides, records and waits out the transport faults of the request of `ticket`, which
/// passed the gate and whose response carries `request_id`.
pub(crate) async fn apply(shared: &Shared, ticket: &Ticket, request_id: &str) -> Verdict {
    let faults = &shared.faults;
    let (refused, errors, timeout_hold, latency) = {
        let mut state = faults.state();
        let crate::faults::State {
            config, transport, ..
        } = &mut *state;
        let refused = if transport.storming() {
            Some("a forced rate-limit storm")
        } else {
            match config.api.rate_limit {
                Some(limit) if !transport.take(&ticket.scope, limit) => {
                    Some("the scope's bucket is empty")
                }
                _ => None,
            }
        };
        let api = &config.api;
        (refused, api.errors, api.timeout_hold, api.latency.clone())
    };
    let record = |kind, detail: String| {
        faults.record(shared.sim_now(), kind, request_id, detail);
    };
    let verdict = if let Some(why) = refused {
        record(FaultKind::RateLimit, format!("429: {why}"));
        Verdict::Refuse(FaultError {
            error: ApiError::rate_limited(),
            retry_after: true,
        })
    } else {
        // In precedence order; each its own draw.
        let drawn = [
            (FaultKind::Reset, "reset", errors.reset),
            (FaultKind::Timeout, "timeout", errors.timeout),
            (FaultKind::Error503, "error503", errors.p503),
            (FaultKind::Error500, "error500", errors.p500),
        ];
        let fired = drawn
            .into_iter()
            .find(|&(_, name, p)| faults.fires(name, p, ticket))
            .map(|(kind, ..)| kind);
        match fired {
            Some(FaultKind::Reset) => {
                record(
                    FaultKind::Reset,
                    "closed the connection at once, without a response".to_string(),
                );
                return Verdict::Drop;
            }
            Some(FaultKind::Timeout) => {
                record(
                    FaultKind::Timeout,
                    format!(
                        "held the connection {timeout_hold:?}, then closed it without a response"
                    ),
                );
                tokio::time::sleep(timeout_hold).await;
                return Verdict::Drop;
            }
            Some(kind) => {
                let error = if kind == FaultKind::Error503 {
                    ApiError::unavailable()
                } else {
                    ApiError::server_error()
                };
                record(kind, format!("{} api_error", error.status.as_u16()));
                Verdict::Refuse(FaultError {
                    error,
                    retry_after: false,
                })
            }
            None => Verdict::Pass,
        }
    };
    if let Some(latency) = latency {
        let delay = latency.sample(&mut faults.draw("latency", ticket));
        if !delay.is_zero() {
            record(
                FaultKind::Latency,
                format!("slept {delay:?} before the response"),
            );
            tokio::time::sleep(delay).await;
        }
    }
    verdict
}

/// Refuses every request for `real` from now on, in every scope; a `real` too long for the
/// clock storms for ever. A storm already running ends at the later end.
pub(crate) fn force_rate_limit(shared: &Shared, real: Duration) {
    let until = match Instant::now().checked_add(real) {
        Some(t) => Storm::Until(t),
        None => Storm::Forever,
    };
    let mut state = shared.faults.state();
    let storm = &mut state.transport.storm;
    *storm = Some(match (*storm, until) {
        (Some(Storm::Forever), _) | (_, Storm::Forever) => Storm::Forever,
        (Some(Storm::Until(a)), Storm::Until(b)) => Storm::Until(a.max(b)),
        (None, b) => b,
    });
}

/// The server's listener: each connection carries a `Conn`, through which a fault drops it.
pub(crate) struct Listener(pub(crate) TcpListener);

impl axum::serve::Listener for Listener {
    type Io = Stream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Stream, SocketAddr) {
        let (io, addr) = axum::serve::Listener::accept(&mut self.0).await;
        let stream = Stream {
            io,
            conn: Conn::default(),
        };
        (stream, addr)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

/// One connection's switch: once dropped, its stream fails every read and write, so the
/// server closes it without writing the response it was given.
#[derive(Clone, Default, Debug)]
pub(crate) struct Conn(Arc<AtomicBool>);

impl Conn {
    pub(crate) fn drop_now(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn dropped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl Connected<IncomingStream<'_, Listener>> for Conn {
    fn connect_info(stream: IncomingStream<'_, Listener>) -> Conn {
        stream.io().conn.clone()
    }
}

/// A connection's stream, failing once its `Conn` is dropped.
pub(crate) struct Stream {
    io: TcpStream,
    conn: Conn,
}

fn dropped_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "dropped by a transport fault",
    )
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.conn.dropped() {
            return Poll::Ready(Err(dropped_error()));
        }
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.conn.dropped() {
            return Poll::Ready(Err(dropped_error()));
        }
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.conn.dropped() {
            return Poll::Ready(Err(dropped_error()));
        }
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.conn.dropped() {
            return Poll::Ready(Err(dropped_error()));
        }
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
