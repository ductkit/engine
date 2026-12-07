//! The `account` type: a connected account, a scope object of the platform's scope
//! (spec 5.2). Written only by the account flows, announced by the
//! `account.application.*` event of the account's own scope.

mod descriptor;
pub(crate) mod fields;
mod model;
pub(crate) mod render;

pub(crate) use descriptor::DESCRIPTOR;
pub use model::Account;
