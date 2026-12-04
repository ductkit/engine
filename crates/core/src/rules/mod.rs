//! Pure correctness rules. No I/O; every storage implementation calls these.

pub mod cursor;
pub mod delete;
pub mod guard;
pub mod lease;
pub mod notify;
pub mod pass;

#[cfg(test)]
pub(crate) mod testutil;
