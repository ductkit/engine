//! The network transports of the relay (design section 5).
//!
//! The transports implement the traits `Transport`, `Listener` and
//! `Connection` of `ductkit-relay-proto`. Each transport is behind a cargo
//! feature:
//!
//! - `tcp` (on by default): TLS 1.3 over TCP, with HTTP/2 streams. An optional
//!   HTTP proxy is supported on the dialing side.
//!
//! The design is in `docs/2026-12-07-relay-design.md`.

#![warn(missing_docs)]

#[cfg(feature = "tcp")]
mod tcp;

#[cfg(feature = "tcp")]
pub use tcp::{
    ALPN, MuxStream, ServerCertificate, TcpConnection, TcpListener, TcpListenerConfig,
    TcpTransport, TcpTransportConfig,
};
