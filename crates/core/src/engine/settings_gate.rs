//! The settings gate (design 7.8, 15.1): the `ConfigProvider` every engine task reads
//! through. It validates each new settings version once, keeps the last valid version
//! in force when a new one is rejected, and hands new limits to the throttle.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::watch;

use super::{CALL_TIMEOUT, Health, Observers, TaskName, Throttle, bounded};
use crate::error::{PortError, PortErrorKind};
use crate::ids::EntityType;
use crate::ports::config::{ConfigProvider, VersionedSettings};
use crate::ports::observer::EventKind;
use crate::settings::{SettingsProblem, SettingsVersion};
use crate::time::Clock;

/// The settings the engine works under, and the types they cannot serve.
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedSettings {
    pub settings: Arc<VersionedSettings>,
    /// Problems confined to one type's mapping. Those types are halted.
    pub type_problems: BTreeMap<EntityType, Vec<SettingsProblem>>,
}

/// The `ConfigProvider` every engine task reads through.
pub struct SettingsGate {
    inner: Arc<dyn ConfigProvider>,
    clock: Arc<dyn Clock>,
    throttle: Throttle,
    observers: Observers,
    health: Health,
    applied: watch::Sender<Option<Arc<AppliedSettings>>>,
    /// The provider's version and problem count, while it is a rejected one.
    rejected: Mutex<Option<(SettingsVersion, u32)>>,
    /// Serializes the decision about a new version and its notice, so a version is
    /// validated and announced once however many callers see it at the same time.
    deciding: tokio::sync::Mutex<()>,
}

impl SettingsGate {
    pub fn new(
        inner: Arc<dyn ConfigProvider>,
        clock: Arc<dyn Clock>,
        throttle: Throttle,
        observers: Observers,
        health: Health,
    ) -> Self {
        Self {
            inner,
            clock,
            throttle,
            observers,
            health,
            applied: watch::channel(None).0,
            rejected: Mutex::new(None),
            deciding: tokio::sync::Mutex::new(()),
        }
    }

    /// The version in force. Changes only when a new version is applied.
    pub fn applied(&self) -> watch::Receiver<Option<Arc<AppliedSettings>>> {
        self.applied.subscribe()
    }

