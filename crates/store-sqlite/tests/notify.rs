use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::TimeZone;
use ductkit_core::contract;
use ductkit_core::error::PortErrorKind;
use ductkit_core::fakes::FakeClock;
use ductkit_core::ids::{AccountId, EntityKey, EntityType, FencingToken, Seq};
use ductkit_core::ports::notify::{
    Notification, NotificationSink, NotificationSource, ParkItem, PendingQuery, Source,
};
use ductkit_core::time::Timestamp;
use ductkit_store_sqlite::{SqliteStore, StoreOptions};

fn t(s: i64) -> Timestamp {
    chrono::Utc.timestamp_opt(1_700_000_000 + s, 0).unwrap()
}

fn clock() -> Arc<FakeClock> {
    Arc::new(FakeClock::new(t(0)))
}

fn key(id: &str) -> EntityKey {
    EntityKey {
        account: AccountId("acct_1".into()),
        kind: EntityType::Customer,
        id: id.into(),
    }
}

fn note(key: &EntityKey, at: Timestamp) -> Notification {
    Notification {
        key: key.clone(),
        source: Source::Webhook,
        observed_at: at,
        delete_seen: false,
    }
}

fn query(at: Timestamp, wait: Duration) -> PendingQuery {
    PendingQuery {
        first_pending_before: at,
        now: at,
        limit: 10,
        wait,
        exclude_kinds: vec![],
        exclude_accounts: vec![],
        exclude_keys: vec![],
    }
}

