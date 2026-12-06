//! The `charge` type.

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::Charge;
// Only the `testing` module names the status from outside the model.
#[cfg(feature = "testing")]
pub use model::ChargeStatus;