    /// The provider's current version and its problem count, while it is a rejected one.
    pub fn rejected(&self) -> Option<(SettingsVersion, u32)> {
        self.rejected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn set_rejected(&self, value: Option<(SettingsVersion, u32)>) {
        *self.rejected.lock().unwrap_or_else(|p| p.into_inner()) = value;
    }

    /// The version in force, or `Invalid` if there has never been one.
    fn in_force(&self) -> Result<Arc<VersionedSettings>, PortError> {
        match &*self.applied.borrow() {
            Some(applied) => Ok(applied.settings.clone()),
            None => Err(PortError::new(
                PortErrorKind::Invalid,
                "the settings are invalid and there is no earlier valid version",
            )),
        }
    }

    fn applied_version(&self) -> Option<SettingsVersion> {
        self.applied
            .borrow()
            .as_ref()
            .map(|a| a.settings.version.clone())
    }
}

#[async_trait]
impl ConfigProvider for SettingsGate {
    async fn current(&self) -> Result<Arc<VersionedSettings>, PortError> {
        let fetched = bounded(
            &*self.clock,
            CALL_TIMEOUT,
            "settings read",
            self.inner.current(),
        )
        .await;
        let latest = match fetched {
            Ok(latest) => latest,
            Err(e) => {
                self.health.failed(TaskName::Settings, self.clock.now(), &e);
                return Err(e);
            }
        };
        self.health.ok(TaskName::Settings, self.clock.now());

        let _deciding = self.deciding.lock().await;
        if self.applied_version().as_ref() == Some(&latest.version) {
            self.set_rejected(None);
            return self.in_force();
        }
        if self
            .rejected()
            .is_some_and(|(version, _)| version == latest.version)
        {
            return self.in_force();
        }

        let mut type_problems: BTreeMap<EntityType, Vec<SettingsProblem>> = BTreeMap::new();
        let mut rejecting = 0u32;
        for problem in latest.settings.validate() {
            match &problem {
                SettingsProblem::Mapping { kind, .. }
                | SettingsProblem::MissingParentMapping { kind, .. } => {
                    type_problems.entry(*kind).or_default().push(problem);
                }
                _ => rejecting += 1,
            }
        }
        if rejecting > 0 {
            self.set_rejected(Some((latest.version.clone(), rejecting)));
            self.observers
                .notice(EventKind::ConfigRejected {
                    version: latest.version.clone(),
                    problems: rejecting,
                })
                .await;
            return self.in_force();
        }

        self.set_rejected(None);
        self.throttle.set_limits(&latest.settings.limits);
        self.applied.send_replace(Some(Arc::new(AppliedSettings {
            settings: latest.clone(),
            type_problems,
        })));
        self.observers
            .notice(EventKind::ConfigApplied {
                version: latest.version.clone(),
            })
            .await;
        Ok(latest)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::engine::Lane;
    use crate::fakes::settings::with_mappings;
    use crate::fakes::{FakeClock, FakeStripe, RecordingObserver, StaticConfig};
    use crate::ids::{AccountId, ApiVersion, PipelineId, Scope};
    use crate::mapping::{ColumnMap, ColumnType};
    use crate::ports::observer::Delivery;
    use crate::ports::stripe::RetrieveRequest;
    use crate::rules::testutil::t;
    use crate::settings::Settings;

    struct World {
        config: StaticConfig,
        observer: RecordingObserver,
        clock: FakeClock,
        throttle: Throttle,
        health: Health,
        gate: SettingsGate,
    }

    fn valid() -> Settings {
        let mut s = with_mappings(&[EntityType::Customer]);
        s.limits.api_rps = 1.0;
        s
    }

    fn world() -> World {
        let clock = FakeClock::new(t(0));
        let config = StaticConfig::new(valid());
        let observer = RecordingObserver::new();
        let observers = Observers::new(
            PipelineId("p".into()),
            Arc::new(clock.clone()),
            vec![(Delivery::BestEffort, Arc::new(observer.clone()))],
        );
        let throttle = Throttle::new(Arc::new(clock.clone()), &valid().limits);
        let health = Health::default();
        let gate = SettingsGate::new(
            Arc::new(config.clone()),
            Arc::new(clock.clone()),
            throttle.clone(),
            observers,
            health.clone(),
        );
        World {
            config,
            observer,
            clock,
            throttle,
            health,
            gate,
        }
    }

    async fn settle() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    async fn kinds(w: &World) -> Vec<EventKind> {
        settle().await;
        w.observer.events().into_iter().map(|e| e.kind).collect()
    }

    fn invalid() -> Settings {
        let mut s = valid();
        s.limits.api_rps = 0.0;
        s
    }

    #[tokio::test]
    async fn an_unchanged_version_is_validated_once() {
        let w = world();
        for _ in 0..3 {
            w.gate.current().await.unwrap();
        }
        assert_eq!(
            kinds(&w).await,
            [EventKind::ConfigApplied {
                version: SettingsVersion("1".into())
            }]
        );
    }

    #[tokio::test]
    async fn concurrent_callers_announce_a_version_once() {
        let w = world();
        let gate = Arc::new(w.gate);
        let calls: Vec<_> = (0..5)
            .map(|_| {
                let gate = gate.clone();
                tokio::spawn(async move { gate.current().await.unwrap() })
            })
            .collect();
        for c in calls {
            c.await.unwrap();
        }
        settle().await;
        assert_eq!(w.observer.events().len(), 1);
    }

    #[tokio::test]
    async fn an_invalid_version_keeps_the_last_valid_one() {
        let w = world();
        w.gate.current().await.unwrap();
        w.config.set(invalid());
        for _ in 0..3 {
            let got = w.gate.current().await.unwrap();
            assert_eq!(got.version, SettingsVersion("1".into()));
        }
        assert_eq!(w.gate.rejected(), Some((SettingsVersion("2".into()), 1)));
        let rejected: Vec<_> = kinds(&w)
            .await
            .into_iter()
            .filter(|k| matches!(k, EventKind::ConfigRejected { .. }))
            .collect();
        assert_eq!(
            rejected,
            [EventKind::ConfigRejected {
                version: SettingsVersion("2".into()),
                problems: 1
            }]
        );
        // The version in force did not change.
        let applied = w.gate.applied().borrow().clone().unwrap();
        assert_eq!(applied.settings.version, SettingsVersion("1".into()));

        w.config.set(valid());
        let got = w.gate.current().await.unwrap();
        assert_eq!(got.version, SettingsVersion("3".into()));
        assert_eq!(w.gate.rejected(), None);
    }

    #[tokio::test]
    async fn a_first_version_that_is_invalid_is_an_error() {
        let w = world();
        w.config.set(invalid());
        let err = w.gate.current().await.unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Invalid);
        assert!(w.gate.applied().borrow().is_none());
        // Asking again is the same answer, without a second notice.
        w.gate.current().await.unwrap_err();
        assert_eq!(kinds(&w).await.len(), 1);
    }

