//! The ductkit sync engine.
//!
//! The engine gets its inputs from three traits that the host implements:
//!
//! - [`ConfigProvider`] gives the current [`Config`] and each change to it.
//! - [`SecretStore`] gives the current [`Secrets`] and each change to them.
//! - [`Observer`] receives each [`Event`] for logging, the audit trail and billing.
//!
//! The host gives implementations of these traits to [`Engine::new`], then calls
//! [`Engine::start`].
//!
//! The traits use [`async_trait`](macro@async_trait), so each implementation must also have the
//! `#[async_trait]` attribute. This crate re-exports the attribute. Because of
//! `async_trait`, each future is `Send`, and you can use each trait as a `dyn` object.

mod config;
mod engine;
mod observer;
mod secrets;

pub use config::{Config, ConfigProvider};
pub use engine::Engine;
pub use observer::{Event, Observer};
pub use secrets::{SecretStore, Secrets};

pub use async_trait::async_trait;
pub use tokio::sync::watch;
pub use tokio_util::sync::CancellationToken;
