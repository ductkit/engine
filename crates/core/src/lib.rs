//! Core library for the ductkit engine.

#[cfg(any(test, feature = "test-util"))]
pub mod contract;
pub mod error;
#[cfg(any(test, feature = "test-util"))]
pub mod fakes;
pub mod ids;
pub mod mapping;
pub mod ports;
pub mod registry;
pub mod rules;
pub mod settings;
pub mod state;
pub mod time;

pub use error::{ErrorClass, PortError, PortErrorKind};
pub use ids::{
    AccountId, ApiVersion, EntityKey, EntityType, FencingToken, Generation, PipelineId, Scope, Seq,
};
pub use time::{Clock, SystemClock, Timestamp};

/// Returns the engine version.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_set() {
        assert!(!version().is_empty());
    }
}
