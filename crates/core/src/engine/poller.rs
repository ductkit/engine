//! The event poller: reads a Stripe event stream for the platform scope, publishes a
//! notification per changed entity and advances a settle-age cursor (design 9.2).
//!
//! Connected-account polling comes later (stage 9): this poller reads only the platform
//! scope, though the events it reads may name a connected account.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{SubsecRound, TimeDelta};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::engine::lease_keeper::LeaseStatus;
use crate::engine::{CALL_TIMEOUT, bounded};
use crate::error::{PortError, PortErrorKind};
use crate::ids::{AccountId, EntityKey, FencingToken, Scope};
use crate::ports::config::{ConfigProvider, VersionedSettings};
use crate::ports::datastore::{Datastore, StoreKey, StoreOp};
use crate::ports::notify::{Notification, NotificationSink, Source};
use crate::ports::stripe::{EventStream, EventsRequest, StripeApi};
use crate::registry;
use crate::rules::cursor::{SeenEvents, advance_cursor};
use crate::settings::{Schedule, Settings};
use crate::state::keys;
use crate::time::{Clock, Timestamp};

/// How long Stripe keeps events.
pub const EVENT_RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);

/// Pages one poll may read before it gives up.
pub const MAX_PAGES_PER_POLL: u32 = 1000;

/// Events per page.
const PAGE_LIMIT: u32 = 100;

/// Stored at `keys::event_cursor(scope, stream)` as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CursorRecord {
    pub created: Option<Timestamp>,
    pub polled_at: Timestamp,
}

/// Stored at `keys::gap_report(scope)` as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GapReport {
    pub detected_at: Timestamp,
    pub last_polled_at: Timestamp,
    pub stream: EventStream,
}

/// What one poll did.
#[derive(Debug, Clone, PartialEq)]
pub struct PollReport {
    pub published: usize,
    pub cursor: Option<Timestamp>,
    pub gap: bool,
}

/// Polls one event stream of the platform scope.
pub struct EventPoller {
    stream: EventStream,
    platform: AccountId,
    stripe: Arc<dyn StripeApi>,
    sink: Arc<dyn NotificationSink>,
    store: Arc<dyn Datastore>,
    clock: Arc<dyn Clock>,
    /// Events already published by this process.
    seen: SeenEvents,
}

