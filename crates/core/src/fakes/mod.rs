//! In-memory fakes for tests.

pub mod clock;
pub mod faults;
pub mod target;

pub use clock::FakeClock;
pub use faults::Faults;
pub use target::MemoryTarget;
