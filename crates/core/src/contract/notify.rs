//! The contract every notification store (`NotificationSink` + `NotificationSource`)
//! must pass.
//!
//! The store may be shared and non-empty: every entity ID is fresh and distinctive,
//! every timestamp lies in a per-block window, and engine-side calls use `first_token`,
//! `first_token + 1`, ... so the store may already have accepted any token below
//! `first_token`. Records of other entities are never asserted on, except that:
//!
//! - `stats` is judged by differences before and after, so the store must see no other
//!   writer while a block runs;
//! - `unpark(None)` unparks every record, other tenants' included, so this suite should
//!   not be pointed at a store whose parked records matter;
//! - the "refetch wait" and `next_due_at` blocks bound `pending` at a moment in 1970.
//!   If the store holds other records that old, `pending` returns at once or reports
//!   their due time, and those blocks FAIL;
//! - the exclusion blocks exclude whole entity types and accounts, which hides other
//!   tenants' records of them from those queries (harmless: nothing is changed).
//!
//! No two runs may use one store at the same time. Each block clears (acknowledges)
//! its own records when it ends, so a run leaves nothing pending behind.
//!
//! Requirements on a store, beyond the port's own contract:
//!
//! - timestamps round-trip at microsecond precision (the suite relies on sub-second
//!   parts to tell its records from others');
//! - `ack`, `defer` and `park` accept any `Seq` up to and including `u64::MAX` without
//!   error (the suite defers and parks with `u64::MAX` where the sequence is not the
//!   point);
//! - one run consumes at most [`TOKENS_PER_RUN`] fencing tokens, `first_token` upwards,
//!   so the next run on the same store may start at `first_token + TOKENS_PER_RUN`.
//!
//! Needs a multi-thread runtime (`#[tokio::test(flavor = "multi_thread")]`) for its
//! concurrency probes.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::TimeZone;

use super::Job;
use crate::error::{PortError, PortErrorKind};
use crate::ids::{AccountId, EntityKey, EntityType, FencingToken, Seq};
use crate::ports::notify::{
    DeferItem, DeferReason, Notification, NotificationSink, NotificationSource, ParkItem,
    PendingPage, PendingQuery, Source,
};
use crate::rules::notify::PendingRecord;
use crate::time::Timestamp;

/// The most fencing tokens one `run` consumes. Token use is deterministic, so this is
/// the measured count; re-measure it when blocks change.
pub const TOKENS_PER_RUN: u64 = 92;

/// Runs every contract block. `first_token` must be above every token the store has seen.
pub async fn run<N: NotificationSink + NotificationSource>(store: &N, first_token: FencingToken) {
    let cx = Cx::new(store, first_token);
    macro_rules! blocks {
        ($($block:ident),* $(,)?) => {$(
            $block(&cx).await;
            cx.clear().await;
        )*};
    }
    blocks!(
        publish_assigns_increasing_sequences_in_batch_order,
        publish_keeps_one_record_per_entity_and_merges,
        publish_revives_a_deferred_or_parked_record,
        pending_holds_back_young_deferred_and_parked_records,
        pending_is_oldest_first_with_ties_by_sequence,
        pending_stops_at_the_limit,
        pending_with_no_wait_returns_at_once,
        pending_waits_for_a_publish_and_looks_once_more,
        ack_clears_what_it_covers_and_keeps_newer_notifications,
        ack_of_unknown_entities_or_future_sequences_is_not_an_error,
        a_cleared_record_starts_afresh,
        defer_counts_errors_and_marks_rechecks,
        defer_and_park_yield_to_a_newer_notification,
        defer_and_park_apply_per_item_in_a_batch,
        last_error_is_recorded_and_cleared,
        pending_excludes_kinds_accounts_and_keys,
        next_due_at_is_the_earliest_waiting_record,
        park_hides_a_record_and_unpark_restores_it,
        unpark_of_every_record,
        stats_count_unparked_and_parked_records,
        a_lower_token_is_fenced_and_changes_nothing,
        a_lower_token_is_fenced_even_with_nothing_to_do,
        an_equal_token_is_accepted,
        a_higher_token_becomes_the_new_bar_for_every_engine_call,
        each_engine_call_raises_the_bar_on_its_own,
        a_rejected_call_does_not_lower_the_bar,
        publish_and_heartbeat_take_no_token,
        silence_with_no_heartbeats_is_the_whole_window,
        silence_is_the_longest_gap_between_heartbeats,
        silence_counts_only_heartbeats_inside_the_window,
        concurrent_publishes_get_distinct_sequences_and_merge,
        an_ack_never_swallows_a_newer_notification_under_races,
    );
    let used = cx.next_token.load(Ordering::Relaxed) - first_token.0;
    assert!(
        used <= TOKENS_PER_RUN,
        "the suite used {used} tokens, more than TOKENS_PER_RUN"
    );
}

/// Every record that is not parked, however young, and not deferred beyond year 2190.
const FAR_SECS: i64 = 6_900_000_000;
const ALL: u32 = u32::MAX;

/// Timestamps of one block: `base + s` seconds, with the run's own sub-second part, so
/// no timestamp of one block or run equals one of another.
struct Times {
    base: i64,
    nanos: u32,
}

impl Times {
    fn at(&self, s: i64) -> Timestamp {
        chrono::Utc
            .timestamp_opt(self.base + s, self.nanos)
            .unwrap()
    }
}

/// A moment in 1970: no real record is that old, so a query bounded by it finds
/// nothing but what the suite itself publishes with such a time.
fn epoch(s: i64) -> Timestamp {
    chrono::Utc.timestamp_opt(s, 0).unwrap()
}

fn far() -> Timestamp {
    chrono::Utc.timestamp_opt(FAR_SECS, 0).unwrap()
}

/// A query with the given bounds and no exclusions.
fn query(before: Timestamp, now: Timestamp, limit: u32, wait: Duration) -> PendingQuery {
    PendingQuery {
        first_pending_before: before,
        now,
        limit,
        wait,
        exclude_kinds: vec![],
        exclude_accounts: vec![],
        exclude_keys: vec![],
    }
}

struct Cx<'a, N> {
    store: &'a N,
    /// Distinctive per run, so a shared store never collides.
    tag: String,
    random: u64,
    next_token: AtomicU64,
    blocks: AtomicU64,
    entities: AtomicU64,
    /// Every key made so far and not yet cleared.
    created: Mutex<Vec<EntityKey>>,
}

impl<'a, N: NotificationSink + NotificationSource> Cx<'a, N> {
    fn new(store: &'a N, first_token: FencingToken) -> Self {
        static RUNS: AtomicU64 = AtomicU64::new(0);
        // A per-process random value, so two processes sharing a store differ too.
        let random = RandomState::new().build_hasher().finish();
        Cx {
            store,
            tag: format!(
                "contract-{random:x}-{}",
                RUNS.fetch_add(1, Ordering::Relaxed)
            ),
            random,
            next_token: AtomicU64::new(first_token.0),
            blocks: AtomicU64::new(0),
            entities: AtomicU64::new(0),
            created: Mutex::new(Vec::new()),
        }
    }

    /// The next unused token, strictly above every earlier one in this run.
    fn token(&self) -> FencingToken {
        FencingToken(self.next_token.fetch_add(1, Ordering::Relaxed))
    }

    /// A fresh entity key.
    fn key(&self) -> EntityKey {
        self.key_in(&AccountId("acct_contract".into()), EntityType::Customer)
    }

