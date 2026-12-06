//! The `customer` type.

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::Customer;
// Only the `testing` module names the address type from outside the model.
#[cfg(feature = "testing")]
pub use model::Address;
