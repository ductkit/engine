//! In-memory notification store for tests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Notify;

use super::Faults;
use crate::error::{PortError, PortErrorKind};
use crate::ids::{EntityKey, FencingToken, Seq};
use crate::ports::notify::{
    DeferReason, Notification, NotificationSink, NotificationSource, NotificationStats,
    PendingQuery,
};
use crate::rules::notify::{AckOutcome, Incoming, PendingRecord, ack, is_due, merge};
use crate::time::Timestamp;

#[derive(Default)]
struct State {
    records: HashMap<EntityKey, PendingRecord>,
    last_seq: u64,
    /// The highest token any engine-side call has presented.
    highest: Option<FencingToken>,
    heartbeats: Vec<Timestamp>,
}

impl State {
    /// Rejects a token below the highest seen; otherwise it becomes the highest.
    fn fence(&mut self, token: FencingToken) -> Result<(), PortError> {
        if self.highest.is_some_and(|h| token < h) {
            return Err(PortError::new(
                PortErrorKind::Fenced,
                format!("token {} is below the highest accepted", token.0),
            ));
        }
        self.highest = Some(token);
        Ok(())
    }

    fn due(&self, query: &PendingQuery) -> Vec<PendingRecord> {
        let mut due: Vec<_> = self
            .records
            .values()
            .filter(|r| is_due(r, query.first_pending_before, query.now))
            .cloned()
            .collect();
        due.sort_by_key(|r| (r.first_pending_at, r.seq));
        due.truncate(query.limit as usize);
        due
    }
}

/// A notification store that keeps its records in memory. Clones share state.
#[derive(Clone, Default)]
pub struct MemoryNotifications {
    faults: Faults,
    state: Arc<Mutex<State>>,
    published: Arc<Notify>,
}

impl MemoryNotifications {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn faults(&self) -> &Faults {
        &self.faults
    }
}

#[async_trait]
impl NotificationSink for MemoryNotifications {
    async fn publish(&self, items: &[Notification]) -> Result<(), PortError> {
        self.faults.check().await?;
        {
            let mut state = self.state.lock().unwrap();
            for item in items {
                state.last_seq += 1;
                let seq = Seq(state.last_seq);
                let existing = state.records.remove(&item.key);
                let record = merge(
                    existing,
                    &Incoming {
                        key: &item.key,
                        observed_at: item.observed_at,
                        delete_seen: item.delete_seen,
                    },
                    seq,
                );
                state.records.insert(item.key.clone(), record);
            }
        }
        self.published.notify_waiters();
        Ok(())
    }

    async fn heartbeat(&self, _receiver: &str, at: Timestamp) -> Result<(), PortError> {
        self.faults.check().await?;
        self.state.lock().unwrap().heartbeats.push(at);
        Ok(())
    }
}

#[async_trait]
impl NotificationSource for MemoryNotifications {
    async fn pending(&self, query: &PendingQuery) -> Result<Vec<PendingRecord>, PortError> {
        self.faults.check().await?;
        // Register for wake-ups before looking, so a publish in between is not missed.
        let mut woken = std::pin::pin!(self.published.notified());
        woken.as_mut().enable();
        let due = self.state.lock().unwrap().due(query);
        if !due.is_empty() || query.wait.is_zero() {
            return Ok(due);
        }
        // The wait only bounds a long-poll, so it uses real time.
        let _ = tokio::time::timeout(query.wait, woken).await;
        Ok(self.state.lock().unwrap().due(query))
    }

    async fn ack(&self, token: FencingToken, items: &[(EntityKey, Seq)]) -> Result<(), PortError> {
        self.faults.check().await?;
        let mut state = self.state.lock().unwrap();
        state.fence(token)?;
        for (key, acked) in items {
            let Some(record) = state.records.remove(key) else {
                continue;
            };
            if let AckOutcome::StillPending(left) = ack(record, *acked) {
                state.records.insert(key.clone(), left);
            }
        }
        Ok(())
    }

    async fn defer(
        &self,
        token: FencingToken,
        key: &EntityKey,
        until: Timestamp,
        reason: DeferReason,
    ) -> Result<(), PortError> {
        self.faults.check().await?;
        let mut state = self.state.lock().unwrap();
        state.fence(token)?;
        if let Some(r) = state.records.get_mut(key) {
            r.deferred_until = Some(until);
            match reason {
                DeferReason::Error(_) => r.attempts += 1,
                DeferReason::Recheck => r.recheck = true,
            }
        }
        Ok(())
    }

    async fn park(
        &self,
        token: FencingToken,
        key: &EntityKey,
        error: &str,
    ) -> Result<(), PortError> {
        self.faults.check().await?;
        let mut state = self.state.lock().unwrap();
        state.fence(token)?;
        if let Some(r) = state.records.get_mut(key) {
            r.parked = Some(error.to_owned());
        }
        Ok(())
    }

    async fn unpark(
        &self,
        token: FencingToken,
        keys: Option<&[EntityKey]>,
    ) -> Result<u64, PortError> {
        self.faults.check().await?;
        let mut state = self.state.lock().unwrap();
        state.fence(token)?;
        let mut changed = 0;
        for (key, r) in state.records.iter_mut() {
            if r.parked.is_some() && keys.is_none_or(|ks| ks.contains(key)) {
                r.parked = None;
                r.attempts = 0;
                changed += 1;
            }
        }
        Ok(changed)
    }

    async fn stats(&self) -> Result<NotificationStats, PortError> {
        self.faults.check().await?;
        let state = self.state.lock().unwrap();
        let unparked = || state.records.values().filter(|r| r.parked.is_none());
        Ok(NotificationStats {
            pending: unparked().count() as u64,
            oldest_pending_at: unparked().map(|r| r.first_pending_at).min(),
            parked: state.records.len() as u64 - unparked().count() as u64,
        })
    }

