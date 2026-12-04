//! The status snapshot of a running `Rig`.

use std::collections::BTreeMap;

use super::*;
use crate::engine::FIRST_GENERATION;
use crate::engine::status::{STATUS_REFRESH, TypeStatus};
use crate::ports::notify::NotificationStats;
use crate::settings::SettingsVersion;

/// An instance that has synced `cus_1` and completed its first pass.
async fn synced(rig: &Rig) -> Instance {
    let engine = rig.start();
    rig.polling().await;
    rig.notify(Customer, "cus_1");
    rig.until("the row and the first pass", || {
        rig.row(Customer, "cus_1").is_some() && last_pass(&engine, Customer).is_some()
    })
    .await;
    engine
}

#[tokio::test]
async fn a_standby_snapshot() {
    let rig = Rig::new(&[Customer]);
    let a = rig.start();
    rig.polling().await;
    let b = rig.start_on(Arc::new(rig.stripe.clone()), "b");
    rig.idle(STATUS_REFRESH).await;
    let snap = b.status.snapshot();
    assert_eq!(snap.state, RunState::Standby);
    assert_eq!(snap.holder, "b");
    assert_eq!(snap.pipeline, pipeline());
    assert_eq!(snap.lease, None);
    assert_eq!(snap.paused, None);
    assert!(snap.errors.is_empty());
    assert_eq!(
        snap.notifications,
        Some(NotificationStats {
            pending: 0,
            oldest_pending_at: None,
            parked: 0
        })
    );
    b.shutdown(&rig).await;
    a.shutdown(&rig).await;
}

#[tokio::test]
async fn a_failed_stats_read_keeps_the_last_stats() {
    let rig = Rig::new(&[Customer]);
    // Someone else holds the lease: only the status task reads the store.
    ready(rig.lock.acquire(&pipeline(), "other", S(3600)))
        .unwrap()
        .unwrap();
    let engine = rig.start();
    rig.until("the stats", || {
        engine.status.snapshot().notifications.is_some()
    })
    .await;
    let before = engine.status.snapshot().notifications;
    rig.notes
        .faults()
        .fail_next(1, PortError::new(PortErrorKind::Unavailable, "down"));
    rig.idle(STATUS_REFRESH).await;
    let snap = engine.status.snapshot();
    assert_eq!(snap.state, RunState::Standby);
    assert_eq!(snap.notifications, before);
    let status = snap.tasks.iter().find(|t| t.task == TaskName::Status);
    assert!(
        status.is_some_and(|s| s.consecutive_failures == 1 && s.running),
        "{:?}",
        snap.tasks
    );
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_running_snapshot() {
    let rig = Rig::new(&[Customer]);
    let engine = synced(&rig).await;
    let snap = engine.status.snapshot();
    assert_eq!(snap.at, rig.clock.now());
    assert_eq!(snap.state, RunState::Running);
    assert_eq!(snap.lease.as_ref().map(|l| l.token), Some(FencingToken(1)));
    assert_eq!(snap.config.applied, Some(SettingsVersion("1".into())));
    assert_eq!(
        (snap.config.rejected, snap.config.rejected_problems),
        (None, 0)
    );
    let done = last_pass(&engine, Customer).unwrap();
    assert_eq!(done.reason, PassReason::Generation);
    let interval = rig.settings.schedule.sweep_interval.unwrap();
    assert_eq!(
        snap.types,
        BTreeMap::from([(
            Customer,
            TypeStatus {
                generation: FIRST_GENERATION,
                halted: false,
                pass: None,
                next_sweep_at: Some(done.started_at + interval),
                last_pass: Some(done),
            }
        )])
    );
    let v1 = snap.polling.v1.as_ref().expect("the v1 poller reported");
    let cursor = v1.cursor.expect("a cursor");
    assert_eq!(
        v1.lag_ms,
        u64::try_from((snap.at - cursor).num_milliseconds()).unwrap()
    );
    assert_eq!(snap.polling.settle_age_ms, 10_000);
    assert!(snap.target.last_write_at.is_some());
    assert!(snap.target.agents.is_empty());
    assert!(snap.stripe.last_ok_at.is_some());
    assert_eq!(snap.stripe.blocked_until, None);
    assert_eq!(snap.last_webhook_at, None);
    assert!(snap.convergence_guaranteed, "sweeps are on by default");
    assert!(snap.errors.is_empty());
    let worker = snap.tasks.iter().find(|t| t.task == TaskName::Worker);
    assert!(worker.is_some_and(|w| w.running));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_halted_snapshot_lists_the_error() {
    let rig = Rig::new(&[Customer]);
    let stripe = rig.rigged(None);
    let engine = rig.start_on(stripe.clone(), "a");
    rig.polling().await;
    stripe
        .events
        .fail_next(1, PortError::new(PortErrorKind::Unauthorized, "bad key"));
    rig.until("halted", || rig.halted()).await;
    let snap = engine.status.snapshot();
    assert_eq!(snap.state, RunState::Halted);
    let ids: Vec<&str> = snap.errors.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, ["poller_v1/unauthorized"]);
    let poller = snap.tasks.iter().find(|t| t.task == TaskName::PollerV1);
    assert!(poller.is_some_and(|p| p.last_error.is_some()));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn a_rate_limit_shows_in_stripe_stats() {
    let rig = Rig::new(&[Customer]);
    let stripe = rig.rigged(None);
    let limited = PortError::new(
        PortErrorKind::RateLimited {
            retry_after: Some(S(30)),
        },
        "slow down",
    );
    stripe.events.fail_next(1, limited);
    let engine = rig.start_on(stripe, "a");
    rig.until("rate limited", || {
        rig.count(|k| matches!(k, EventKind::RateLimited { .. })) > 0
    })
    .await;
    let snap = engine.status.snapshot();
    let limited_at = snap.stripe.last_rate_limited_at.expect("the 429 is seen");
    let until = snap.stripe.blocked_until.expect("blocked");
    assert_eq!(until, limited_at + chrono::Duration::seconds(30));
    assert!(until > snap.at);

    rig.until("a call after the block", || {
        let stats = engine.status.snapshot().stripe;
        stats.last_ok_at.is_some_and(|at| at >= until)
    })
    .await;
    let snap = engine.status.snapshot();
    assert_eq!(snap.stripe.blocked_until, None, "the block is over");
    assert_eq!(snap.stripe.last_rate_limited_at, Some(limited_at));
    engine.shutdown(&rig).await;
}

#[tokio::test]
async fn the_snapshot_serializes_without_entity_data() {
    let rig = Rig::new(&[Customer]);
    let engine = synced(&rig).await;
    let json = serde_json::to_string(&engine.status.snapshot()).unwrap();
    assert!(json.contains(r#""state":"running""#), "{json}");
    assert!(!json.contains("jo@example.com"), "{json}");
    engine.shutdown(&rig).await;
}
