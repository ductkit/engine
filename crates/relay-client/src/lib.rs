//! The implementations of the engine's `Relay` trait (sections 4, 6.5 and 6.8 of
//! `docs/2026-12-07-relay-design.md`).
//!
//! - [`LocalRelay`] is for an engine in the process of the [`RelayServer`](ductkit_relay::RelayServer).
//! - [`RelayClient`] is for one instance of a relay service. It connects over a `Transport`.
//! - [`MultiRelayClient`] is for a relay service with more than one instance.

#![warn(missing_docs)]

mod client;
mod local;
mod multi;

pub use client::RelayClient;
pub use local::LocalRelay;
pub use multi::MultiRelayClient;
