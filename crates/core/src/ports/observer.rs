//! Observer port: the engine's account of what it is doing. The engine fans each
//! event out to every configured observer (`engine::Observers`): a required one must
//! accept it before the work it reports is acknowledged, a best-effort one is fed
//! through a buffer that drops and counts what it cannot keep.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::PortError;
use crate::ids::{AccountId, EntityKey, EntityType, FencingToken, Generation, PipelineId, Seq};
use crate::ports::notify::Source;
use crate::ports::target::RowOutcome;
use crate::settings::{SecretRef, SettingsVersion};
use crate::time::Timestamp;

/// Whether the engine waits for an observer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Required,
    BestEffort,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub at: Timestamp,
    pub pipeline: PipelineId,
    pub kind: EventKind,
}

/// The unit of work an entity event belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    Notification(Seq),
    /// One saved unit of a pass, the pass named by its start.
    Page {
        pass: Timestamp,
        unit: u32,
    },
}

impl Event {
    /// "{account}/{type}/{id}#n{seq}#{tag}" for a notification,
    /// "{account}/{type}/{id}#p{pass µs}.{unit}#{tag}" for a page. The same after a
    /// crash repeat.
    pub fn entity_event_id(key: &EntityKey, work: &Work, tag: &str) -> String {
        let at = match work {
            Work::Notification(seq) => format!("n{}", seq.0),
            Work::Page { pass, unit } => format!("p{}.{unit}", pass.timestamp_micros()),
        };
        format!(
            "{}/{}/{}#{at}#{tag}",
            key.account.0,
            key.kind.as_str(),
            key.id
        )
    }

    /// "{account}/{type}#p{pass µs}#{tag}": a pass's own events.
    pub fn pass_event_id(
        account: &AccountId,
        kind: EntityType,
        pass: Timestamp,
        tag: &str,
    ) -> String {
        format!(
            "{}/{}#p{}#{tag}",
            account.0,
            kind.as_str(),
            pass.timestamp_micros()
        )
    }
}

/// What happened. Carries keys and counts, never entity data.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    PipelineStarted,
    LeaseAcquired {
        token: FencingToken,
    },
    LeaseLost,
    Paused {
        /// Never contains entity data or secret values.
        reason: String,
    },
    Resumed,
    Halted {
        error_id: String,
    },
    ErrorRaised {
        error_id: String,
        component: String,
        /// Never contains entity data or secret values.
        message: String,
    },
    ErrorCleared {
        error_id: String,
    },
    TaskRestarted {
        task: String,
        restarts: u32,
    },
    ConfigApplied {
        version: SettingsVersion,
    },
    ConfigRejected {
        version: SettingsVersion,
        problems: u32,
    },
    SecretRejected {
        secret: SecretRef,
    },
    SecretRotated {
        secret: SecretRef,
    },
    NotificationReceived {
        key: EntityKey,
        source: Source,
    },
    EntityFetched {
        key: EntityKey,
        fetched_at: Timestamp,
    },
    EntityWritten {
        key: EntityKey,
        fetched_at: Timestamp,
        outcome: RowOutcome,
        generation: Generation,
    },
    EntityDeferred {
        key: EntityKey,
        attempts: u32,
    },
    EntityParked {
        key: EntityKey,
    },
    BackfillStarted {
        kind: EntityType,
        account: AccountId,
        generation: Generation,
    },
    BackfillProgressed {
        kind: EntityType,
        account: AccountId,
        rows: u64,
    },
    BackfillCompleted {
        kind: EntityType,
        account: AccountId,
        rows: u64,
    },
    SweepStarted {
        kind: EntityType,
        account: AccountId,
    },
    SweepCompleted {
        kind: EntityType,
        account: AccountId,
        rows: u64,
        leftovers: u64,
    },
    EventGapDetected {
        account: AccountId,
        stream: String,
    },
    RateLimited {
        retry_after_ms: Option<u64>,
    },
    AgentConnected {
        agent: String,
    },
    AgentDisconnected {
        agent: String,
    },
    AccountDisconnected {
        account: AccountId,
    },
}

#[async_trait]
pub trait Observer: Send + Sync {
    async fn emit(&self, events: &[Event]) -> Result<(), PortError>;
}

#[allow(dead_code)]
fn _object_safe(_: &dyn Observer) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::Generation;
    use crate::ports::target::RowOutcome;
    use crate::rules::testutil::{key, t};

    #[test]
    fn entity_event_ids_follow_the_work() {
        let k = key("cus_1");
        let w = |n| Work::Notification(Seq(n));
        let id = Event::entity_event_id(&k, &w(7), "written");
        assert_eq!(id, "acct_test/customer/cus_1#n7#written");
        assert_eq!(id, Event::entity_event_id(&k, &w(7), "written"));
        assert_ne!(id, Event::entity_event_id(&k, &w(8), "written"));
        assert_ne!(id, Event::entity_event_id(&k, &w(7), "fetched"));
    }

    #[test]
    fn page_event_ids_follow_the_unit() {
        use chrono::TimeZone;
        let pass = chrono::Utc.timestamp_opt(7, 0).unwrap();
        let k = key("cus_1");
        let w = |unit| Work::Page { pass, unit };
        let id = Event::entity_event_id(&k, &w(3), "written");
        assert_eq!(id, "acct_test/customer/cus_1#p7000000.3#written");
        assert_ne!(id, Event::entity_event_id(&k, &w(4), "written"));
        assert_eq!(
            Event::pass_event_id(&k.account, EntityType::Customer, pass, "started"),
            "acct_test/customer#p7000000#started"
        );
    }

    #[test]
    fn events_round_trip_through_serde() {
        let e = Event {
            id: "e1".into(),
            at: t(1),
            pipeline: PipelineId("p".into()),
            kind: EventKind::SecretRotated {
                secret: SecretRef("env:STRIPE_KEY".into()),
            },
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"]["type"], "secret_rotated");
        assert_eq!(serde_json::from_value::<Event>(v).unwrap(), e);
    }

    #[test]
    fn events_serialize_without_entity_data() {
        let e = EventKind::EntityWritten {
            key: key("cus_1"),
            fetched_at: t(5),
            outcome: RowOutcome::Updated,
            generation: Generation(2),
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["type"], "entity_written");
        assert_eq!(v["key"]["id"], "cus_1");
        assert_eq!(v["outcome"], "updated");
    }
}