impl EventPoller {
    pub fn new(
        stream: EventStream,
        platform: AccountId,
        stripe: Arc<dyn StripeApi>,
        sink: Arc<dyn NotificationSink>,
        store: Arc<dyn Datastore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            stream,
            platform,
            stripe,
            sink,
            store,
            clock,
            seen: SeenEvents::default(),
        }
    }

    fn scope(&self) -> Scope {
        Scope::Platform
    }

    fn source(&self) -> Source {
        match self.stream {
            EventStream::V1 => Source::PollV1,
            EventStream::V2 => Source::PollV2,
        }
    }

    /// One datastore or notification call, bounded by `CALL_TIMEOUT`. Stripe calls are
    /// bounded by the caller's `StripeApi` (`bounded_stripe`, under the throttle).
    async fn bounded<T>(
        &self,
        what: &str,
        call: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        bounded(&*self.clock, CALL_TIMEOUT, what, call).await
    }

    /// One poll of the platform scope. `None` token: does nothing and returns `Ok(None)`.
    /// Each datastore and publish call it makes is bounded by `CALL_TIMEOUT`; a timeout
    /// ends the poll with a transient `Timeout` error, before the cursor moves. The
    /// Stripe calls are as bounded as the `StripeApi` it was given.
    pub async fn poll_once(
        &mut self,
        token: Option<FencingToken>,
        settings: &Settings,
    ) -> Result<Option<PollReport>, PortError> {
        let Some(token) = token else {
            return Ok(None);
        };
        let now = self.clock.now();
        let scope = self.scope();
        let cursor_key = keys::event_cursor(&scope, self.stream);
        // Whole seconds, the coarsest stream precision: v1 reads `created[gte]` floored
        // to the second, so a sub-second cursor would re-read events that `seen.prune`
        // then drops as older than it, and republish them on every poll.
        let fresh = CursorRecord {
            created: Some(now.trunc_subsecs(0)),
            polled_at: now,
        };

        let read = read_json::<CursorRecord>(&*self.store, &cursor_key);
        let Some(cursor) = self.bounded("cursor read", read).await? else {
            // Events from before the first start are the first backfill's.
            let ops = [put_json(cursor_key, &fresh)];
            self.bounded("cursor write", self.store.write(token, &ops))
                .await?;
            return Ok(Some(PollReport {
                published: 0,
                cursor: fresh.created,
                gap: false,
            }));
        };

        let gap_after = settings
            .thresholds
            .offline_backfill_after
            .min(EVENT_RETENTION);
        let gap_after = TimeDelta::from_std(gap_after).unwrap_or(TimeDelta::MAX);
        if now.signed_duration_since(cursor.polled_at) > gap_after {
            let report = GapReport {
                detected_at: now,
                last_polled_at: cursor.polled_at,
                stream: self.stream,
            };
            let ops = [
                put_json(keys::gap_report(&scope), &report),
                put_json(cursor_key, &fresh),
            ];
            self.bounded("gap report write", self.store.write(token, &ops))
                .await?;
            self.seen = SeenEvents::default();
            return Ok(Some(PollReport {
                published: 0,
                cursor: fresh.created,
                gap: true,
            }));
        }

        // Whole seconds, as for a fresh cursor: a stored one may be finer.
        let since = cursor.created.map(|c| c.trunc_subsecs(0));
        let mut created = Vec::new();
        let mut published = 0;
        let mut page_cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let request = EventsRequest {
                scope: scope.clone(),
                stream: self.stream,
                created_gte: since,
                cursor: page_cursor.clone(),
                limit: PAGE_LIMIT,
            };
            let page = self.stripe.events(&request).await?;
            pages += 1;
            created.extend(page.events.iter().map(|h| h.created));

            let mut batch: Vec<Notification> = Vec::new();
            let mut batch_events: Vec<(&str, Timestamp)> = Vec::new();
            for hint in &page.events {
                let Some(kind) = registry::by_object(&hint.object) else {
                    continue;
                };
                if !settings.mappings.contains_key(&kind)
                    || self.seen.contains(&hint.event_id)
                    || batch_events.iter().any(|(id, _)| *id == hint.event_id)
                {
                    continue;
                }
                batch_events.push((&hint.event_id, hint.created));
                batch.push(Notification {
                    key: EntityKey {
                        account: hint
                            .account
                            .clone()
                            .unwrap_or_else(|| self.platform.clone()),
                        kind,
                        id: hint.object_id.clone(),
                    },
                    source: self.source(),
                    observed_at: hint.created,
                    delete_seen: registry::is_delete_event(kind, &hint.event_type),
                });
            }
            if !batch.is_empty() {
                self.bounded("publish", self.sink.publish(&batch)).await?;
                // Marked only once published, so a failed publish is retried.
                for (id, at) in batch_events {
                    self.seen.insert(id, at);
                }
                published += batch.len();
            }

            match page.next_cursor {
                Some(next)
                    if page_cursor.as_ref() == Some(&next) || pages >= MAX_PAGES_PER_POLL =>
                {
                    return Err(PortError::new(
                        PortErrorKind::Unavailable,
                        "event list did not advance",
                    ));
                }
                Some(next) => page_cursor = Some(next),
                None => break,
            }
        }

        // Rule 6: the cursor moves only after every publish.
        let new = advance_cursor(since, &created, now, settings.schedule.settle_age);
        let record = CursorRecord {
            created: new,
            polled_at: now,
        };
        // `token` was read at poll start, and the poll may outlast the lease deadline.
        // That is safe: the datastore fences the write once another instance has
        // acquired with a higher token, and a write that lands late never skips events,
        // since (rule 6) it only moves the cursor to settled, already-published events.
        let ops = [put_json(cursor_key, &record)];
        self.bounded("cursor write", self.store.write(token, &ops))
            .await?;
        if let Some(new) = new {
            self.seen.prune(new);
        }
        Ok(Some(PollReport {
            published,
            cursor: new,
            gap: false,
        }))
    }

    /// Sleeps `settings.schedule.poll_interval` between polls; takes the token from the
    /// lease status at each poll; stops on shutdown or a `Fenced` error.
    ///
    /// Any other error ends only that poll: the next one comes after the interval. A
    /// poll is cancelled by shutdown; that is safe, since the cursor moves in one write
    /// after the publishes and a repeated publish is harmless.
    pub async fn run(
        mut self,
        lease: watch::Receiver<LeaseStatus>,
        settings: Arc<dyn ConfigProvider>,
        shutdown: impl Future<Output = ()> + Send,
    ) -> Result<(), PortError> {
        tokio::pin!(shutdown);
        let mut last: Option<Arc<VersionedSettings>> = None;
        loop {
            let read = tokio::select! {
                biased;
                _ = &mut shutdown => return Ok(()),
                read = settings.current() => read,
            };
            // Unreadable settings: keep polling under the last ones read.
            if let Ok(current) = read {
                last = Some(current);
            }
            let interval = match &last {
                Some(current) => {
                    // Read the token right before the work, never cached across polls.
                    let token = lease.borrow().token_at(self.clock.now());
                    let polled = tokio::select! {
                        biased;
                        _ = &mut shutdown => return Ok(()),
                        polled = self.poll_once(token, &current.settings) => polled,
                    };
                    // Other errors are retried after the interval; reporting them
                    // comes with the observer wiring.
                    if let Err(e) = polled
                        && e.kind == PortErrorKind::Fenced
                    {
                        return Err(e);
                    }
                    current.settings.schedule.poll_interval
                }
                None => Schedule::default().poll_interval,
            };
            tokio::select! {
                biased;
                _ = &mut shutdown => return Ok(()),
                _ = self.clock.sleep(interval) => {}
            }
        }
    }
}

async fn read_json<T: DeserializeOwned>(
    store: &dyn Datastore,
    key: &StoreKey,
) -> Result<Option<T>, PortError> {
    let Some(bytes) = store.get(std::slice::from_ref(key)).await?.pop().flatten() else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|e| {
        PortError::new(
            PortErrorKind::Invalid,
            format!("{} does not hold a valid record: {e}", key.0),
        )
    })
}

