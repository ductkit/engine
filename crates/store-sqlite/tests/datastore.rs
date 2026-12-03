use std::sync::Arc;
use std::time::{Duration, Instant};

use ductkit_core::contract;
use ductkit_core::error::{ErrorClass, PortErrorKind};
use ductkit_core::ids::FencingToken;
use ductkit_core::ports::datastore::{Datastore, StoreKey, StoreOp};
use ductkit_core::time::SystemClock;
use ductkit_store_sqlite::{SqliteStore, StoreOptions};

fn clock() -> Arc<SystemClock> {
    Arc::new(SystemClock)
}

fn key(k: &str) -> StoreKey {
    StoreKey(k.into())
}

fn put(k: &str, v: &[u8]) -> StoreOp {
    StoreOp::Put {
        key: key(k),
        value: v.to_vec(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_datastore_passes_the_contract() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(
        &dir.path().join("store.db"),
        clock(),
        StoreOptions::default(),
    )
    .unwrap();
    contract::datastore::run(&store, FencingToken(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_in_memory_datastore_passes_the_contract() {
    let store = SqliteStore::open_in_memory(clock(), StoreOptions::default()).unwrap();
    contract::datastore::run(&store, FencingToken(1)).await;
}

#[tokio::test]
async fn a_failed_batch_changes_nothing() {
    let store = SqliteStore::open_in_memory(clock(), StoreOptions::default()).unwrap();
    store.write(FencingToken(5), &[]).await.unwrap();
    store.fail_writes_after(Some(2));
    let ops = [put("k1", b"1"), put("k2", b"2"), put("k3", b"3")];
    let err = store.write(FencingToken(6), &ops).await.unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Other);
    store.fail_writes_after(None);
    let got = store.get(&[key("k1"), key("k2"), key("k3")]).await.unwrap();
    assert_eq!(got, vec![None, None, None]);
    // The bar is still 5: token 5 works (a bar of 6 would fence it).
    store
        .write(FencingToken(5), &[put("k1", b"1")])
        .await
        .unwrap();
}

#[tokio::test]
async fn scan_uses_byte_prefixes() {
    let store = SqliteStore::open_in_memory(clock(), StoreOptions::default()).unwrap();
    let names = ["a%b/1", "a_b/1", "axb/1", "é/1", "é/2", "é", "f"];
    let ops: Vec<_> = names.iter().map(|n| put(n, b"v")).collect();
    store.write(FencingToken(1), &ops).await.unwrap();
    let scan = |p: &'static str| {
        let store = store.clone();
        async move {
            store
                .scan(&key(p), None, 100)
                .await
                .unwrap()
                .into_iter()
                .map(|(k, _)| k.0)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(scan("a%b/").await, vec!["a%b/1"]);
    assert_eq!(scan("a_b/").await, vec!["a_b/1"]);
    assert_eq!(scan("é").await, vec!["é", "é/1", "é/2"]);
    let mut all: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    all.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    assert_eq!(scan("").await, all);
}

#[tokio::test]
async fn a_busy_database_is_transient() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let options = StoreOptions {
        busy_timeout: Duration::from_millis(100),
        ..StoreOptions::default()
    };
    let store = SqliteStore::open(&path, clock(), options).unwrap();
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let started = Instant::now();
    let err = store
        .write(FencingToken(1), &[put("a", b"1")])
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Transient);
    assert!(started.elapsed() < Duration::from_secs(2));
    raw.execute_batch("ROLLBACK").unwrap();
    store
        .write(FencingToken(1), &[put("a", b"1")])
        .await
        .unwrap();
}

#[tokio::test]
async fn state_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    {
        let store = SqliteStore::open(&path, clock(), StoreOptions::default()).unwrap();
        store
            .write(FencingToken(5), &[put("a", b"1")])
            .await
            .unwrap();
    }
    let store = SqliteStore::open(&path, clock(), StoreOptions::default()).unwrap();
    assert_eq!(
        store.get(&[key("a")]).await.unwrap(),
        vec![Some(b"1".to_vec())]
    );
    assert_eq!(
        store.write(FencingToken(4), &[]).await.unwrap_err().kind,
        PortErrorKind::Fenced
    );
    store.write(FencingToken(5), &[]).await.unwrap();
}
