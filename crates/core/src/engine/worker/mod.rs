//! The notification worker: turns a pending "entity X may have changed" record into
//! target row operations. This module holds its two inner pieces, fetching an entity
//! with its children and planning the row ops.

use crate::ids::Generation;

pub mod fetch;
pub mod plan;

pub use fetch::{Fetch, FetchedRow, fetch_entity};
pub use plan::{Step, TombstoneChange, plan};

/// The generation every type is on until stage 4 builds generations.
pub const FIRST_GENERATION: Generation = Generation(1);

/// Items per page when a child list is paged.
pub const CHILD_PAGE_LIMIT: u32 = 100;
