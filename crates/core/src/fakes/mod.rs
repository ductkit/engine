//! In-memory fakes for tests.

pub mod clock;
pub mod datastore;
pub mod faults;
pub mod lock;
pub mod notify;
pub mod target;

pub use clock::FakeClock;
pub use datastore::MemoryDatastore;
pub use faults::Faults;
pub use lock::MemoryLock;
pub use notify::MemoryNotifications;
pub use target::MemoryTarget;
