//! The `payment_intent` type.

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::PaymentIntent;
// Only the `testing` module names these from outside the model.
#[cfg(feature = "testing")]
pub use model::{PaymentError, PiStatus};
