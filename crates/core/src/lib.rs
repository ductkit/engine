//! Core library for the ductkit engine.

pub mod caching;
#[cfg(any(test, feature = "test-util"))]
pub mod contract;
pub mod engine;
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

pub use caching::{CachingConfig, CachingSecrets};
pub use engine::{Engine, EngineDeps, EngineOptions, StatusHandle, StatusSnapshot};
pub use error::{ErrorClass, PortError, PortErrorKind};
pub use ids::{
    AccountId, ApiVersion, EntityKey, EntityType, FencingToken, Generation, PipelineId, Scope, Seq,
};
pub use mapping::{ColumnMap, ColumnType, ColumnValue, DeleteMode, Mapping};
pub use ports::config::{ConfigProvider, VersionedSettings};
pub use ports::control::{Command, ControlRequest, ControlSource};
pub use ports::datastore::{Datastore, StoreKey, StoreOp};
pub use ports::lock::{Lease, Lock};
pub use ports::notify::{
    DeferItem, DeferReason, Notification, NotificationSink, NotificationSource, NotificationStats,
    ParkItem, PendingPage, PendingQuery, Source,
};
pub use ports::observer::{Delivery, Event, EventKind, Observer, Work};
pub use ports::secrets::{Secret, SecretValue, SecretVersion, Secrets};
pub use ports::stripe::{
    EventHint, EventPage, EventStream, EventsRequest, ListRequest, Page, RetrieveRequest,
    Retrieved, StripeApi,
};
pub use ports::target::{
    ApplyBatch, LeftoverPage, LeftoverRow, LeftoverScan, RowKey, RowOp, RowOutcome, TableRef,
    TableReport, Target, TargetProblem,
};
pub use rules::delete::Tombstone;
pub use rules::notify::PendingRecord;
pub use settings::{SecretRef, Settings, SettingsVersion};
pub use time::{Clock, SystemClock, Timestamp};

/// Returns the engine version.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::too_many_arguments)]
    fn every_port_is_object_safe() {
        fn _f(
            _: &dyn StripeApi,
            _: &dyn Secrets,
            _: &dyn ConfigProvider,
            _: &dyn Observer,
            _: &dyn ControlSource,
            _: &dyn Target,
            _: &dyn Datastore,
            _: &dyn Lock,
            _: &dyn NotificationSink,
            _: &dyn NotificationSource,
            _: &dyn Clock,
        ) {
        }
    }

    #[test]
    fn version_is_set() {
        assert!(!version().is_empty());
    }
}