    /// A fresh entity key of the given account and type.
    fn key_in(&self, account: &AccountId, kind: EntityType) -> EntityKey {
        let key = EntityKey {
            account: account.clone(),
            kind,
            id: format!(
                "{}-{}",
                self.tag,
                self.entities.fetch_add(1, Ordering::Relaxed)
            ),
        };
        self.created.lock().unwrap().push(key.clone());
        key
    }

    /// An account of this run's own.
    fn account(&self, suffix: &str) -> AccountId {
        AccountId(format!("acct_{}_{suffix}", self.tag))
    }

    /// Acknowledges everything the suite has published so far, so that a block leaves
    /// nothing pending behind, parked records included.
    async fn clear(&self) {
        let keys: Vec<_> = std::mem::take(&mut *self.created.lock().unwrap());
        if keys.is_empty() {
            return;
        }
        let items: Vec<_> = keys.into_iter().map(|k| (k, Seq(u64::MAX))).collect();
        self.store.ack(self.token(), &items).await.unwrap();
    }

    fn keys<const M: usize>(&self) -> [EntityKey; M] {
        std::array::from_fn(|_| self.key())
    }

    /// Timestamps in a window of their own, around the year 2023.
    fn times(&self) -> Times {
        let block = self.blocks.fetch_add(1, Ordering::Relaxed) as i64;
        Times {
            base: 1_700_000_000 + block * 100_000,
            nanos: (self.random % 900_000) as u32 * 1_000 + block as u32 * 1_000,
        }
    }

    /// Timestamps in a window of their own, around the year 2100, where no real
    /// heartbeat lives.
    fn quiet_times(&self) -> Times {
        let block = self.blocks.fetch_add(1, Ordering::Relaxed) as i64;
        Times {
            base: 4_000_000_000 + (self.random % 10_000) as i64 * 100_000 + block * 1_000,
            nanos: 0,
        }
    }

    /// Publishes `items` and checks the returned sequences: one per item, strictly
    /// increasing in batch order.
    async fn publish(&self, items: &[Notification]) -> Vec<Seq> {
        let seqs = self.store.publish(items).await.unwrap();
        assert_eq!(seqs.len(), items.len(), "one sequence per item: {seqs:?}");
        assert!(
            seqs.windows(2).all(|w| w[0] < w[1]),
            "returned sequences must grow in batch order: {seqs:?}"
        );
        seqs
    }

    /// Every record visible to a query with the given bounds, whoever owns it.
    async fn due(&self, before: Timestamp, now: Timestamp) -> Vec<PendingRecord> {
        self.page(&query(before, now, ALL, Duration::ZERO))
            .await
            .records
    }

    async fn page(&self, query: &PendingQuery) -> PendingPage {
        self.store.pending(query).await.unwrap()
    }

    /// Defers one record from any sequence (`u64::MAX`, so the sequence never stops it).
    async fn defer(
        &self,
        token: FencingToken,
        key: &EntityKey,
        until: Timestamp,
        reason: DeferReason,
    ) -> Result<(), PortError> {
        let item = defer_item(key, Seq(u64::MAX), until, reason);
        self.store.defer(token, &[item]).await
    }

    /// Parks one record from any sequence.
    async fn park(
        &self,
        token: FencingToken,
        key: &EntityKey,
        error: &str,
    ) -> Result<(), PortError> {
        let item = park_item(key, Seq(u64::MAX), error);
        self.store.park(token, &[item]).await
    }

    /// The record of `key`, if it is unparked and not deferred past year 2190.
    async fn view(&self, key: &EntityKey) -> Option<PendingRecord> {
        self.due(far(), far())
            .await
            .into_iter()
            .find(|r| &r.key == key)
    }

    /// The records of `keys` among those due, in the order the store returned them.
    async fn due_of(
        &self,
        keys: &[&EntityKey],
        before: Timestamp,
        now: Timestamp,
    ) -> Vec<PendingRecord> {
        self.due(before, now)
            .await
            .into_iter()
            .filter(|r| keys.contains(&&r.key))
            .collect()
    }

    async fn is_due(&self, key: &EntityKey, before: Timestamp, now: Timestamp) -> bool {
        !self.due_of(&[key], before, now).await.is_empty()
    }

    async fn seq(&self, key: &EntityKey) -> Seq {
        self.view(key)
            .await
            .unwrap_or_else(|| panic!("{key:?} must be pending"))
            .seq
    }

    async fn ack(&self, token: FencingToken, key: &EntityKey, seq: Seq) {
        self.store.ack(token, &[(key.clone(), seq)]).await.unwrap();
    }

    async fn stats(&self) -> (u64, u64, Option<Timestamp>) {
        let s = self.store.stats().await.unwrap();
        (s.pending, s.parked, s.oldest_pending_at)
    }
}

/// A notification whose source rotates through all of them.
fn note(key: &EntityKey, at: Timestamp, delete_seen: bool) -> Notification {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let source = [
        Source::Webhook,
        Source::PollV1,
        Source::PollV2,
        Source::Control,
        Source::Confirm,
        Source::Leftover,
    ][(NEXT.fetch_add(1, Ordering::Relaxed) % 6) as usize];
    Notification {
        key: key.clone(),
        source,
        observed_at: at,
        delete_seen,
    }
}

fn error(text: &str) -> DeferReason {
    DeferReason::Error(text.into())
}

fn defer_item(key: &EntityKey, seq: Seq, until: Timestamp, reason: DeferReason) -> DeferItem {
    DeferItem {
        key: key.clone(),
        seq,
        until,
        reason,
    }
}

fn park_item(key: &EntityKey, seq: Seq, error: &str) -> ParkItem {
    ParkItem {
        key: key.clone(),
        seq,
        error: error.into(),
    }
}

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

async fn publish_assigns_increasing_sequences_in_batch_order<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, b, c, d] = cx.keys();
    let first = cx
        .publish(&[note(&a, tm.at(1), false), note(&b, tm.at(1), false)])
        .await;
    let second = cx.publish(&[note(&c, tm.at(1), false)]).await;
    let (sa, sb, sc) = (cx.seq(&a).await, cx.seq(&b).await, cx.seq(&c).await);
    assert!(
        sa < sb && sb < sc,
        "sequences must grow in batch order and across calls: {sa:?} {sb:?} {sc:?}"
    );
    assert_eq!(
        (first, second),
        (vec![sa, sb], vec![sc]),
        "publish returns the sequences of the records it produced"
    );

    // One entity twice in a batch: the record carries the later of its two sequences,
    // and the entity between them was numbered between them.
    let before = cx.seq(&c).await;
    let returned = cx
        .publish(&[
            note(&d, tm.at(2), false),
            note(&a, tm.at(2), false),
            note(&d, tm.at(3), false),
        ])
        .await;
    let (sa, sd) = (cx.seq(&a).await, cx.seq(&d).await);
    assert!(
        before < sa && sa < sd,
        "batch order decides the sequences: {before:?} {sa:?} {sd:?}"
    );
    assert!(before < returned[0], "{before:?} {returned:?}");
    assert_eq!(
        returned[1..],
        [sa, sd],
        "publish returns the sequences of the records it produced"
    );
}

