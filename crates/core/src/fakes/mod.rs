//! In-memory fakes for tests.

pub mod clock;
pub mod config;
pub mod control;
pub mod datastore;
pub mod faults;
pub mod lock;
pub mod notify;
pub mod observer;
pub mod secrets;
pub mod settings;
pub mod stripe;
pub mod target;

pub use clock::FakeClock;
pub use config::StaticConfig;
pub use control::{ChannelControl, ControlHandle, control_channel};
pub use datastore::MemoryDatastore;
pub use faults::Faults;
pub use lock::MemoryLock;
pub use notify::MemoryNotifications;
pub use observer::RecordingObserver;
pub use secrets::StaticSecrets;
pub use stripe::FakeStripe;
pub use target::MemoryTarget;
