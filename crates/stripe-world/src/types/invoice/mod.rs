//! The `invoice` type.

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::{BillingReason, CollectionMethod, InvStatus, Invoice};
