//! The `payment_intent` type.

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::PaymentIntent;
pub use model::{CancellationReason, PaymentError, PiStatus};
