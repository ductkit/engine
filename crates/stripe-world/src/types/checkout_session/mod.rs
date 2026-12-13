//! The `checkout.session` type.

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::{
    CheckoutLine, CheckoutMode, CheckoutSession, CsPaymentStatus, CsStatus, CustomerDetails,
};
pub use render::LineItemExpand;
