//! The Stripe client of the sync engine. The design is
//! `docs/2026-12-12-stripe-client-design.md`.
//!
//! The client is the layer between the work of the engine and the host's [`StripeApi`]
//! adapter. It sends each request through the rate limiter (`ductkit-ratelimit`), retries it
//! when this is safe, and returns each object with all of its lists complete.
//!
//! # Configuration
//!
//! [`ClientConfig`] has no defaults. This is a full example in TOML:
//!
#![doc = concat!("```toml\n", include_str!("../config.example.toml"), "```")]

mod api;
mod classify;
mod client;
mod config;
mod event;
mod resource;
mod scope;
mod types;

pub use api::{
    ApiError, ApiErrorKind, ErrorType, RateLimitReason, StripeApi, StripeApiExt, StripeError,
    StripeRequest, StripeResponse, StripeTransportError,
};
pub use client::{ScopedClient, StripeClient};
pub use config::{ClientConfig, ConfigError, RetryConfig, RetryConfigs};
pub use event::{ClientEvent, ClientEventSink};
pub use resource::{Filter, ListField, ListMode, Resource, ResourceSpec, route_path};
pub use scope::{Account, AccountId, InvalidAccountId, Scope, Work};
pub use types::{ClientError, CreatedRange, Cursor, Fetched, ListParams, Object, Page};

pub use async_trait::async_trait;
pub use bytes::Bytes;
pub use ductkit_ratelimit as ratelimit;
pub use ductkit_stripe_schema::ApiVersion;
pub use http;