async fn publish_keeps_one_record_per_entity_and_merges<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let a = cx.key();
    cx.publish(&[note(&a, tm.at(5), false)]).await;
    let first = cx.view(&a).await.unwrap();
    assert_eq!(first.first_pending_at, tm.at(5));
    assert_eq!(first.last_observed_at, tm.at(5));
    assert!(!first.delete_seen && !first.recheck);
    assert_eq!(
        (first.attempts, first.deferred_until, first.parked),
        (0, None, None)
    );

    // An older observation arriving later does not move time back; a delete is sticky.
    cx.publish(&[note(&a, tm.at(3), true)]).await;
    let second = cx.view(&a).await.unwrap();
    assert_eq!(second.last_observed_at, tm.at(5), "time never moves back");
    assert_eq!(
        second.first_pending_at,
        tm.at(5),
        "the first pending time stays"
    );
    assert!(second.delete_seen);
    assert!(second.seq > first.seq, "a publish renumbers the record");

    cx.publish(&[note(&a, tm.at(9), false)]).await;
    let third = cx.view(&a).await.unwrap();
    assert_eq!(third.last_observed_at, tm.at(9));
    assert_eq!(third.first_pending_at, tm.at(5));
    assert!(
        third.delete_seen,
        "delete_seen is not cleared by a later notification"
    );
    assert!(third.seq > second.seq);
    assert_eq!(
        cx.due_of(&[&a], far(), far()).await.len(),
        1,
        "one record per entity"
    );
}

async fn publish_revives_a_deferred_or_parked_record<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, b] = cx.keys();
    cx.publish(&[note(&a, tm.at(1), false), note(&b, tm.at(1), false)])
        .await;
    for k in [&a, &b] {
        cx.defer(cx.token(), k, tm.at(500), error("x"))
            .await
            .unwrap();
    }
    cx.park(cx.token(), &b, "boom").await.unwrap();
    assert!(
        cx.view(&b).await.is_none(),
        "a parked record is not pending"
    );

    cx.publish(&[note(&a, tm.at(2), false), note(&b, tm.at(2), false)])
        .await;
    for k in [&a, &b] {
        let r = cx
            .view(k)
            .await
            .expect("a new notification un-parks the record");
        assert_eq!(r.parked, None);
        assert_eq!(
            r.deferred_until, None,
            "a new notification ends the deferral"
        );
        assert_eq!(r.attempts, 1, "the attempts so far are kept");
        assert!(cx.is_due(k, tm.at(1), tm.at(2)).await);
    }
}

async fn pending_holds_back_young_deferred_and_parked_records<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [young, deferred, parked] = cx.keys();
    cx.publish(&[note(&young, tm.at(100), false)]).await;
    assert!(
        !cx.is_due(&young, tm.at(99), tm.at(1_000)).await,
        "a record first pending after the bound is held back"
    );
    assert!(
        cx.is_due(&young, tm.at(100), tm.at(1_000)).await,
        "a record first pending exactly at the bound is due"
    );

    cx.publish(&[note(&deferred, tm.at(1), false)]).await;
    cx.defer(cx.token(), &deferred, tm.at(200), DeferReason::Recheck)
        .await
        .unwrap();
    assert!(
        !cx.is_due(&deferred, tm.at(10), tm.at(199)).await,
        "a deferred record is not due before its time"
    );
    assert!(
        cx.is_due(&deferred, tm.at(10), tm.at(200)).await,
        "a deferred record is due at its time"
    );

    cx.publish(&[note(&parked, tm.at(1), false)]).await;
    cx.park(cx.token(), &parked, "boom").await.unwrap();
    assert!(
        !cx.is_due(&parked, tm.at(10), far()).await,
        "a parked record is never due"
    );
}

async fn pending_is_oldest_first_with_ties_by_sequence<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [p1, p2, p3, p4] = cx.keys();
    cx.publish(&[note(&p1, tm.at(30), false)]).await;
    cx.publish(&[note(&p2, tm.at(10), false)]).await;
    cx.publish(&[note(&p3, tm.at(20), false)]).await;
    cx.publish(&[note(&p4, tm.at(10), false)]).await;
    let mine = cx.due_of(&[&p1, &p2, &p3, &p4], far(), far()).await;
    assert_eq!(
        mine.iter().map(|r| &r.key).collect::<Vec<_>>(),
        vec![&p2, &p4, &p3, &p1],
        "oldest first_pending_at first; a tie goes to the lower sequence"
    );
    // A tie must go by sequence, not by key: publish the larger key first.
    let mut pair: [EntityKey; 2] = cx.keys();
    pair.sort();
    let [k1, k2] = pair;
    cx.publish(&[note(&k2, tm.at(5), false)]).await;
    cx.publish(&[note(&k1, tm.at(5), false)]).await;
    assert_eq!(
        cx.due_of(&[&k1, &k2], far(), far())
            .await
            .iter()
            .map(|r| &r.key)
            .collect::<Vec<_>>(),
        vec![&k2, &k1],
        "a tie goes to the lower sequence even when its key is the larger"
    );
    let all = cx.due(far(), far()).await;
    assert!(
        all.windows(2)
            .all(|w| (w[0].first_pending_at, w[0].seq) <= (w[1].first_pending_at, w[1].seq)),
        "the whole result is ordered by first_pending_at, then sequence"
    );
}

async fn pending_stops_at_the_limit<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let keys: [EntityKey; 4] = cx.keys();
    for (i, k) in keys.iter().enumerate() {
        cx.publish(&[note(k, tm.at(i as i64), false)]).await;
    }
    let all = cx.due(far(), far()).await;
    assert!(all.len() >= 4);
    for limit in [0, 1, 3] {
        let got = cx.page(&query(far(), far(), limit, Duration::ZERO)).await;
        assert_eq!(
            got.records,
            all[..limit as usize],
            "a limit of {limit} returns the oldest-first prefix"
        );
    }
}

async fn pending_with_no_wait_returns_at_once<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let started = Instant::now();
    let got = cx.due(epoch(100), epoch(100)).await;
    assert!(got.iter().all(|r| r.first_pending_at <= epoch(100)));
    assert!(started.elapsed() < secs(5), "a wait of zero must not wait");
}

async fn pending_waits_for_a_publish_and_looks_once_more<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [young, due] = cx.keys();
    let query = |wait| query(epoch(100), epoch(100), ALL, wait);

    // A publish ends the wait; the store looks once more with the same bounds, and the
    // record published is too young for them.
    let started = Instant::now();
    let q = query(secs(30));
    let (got, ()) = tokio::join!(cx.store.pending(&q), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cx.publish(&[note(&young, tm.at(50), false)]).await;
    });
    assert!(
        started.elapsed() < secs(10),
        "a publish must end the wait early, not leave it to run its 30 seconds"
    );
    assert!(
        got.unwrap().records.iter().all(|r| r.key != young),
        "after the wake-up the store looks once more and applies the same bounds"
    );

    // A due record published during the wait is returned.
    let started = Instant::now();
    let q = query(secs(30));
    let (got, ()) = tokio::join!(cx.store.pending(&q), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cx.publish(&[note(&due, epoch(50), false)]).await;
    });
    assert!(
        got.unwrap().records.iter().any(|r| r.key == due),
        "a record published during the wait is returned"
    );
    assert!(started.elapsed() < secs(10));
    cx.ack(cx.token(), &due, Seq(u64::MAX)).await;

    // A record already due is returned at once, without sitting out the wait.
    let [ready] = cx.keys();
    cx.publish(&[note(&ready, epoch(60), false)]).await;
    let started = Instant::now();
    let got = cx.store.pending(&query(secs(30))).await.unwrap().records;
    assert!(
        started.elapsed() < secs(5),
        "pending must not wait when something is already due"
    );
    assert!(got.iter().any(|r| r.key == ready));
    cx.ack(cx.token(), &ready, Seq(u64::MAX)).await;

    // With nothing coming, the wait is honoured and then the store answers.
    let started = Instant::now();
    cx.store
        .pending(&query(Duration::from_millis(300)))
        .await
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "with nothing due, pending waits for its `wait`"
    );
}