    async fn longest_silence(
        &self,
        since: Timestamp,
        now: Timestamp,
    ) -> Result<Duration, PortError> {
        self.faults.check().await?;
        let state = self.state.lock().unwrap();
        let mut beats: Vec<_> = state
            .heartbeats
            .iter()
            .copied()
            .filter(|at| (since..=now).contains(at))
            .collect();
        beats.sort();
        let points = std::iter::once(since)
            .chain(beats)
            .chain(std::iter::once(now));
        let mut longest = Duration::ZERO;
        let mut previous = since;
        for at in points {
            longest = longest.max((at - previous).to_std().unwrap_or_default());
            previous = at;
        }
        Ok(longest)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::contract;
    use crate::error::PortErrorKind;
    use crate::ports::notify::{NotificationSink, NotificationSource, PendingQuery, Source};
    use crate::rules::testutil::{key, t};

    fn note(key: &EntityKey, at: Timestamp, delete_seen: bool) -> Notification {
        Notification {
            key: key.clone(),
            source: Source::Webhook,
            observed_at: at,
            delete_seen,
        }
    }

    fn due_at(at: Timestamp) -> PendingQuery {
        PendingQuery {
            first_pending_before: at,
            now: at,
            limit: 10,
            wait: Duration::ZERO,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn memory_notifications_pass_the_contract() {
        contract::notify::run(&MemoryNotifications::new(), FencingToken(1)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_contract_runs_against_a_used_store() {
        let n = MemoryNotifications::new();
        let k = key("cus_old");
        n.publish(&[note(&k, t(1), false)]).await.unwrap();
        n.park(FencingToken(7), &k, "old").await.unwrap();
        contract::notify::run(&n, FencingToken(8)).await;
        contract::notify::run(&n, FencingToken(8 + contract::notify::TOKENS_PER_RUN)).await;
    }

    #[tokio::test]
    async fn a_notification_arriving_mid_processing_survives_the_ack() {
        let n = MemoryNotifications::new();
        let k = key("cus_1");
        n.publish(&[note(&k, t(1), false)]).await.unwrap();
        let first = n.pending(&due_at(t(10))).await.unwrap().remove(0);
        n.publish(&[note(&k, t(2), true)]).await.unwrap();
        n.ack(FencingToken(1), &[(k.clone(), first.seq)])
            .await
            .unwrap();
        let again = n.pending(&due_at(t(10))).await.unwrap();
        assert_eq!(again.len(), 1);
        assert!(again[0].seq > first.seq);
        assert!(again[0].delete_seen);
        n.ack(FencingToken(1), &[(k, again[0].seq)]).await.unwrap();
        assert!(n.pending(&due_at(t(10))).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn acks_for_unknown_entities_or_future_sequences_succeed() {
        let n = MemoryNotifications::new();
        let k = key("cus_1");
        n.ack(FencingToken(1), &[(key("cus_gone"), Seq(3))])
            .await
            .unwrap();
        n.publish(&[note(&k, t(1), false)]).await.unwrap();
        n.ack(FencingToken(1), &[(k, Seq(u64::MAX))]).await.unwrap();
        assert_eq!(n.stats().await.unwrap().pending, 0);
    }

    #[tokio::test]
    async fn engine_side_writes_are_fenced_and_publish_is_not() {
        let n = MemoryNotifications::new();
        let k = key("cus_1");
        n.publish(&[note(&k, t(1), false)]).await.unwrap();
        n.park(FencingToken(5), &k, "boom").await.unwrap();
        assert_eq!(
            n.unpark(FencingToken(4), None).await.unwrap_err().kind,
            PortErrorKind::Fenced
        );
        n.publish(&[note(&k, t(2), false)]).await.unwrap(); // un-parks by merge; no token needed
        assert_eq!(n.stats().await.unwrap().parked, 0);
    }

    #[tokio::test]
    async fn the_refetch_wait_holds_back_young_records() {
        let n = MemoryNotifications::new();
        n.publish(&[note(&key("cus_1"), t(100), false)])
            .await
            .unwrap();
        let q = |before| PendingQuery {
            first_pending_before: before,
            now: t(101),
            limit: 10,
            wait: Duration::ZERO,
        };
        assert!(n.pending(&q(t(99))).await.unwrap().is_empty());
        assert_eq!(n.pending(&q(t(100))).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn pending_wakes_on_publish() {
        let n = MemoryNotifications::new();
        let n2 = n.clone();
        let waiter = tokio::spawn(async move {
            n2.pending(&PendingQuery {
                first_pending_before: t(10),
                now: t(10),
                limit: 1,
                wait: Duration::from_secs(30),
            })
            .await
            .unwrap()
        });
        tokio::task::yield_now().await;
        n.publish(&[note(&key("cus_1"), t(1), false)])
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn receiver_silence_is_the_longest_gap() {
        let n = MemoryNotifications::new();
        assert_eq!(
            n.longest_silence(t(0), t(100)).await.unwrap(),
            Duration::from_secs(100)
        );
        for (r, at) in [("a", 10), ("b", 20), ("a", 70)] {
            n.heartbeat(r, t(at)).await.unwrap();
        }
        assert_eq!(
            n.longest_silence(t(0), t(100)).await.unwrap(),
            Duration::from_secs(50)
        );
        assert_eq!(
            n.longest_silence(t(60), t(100)).await.unwrap(),
            Duration::from_secs(30)
        );
    }
}
