//! The notification worker: turns a pending "entity X may have changed" record into
//! target row operations. `fetch` fetches an entity with its children, `plan` decides
//! the row ops, and `unit` runs one batch of records from read to acknowledgement.

use crate::ids::Generation;

pub mod fetch;
pub mod plan;
pub mod unit;

pub use fetch::{Fetch, FetchedRow, fetch_entity};
pub use plan::{Step, TombstoneChange, plan, plan_sighting};
pub use unit::{WorkContext, WorkReport, Worker, WorkerDeps};

/// The generation every type is on until stage 4 builds generations.
pub const FIRST_GENERATION: Generation = Generation(1);

/// Items per page when a child list is paged.
pub const CHILD_PAGE_LIMIT: u32 = 100;