    #[tokio::test]
    async fn a_mapping_problem_is_confined_to_its_type() {
        let w = world();
        let mut s = valid();
        s.mappings
            .get_mut(&EntityType::Customer)
            .unwrap()
            .columns
            .push(ColumnMap {
                path: "no_such_field".into(),
                column: "nope".into(),
                ty: ColumnType::Text,
            });
        w.config.set(s);
        let got = w.gate.current().await.unwrap();
        assert_eq!(got.version, SettingsVersion("2".into()));
        let applied = w.gate.applied().borrow().clone().unwrap();
        assert_eq!(
            applied.type_problems.keys().copied().collect::<Vec<_>>(),
            [EntityType::Customer]
        );
        assert_eq!(w.gate.rejected(), None);
    }

    #[tokio::test]
    async fn new_limits_reach_the_throttle() {
        let w = world();
        w.gate.current().await.unwrap();
        let mut fast = valid();
        fast.limits.api_rps = 1000.0;
        w.config.set(fast);
        w.gate.current().await.unwrap();

        let stripe = FakeStripe::new(AccountId("acct_p".into()));
        let live = w.throttle.stripe(Arc::new(stripe), Lane::Live);
        let start = w.clock.now();
        let task = tokio::spawn(async move {
            for i in 0..10 {
                let req = RetrieveRequest {
                    scope: Scope::Platform,
                    kind: EntityType::Customer,
                    id: format!("cus_{i}"),
                    api_version: ApiVersion("2025-01-01".into()),
                };
                // Not found is fine: the call went through the throttle.
                let _ = live.retrieve(&req).await;
            }
        });
        // The buckets fill at the new rate as time passes: at 1000/s, 20 ms is enough
        // for all ten calls, where 1/s would take about ten seconds.
        settle().await;
        w.clock.advance(Duration::from_millis(20));
        settle().await;
        assert!(task.is_finished(), "ten calls at 1000/s need 20 ms");
        task.await.unwrap();
        assert!(w.clock.now() - start <= chrono::Duration::milliseconds(20));
    }

    #[tokio::test]
    async fn a_provider_error_surfaces_and_is_recorded() {
        let w = world();
        w.config
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::Unavailable, "down"));
        let err = w.gate.current().await.unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Unavailable);
        let health = w.health.snapshot();
        assert_eq!(health.len(), 1);
        assert_eq!(health[0].task, TaskName::Settings);
        assert_eq!(health[0].consecutive_failures, 1);
        assert_eq!(health[0].restarts, 1);
    }
}
