//! The `invoice` type.

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::Invoice;
// Only the `testing` module names these from outside the model.
#[cfg(feature = "testing")]
pub use model::{BillingReason, CollectionMethod, InvStatus};