async fn ack_clears_what_it_covers_and_keeps_newer_notifications<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, b, c] = cx.keys();
    // `a` gets an attempt and a recheck, then a second notification during processing.
    cx.publish(&[note(&a, tm.at(1), false)]).await;
    let first = cx.seq(&a).await;
    cx.defer(cx.token(), &a, tm.at(2), error("x"))
        .await
        .unwrap();
    cx.defer(cx.token(), &a, tm.at(2), DeferReason::Recheck)
        .await
        .unwrap();
    cx.publish(&[note(&a, tm.at(7), true)]).await;
    let second = cx.seq(&a).await;
    assert!(second > first);

    cx.ack(cx.token(), &a, first).await;
    let r = cx
        .view(&a)
        .await
        .expect("an ack below the stored sequence leaves the record pending");
    assert_eq!(r.seq, second);
    assert_eq!(
        r.first_pending_at,
        tm.at(7),
        "what is left starts pending at its last observation"
    );
    assert_eq!(r.last_observed_at, tm.at(7));
    assert!(r.delete_seen, "the newer notification's delete is kept");
    assert_eq!(r.attempts, 0, "attempts restart");
    assert!(!r.recheck, "a recheck is dropped");
    assert_eq!(r.deferred_until, None);

    cx.ack(cx.token(), &a, second).await;
    assert!(cx.view(&a).await.is_none(), "an ack at the sequence clears");

    // Equal and higher sequences clear; a batch applies every item.
    cx.publish(&[note(&b, tm.at(1), false), note(&c, tm.at(1), false)])
        .await;
    let (sb, sc) = (cx.seq(&b).await, cx.seq(&c).await);
    cx.store
        .ack(
            cx.token(),
            &[(b.clone(), sb), (c.clone(), Seq(sc.0 + 1_000))],
        )
        .await
        .unwrap();
    assert!(cx.due_of(&[&b, &c], far(), far()).await.is_empty());
}

async fn ack_of_unknown_entities_or_future_sequences_is_not_an_error<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [gone, a, b] = cx.keys();
    cx.store
        .ack(cx.token(), &[(gone.clone(), Seq(3))])
        .await
        .expect("an ack of an entity with no record is Ok");
    cx.store
        .ack(cx.token(), &[(gone.clone(), Seq(u64::MAX)), (gone, Seq(0))])
        .await
        .unwrap();
    cx.publish(&[note(&a, tm.at(1), false)]).await;
    cx.ack(cx.token(), &a, Seq(u64::MAX)).await;
    assert!(
        cx.view(&a).await.is_none(),
        "a sequence above the stored one clears what is there"
    );
    // Seq(0) is below every assigned sequence: nothing is acknowledged.
    cx.publish(&[note(&b, tm.at(1), false)]).await;
    cx.ack(cx.token(), &b, Seq(0)).await;
    assert!(
        cx.view(&b).await.is_some(),
        "an ack below the sequence keeps it"
    );
}

async fn a_cleared_record_starts_afresh<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let a = cx.key();
    cx.publish(&[note(&a, tm.at(1), true)]).await;
    cx.defer(cx.token(), &a, tm.at(2), error("x"))
        .await
        .unwrap();
    let old = cx.seq(&a).await;
    cx.ack(cx.token(), &a, old).await;
    cx.publish(&[note(&a, tm.at(40), false)]).await;
    let r = cx.view(&a).await.unwrap();
    assert_eq!(
        r.first_pending_at,
        tm.at(40),
        "nothing of the cleared record survives"
    );
    assert!(!r.delete_seen);
    assert_eq!(
        (r.attempts, r.deferred_until, r.parked, r.recheck),
        (0, None, None, false)
    );
    assert!(r.seq > old);
}

async fn defer_counts_errors_and_marks_rechecks<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, other, missing] = cx.keys();
    cx.publish(&[note(&a, tm.at(1), false), note(&other, tm.at(1), false)])
        .await;
    let seq = cx.seq(&a).await;

    cx.defer(cx.token(), &a, tm.at(100), error("first"))
        .await
        .unwrap();
    cx.defer(cx.token(), &a, tm.at(200), error("second"))
        .await
        .unwrap();
    let r = cx.view(&a).await.unwrap();
    assert_eq!(r.attempts, 2, "each error adds one attempt");
    assert_eq!(
        r.deferred_until,
        Some(tm.at(200)),
        "the latest deferral wins"
    );
    assert!(!r.recheck, "an error is not a recheck");
    assert_eq!(r.seq, seq, "a deferral does not renumber the record");
    assert!(!cx.is_due(&a, tm.at(10), tm.at(199)).await);
    assert!(cx.is_due(&a, tm.at(10), tm.at(200)).await);

    cx.defer(cx.token(), &a, tm.at(300), DeferReason::Recheck)
        .await
        .unwrap();
    let r = cx.view(&a).await.unwrap();
    assert_eq!(r.attempts, 2, "a recheck is not an attempt");
    assert!(r.recheck);
    assert_eq!(r.deferred_until, Some(tm.at(300)));

    let o = cx.view(&other).await.unwrap();
    assert_eq!((o.attempts, o.deferred_until, o.recheck), (0, None, false));

    cx.defer(cx.token(), &missing, tm.at(5), error("x"))
        .await
        .expect("a deferral of a missing entity is Ok");
    cx.defer(cx.token(), &missing, tm.at(5), DeferReason::Recheck)
        .await
        .unwrap();
    assert!(
        cx.view(&missing).await.is_none(),
        "a deferral of a missing entity creates nothing"
    );
}

async fn defer_and_park_yield_to_a_newer_notification<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, b] = cx.keys();
    cx.publish(&[note(&a, tm.at(1), false), note(&b, tm.at(1), false)])
        .await;
    let (old_a, old_b) = (cx.seq(&a).await, cx.seq(&b).await);
    // A newer notification arrives while the engine works from `old_a` and `old_b`.
    cx.publish(&[note(&a, tm.at(2), false), note(&b, tm.at(2), false)])
        .await;
    let (new_a, new_b) = (cx.seq(&a).await, cx.seq(&b).await);
    let token = cx.token();
    for reason in [error("stale"), DeferReason::Recheck] {
        cx.store
            .defer(token, &[defer_item(&a, old_a, tm.at(500), reason)])
            .await
            .unwrap();
    }
    cx.store
        .park(token, &[park_item(&b, old_b, "stale")])
        .await
        .unwrap();
    for (k, seq) in [(&a, new_a), (&b, new_b)] {
        let r = cx
            .view(k)
            .await
            .expect("a defer or park from an older sequence leaves the record pending");
        assert_eq!(
            (r.seq, r.attempts, r.deferred_until, r.recheck),
            (seq, 0, None, false),
            "a defer or park from an older sequence does nothing: the newer notification wins"
        );
        assert_eq!((r.parked, r.last_error), (None, None));
    }

    cx.store
        .defer(token, &[defer_item(&a, new_a, tm.at(500), error("now"))])
        .await
        .unwrap();
    let r = cx.view(&a).await.unwrap();
    assert_eq!(
        (r.attempts, r.deferred_until, r.last_error.as_deref()),
        (1, Some(tm.at(500)), Some("now")),
        "a defer from the current sequence applies"
    );
    let higher_a = Seq(new_a.0 + 1_000);
    cx.store
        .defer(
            token,
            &[defer_item(&a, higher_a, tm.at(600), DeferReason::Recheck)],
        )
        .await
        .unwrap();
    let r = cx.view(&a).await.unwrap();
    assert_eq!(
        (r.attempts, r.deferred_until, r.recheck),
        (1, Some(tm.at(600)), true),
        "a defer from a higher sequence applies"
    );

    let (_, parked, _) = cx.stats().await;
    cx.store
        .park(token, &[park_item(&b, new_b, "now")])
        .await
        .unwrap();
    assert!(
        cx.view(&b).await.is_none(),
        "a park from the current sequence applies"
    );
    cx.store
        .park(token, &[park_item(&a, higher_a, "higher")])
        .await
        .unwrap();
    assert!(
        cx.view(&a).await.is_none(),
        "a park from a higher sequence applies"
    );
    assert_eq!(cx.stats().await.1, parked + 2);
}

