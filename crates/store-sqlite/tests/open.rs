use std::sync::Arc;

use ductkit_core::error::ErrorClass;
use ductkit_core::time::SystemClock;
use ductkit_store_sqlite::{SCHEMA_VERSION, SqliteStore, StoreOptions};

fn clock() -> Arc<SystemClock> {
    Arc::new(SystemClock)
}

fn pragma(path: &std::path::Path, name: &str) -> rusqlite::types::Value {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn open_creates_a_file_at_the_current_schema_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let store = SqliteStore::open(&path, clock(), StoreOptions::default()).unwrap();
    assert!(path.exists());
    assert_eq!(
        pragma(&path, "synchronous"),
        rusqlite::types::Value::Integer(2)
    );
    // `synchronous` is per connection: every connection of the store runs FULL.
    let own = store.connection_pragma("synchronous").unwrap();
    assert_eq!(own.len(), 2, "the main and the lock connection");
    assert!(own.iter().all(|v| *v == 2), "{own:?}");
    assert_eq!(
        pragma(&path, "user_version"),
        rusqlite::types::Value::Integer(SCHEMA_VERSION)
    );
    assert_eq!(
        pragma(&path, "journal_mode"),
        rusqlite::types::Value::Text("wal".into())
    );
}

#[test]
fn reopening_an_existing_file_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let first = SqliteStore::open(&path, clock(), StoreOptions::default()).unwrap();
    drop(first);
    SqliteStore::open(&path, clock(), StoreOptions::default()).unwrap();
}

#[test]
fn a_newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let newer = SCHEMA_VERSION + 1;
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", newer).unwrap();
    }
    let err = match SqliteStore::open(&path, clock(), StoreOptions::default()) {
        Ok(_) => panic!("open must refuse a newer schema"),
        Err(e) => e,
    };
    assert_eq!(err.class(), ErrorClass::Permanent);
    assert!(err.message.contains(&newer.to_string()), "{}", err.message);
    assert!(
        err.message.contains(&SCHEMA_VERSION.to_string()),
        "{}",
        err.message
    );
    assert_eq!(
        pragma(&path, "user_version"),
        rusqlite::types::Value::Integer(newer)
    );
    assert_ne!(
        pragma(&path, "journal_mode"),
        rusqlite::types::Value::Text("wal".into())
    );
}

#[test]
fn concurrent_first_opens_all_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                SqliteStore::open(&path, clock(), StoreOptions::default()).map(|_| ())
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap().unwrap();
    }
    assert_eq!(
        pragma(&path, "user_version"),
        rusqlite::types::Value::Integer(SCHEMA_VERSION)
    );
}

#[test]
fn open_in_memory_needs_no_file() {
    SqliteStore::open_in_memory(clock(), StoreOptions::default()).unwrap();
}
