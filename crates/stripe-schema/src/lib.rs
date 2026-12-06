//! Stripe API versions, their vendored OpenAPI specs, and the Rust types generated from them.

pub mod support;
mod version;

// Emitted by `ductkit-stripe-codegen` and committed; never edit by hand. The generator emits
// formatted code (prettyplease); rustfmt must not reformat it, or the freshness test fails.
#[rustfmt::skip]
pub mod generated;

pub use version::ApiVersion;