async fn defer_and_park_apply_per_item_in_a_batch<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, b, stale, missing] = cx.keys();
    cx.publish(&[
        note(&a, tm.at(1), false),
        note(&b, tm.at(1), false),
        note(&stale, tm.at(1), false),
    ])
    .await;
    let old = cx.seq(&stale).await;
    cx.publish(&[note(&stale, tm.at(2), false)]).await;
    let (sa, sb, ss) = (cx.seq(&a).await, cx.seq(&b).await, cx.seq(&stale).await);
    let token = cx.token();

    cx.store
        .defer(
            token,
            &[
                defer_item(&a, sa, tm.at(300), error("ea")),
                defer_item(&missing, Seq(1), tm.at(300), error("em")),
                defer_item(&stale, old, tm.at(300), error("es")),
                defer_item(&b, sb, tm.at(400), DeferReason::Recheck),
            ],
        )
        .await
        .unwrap();
    let r = cx.view(&a).await.unwrap();
    assert_eq!(
        (r.attempts, r.deferred_until, r.last_error.as_deref()),
        (1, Some(tm.at(300)), Some("ea")),
        "a batch defer applies each known, current item"
    );
    let r = cx.view(&b).await.unwrap();
    assert_eq!(
        (r.attempts, r.deferred_until, r.recheck),
        (0, Some(tm.at(400)), true),
        "each item with its own time and reason"
    );
    let r = cx.view(&stale).await.unwrap();
    assert_eq!(
        (r.seq, r.attempts, r.deferred_until, r.last_error),
        (ss, 0, None, None),
        "a stale item in a batch does nothing"
    );
    assert!(
        cx.view(&missing).await.is_none(),
        "an unknown item in a batch creates nothing"
    );

    let (pending, parked, _) = cx.stats().await;
    cx.store
        .park(
            token,
            &[
                park_item(&a, sa, "pa"),
                park_item(&missing, Seq(1), "pm"),
                park_item(&stale, old, "ps"),
            ],
        )
        .await
        .unwrap();
    assert!(
        cx.view(&a).await.is_none(),
        "a batch park applies each known, current item"
    );
    let r = cx
        .view(&stale)
        .await
        .expect("a stale item in a batch park leaves the record pending");
    assert_eq!((r.parked, r.last_error), (None, None));
    assert!(
        cx.view(&missing).await.is_none(),
        "an unknown item in a batch park creates nothing"
    );
    assert_eq!(
        (cx.stats().await.0, cx.stats().await.1),
        (pending - 1, parked + 1),
        "exactly one record was parked"
    );
    cx.store
        .defer(token, &[])
        .await
        .expect("an empty batch defer is Ok");
    cx.store
        .park(token, &[])
        .await
        .expect("an empty batch park is Ok");
}

async fn last_error_is_recorded_and_cleared<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a] = cx.keys();
    let token = cx.token();
    cx.publish(&[note(&a, tm.at(1), false)]).await;
    assert_eq!(
        cx.view(&a).await.unwrap().last_error,
        None,
        "a new record has no last error"
    );
    cx.defer(token, &a, tm.at(2), error("first")).await.unwrap();
    assert_eq!(
        cx.view(&a).await.unwrap().last_error.as_deref(),
        Some("first"),
        "a defer with an error records it"
    );
    cx.defer(token, &a, tm.at(2), DeferReason::Recheck)
        .await
        .unwrap();
    assert_eq!(
        cx.view(&a).await.unwrap().last_error.as_deref(),
        Some("first"),
        "a recheck deferral keeps the last error"
    );
    cx.publish(&[note(&a, tm.at(3), false)]).await;
    assert_eq!(
        cx.view(&a).await.unwrap().last_error.as_deref(),
        Some("first"),
        "a new notification keeps the last error"
    );

    cx.park(token, &a, "parked").await.unwrap();
    cx.store
        .unpark(token, Some(std::slice::from_ref(&a)))
        .await
        .unwrap();
    let r = cx.view(&a).await.unwrap();
    assert_eq!(
        (r.parked, r.last_error.as_deref()),
        (None, Some("parked")),
        "a park records its error as the last error, and unpark keeps it"
    );

    let s1 = cx.seq(&a).await;
    cx.publish(&[note(&a, tm.at(4), false)]).await;
    cx.ack(token, &a, s1).await;
    assert_eq!(
        cx.view(&a).await.unwrap().last_error,
        None,
        "an ack that leaves the record pending clears the last error"
    );
}

async fn pending_excludes_kinds_accounts_and_keys<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let (x, y) = (cx.account("x"), cx.account("y"));
    let a = cx.key_in(&x, EntityType::Customer);
    let b = cx.key_in(&x, EntityType::Invoice);
    let c = cx.key_in(&y, EntityType::Customer);
    let d = cx.key_in(&x, EntityType::Customer);
    for (i, k) in [&a, &b, &c, &d].into_iter().enumerate() {
        cx.publish(&[note(k, tm.at(i as i64), false)]).await;
    }
    let mine = async |q: PendingQuery| -> Vec<EntityKey> {
        cx.page(&q)
            .await
            .records
            .into_iter()
            .map(|r| r.key)
            .filter(|k| [&a, &b, &c, &d].contains(&k))
            .collect()
    };
    let all = || query(far(), far(), ALL, Duration::ZERO);
    assert_eq!(
        mine(all()).await,
        [a.clone(), b.clone(), c.clone(), d.clone()]
    );
    assert_eq!(
        mine(PendingQuery {
            exclude_kinds: vec![EntityType::Invoice],
            ..all()
        })
        .await,
        [a.clone(), c.clone(), d.clone()],
        "an excluded entity type is never returned"
    );
    assert_eq!(
        mine(PendingQuery {
            exclude_accounts: vec![y.clone()],
            ..all()
        })
        .await,
        [a.clone(), b.clone(), d.clone()],
        "an excluded account is never returned"
    );
    assert_eq!(
        mine(PendingQuery {
            exclude_keys: vec![d.clone()],
            ..all()
        })
        .await,
        [a.clone(), b.clone(), c.clone()],
        "an excluded entity is never returned"
    );
    assert_eq!(
        mine(PendingQuery {
            exclude_kinds: vec![EntityType::Invoice],
            exclude_accounts: vec![y.clone()],
            exclude_keys: vec![d.clone()],
            ..all()
        })
        .await,
        std::slice::from_ref(&a),
        "exclusions combine"
    );

    // Excluded records do not use up the limit. Bounded in 1970, nothing but these two
    // records is due.
    let [e, f] = cx.keys();
    cx.publish(&[note(&e, epoch(70), false), note(&f, epoch(80), false)])
        .await;
    let page = cx
        .page(&PendingQuery {
            exclude_keys: vec![e.clone()],
            ..query(epoch(100), far(), 1, Duration::ZERO)
        })
        .await;
    assert_eq!(
        page.records.iter().map(|r| &r.key).collect::<Vec<_>>(),
        [&f],
        "the limit applies after the exclusions"
    );
}

