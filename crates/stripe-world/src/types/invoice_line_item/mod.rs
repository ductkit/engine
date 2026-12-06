//! The invoice line item (`line_item`), a child of its invoice.

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::InvoiceLineItem;