fn put_json(key: StoreKey, value: &impl Serialize) -> StoreOp {
    StoreOp::Put {
        key,
        value: serde_json::to_vec(value).expect("a record serializes"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::testutil::finish;
    use crate::engine::{CALL_TIMEOUT, Lane, Throttle, bounded_stripe};
    use crate::error::PortErrorKind;
    use crate::fakes::settings::with_mappings;
    use crate::fakes::{FakeClock, FakeStripe, MemoryDatastore, MemoryNotifications, StaticConfig};
    use crate::ids::{EntityKey, EntityType, PipelineId, Scope};
    use crate::ports::datastore::StoreOp;
    use crate::ports::lock::Lease;
    use crate::ports::notify::{NotificationSource, PendingQuery, Source};
    use crate::ports::stripe::{
        EventHint, EventPage, ListRequest, Page, RetrieveRequest, Retrieved,
    };
    use crate::rules::notify::PendingRecord;
    use crate::rules::testutil::t;
    use crate::state::keys;
    use std::sync::atomic::Ordering;

    const S: fn(u64) -> Duration = Duration::from_secs;
    const TOKEN: FencingToken = FencingToken(1);

    fn platform() -> AccountId {
        AccountId("acct_platform".into())
    }

    fn settings() -> Settings {
        with_mappings(&[EntityType::Customer, EntityType::Invoice])
    }

    fn hint(event_id: &str, event_type: &str, object_id: &str, created: Timestamp) -> EventHint {
        let object = match event_type.rsplit_once('.') {
            Some((object, _)) => object.strip_prefix("v1.").unwrap_or(object),
            None => event_type,
        };
        EventHint {
            event_id: event_id.into(),
            created,
            event_type: event_type.into(),
            object: object.into(),
            object_id: object_id.into(),
            account: None,
        }
    }

    fn platform_key(kind: EntityType, id: &str) -> EntityKey {
        EntityKey {
            account: platform(),
            kind,
            id: id.into(),
        }
    }

    struct World {
        clock: FakeClock,
        stripe: FakeStripe,
        notifications: MemoryNotifications,
        store: MemoryDatastore,
    }

    impl World {
        /// The clock starts at `t(start)`.
        fn new(start: i64) -> Self {
            Self {
                clock: FakeClock::new(t(start)),
                stripe: FakeStripe::new(platform()),
                notifications: MemoryNotifications::new(),
                store: MemoryDatastore::new(),
            }
        }

        fn poller(&self, stream: EventStream) -> EventPoller {
            self.poller_on(stream, Arc::new(self.stripe.clone()))
        }

        /// A poller on `stripe`, bounded by `CALL_TIMEOUT` as the engine wires it.
        fn poller_on(&self, stream: EventStream, stripe: Arc<dyn StripeApi>) -> EventPoller {
            EventPoller::new(
                stream,
                platform(),
                bounded_stripe(stripe, Arc::new(self.clock.clone()), CALL_TIMEOUT),
                Arc::new(self.notifications.clone()),
                Arc::new(self.store.clone()),
                Arc::new(self.clock.clone()),
            )
        }

        fn push(&self, hint: EventHint) {
            self.stripe
                .push_event(&Scope::Platform, EventStream::V1, hint);
        }

        /// Moves the clock to `t(seconds)`.
        fn at(&self, seconds: i64) {
            let now = self.clock.now();
            let target = t(seconds);
            assert!(target >= now, "the clock never goes back");
            self.clock.advance((target - now).to_std().unwrap());
        }

        async fn cursor(&self, stream: EventStream) -> Option<CursorRecord> {
            self.store
                .get(&[keys::event_cursor(&Scope::Platform, stream)])
                .await
                .unwrap()[0]
                .as_ref()
                .map(|v| serde_json::from_slice(v).unwrap())
        }

        async fn gap(&self) -> Option<GapReport> {
            self.store
                .get(&[keys::gap_report(&Scope::Platform)])
                .await
                .unwrap()[0]
                .as_ref()
                .map(|v| serde_json::from_slice(v).unwrap())
        }

        async fn put_cursor(&self, record: &CursorRecord) {
            self.store
                .write(
                    TOKEN,
                    &[StoreOp::Put {
                        key: keys::event_cursor(&Scope::Platform, EventStream::V1),
                        value: serde_json::to_vec(record).unwrap(),
                    }],
                )
                .await
                .unwrap();
        }

        async fn pending(&self) -> Vec<PendingRecord> {
            let mut records = self
                .notifications
                .pending(&PendingQuery {
                    first_pending_before: t(1_000_000_000),
                    now: self.clock.now(),
                    limit: 1000,
                    wait: Duration::ZERO,
                    exclude_kinds: vec![],
                    exclude_accounts: vec![],
                    exclude_keys: vec![],
                })
                .await
                .unwrap()
                .records;
            records.sort_by(|a, b| a.key.id.cmp(&b.key.id));
            records
        }

        async fn pending_keys(&self) -> Vec<EntityKey> {
            self.pending().await.into_iter().map(|r| r.key).collect()
        }
    }

    async fn poll(p: &mut EventPoller, settings: &Settings) -> PollReport {
        p.poll_once(Some(TOKEN), settings).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn the_first_poll_starts_the_cursor_at_now() {
        let w = World::new(100);
        w.push(hint("evt_old", "customer.updated", "cus_1", t(50)));
        let mut p = w.poller(EventStream::V1);
        let report = poll(&mut p, &settings()).await;
        assert_eq!(
            report,
            PollReport {
                published: 0,
                cursor: Some(t(100)),
                gap: false
            }
        );
        assert_eq!(
            w.cursor(EventStream::V1).await,
            Some(CursorRecord {
                created: Some(t(100)),
                polled_at: t(100)
            })
        );
        assert!(w.pending().await.is_empty());
        assert!(
            w.stripe.requests().is_empty(),
            "the first poll reads no events"
        );
    }

    #[tokio::test]
    async fn events_become_notifications_for_mapped_types() {
        let w = World::new(0);
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &settings()).await;
        w.push(hint("evt_1", "customer.updated", "cus_1", t(5)));
        w.push(hint("evt_2", "invoice.paid", "in_1", t(6)));
        w.push(hint("evt_3", "payment_intent.created", "pi_1", t(7)));
        w.at(20);
        let report = poll(&mut p, &settings()).await;
        assert_eq!(report.published, 2);
        let pending = w.pending().await;
        assert_eq!(
            pending.iter().map(|r| r.key.clone()).collect::<Vec<_>>(),
            [
                platform_key(EntityType::Customer, "cus_1"),
                platform_key(EntityType::Invoice, "in_1"),
            ]
        );
        assert_eq!(pending[0].first_pending_at, t(5));
        assert_eq!(pending[1].first_pending_at, t(6));
        assert!(pending.iter().all(|r| !r.delete_seen));
        // The unmapped event still counts for the cursor.
        assert_eq!(report.cursor, Some(t(7)));
    }

    #[tokio::test]
    async fn the_source_is_poll_v1_and_observed_at_is_the_event_created() {
        // `PendingRecord` does not keep the source; check it through a recording sink.
        let w = World::new(0);
        let sink = Arc::new(RecordingSink::default());
        let mut p = EventPoller::new(
            EventStream::V1,
            platform(),
            Arc::new(w.stripe.clone()),
            sink.clone(),
            Arc::new(w.store.clone()),
            Arc::new(w.clock.clone()),
        );
        poll(&mut p, &settings()).await;
        w.push(hint("evt_1", "customer.updated", "cus_1", t(5)));
        w.at(20);
        poll(&mut p, &settings()).await;
        let batches = sink.batches();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 1);
        let n = &batches[0][0];
        assert_eq!(n.source, Source::PollV1);
        assert_eq!(n.observed_at, t(5));
        assert!(!n.delete_seen);
    }

    #[tokio::test]
    async fn a_connected_accounts_event_keeps_its_account() {
        let w = World::new(0);
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &settings()).await;
        let acct = AccountId("acct_c".into());
        w.push(EventHint {
            account: Some(acct.clone()),
            ..hint("evt_1", "customer.updated", "cus_1", t(5))
        });
        w.at(20);
        poll(&mut p, &settings()).await;
        assert_eq!(
            w.pending_keys().await,
            [EntityKey {
                account: acct,
                kind: EntityType::Customer,
                id: "cus_1".into()
            }]
        );
    }

    #[tokio::test]
    async fn a_delete_event_sets_delete_seen() {
        let w = World::new(0);
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &settings()).await;
        w.push(hint("evt_1", "customer.deleted", "cus_1", t(5)));
        w.at(20);
        poll(&mut p, &settings()).await;
        let pending = w.pending().await;
        assert_eq!(pending.len(), 1);
        assert!(pending[0].delete_seen);
    }

    #[tokio::test]
    async fn the_cursor_waits_for_the_settle_age() {
        let w = World::new(0);
        let s = settings();
        assert_eq!(s.schedule.settle_age, S(10));
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &s).await;
        w.at(30);
        w.push(hint("evt_old", "customer.updated", "cus_old", t(10)));
        w.push(hint("evt_young", "customer.updated", "cus_young", t(28)));
        let report = poll(&mut p, &s).await;
        assert_eq!(report.published, 2, "the young event is published at once");
        assert_eq!(report.cursor, Some(t(10)));
        assert_eq!(
            w.cursor(EventStream::V1).await,
            Some(CursorRecord {
                created: Some(t(10)),
                polled_at: t(30)
            })
        );
        w.at(31);
        let report = poll(&mut p, &s).await;
        assert_eq!(report.published, 0, "nothing is published twice");
        assert_eq!(report.cursor, Some(t(10)));
        w.at(40);
        let report = poll(&mut p, &s).await;
        assert_eq!(report.published, 0);
        assert_eq!(report.cursor, Some(t(28)), "the young event has settled");
    }

    #[tokio::test]
    async fn a_late_visible_event_is_still_published() {
        let w = World::new(90);
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &settings()).await;
        w.push(hint("evt_100", "customer.updated", "cus_100", t(100)));
        w.at(101);
        let report = poll(&mut p, &settings()).await;
        assert_eq!(report.published, 1);
        let cursor = report.cursor.unwrap();
        assert!(cursor <= t(95), "the cursor has not passed 95: {cursor}");

        // Created before the event already seen, visible only now.
        w.push(hint("evt_95", "customer.updated", "cus_95", t(95)));
        w.at(102);
        let report = poll(&mut p, &settings()).await;
        assert_eq!(report.published, 1);
        assert_eq!(
            w.pending_keys().await,
            [
                platform_key(EntityType::Customer, "cus_100"),
                platform_key(EntityType::Customer, "cus_95"),
            ]
        );
        assert!(report.cursor.unwrap() <= t(95));
    }

    #[tokio::test]
    async fn a_restart_republishes_unsettled_events() {
        let w = World::new(0);
        let mut first = w.poller(EventStream::V1);
        poll(&mut first, &settings()).await;
        w.push(hint("evt_young", "customer.updated", "cus_1", t(25)));
        w.at(30);
        assert_eq!(poll(&mut first, &settings()).await.published, 1);
        assert_eq!(poll(&mut first, &settings()).await.published, 0);
        drop(first);

        // A new process on the same store: the event is still ahead of the cursor.
        let mut second = w.poller(EventStream::V1);
        w.at(31);
        assert_eq!(poll(&mut second, &settings()).await.published, 1);
        assert_eq!(poll(&mut second, &settings()).await.published, 0);
        let pending = w.pending().await;
        assert_eq!(pending.len(), 1);
    }

    #[tokio::test]
    async fn one_event_on_two_pages_is_published_once() {
        let w = World::new(0);
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &settings()).await;
        // Newest first: evt_000 .. evt_099, then evt_099 again (the first on page 2),
        // then evt_100.
        for i in 0..=100i64 {
            w.push(hint(
                &format!("evt_{i:03}"),
                "customer.updated",
                &format!("cus_{i:03}"),
                t(500 - i),
            ));
        }
        w.push(hint("evt_099", "customer.updated", "cus_099", t(401)));
        w.at(1000);
        let report = poll(&mut p, &settings()).await;
        assert_eq!(w.stripe.requests().len(), 2, "two pages");
        assert_eq!(report.published, 101);
        assert_eq!(w.pending().await.len(), 101);
        assert_eq!(report.cursor, Some(t(500)));
    }

    #[tokio::test]
    async fn a_lost_lease_does_not_move_the_cursor() {
        let w = World::new(0);
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &settings()).await;
        let before = w.cursor(EventStream::V1).await;
        // Another instance took over with a higher token.
        w.store.write(FencingToken(2), &[]).await.unwrap();
        w.push(hint("evt_1", "customer.updated", "cus_1", t(5)));
        w.at(20);
        let err = p.poll_once(Some(TOKEN), &settings()).await.unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Fenced);
        assert_eq!(w.cursor(EventStream::V1).await, before);
        assert_eq!(
            w.pending_keys().await,
            [platform_key(EntityType::Customer, "cus_1")],
            "what was published before the write stays"
        );
    }

    #[tokio::test]
    async fn no_token_no_work() {
        let w = World::new(0);
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &settings()).await;
        w.push(hint("evt_1", "customer.updated", "cus_1", t(5)));
        w.at(20);
        let calls = w.store.faults().calls();
        assert_eq!(p.poll_once(None, &settings()).await.unwrap(), None);
        assert!(w.stripe.requests().is_empty());
        assert_eq!(w.store.faults().calls(), calls, "not even a read");
        assert!(w.pending().await.is_empty());
    }

    #[tokio::test]
    async fn an_old_cursor_is_a_gap() {
        let s = settings();
        let start = 100 * 24 * 3600;
        let w = World::new(start);
        let behind = s.thresholds.offline_backfill_after + S(1);
        let polled_at = t(start) - chrono::Duration::from_std(behind).unwrap();
        w.put_cursor(&CursorRecord {
            created: Some(polled_at),
            polled_at,
        })
        .await;
        w.push(hint(
            "evt_1",
            "customer.updated",
            "cus_1",
            polled_at + chrono::Duration::seconds(5),
        ));
        let mut p = w.poller(EventStream::V1);
        let report = poll(&mut p, &s).await;
        assert_eq!(
            report,
            PollReport {
                published: 0,
                cursor: Some(t(start)),
                gap: true
            }
        );
        assert_eq!(
            w.gap().await,
            Some(GapReport {
                detected_at: t(start),
                last_polled_at: polled_at,
                stream: EventStream::V1
            })
        );
        assert_eq!(
            w.cursor(EventStream::V1).await,
            Some(CursorRecord {
                created: Some(t(start)),
                polled_at: t(start)
            })
        );
        assert!(w.pending().await.is_empty());
        assert!(w.stripe.requests().is_empty());
    }

    #[tokio::test]
    async fn a_cursor_exactly_at_the_threshold_is_not_a_gap() {
        let s = settings();
        let start = 100 * 24 * 3600;
        let w = World::new(start);
        let polled_at =
            t(start) - chrono::Duration::from_std(s.thresholds.offline_backfill_after).unwrap();
        w.put_cursor(&CursorRecord {
            created: Some(polled_at),
            polled_at,
        })
        .await;
        let mut p = w.poller(EventStream::V1);
        assert!(!poll(&mut p, &s).await.gap);
        assert_eq!(w.gap().await, None);
    }

    #[tokio::test]
    async fn retention_caps_the_gap_threshold() {
        let mut s = settings();
        s.thresholds.offline_backfill_after = EVENT_RETENTION * 2;
        let start = 100 * 24 * 3600;
        let w = World::new(start);
        let polled_at = t(start) - chrono::Duration::from_std(EVENT_RETENTION + S(1)).unwrap();
        w.put_cursor(&CursorRecord {
            created: Some(polled_at),
            polled_at,
        })
        .await;
        let mut p = w.poller(EventStream::V1);
        assert!(poll(&mut p, &s).await.gap);
    }

    #[tokio::test]
    async fn v2_events_use_the_v2_source() {
        let w = World::new(0);
        let sink = Arc::new(RecordingSink::default());
        let mut p = EventPoller::new(
            EventStream::V2,
            platform(),
            Arc::new(w.stripe.clone()),
            sink.clone(),
            Arc::new(w.store.clone()),
            Arc::new(w.clock.clone()),
        );
        poll(&mut p, &settings()).await;
        w.stripe.push_event(
            &Scope::Platform,
            EventStream::V2,
            hint("evt_1", "v1.customer.updated", "cus_1", t(5)),
        );
        w.at(20);
        assert_eq!(poll(&mut p, &settings()).await.published, 1);
        assert_eq!(w.stripe.requests(), ["events v2"]);
        assert_eq!(sink.batches()[0][0].source, Source::PollV2);
        assert!(w.cursor(EventStream::V2).await.is_some());
        assert_eq!(w.cursor(EventStream::V1).await, None);
    }

    #[tokio::test]
    async fn a_failed_publish_is_retried_on_the_next_poll() {
        let w = World::new(0);
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &settings()).await;
        let before = w.cursor(EventStream::V1).await;
        w.push(hint("evt_1", "customer.updated", "cus_1", t(5)));
        w.at(20);
        w.notifications
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::Unavailable, "down"));
        let err = p.poll_once(Some(TOKEN), &settings()).await.unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Unavailable);
        assert_eq!(
            w.cursor(EventStream::V1).await,
            before,
            "no publish, no advance"
        );
        assert_eq!(poll(&mut p, &settings()).await.published, 1);
    }

    /// Reads v1 events as Stripe does: `created[gte]` is floored to whole seconds.
    struct WholeSecondStripe(FakeStripe);

    #[async_trait::async_trait]
    impl StripeApi for WholeSecondStripe {
        async fn account(&self) -> Result<AccountId, PortError> {
            self.0.account().await
        }
        async fn retrieve(
            &self,
            req: &crate::ports::stripe::RetrieveRequest,
        ) -> Result<crate::ports::stripe::Retrieved, PortError> {
            self.0.retrieve(req).await
        }
        async fn list(
            &self,
            req: &crate::ports::stripe::ListRequest,
        ) -> Result<crate::ports::stripe::Page, PortError> {
            self.0.list(req).await
        }
        async fn events(
            &self,
            req: &EventsRequest,
        ) -> Result<crate::ports::stripe::EventPage, PortError> {
            let mut req = req.clone();
            req.created_gte = req.created_gte.map(|c| c.trunc_subsecs(0));
            self.0.events(&req).await
        }
    }

    #[tokio::test]
    async fn a_sub_second_first_poll_does_not_republish_its_seconds_events() {
        let w = World::new(100);
        w.clock.advance(Duration::from_millis(500));
        let mut p = EventPoller::new(
            EventStream::V1,
            platform(),
            Arc::new(WholeSecondStripe(w.stripe.clone())),
            Arc::new(w.notifications.clone()),
            Arc::new(w.store.clone()),
            Arc::new(w.clock.clone()),
        );
        poll(&mut p, &settings()).await;
        // Same second as the first poll, created before it: v1 re-reads it.
        w.push(hint("evt_1", "customer.updated", "cus_1", t(100)));
        w.at(101);
        let published: Vec<usize> = [
            poll(&mut p, &settings()).await.published,
            poll(&mut p, &settings()).await.published,
            poll(&mut p, &settings()).await.published,
        ]
        .into();
        assert!(
            published[1..].iter().all(|n| *n == 0),
            "nothing is published twice: {published:?}"
        );
    }

    /// A sink that keeps every batch as given.
    #[derive(Default)]
    struct RecordingSink(std::sync::Mutex<Vec<Vec<crate::ports::notify::Notification>>>);

    impl RecordingSink {
        fn batches(&self) -> Vec<Vec<crate::ports::notify::Notification>> {
            self.0.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl NotificationSink for RecordingSink {
        async fn publish(
            &self,
            items: &[crate::ports::notify::Notification],
        ) -> Result<(), PortError> {
            self.0.lock().unwrap().push(items.to_vec());
            Ok(())
        }

        async fn heartbeat(&self, _receiver: &str, _at: Timestamp) -> Result<(), PortError> {
            Ok(())
        }
    }

    // ---- run ----

    fn held(token: FencingToken) -> LeaseStatus {
        LeaseStatus::Held {
            lease: Lease {
                pipeline: PipelineId("p".into()),
                holder: "a".into(),
                token,
                acquired_at: t(0),
                expires_at: t(1_000_000),
                previous_released_cleanly: true,
            },
            writable_from: t(0),
            deadline: t(1_000_000),
        }
    }

    /// Advance the clock a second at a time, letting the poller task run, until `done`.
    async fn advance_until(clock: &FakeClock, done: impl Fn() -> bool) {
        for _ in 0..1000 {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            if done() {
                return;
            }
            clock.advance(S(1));
        }
        panic!("condition never held");
    }

    fn cursor_written(store: &MemoryDatastore) -> bool {
        let store = store.clone();
        futures_now(async move {
            store
                .get(&[keys::event_cursor(&Scope::Platform, EventStream::V1)])
                .await
                .unwrap()[0]
                .is_some()
        })
    }

    /// Runs a future that never waits (the in-memory fakes do not).
    fn futures_now<T>(f: impl Future<Output = T>) -> T {
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        let mut f = std::pin::pin!(f);
        match f.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(v) => v,
            std::task::Poll::Pending => panic!("the fake waited"),
        }
    }

    #[tokio::test]
    async fn run_polls_each_interval_and_stops_on_shutdown() {
        let w = World::new(0);
        let config = StaticConfig::new(settings());
        let (_lease_tx, lease_rx) = watch::channel(held(TOKEN));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(w.poller(EventStream::V1).run(
            lease_rx,
            Arc::new(config.clone()),
            async move {
                let _ = stopped.await;
            },
        ));
        advance_until(&w.clock, || cursor_written(&w.store)).await;
        w.push(hint("evt_1", "customer.updated", "cus_1", w.clock.now()));
        let n = w.notifications.clone();
        advance_until(&w.clock, || futures_now(n.stats()).unwrap().pending == 1).await;
        assert!(config.fetches() >= 2, "settings are read on every poll");
        stop.send(()).unwrap();
        assert_eq!(task.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn run_on_standby_does_nothing_until_the_lease_is_writable() {
        let w = World::new(0);
        let config = StaticConfig::new(settings());
        let (lease_tx, lease_rx) = watch::channel(LeaseStatus::Standby);
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(w.poller(EventStream::V1).run(
            lease_rx,
            Arc::new(config.clone()),
            async move {
                let _ = stopped.await;
            },
        ));
        advance_until(&w.clock, || config.fetches() >= 3).await;
        assert_eq!(w.store.faults().calls(), 0);
        assert!(w.stripe.requests().is_empty());

        // Held, but not writable until t(1000): still nothing.
        let mut not_yet = held(TOKEN);
        if let LeaseStatus::Held { writable_from, .. } = &mut not_yet {
            *writable_from = t(1000);
        }
        lease_tx.send(not_yet).unwrap();
        let fetches = config.fetches();
        advance_until(&w.clock, || config.fetches() >= fetches + 3).await;
        assert_eq!(w.store.faults().calls(), 0);

        lease_tx.send(held(TOKEN)).unwrap();
        advance_until(&w.clock, || cursor_written(&w.store)).await;
        stop.send(()).unwrap();
        assert_eq!(task.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn run_stops_on_fenced() {
        let w = World::new(0);
        w.put_cursor(&CursorRecord {
            created: Some(t(0)),
            polled_at: t(0),
        })
        .await;
        w.store.write(FencingToken(2), &[]).await.unwrap();
        let config = StaticConfig::new(settings());
        let (_lease_tx, lease_rx) = watch::channel(held(TOKEN));
        let task = tokio::spawn(w.poller(EventStream::V1).run(
            lease_rx,
            Arc::new(config),
            std::future::pending(),
        ));
        let clock = w.clock.clone();
        let result = loop {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            if task.is_finished() {
                break task.await.unwrap();
            }
            clock.advance(S(1));
        };
        assert_eq!(result.unwrap_err().kind, PortErrorKind::Fenced);
    }

    #[tokio::test]
    async fn run_keeps_going_after_an_error() {
        let w = World::new(0);
        w.put_cursor(&CursorRecord {
            created: Some(t(0)),
            polled_at: t(0),
        })
        .await;
        w.stripe
            .faults()
            .fail_next(3, PortError::new(PortErrorKind::Unavailable, "down"));
        w.push(hint("evt_1", "customer.updated", "cus_1", t(0)));
        let config = StaticConfig::new(settings());
        let (_lease_tx, lease_rx) = watch::channel(held(TOKEN));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(w.poller(EventStream::V1).run(
            lease_rx,
            Arc::new(config.clone()),
            async move {
                let _ = stopped.await;
            },
        ));
        let n = w.notifications.clone();
        advance_until(&w.clock, || futures_now(n.stats()).unwrap().pending == 1).await;
        assert!(w.stripe.faults().calls() >= 4);
        stop.send(()).unwrap();
        assert_eq!(task.await.unwrap(), Ok(()));
    }

    /// Records the events requests it is sent, and answers from `answer`.
    struct Spy {
        requests: std::sync::Mutex<Vec<EventsRequest>>,
        answer: Box<dyn Fn() -> EventPage + Send + Sync>,
    }

    #[async_trait::async_trait]
    impl StripeApi for Spy {
        async fn account(&self) -> Result<AccountId, PortError> {
            unimplemented!()
        }
        async fn retrieve(&self, _: &RetrieveRequest) -> Result<Retrieved, PortError> {
            unimplemented!()
        }
        async fn list(&self, _: &ListRequest) -> Result<Page, PortError> {
            unimplemented!()
        }
        async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
            self.requests.lock().unwrap().push(req.clone());
            Ok((self.answer)())
        }
    }

    fn spy(answer: impl Fn() -> EventPage + Send + Sync + 'static) -> Arc<Spy> {
        Arc::new(Spy {
            requests: Default::default(),
            answer: Box::new(answer),
        })
    }

    fn empty_page() -> EventPage {
        EventPage {
            events: vec![],
            next_cursor: None,
        }
    }

    #[tokio::test]
    async fn a_stored_sub_second_cursor_is_read_at_whole_seconds() {
        let w = World::new(110);
        w.put_cursor(&CursorRecord {
            created: Some(t(100) + TimeDelta::milliseconds(400)),
            polled_at: t(105),
        })
        .await;
        let spy = spy(empty_page);
        let mut p = w.poller_on(EventStream::V1, spy.clone());
        poll(&mut p, &settings()).await;
        let requests = spy.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].created_gte, Some(t(100)));
    }

    #[tokio::test]
    async fn a_list_that_does_not_advance_ends_the_poll() {
        let w = World::new(110);
        let before = CursorRecord {
            created: Some(t(100)),
            polled_at: t(105),
        };
        w.put_cursor(&before).await;
        let spy = spy(|| EventPage {
            events: vec![],
            next_cursor: Some("evt_same".into()),
        });
        let mut p = w.poller_on(EventStream::V1, spy.clone());
        let err = p.poll_once(Some(TOKEN), &settings()).await.unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Unavailable);
        assert!(err.message.contains("did not advance"), "{}", err.message);
        assert_eq!(spy.requests.lock().unwrap().len(), 2);
        assert_eq!(w.cursor(EventStream::V1).await, Some(before));
    }

    #[tokio::test]
    async fn a_list_of_endless_pages_ends_the_poll() {
        let w = World::new(110);
        w.put_cursor(&CursorRecord {
            created: Some(t(100)),
            polled_at: t(105),
        })
        .await;
        let n = std::sync::atomic::AtomicU64::new(0);
        let spy = spy(move || EventPage {
            events: vec![],
            next_cursor: Some(format!("evt_{}", n.fetch_add(1, Ordering::SeqCst))),
        });
        let mut p = w.poller_on(EventStream::V1, spy.clone());
        let err = p.poll_once(Some(TOKEN), &settings()).await.unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Unavailable);
        assert_eq!(
            spy.requests.lock().unwrap().len(),
            MAX_PAGES_PER_POLL as usize
        );
    }

    #[tokio::test]
    async fn time_in_the_throttle_does_not_count_against_the_call_bound() {
        let w = World::new(100);
        let mut limits = settings().limits;
        limits.events_rps = 0.01;
        let throttle = Throttle::new(Arc::new(w.clock.clone()), &limits);
        let stripe = throttle.stripe(
            bounded_stripe(
                Arc::new(w.stripe.clone()),
                Arc::new(w.clock.clone()),
                CALL_TIMEOUT,
            ),
            Lane::Live,
        );
        let mut p = EventPoller::new(
            EventStream::V1,
            platform(),
            stripe,
            Arc::new(w.notifications.clone()),
            Arc::new(w.store.clone()),
            Arc::new(w.clock.clone()),
        );
        poll(&mut p, &settings()).await; // starts the cursor
        poll(&mut p, &settings()).await; // takes the bucket's one token
        let start = w.clock.now();
        let s = settings();
        let task = tokio::spawn(async move { p.poll_once(Some(TOKEN), &s).await });
        let report = finish(&w.clock, task, S(200)).await;
        assert!(report.unwrap().is_some());
        assert!((w.clock.now() - start).to_std().unwrap() >= S(100));
    }

    /// A datastore whose writes never return.
    struct HungWrites(MemoryDatastore);

    #[async_trait::async_trait]
    impl Datastore for HungWrites {
        async fn get(&self, keys: &[StoreKey]) -> Result<Vec<Option<Vec<u8>>>, PortError> {
            self.0.get(keys).await
        }
        async fn scan(
            &self,
            prefix: &StoreKey,
            after: Option<&StoreKey>,
            limit: u32,
        ) -> Result<Vec<(StoreKey, Vec<u8>)>, PortError> {
            self.0.scan(prefix, after, limit).await
        }
        async fn write(&self, _: FencingToken, _: &[StoreOp]) -> Result<(), PortError> {
            std::future::pending().await
        }
    }

    /// One poll in a task while the clock is driven. Expects it to end in a `Timeout`
    /// exactly `CALL_TIMEOUT` after it began.
    async fn times_out(w: &World, mut p: EventPoller) {
        let start = w.clock.now();
        let s = settings();
        let task = tokio::spawn(async move { p.poll_once(Some(TOKEN), &s).await });
        let err = finish(&w.clock, task, S(61)).await.unwrap_err();
        assert_eq!(err.kind, PortErrorKind::Timeout);
        assert_eq!((w.clock.now() - start).to_std().unwrap(), CALL_TIMEOUT);
    }

    #[tokio::test]
    async fn a_hung_cursor_read_times_out() {
        let w = World::new(100);
        w.store.faults().hold();
        times_out(&w, w.poller(EventStream::V1)).await;
    }

    #[tokio::test]
    async fn a_hung_events_call_times_out() {
        let w = World::new(100);
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &settings()).await;
        let before = w.cursor(EventStream::V1).await;
        w.at(110);
        w.stripe.faults().hold();
        times_out(&w, p).await;
        assert_eq!(w.cursor(EventStream::V1).await, before);
    }

    #[tokio::test]
    async fn a_hung_publish_times_out_and_the_cursor_stays() {
        let w = World::new(100);
        let mut p = w.poller(EventStream::V1);
        poll(&mut p, &settings()).await;
        let before = w.cursor(EventStream::V1).await;
        w.at(130);
        w.push(hint("evt_1", "customer.updated", "cus_1", t(105)));
        w.notifications.faults().hold();
        times_out(&w, p).await;
        assert_eq!(w.cursor(EventStream::V1).await, before);
    }

    #[tokio::test]
    async fn a_hung_cursor_write_times_out() {
        let w = World::new(100);
        let mut first = w.poller(EventStream::V1);
        poll(&mut first, &settings()).await;
        w.at(110);
        let p = EventPoller::new(
            EventStream::V1,
            platform(),
            Arc::new(w.stripe.clone()),
            Arc::new(w.notifications.clone()),
            Arc::new(HungWrites(w.store.clone())),
            Arc::new(w.clock.clone()),
        );
        times_out(&w, p).await;
    }
}
