//! The `subscription_item` type, a child of its subscription.

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::SubscriptionItem;