async fn next_due_at_is_the_earliest_waiting_record<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let [young, deferred, both] = cx.keys();
    let token = cx.token();
    // A refetch wait of 100 seconds, bounded in 1970 where no real record lives.
    let q = |exclude_keys: Vec<EntityKey>| PendingQuery {
        exclude_keys,
        ..query(epoch(100), epoch(200), ALL, Duration::ZERO)
    };

    cx.publish(&[note(&young, epoch(150), false)]).await;
    let page = cx.page(&q(vec![])).await;
    assert!(page.records.iter().all(|r| r.key != young));
    assert_eq!(
        page.next_due_at,
        Some(epoch(250)),
        "a too-young record is due once it has waited out the refetch wait"
    );

    // Old enough, but deferred until 220.
    cx.publish(&[note(&deferred, epoch(50), false)]).await;
    cx.defer(token, &deferred, epoch(220), DeferReason::Recheck)
        .await
        .unwrap();
    assert_eq!(
        cx.page(&q(vec![])).await.next_due_at,
        Some(epoch(220)),
        "a deferred record is due when its deferral ends"
    );
    assert_eq!(
        cx.page(&q(vec![deferred.clone()])).await.next_due_at,
        Some(epoch(250)),
        "an excluded record does not count"
    );

    // Too young until 260 and deferred until 230: the later of the two.
    cx.publish(&[note(&both, epoch(160), false)]).await;
    cx.defer(token, &both, epoch(230), error("x"))
        .await
        .unwrap();
    assert_eq!(
        cx.page(&q(vec![young.clone(), deferred.clone()]))
            .await
            .next_due_at,
        Some(epoch(260)),
        "the later of coming of age and the end of the deferral"
    );

    cx.park(token, &young, "boom").await.unwrap();
    assert_eq!(
        cx.page(&q(vec![deferred.clone()])).await.next_due_at,
        Some(epoch(260)),
        "a parked record never becomes due and does not count"
    );

    assert_eq!(
        cx.page(&query(far(), far(), ALL, Duration::ZERO))
            .await
            .next_due_at,
        None,
        "None when every record is due or parked"
    );
}

async fn park_hides_a_record_and_unpark_restores_it<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, b, c, missing] = cx.keys();
    cx.publish(&[
        note(&a, tm.at(1), false),
        note(&b, tm.at(1), false),
        note(&c, tm.at(1), false),
    ])
    .await;
    // Two failed attempts on `a`: unparking must zero them.
    for _ in 0..2 {
        cx.defer(cx.token(), &a, tm.at(2), error("x"))
            .await
            .unwrap();
    }
    let seq_a = cx.seq(&a).await;
    let (pending, parked, _) = cx.stats().await;

    cx.park(cx.token(), &a, "boom").await.unwrap();
    cx.park(cx.token(), &b, "bang").await.unwrap();
    cx.park(cx.token(), &b, "bang again")
        .await
        .expect("parking a parked record is Ok");
    cx.park(cx.token(), &missing, "x")
        .await
        .expect("parking a missing entity is Ok");
    assert!(cx.due_of(&[&a, &b], far(), far()).await.is_empty());
    assert_eq!(
        cx.stats().await.0,
        pending - 2,
        "parked records leave the pending count"
    );
    let (_, parked_now, _) = cx.stats().await;
    assert_eq!(
        parked_now,
        parked + 2,
        "and join the parked count, once each"
    );

    let changed = cx
        .store
        .unpark(cx.token(), Some(&[a.clone(), c.clone(), missing.clone()]))
        .await
        .unwrap();
    assert_eq!(
        changed, 1,
        "unpark counts the records it changed: not the unparked one, not the missing one"
    );
    let r = cx
        .view(&a)
        .await
        .expect("an unparked record is pending again");
    assert_eq!(
        (r.parked.clone(), r.attempts),
        (None, 0),
        "unpark zeroes the attempts"
    );
    assert_eq!(r.seq, seq_a, "unpark does not renumber the record");
    assert!(cx.view(&b).await.is_none(), "keys not named stay parked");
    assert_eq!(cx.stats().await.1, parked + 1);

    assert_eq!(cx.store.unpark(cx.token(), Some(&[])).await.unwrap(), 0);
    assert_eq!(
        cx.store
            .unpark(cx.token(), Some(std::slice::from_ref(&b)))
            .await
            .unwrap(),
        1
    );
    assert_eq!(cx.stats().await.1, parked);
    assert!(cx.view(&b).await.is_some());
}

async fn unpark_of_every_record<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, b, c] = cx.keys();
    let (_, parked, _) = cx.stats().await;
    cx.publish(&[
        note(&a, tm.at(1), false),
        note(&b, tm.at(1), false),
        note(&c, tm.at(1), false),
    ])
    .await;
    cx.park(cx.token(), &a, "x").await.unwrap();
    cx.park(cx.token(), &b, "y").await.unwrap();
    assert_eq!(cx.stats().await.1, parked + 2);
    let changed = cx.store.unpark(cx.token(), None).await.unwrap();
    assert!(changed >= 2, "unpark(None) counts every record it unparked");
    assert_eq!(cx.due_of(&[&a, &b, &c], far(), far()).await.len(), 3);
    assert!(
        cx.stats().await.1 <= parked,
        "unpark(None) leaves none of ours parked"
    );
}

async fn stats_count_unparked_and_parked_records<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [old, a, b] = cx.keys();
    // Older than every window of the suite, with a sub-second part of this run's own.
    let ancient = chrono::Utc
        .timestamp_opt(40_000_000, (cx.random % 900_000) as u32 * 1_000)
        .unwrap();
    let (pending, parked, _) = cx.stats().await;

    cx.publish(&[note(&old, ancient, false), note(&a, tm.at(10), false)])
        .await;
    cx.publish(&[note(&b, tm.at(20), false)]).await;
    // A later observation of `old` moves its last_observed_at, not its first_pending_at.
    cx.publish(&[note(&old, tm.at(30), false)]).await;
    let (p, q, oldest) = cx.stats().await;
    assert_eq!(
        (p, q),
        (pending + 3, parked),
        "one pending count per record"
    );
    assert!(
        oldest.unwrap() <= ancient,
        "the oldest pending time is the earliest first_pending_at"
    );

    cx.park(cx.token(), &old, "boom").await.unwrap();
    let (p, q, oldest) = cx.stats().await;
    assert_eq!((p, q), (pending + 2, parked + 1));
    assert_ne!(
        oldest,
        Some(ancient),
        "a parked record does not count towards the oldest pending time"
    );
    assert!(oldest.unwrap() <= tm.at(10));

    let seq_b = cx.seq(&b).await;
    cx.ack(cx.token(), &b, seq_b).await;
    assert_eq!(
        cx.stats().await.0,
        pending + 1,
        "an acknowledged record is gone"
    );

    cx.defer(cx.token(), &a, tm.at(900), error("x"))
        .await
        .unwrap();
    assert_eq!(
        cx.stats().await.0,
        pending + 1,
        "a deferred record is still pending"
    );

    cx.store
        .unpark(cx.token(), Some(std::slice::from_ref(&old)))
        .await
        .unwrap();
    let (p, q, oldest) = cx.stats().await;
    assert_eq!((p, q), (pending + 2, parked));
    assert!(
        oldest.unwrap() <= ancient,
        "an unparked record counts again"
    );
}