fn open(path: &std::path::Path, options: StoreOptions) -> SqliteStore {
    SqliteStore::open(path, clock(), options).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_notifications_pass_the_contract() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("store.db"), StoreOptions::default());
    contract::notify::run(&store, FencingToken(1)).await;
    contract::notify::run(&store, FencingToken(1 + contract::notify::TOKENS_PER_RUN)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_in_memory_notifications_pass_the_contract() {
    let store = SqliteStore::open_in_memory(clock(), StoreOptions::default()).unwrap();
    contract::notify::run(&store, FencingToken(1)).await;
    contract::notify::run(&store, FencingToken(1 + contract::notify::TOKENS_PER_RUN)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_publish_from_another_connection_wakes_pending() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let a = open(&path, StoreOptions::default());
    let b = open(&path, StoreOptions::default());
    let publisher = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        b.publish(&[note(&key("cus_1"), t(1))]).await.unwrap();
    });
    let started = Instant::now();
    let page = a
        .pending(&query(t(10), Duration::from_secs(5)))
        .await
        .unwrap();
    let took = started.elapsed();
    publisher.await.unwrap();
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].key, key("cus_1"));
    assert!(took < Duration::from_millis(1500), "took {took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_returns_after_wait_when_nothing_is_published() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("store.db"), StoreOptions::default());
    let started = Instant::now();
    let page = store
        .pending(&query(t(10), Duration::from_millis(300)))
        .await
        .unwrap();
    let took = started.elapsed();
    assert!(page.records.is_empty());
    assert_eq!(page.next_due_at, None);
    assert!(took >= Duration::from_millis(300), "took {took:?}");
    assert!(took < Duration::from_millis(1500), "took {took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_heartbeats_are_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let clock = clock();
    let store = SqliteStore::open(
        &path,
        clock.clone(),
        StoreOptions {
            heartbeat_retention: Duration::from_secs(60),
            ..StoreOptions::default()
        },
    )
    .unwrap();
    store.heartbeat("r", t(0)).await.unwrap();
    clock.advance(Duration::from_secs(1000));
    store.heartbeat("r", t(1000)).await.unwrap();
    let raw = rusqlite::Connection::open(&path).unwrap();
    let n: i64 = raw
        .query_row("SELECT count(*) FROM heartbeats", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_far_future_heartbeat_does_not_prune_real_ones() {
    let now = t(100_000);
    let store = SqliteStore::open_in_memory(Arc::new(FakeClock::new(now)), StoreOptions::default())
        .unwrap();
    let hour = chrono::Duration::hours(1);
    store.heartbeat("r", now - hour).await.unwrap();
    store.heartbeat("r", now).await.unwrap();
    store
        .heartbeat("r", now + chrono::Duration::days(3650))
        .await
        .unwrap();
    let silence = store.longest_silence(now - hour * 2, now).await.unwrap();
    assert_eq!(silence, Duration::from_secs(3600));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_records_and_sequences_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let first = open(&path, StoreOptions::default());
    first.publish(&[note(&key("cus_1"), t(1))]).await.unwrap();
    first.publish(&[note(&key("cus_1"), t(2))]).await.unwrap();
    first.ack(FencingToken(3), &[]).await.unwrap();
    drop(first);

    let store = open(&path, StoreOptions::default());
    let page = store.pending(&query(t(10), Duration::ZERO)).await.unwrap();
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].key, key("cus_1"));
    assert_eq!(page.records[0].seq, Seq(2));
    assert_eq!(page.records[0].first_pending_at, t(1));
    assert_eq!(page.records[0].last_observed_at, t(2));

    store.publish(&[note(&key("cus_2"), t(3))]).await.unwrap();
    let page = store.pending(&query(t(10), Duration::ZERO)).await.unwrap();
    let second = page.records.iter().find(|r| r.key == key("cus_2")).unwrap();
    assert!(second.seq > Seq(2));

    let err = store
        .ack(FencingToken(0), &[(key("cus_1"), Seq(u64::MAX))])
        .await
        .unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Fenced);
    assert_eq!(store.stats().await.unwrap().pending, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_heartbeat_from_another_connection_does_not_end_the_wait() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let a = open(&path, StoreOptions::default());
    let b = open(&path, StoreOptions::default());
    let other = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        b.heartbeat("r", t(1)).await.unwrap();
    });
    let started = Instant::now();
    let page = a
        .pending(&query(t(10), Duration::from_millis(600)))
        .await
        .unwrap();
    other.await.unwrap();
    assert!(page.records.is_empty());
    assert!(
        started.elapsed() >= Duration::from_millis(600),
        "only a publish ends the wait"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_deadline_looks_once_more() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let a = open(&path, StoreOptions::default());
    let b = open(&path, StoreOptions::default());
    let k = key("cus_1");
    a.publish(&[note(&k, t(1))]).await.unwrap();
    a.park(
        FencingToken(1),
        &[ParkItem {
            key: k.clone(),
            seq: Seq(1),
            error: "boom".into(),
        }],
    )
    .await
    .unwrap();
    // Unparking is not a publish: it does not end the wait, but the record it makes due
    // must show in the look at the deadline.
    let other = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(b.unpark(FencingToken(1), None).await.unwrap(), 1);
    });
    let started = Instant::now();
    let page = a
        .pending(&query(t(10), Duration::from_millis(600)))
        .await
        .unwrap();
    other.await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(600));
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].key, k);
}

#[tokio::test(start_paused = true)]
async fn a_paused_clock_ends_the_wait_without_spinning() {
    let store = SqliteStore::open_in_memory(clock(), StoreOptions::default()).unwrap();
    let started = Instant::now();
    let page = store
        .pending(&query(t(10), Duration::from_secs(5)))
        .await
        .unwrap();
    let took = started.elapsed();
    assert!(page.records.is_empty());
    assert!(took < Duration::from_secs(2), "took {took:?} in real time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_panic_inside_the_connection_does_not_poison_the_store() {
    let store = SqliteStore::open_in_memory(clock(), StoreOptions::default()).unwrap();
    let err = store.panic_in_transaction().await.unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Other);
    // The panic dropped and rolled back its transaction, so the store is usable.
    store.publish(&[note(&key("cus_1"), t(1))]).await.unwrap();
    assert_eq!(store.stats().await.unwrap().pending, 1);
}
