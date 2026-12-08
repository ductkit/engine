//! The socket under the HTTP/2 connection.
//!
//! The HTTP/2 connection and its driver share the socket. The driver uses the
//! shared socket for two things:
//!
//! - It sees whether the last write to the socket had to wait. After the
//!   connection handle is dropped, this tells it when all frames are sent.
//! - It takes the socket back after it drops the HTTP/2 connection, and closes
//!   the socket itself.
//!
//! The wrapper also holds back the shutdown that `h2` starts when its connection
//! ends. `h2` gives no more inbound requests after that shutdown. The driver of
//! the listening side first takes each request that `h2` has, and then lets the
//! shutdown go on.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The state of the shared socket.
struct Slot<S> {
    /// The socket. The driver takes it to close it.
    io: Option<S>,
    /// True if the last write or flush had to wait.
    write_blocked: bool,
    /// True if the driver lets a shutdown from `h2` go on.
    shutdown_allowed: bool,
    /// True if `h2` asked for a shutdown that the driver holds back.
    shutdown_held: bool,
}

/// A socket that the HTTP/2 connection and its driver share.
pub(crate) struct SharedIo<S>(Arc<Mutex<Slot<S>>>);

impl<S> Clone for SharedIo<S> {
    fn clone(&self) -> Self {
        SharedIo(self.0.clone())
    }
}

impl<S> SharedIo<S> {
    /// Wraps a socket. If `hold_shutdown` is true, a shutdown from `h2` waits for [`SharedIo::allow_shutdown`].
    pub(crate) fn new(io: S, hold_shutdown: bool) -> Self {
        SharedIo(Arc::new(Mutex::new(Slot {
            io: Some(io),
            write_blocked: false,
            shutdown_allowed: !hold_shutdown,
            shutdown_held: false,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Slot<S>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns true if the last write or flush had to wait for the socket.
    pub(crate) fn write_blocked(&self) -> bool {
        self.lock().write_blocked
    }

    /// Lets a held shutdown from `h2` go on. Returns true if a shutdown was held until now.
    /// If no shutdown is held, it changes nothing.
    pub(crate) fn allow_held_shutdown(&self) -> bool {
        let mut slot = self.lock();
        let held = slot.shutdown_held && !slot.shutdown_allowed;
        if held {
            slot.shutdown_allowed = true;
        }
        held
    }

    /// Takes the socket. After this, each operation of the wrapper fails.
    pub(crate) fn take_socket(&self) -> Option<S> {
        self.lock().io.take()
    }
}

fn taken() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "the socket is closed")
}

impl<S: AsyncRead + Unpin> AsyncRead for SharedIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut slot = self.lock();
        match slot.io.as_mut() {
            Some(io) => Pin::new(io).poll_read(cx, buf),
            None => Poll::Ready(Err(taken())),
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for SharedIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut slot = self.lock();
        let Some(io) = slot.io.as_mut() else {
            return Poll::Ready(Err(taken()));
        };
        let result = Pin::new(io).poll_write(cx, buf);
        if result.is_pending() {
            slot.write_blocked = true;
        }
        result
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let mut slot = self.lock();
        let Some(io) = slot.io.as_mut() else {
            return Poll::Ready(Err(taken()));
        };
        let result = Pin::new(io).poll_write_vectored(cx, bufs);
        if result.is_pending() {
            slot.write_blocked = true;
        }
        result
    }

    fn is_write_vectored(&self) -> bool {
        self.lock()
            .io
            .as_ref()
            .is_some_and(|io| io.is_write_vectored())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut slot = self.lock();
        let Some(io) = slot.io.as_mut() else {
            return Poll::Ready(Err(taken()));
        };
        let result = Pin::new(io).poll_flush(cx);
        match result {
            Poll::Pending => slot.write_blocked = true,
            Poll::Ready(Ok(())) => slot.write_blocked = false,
            Poll::Ready(Err(_)) => {}
        }
        result
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut slot = self.lock();
        if !slot.shutdown_allowed {
            // The driver polls the connection again after it allows the shutdown.
            slot.shutdown_held = true;
            return Poll::Pending;
        }
        match slot.io.as_mut() {
            Some(io) => Pin::new(io).poll_shutdown(cx),
            None => Poll::Ready(Err(taken())),
        }
    }
}
