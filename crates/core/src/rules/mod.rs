//! Pure correctness rules. No I/O; every storage implementation calls these.

pub mod delete;
pub mod guard;

#[cfg(test)]
mod testutil;