/// Everything a stale engine could do, with what each must leave alone.
async fn stale_calls<N>(cx: &Cx<'_, N>, token: FencingToken, a: &EntityKey, b: &EntityKey)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let seq = cx.seq(a).await;
    let errs = [
        cx.store.ack(token, &[(a.clone(), seq)]).await.unwrap_err(),
        cx.defer(token, a, tm.at(5), error("x")).await.unwrap_err(),
        cx.park(token, a, "boom").await.unwrap_err(),
        cx.store
            .unpark(token, Some(std::slice::from_ref(b)))
            .await
            .unwrap_err(),
        cx.store.unpark(token, None).await.unwrap_err(),
    ];
    for e in errs {
        assert_eq!(e.kind, PortErrorKind::Fenced, "a lower token is fenced");
    }
    let r = cx
        .view(a)
        .await
        .expect("a fenced ack or park changed nothing");
    assert_eq!(
        (r.seq, r.attempts, r.deferred_until, r.parked, r.recheck),
        (seq, 0, None, None, false),
        "a fenced call changes nothing"
    );
    assert!(
        cx.view(b).await.is_none(),
        "a fenced unpark left the parked record parked"
    );
}

async fn a_lower_token_is_fenced_and_changes_nothing<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, b] = cx.keys();
    cx.publish(&[note(&a, tm.at(1), false), note(&b, tm.at(1), false)])
        .await;
    let (low, high) = (cx.token(), cx.token());
    cx.park(high, &b, "boom").await.unwrap();
    stale_calls(cx, low, &a, &b).await;
    // The parked record is still parked after all that.
    assert_eq!(
        cx.store
            .unpark(high, Some(std::slice::from_ref(&b)))
            .await
            .unwrap(),
        1
    );
}

async fn a_lower_token_is_fenced_even_with_nothing_to_do<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let [missing] = cx.keys();
    let (low, high) = (cx.token(), cx.token());
    cx.store.ack(high, &[]).await.unwrap();
    for (what, result) in [
        ("ack of nothing", cx.store.ack(low, &[]).await),
        (
            "defer of a missing entity",
            cx.defer(low, &missing, far(), DeferReason::Recheck).await,
        ),
        (
            "park of a missing entity",
            cx.park(low, &missing, "x").await,
        ),
        (
            "unpark of nothing",
            cx.store.unpark(low, Some(&[])).await.map(|_| ()),
        ),
        (
            "unpark of every parked record, with none to unpark",
            cx.store.unpark(low, None).await.map(|_| ()),
        ),
    ] {
        assert_eq!(
            result.unwrap_err().kind,
            PortErrorKind::Fenced,
            "{what} with a lower token must be fenced"
        );
    }
}

async fn an_equal_token_is_accepted<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a] = cx.keys();
    cx.publish(&[note(&a, tm.at(1), false)]).await;
    let token = cx.token();
    cx.store.ack(token, &[]).await.unwrap();
    cx.store
        .ack(token, &[])
        .await
        .expect("an equal token is accepted");
    cx.defer(token, &a, tm.at(2), error("x"))
        .await
        .expect("an equal token is accepted by every engine call");
    cx.park(token, &a, "x").await.unwrap();
    assert_eq!(
        cx.store
            .unpark(token, Some(std::slice::from_ref(&a)))
            .await
            .unwrap(),
        1
    );
    assert_eq!(cx.view(&a).await.unwrap().attempts, 0);
}

async fn a_higher_token_becomes_the_new_bar_for_every_engine_call<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, missing] = cx.keys();
    cx.publish(&[note(&a, tm.at(1), false)]).await;
    let (t1, t2, t3, t4) = (cx.token(), cx.token(), cx.token(), cx.token());
    // Each kind of call raises the bar for every other kind.
    cx.store.ack(t1, &[]).await.unwrap();
    cx.defer(t2, &missing, far(), DeferReason::Recheck)
        .await
        .unwrap();
    cx.park(t3, &missing, "x").await.unwrap();
    cx.store.unpark(t4, Some(&[])).await.unwrap();
    let seq = cx.seq(&a).await;
    for stale in [t1, t2, t3] {
        assert_eq!(
            cx.store
                .ack(stale, &[(a.clone(), seq)])
                .await
                .unwrap_err()
                .kind,
            PortErrorKind::Fenced
        );
        assert_eq!(
            cx.defer(stale, &a, far(), DeferReason::Recheck)
                .await
                .unwrap_err()
                .kind,
            PortErrorKind::Fenced
        );
        assert_eq!(
            cx.park(stale, &a, "x").await.unwrap_err().kind,
            PortErrorKind::Fenced
        );
        assert_eq!(
            cx.store.unpark(stale, None).await.unwrap_err().kind,
            PortErrorKind::Fenced
        );
    }
    assert!(cx.view(&a).await.is_some());
}

async fn a_rejected_call_does_not_lower_the_bar<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let (t1, t2, t3) = (cx.token(), cx.token(), cx.token());
    cx.store.ack(t3, &[]).await.unwrap();
    for stale in [t1, t2] {
        assert_eq!(
            cx.store.ack(stale, &[]).await.unwrap_err().kind,
            PortErrorKind::Fenced
        );
    }
    assert_eq!(
        cx.store.ack(t2, &[]).await.unwrap_err().kind,
        PortErrorKind::Fenced,
        "a rejected call must not lower the bar"
    );
    cx.store.ack(t3, &[]).await.unwrap();
}

async fn publish_and_heartbeat_take_no_token<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.quiet_times();
    let [a] = cx.keys();
    // Raise the bar; the sink takes no token and so cannot be fenced by it.
    cx.store.ack(cx.token(), &[]).await.unwrap();
    cx.publish(&[note(&a, tm.at(1), false)]).await;
    cx.store.heartbeat("receiver", tm.at(1)).await.unwrap();
    assert!(cx.view(&a).await.is_some());
}

async fn silence_with_no_heartbeats_is_the_whole_window<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.quiet_times();
    assert_eq!(
        cx.store
            .longest_silence(tm.at(0), tm.at(100))
            .await
            .unwrap(),
        secs(100)
    );
    assert_eq!(
        cx.store.longest_silence(tm.at(0), tm.at(0)).await.unwrap(),
        Duration::ZERO
    );
}

async fn silence_is_the_longest_gap_between_heartbeats<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.quiet_times();
    // Any receiver counts, and arrival order does not matter.
    for (receiver, at) in [("a", 70), ("b", 20), ("a", 10)] {
        cx.store.heartbeat(receiver, tm.at(at)).await.unwrap();
    }
    let silence = |since, now| cx.store.longest_silence(tm.at(since), tm.at(now));
    assert_eq!(silence(0, 100).await.unwrap(), secs(50), "the gap 20..70");
    assert_eq!(silence(60, 100).await.unwrap(), secs(30), "the gap 70..100");
    assert_eq!(silence(0, 75).await.unwrap(), secs(50));
    assert_eq!(
        silence(0, 30).await.unwrap(),
        secs(10),
        "the gaps 0..10, 10..20 and 20..30"
    );
    assert_eq!(silence(10, 20).await.unwrap(), secs(10));
}

async fn silence_counts_only_heartbeats_inside_the_window<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.quiet_times();
    for at in [49, 150] {
        cx.store.heartbeat("a", tm.at(at)).await.unwrap();
    }
    let silence = |since, now| cx.store.longest_silence(tm.at(since), tm.at(now));
    assert_eq!(
        silence(50, 100).await.unwrap(),
        secs(50),
        "heartbeats before `since` or after `now` do not break the silence"
    );
    cx.store.heartbeat("a", tm.at(50)).await.unwrap();
    cx.store.heartbeat("b", tm.at(100)).await.unwrap();
    assert_eq!(
        silence(50, 100).await.unwrap(),
        secs(50),
        "heartbeats at the ends are inside, and the gap between them is the whole window"
    );
    cx.store.heartbeat("b", tm.at(75)).await.unwrap();
    assert_eq!(silence(50, 100).await.unwrap(), secs(25));
}

