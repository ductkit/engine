use std::sync::Arc;
use std::time::Duration;

use chrono::TimeZone;
use ductkit_core::contract;
use ductkit_core::fakes::FakeClock;
use ductkit_core::ids::PipelineId;
use ductkit_core::ports::lock::Lock;
use ductkit_core::time::Timestamp;
use ductkit_store_sqlite::{SqliteStore, StoreOptions};

const TTL: Duration = Duration::from_secs(30);

fn start() -> Timestamp {
    chrono::Utc.timestamp_opt(1_700_000_000, 0).unwrap()
}

fn pid(s: &str) -> PipelineId {
    PipelineId(s.into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_lock_passes_the_contract() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(start());
    let store = SqliteStore::open(
        &dir.path().join("store.db"),
        Arc::new(clock.clone()),
        StoreOptions::default(),
    )
    .unwrap();
    contract::lock::run(&store, |d| {
        let c = clock.clone();
        async move { c.advance(d) }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_in_memory_lock_passes_the_contract() {
    let clock = FakeClock::new(start());
    let store =
        SqliteStore::open_in_memory(Arc::new(clock.clone()), StoreOptions::default()).unwrap();
    contract::lock::run(&store, |d| {
        let c = clock.clone();
        async move { c.advance(d) }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_stores_on_one_file_share_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let clock = FakeClock::new(start());
    let open =
        || SqliteStore::open(&path, Arc::new(clock.clone()), StoreOptions::default()).unwrap();
    let (a, b) = (open(), open());
    let first = a.acquire(&pid("p"), "a", TTL).await.unwrap().unwrap();
    assert!(b.acquire(&pid("p"), "b", TTL).await.unwrap().is_none());
    clock.advance(TTL + Duration::from_secs(1));
    let second = b.acquire(&pid("p"), "b", TTL).await.unwrap().unwrap();
    assert!(second.token > first.token);
    assert!(!second.previous_released_cleanly);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_acquires_across_stores_grant_one_lease() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let clock = FakeClock::new(start());
    let stores: Vec<SqliteStore> = (0..4)
        .map(|_| {
            SqliteStore::open(&path, Arc::new(clock.clone()), StoreOptions::default()).unwrap()
        })
        .collect();
    let mut tasks = Vec::new();
    for i in 0..8 {
        let store = stores[i % 4].clone();
        tasks.push(tokio::spawn(async move {
            store.acquire(&pid("p"), &format!("h{i}"), TTL).await
        }));
    }
    let mut granted = 0;
    for t in tasks {
        if t.await.unwrap().unwrap().is_some() {
            granted += 1;
        }
    }
    assert_eq!(granted, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tokens_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let clock = FakeClock::new(start());
    let open = || SqliteStore::open(&path, Arc::new(clock.clone()), StoreOptions::default());
    let store = open().unwrap();
    let first = store.acquire(&pid("p"), "a", TTL).await.unwrap().unwrap();
    store.release(&first).await.unwrap();
    drop(store);
    let store = open().unwrap();
    let second = store.acquire(&pid("p"), "a", TTL).await.unwrap().unwrap();
    assert!(second.token > first.token);
    assert!(second.previous_released_cleanly);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn out_of_range_ttl_is_invalid_not_a_panic() {
    let clock = FakeClock::new(start());
    let store = SqliteStore::open_in_memory(Arc::new(clock), StoreOptions::default()).unwrap();
    let e = store
        .acquire(&pid("p"), "a", Duration::MAX)
        .await
        .unwrap_err();
    assert_eq!(e.kind, ductkit_core::error::PortErrorKind::Invalid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renew_does_not_wait_behind_the_other_ports() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(start());
    let store = SqliteStore::open(
        &dir.path().join("store.db"),
        Arc::new(clock.clone()),
        StoreOptions::default(),
    )
    .unwrap();
    let lease = store.acquire(&pid("p"), "a", TTL).await.unwrap().unwrap();
    let hold = Duration::from_secs(2);
    let held = store.hold_connection(hold);
    let started = std::time::Instant::now();
    let renewed = store.renew(&lease, TTL).await.unwrap();
    let took = started.elapsed();
    held.join().unwrap();
    assert_eq!(renewed.token, lease.token);
    assert!(
        took < hold / 4,
        "renew waited {took:?} behind the main connection"
    );
}
