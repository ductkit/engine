//! The `invoice_payment` type (from dahlia).

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::InvoicePayment;
// Only the `testing` module names the status from outside the model.
#[cfg(feature = "testing")]
pub use model::InpayStatus;