async fn concurrent_publishes_get_distinct_sequences_and_merge<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    const JOBS: usize = 8;
    const ROUNDS: usize = 15;
    let tm = cx.times();
    let shared = cx.key();
    let own: Vec<Vec<EntityKey>> = (0..JOBS)
        .map(|_| (0..ROUNDS).map(|_| cx.key()).collect())
        .collect();

    // No job waits for another: each only publishes and reads.
    let jobs: Vec<Job<'_, Vec<Seq>>> = (0..JOBS)
        .map(|j| {
            let (shared, own, tm) = (&shared, &own[j], &tm);
            Box::pin(async move {
                let mut seen = Vec::new();
                for (i, key) in own.iter().enumerate() {
                    // Only job 0's first publish carries a delete.
                    let delete = j == 0 && i == 0;
                    cx.publish(&[note(shared, tm.at((j * ROUNDS + i) as i64), delete)])
                        .await;
                    cx.publish(&[note(key, tm.at(1), false)]).await;
                    if let Some(r) = cx.view(shared).await {
                        seen.push(r.seq);
                    }
                }
                seen
            }) as Job<'_, Vec<Seq>>
        })
        .collect();
    let seen = super::in_parallel(jobs).await;

    let all = cx
        .due(far(), far())
        .await
        .into_iter()
        .filter(|r| r.key == shared || own.iter().flatten().any(|k| k == &r.key))
        .collect::<Vec<_>>();
    assert_eq!(
        all.len(),
        JOBS * ROUNDS + 1,
        "one record per entity: every distinct entity once, the shared one once"
    );
    let mut seqs: Vec<_> = all.iter().map(|r| r.seq).collect();
    seqs.sort();
    seqs.dedup();
    assert_eq!(
        seqs.len(),
        all.len(),
        "concurrent publishes must be given distinct sequences"
    );
    let end = all.iter().find(|r| r.key == shared).unwrap();
    for job in &seen {
        assert!(
            job.windows(2).all(|w| w[0] <= w[1]),
            "the shared record's sequence never goes back: {job:?}"
        );
        assert!(
            job.iter().all(|s| *s <= end.seq),
            "the shared record ends with the highest sequence"
        );
    }
    assert!(
        end.delete_seen,
        "delete_seen is OR-ed across concurrent publishes"
    );
    assert_eq!(
        end.last_observed_at,
        tm.at((JOBS * ROUNDS - 1) as i64),
        "last_observed_at is the latest observation"
    );
}

/// For each engine call in turn: that call with a high token, then every engine call
/// with a lower one, and nothing in between. Tokens only rise from pair to pair, so a
/// call that accepts a token without remembering it is exposed by its own pair.
async fn each_engine_call_raises_the_bar_on_its_own<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    let tm = cx.times();
    let [a, missing] = cx.keys();
    cx.publish(&[note(&a, tm.at(1), false)]).await;
    for raiser in ["ack", "defer", "park", "unpark"] {
        let (low, high) = (cx.token(), cx.token());
        match raiser {
            "ack" => cx.store.ack(high, &[]).await.unwrap(),
            "defer" => cx
                .defer(high, &missing, far(), DeferReason::Recheck)
                .await
                .unwrap(),
            "park" => cx.park(high, &missing, "x").await.unwrap(),
            _ => {
                cx.store.unpark(high, Some(&[])).await.unwrap();
            }
        }
        let stale = [
            ("ack", cx.store.ack(low, &[]).await),
            (
                "defer",
                cx.defer(low, &missing, far(), DeferReason::Recheck).await,
            ),
            ("park", cx.park(low, &missing, "x").await),
            ("unpark", cx.store.unpark(low, Some(&[])).await.map(|_| ())),
        ];
        for (call, result) in stale {
            assert_eq!(
                result.unwrap_err().kind,
                PortErrorKind::Fenced,
                "after {raiser} with a higher token, {call} with a lower one must be fenced"
            );
        }
    }
}

/// The central rule in its racing form: a notification published while an entity is
/// being processed must survive the ack of the earlier sequence.
///
/// Three publishers hammer one entity, publishing and reading it back and noting the
/// highest sequence they ever saw (`seen`). One acker, the only job that ever clears
/// anything, repeats: publish, read S1, publish again, read S2 (> S1, both its own
/// publishes), note `h` = the highest sequence the publishers saw, `ack(S1)`, read.
/// The record must still be pending with a sequence of at least max(S2, h): the second
/// publish, and anything a publisher saw, completed before the ack began, and an ack
/// of S1 cannot cover them. Because nobody else clears, no concurrent ack can excuse a
/// missing record, so the check cannot fail falsely.
///
/// What this proves: an `ack` that decides on a stale read (read, release, clear) or
/// clears unconditionally loses a notification that arrived before it began, whether
/// or not a publisher raced it. It does NOT prove atomicity against a publish that
/// lands strictly between an ack's read and its write: the port gives no way to know
/// that a publish started after an ack began did or did not precede its write, so no
/// assertion on that interleaving can be sound. The sequential part is deterministic;
/// the racing publishers only add scheduling variety.
///
/// No job waits for another: publishers just stop, the acker runs a fixed number of
/// rounds, and a publisher that panics still counts itself done on the way out.
async fn an_ack_never_swallows_a_newer_notification_under_races<N>(cx: &Cx<'_, N>)
where
    N: NotificationSink + NotificationSource,
{
    const PUBLISHERS: usize = 3;
    const PUBLISHES: usize = 300;
    const ROUNDS: usize = 150;

    struct Done<'a>(&'a AtomicUsize);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let tm = cx.times();
    let entity = cx.key();
    let token = cx.token();
    let seen = AtomicU64::new(0);
    let finished = AtomicUsize::new(0);

    let mut jobs: Vec<Job<'_, ()>> = Vec::new();
    for _ in 0..PUBLISHERS {
        let (entity, seen, finished, tm) = (&entity, &seen, &finished, &tm);
        jobs.push(Box::pin(async move {
            let _done = Done(finished);
            for _ in 0..PUBLISHES {
                cx.publish(&[note(entity, tm.at(1), false)]).await;
                if let Some(r) = cx.view(entity).await {
                    seen.fetch_max(r.seq.0, Ordering::SeqCst);
                }
            }
        }));
    }
    {
        let (entity, seen, tm) = (&entity, &seen, &tm);
        jobs.push(Box::pin(async move {
            for round in 0..ROUNDS {
                cx.publish(&[note(entity, tm.at(2), false)]).await;
                let s1 = cx.seq(entity).await;
                cx.publish(&[note(entity, tm.at(3), true)]).await;
                let s2 = cx.seq(entity).await;
                assert!(s2 > s1, "round {round}: a publish renumbers the record");
                let h = seen.load(Ordering::SeqCst);
                cx.store.ack(token, &[(entity.clone(), s1)]).await.unwrap();
                let left = cx.view(entity).await.unwrap_or_else(|| {
                    panic!("round {round}: ack of {s1:?} swallowed a newer notification")
                });
                assert!(
                    left.seq.0 >= s2.0.max(h),
                    "round {round}: the record went back to {:?}, below {s2:?} / {h}",
                    left.seq
                );
                assert!(left.delete_seen, "round {round}: the newer delete was lost");
                cx.store
                    .ack(token, &[(entity.clone(), left.seq)])
                    .await
                    .unwrap();
            }
        }));
    }
    super::in_parallel(jobs).await;
    assert_eq!(finished.load(Ordering::SeqCst), PUBLISHERS);

    // After the join: a last publish is pending, with a sequence above all seen.
    let top = seen.load(Ordering::SeqCst);
    cx.publish(&[note(&entity, tm.at(4), false)]).await;
    let last = cx.view(&entity).await.expect("the last publish is pending");
    assert!(last.seq.0 > top);
}
