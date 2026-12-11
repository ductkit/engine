//! Stripe API versions, their vendored OpenAPI specs, and the Rust types generated from them.

pub mod spec;
pub mod support;
pub mod validator;
mod version;
pub mod walk;

// Emitted by `ductkit-stripe-codegen` and committed; never edit by hand. The generator emits
// formatted code (prettyplease); rustfmt must not reformat it, or the freshness test fails.
#[rustfmt::skip]
pub mod generated;

pub use spec::FieldInfo;
pub use validator::{Allowance, Violation};
pub use version::ApiVersion;
