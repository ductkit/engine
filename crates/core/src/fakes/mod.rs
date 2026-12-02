//! In-memory fakes for tests.

pub mod clock;
pub mod datastore;
pub mod faults;
pub mod lock;
pub mod target;

pub use clock::FakeClock;
pub use datastore::MemoryDatastore;
pub use faults::Faults;
pub use lock::MemoryLock;
pub use target::MemoryTarget;
