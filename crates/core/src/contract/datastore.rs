//! The contract every `Datastore` implementation must pass.
//!
//! The store may be shared and non-empty: every key lives under a fresh, distinctive
//! prefix, and fenced writes use `first_token`, `first_token + 1`, ... so the store may
//! already have accepted any token below `first_token`.
//!
//! Not covered: all-or-nothing under a FAILURE part-way through a batch (a crash, a
//! constraint error on the third op) cannot be provoked through the port. Through the
//! port the suite only sees that a rejected write changes nothing and, best effort on a
//! multi-threaded runtime, that a reader never sees half of a batch. Every
//! implementation must test mid-batch failure in its own tests.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::Job;
use crate::error::PortErrorKind;
use crate::ids::FencingToken;
use crate::ports::datastore::{Datastore, StoreKey, StoreOp};

/// Needs a multi-thread runtime (`#[tokio::test(flavor = "multi_thread")]`) for its
/// concurrency probes.
/// Runs every contract block. `first_token` must be above every token the store has seen.
pub async fn run<D: Datastore>(store: &D, first_token: FencingToken) {
    let cx = Cx::new(store, first_token);
    get_of_a_missing_key_is_none(&cx).await;
    get_keeps_the_order_of_the_keys(&cx).await;
    scan_filters_by_prefix_in_byte_order(&cx).await;
    scan_resumes_strictly_after_a_key(&cx).await;
    scan_stops_at_the_limit(&cx).await;
    write_applies_every_op(&cx).await;
    a_lower_token_is_fenced_and_changes_nothing(&cx).await;
    a_lower_token_is_fenced_even_with_no_ops(&cx).await;
    an_equal_token_is_accepted(&cx).await;
    a_higher_token_becomes_the_new_highest(&cx).await;
    a_rejected_write_does_not_lower_the_bar(&cx).await;
    a_batch_is_never_seen_half_applied(&cx).await;
    reads_take_no_token(&cx).await;
}

struct Cx<'a, D> {
    store: &'a D,
    /// Distinctive per run, so a shared store never collides.
    tag: String,
    next_token: AtomicU64,
    blocks: AtomicU64,
}

impl<'a, D: Datastore> Cx<'a, D> {
    fn new(store: &'a D, first_token: FencingToken) -> Self {
        static RUNS: AtomicU64 = AtomicU64::new(0);
        // A per-process random value, so two processes sharing a store differ too.
        let random = RandomState::new().build_hasher().finish();
        Cx {
            store,
            tag: format!(
                "contract-{random:x}-{}",
                RUNS.fetch_add(1, Ordering::Relaxed)
            ),
            next_token: AtomicU64::new(first_token.0),
            blocks: AtomicU64::new(0),
        }
    }

    /// The next unused token, strictly above every earlier one in this run.
    fn token(&self) -> FencingToken {
        FencingToken(self.next_token.fetch_add(1, Ordering::Relaxed))
    }

    /// A fresh prefix (ending in "/") for one block.
    fn prefix(&self) -> String {
        format!(
            "{}/b{}/",
            self.tag,
            self.blocks.fetch_add(1, Ordering::Relaxed)
        )
    }
}

fn k(s: impl Into<String>) -> StoreKey {
    StoreKey(s.into())
}

fn put(key: &str, value: &[u8]) -> StoreOp {
    StoreOp::Put {
        key: k(key),
        value: value.to_vec(),
    }
}

fn delete(key: &str) -> StoreOp {
    StoreOp::Delete { key: k(key) }
}

async fn value<D: Datastore>(cx: &Cx<'_, D>, key: &str) -> Option<Vec<u8>> {
    cx.store.get(&[k(key)]).await.unwrap().remove(0)
}

async fn scan_keys<D: Datastore>(
    cx: &Cx<'_, D>,
    prefix: &str,
    after: Option<&str>,
    limit: u32,
) -> Vec<String> {
    let after = after.map(k);
    cx.store
        .scan(&k(prefix), after.as_ref(), limit)
        .await
        .unwrap()
        .into_iter()
        .map(|(key, _)| key.0)
        .collect()
}

async fn get_of_a_missing_key_is_none<D: Datastore>(cx: &Cx<'_, D>) {
    let p = cx.prefix();
    assert_eq!(
        cx.store.get(&[k(format!("{p}nope"))]).await.unwrap(),
        vec![None],
        "get of a missing key must be None"
    );
    assert_eq!(
        cx.store.get(&[]).await.unwrap(),
        Vec::<Option<Vec<u8>>>::new()
    );
}

async fn get_keeps_the_order_of_the_keys<D: Datastore>(cx: &Cx<'_, D>) {
    let p = cx.prefix();
    let (a, b, c) = (format!("{p}a"), format!("{p}b"), format!("{p}c"));
    cx.store
        .write(cx.token(), &[put(&a, b"A"), put(&c, b"C")])
        .await
        .unwrap();
    let got = cx.store.get(&[k(&c), k(&b), k(&a), k(&c)]).await.unwrap();
    assert_eq!(
        got,
        vec![
            Some(b"C".to_vec()),
            None,
            Some(b"A".to_vec()),
            Some(b"C".to_vec())
        ],
        "get must answer in the order of the keys asked, one entry per key"
    );
}

async fn scan_filters_by_prefix_in_byte_order<D: Datastore>(cx: &Cx<'_, D>) {
    let p = cx.prefix();
    // `{p}B` sorts before `{p}a` in byte order; the sibling prefix must not leak in.
    let sibling = format!("{}x/", p.trim_end_matches('/'));
    let ops = [
        put(&format!("{p}b"), b"1"),
        put(&format!("{p}a"), b"2"),
        put(&format!("{p}B"), b"3"),
        put(&format!("{p}a/deep"), b"4"),
        put(&format!("{sibling}a"), b"5"),
    ];
    cx.store.write(cx.token(), &ops).await.unwrap();
    assert_eq!(
        scan_keys(cx, &p, None, 100).await,
        vec![
            format!("{p}B"),
            format!("{p}a"),
            format!("{p}a/deep"),
            format!("{p}b")
        ],
        "scan returns exactly the keys under the prefix, in byte order"
    );
    let entries = cx.store.scan(&k(&p), None, 100).await.unwrap();
    assert_eq!(entries[0].1, b"3".to_vec(), "scan returns the values");
    assert!(
        scan_keys(cx, &format!("{p}zzz"), None, 100)
            .await
            .is_empty(),
        "a prefix with no keys scans empty"
    );
}

async fn scan_resumes_strictly_after_a_key<D: Datastore>(cx: &Cx<'_, D>) {
    let p = cx.prefix();
    let ops: Vec<_> = ["a", "b", "c", "d"]
        .iter()
        .map(|s| put(&format!("{p}{s}"), b"v"))
        .collect();
    cx.store.write(cx.token(), &ops).await.unwrap();
    assert_eq!(
        scan_keys(cx, &p, Some(&format!("{p}b")), 100).await,
        vec![format!("{p}c"), format!("{p}d")],
        "scan returns keys strictly after `after`"
    );
    // `after` need not exist as a key.
    assert_eq!(
        scan_keys(cx, &p, Some(&format!("{p}bb")), 100).await,
        vec![format!("{p}c"), format!("{p}d")]
    );
    assert!(
        scan_keys(cx, &p, Some(&format!("{p}d")), 100)
            .await
            .is_empty()
    );
    // `after` below the prefix changes nothing.
    assert_eq!(scan_keys(cx, &p, Some("!"), 100).await.len(), 4);
}

async fn scan_stops_at_the_limit<D: Datastore>(cx: &Cx<'_, D>) {
    let p = cx.prefix();
    let ops: Vec<_> = (0..5).map(|i| put(&format!("{p}{i}"), b"v")).collect();
    cx.store.write(cx.token(), &ops).await.unwrap();
    assert_eq!(
        scan_keys(cx, &p, None, 2).await,
        vec![format!("{p}0"), format!("{p}1")],
        "scan returns at most `limit` keys"
    );
    // Paging with `after` walks the whole prefix exactly once.
    let mut seen = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = scan_keys(cx, &p, after.as_deref(), 2).await;
        if page.is_empty() {
            break;
        }
        after = page.last().cloned();
        seen.extend(page);
    }
    let all: Vec<_> = (0..5).map(|i| format!("{p}{i}")).collect();
    assert_eq!(seen, all);
}

async fn write_applies_every_op<D: Datastore>(cx: &Cx<'_, D>) {
    let p = cx.prefix();
    let (a, b, c) = (format!("{p}a"), format!("{p}b"), format!("{p}c"));
    cx.store
        .write(cx.token(), &[put(&a, b"1"), put(&b, b"2")])
        .await
        .unwrap();
    cx.store
        .write(cx.token(), &[put(&a, b"1b"), delete(&b), put(&c, b"3")])
        .await
        .unwrap();
    assert_eq!(
        cx.store.get(&[k(&a), k(&b), k(&c)]).await.unwrap(),
        vec![Some(b"1b".to_vec()), None, Some(b"3".to_vec())],
        "a write applies all of its ops"
    );
    cx.store.write(cx.token(), &[]).await.unwrap();
    cx.store
        .write(cx.token(), &[delete(&format!("{p}never"))])
        .await
        .unwrap();
}

async fn a_lower_token_is_fenced_and_changes_nothing<D: Datastore>(cx: &Cx<'_, D>) {
    let p = cx.prefix();
    let (a, b) = (format!("{p}a"), format!("{p}b"));
    let low = cx.token();
    let high = cx.token();
    cx.store.write(high, &[put(&a, b"1")]).await.unwrap();
    let err = cx
        .store
        .write(low, &[put(&a, b"2"), put(&b, b"2"), delete(&a)])
        .await
        .unwrap_err();
    assert_eq!(err.kind, PortErrorKind::Fenced, "a lower token is fenced");
    assert_eq!(
        cx.store.get(&[k(&a), k(&b)]).await.unwrap(),
        vec![Some(b"1".to_vec()), None],
        "a fenced write changes nothing, none of its ops"
    );
}

async fn a_lower_token_is_fenced_even_with_no_ops<D: Datastore>(cx: &Cx<'_, D>) {
    let low = cx.token();
    let high = cx.token();
    cx.store.write(high, &[]).await.unwrap();
    let err = cx.store.write(low, &[]).await.unwrap_err();
    assert_eq!(
        err.kind,
        PortErrorKind::Fenced,
        "a lower token is fenced even for an empty batch"
    );
}

async fn an_equal_token_is_accepted<D: Datastore>(cx: &Cx<'_, D>) {
    let p = cx.prefix();
    let a = format!("{p}a");
    let token = cx.token();
    cx.store.write(token, &[put(&a, b"1")]).await.unwrap();
    cx.store
        .write(token, &[put(&a, b"2")])
        .await
        .expect("an equal token is accepted");
    assert_eq!(value(cx, &a).await, Some(b"2".to_vec()));
}

async fn a_higher_token_becomes_the_new_highest<D: Datastore>(cx: &Cx<'_, D>) {
    let p = cx.prefix();
    let a = format!("{p}a");
    let first = cx.token();
    let second = cx.token();
    let third = cx.token();
    cx.store.write(first, &[put(&a, b"1")]).await.unwrap();
    cx.store
        .write(second, &[put(&a, b"2")])
        .await
        .expect("a higher token is accepted");
    let err = cx.store.write(first, &[put(&a, b"3")]).await.unwrap_err();
    assert_eq!(
        err.kind,
        PortErrorKind::Fenced,
        "the token that was highest before is now stale"
    );
    cx.store.write(third, &[]).await.unwrap();
    let err = cx.store.write(second, &[put(&a, b"4")]).await.unwrap_err();
    assert_eq!(
        err.kind,
        PortErrorKind::Fenced,
        "even an empty write moves the highest token"
    );
    assert_eq!(value(cx, &a).await, Some(b"2".to_vec()));
}

async fn reads_take_no_token<D: Datastore>(cx: &Cx<'_, D>) {
    // The API gives `get` and `scan` no token, so there is nothing a violation could
    // break beyond reading back what was written; this only pins that they work.
    let p = cx.prefix();
    let a = format!("{p}a");
    cx.store.write(cx.token(), &[put(&a, b"1")]).await.unwrap();
    assert_eq!(value(cx, &a).await, Some(b"1".to_vec()));
    assert_eq!(scan_keys(cx, &p, None, 10).await, vec![a]);
}

async fn a_rejected_write_does_not_lower_the_bar<D: Datastore>(cx: &Cx<'_, D>) {
    let (t1, t2, t3) = (cx.token(), cx.token(), cx.token());
    cx.store.write(t3, &[]).await.unwrap();
    assert_eq!(
        cx.store.write(t1, &[]).await.unwrap_err().kind,
        PortErrorKind::Fenced
    );
    assert_eq!(
        cx.store.write(t2, &[]).await.unwrap_err().kind,
        PortErrorKind::Fenced,
        "a rejected write must not lower the highest token"
    );
    cx.store.write(t3, &[]).await.unwrap();
}

/// What one job of the half-applied probe saw.
#[derive(Debug, PartialEq)]
enum Probe {
    /// The writer's result.
    Wrote,
    /// The reader saw both keys equal on every read until the writer was done.
    Consistent,
    /// The reader saw the two keys differ.
    Torn(Vec<u8>, Vec<u8>),
    /// The reader ran out of reads before the writer was done: the probe proved nothing.
    CapReached,
}

/// Best effort: a writer flips two keys together while a reader reads both in one call.
/// Needs a multi-threaded runtime to mean anything.
async fn a_batch_is_never_seen_half_applied<D: Datastore>(cx: &Cx<'_, D>) {
    const FLIPS: usize = 300;
    const MAX_READS: usize = 1_000_000;

    struct DoneOnDrop<'a>(&'a AtomicBool);
    impl Drop for DoneOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let p = cx.prefix();
    let (a, b) = (format!("{p}a"), format!("{p}b"));
    let token = cx.token();
    cx.store
        .write(token, &[put(&a, b"A"), put(&b, b"A")])
        .await
        .unwrap();
    let done = AtomicBool::new(false);
    let writer: Job<'_, Probe> = Box::pin(async {
        // Sets `done` when the writer finishes or panics, so the reader always stops.
        let _signal = DoneOnDrop(&done);
        for _ in 0..FLIPS {
            for v in [b"B", b"A"] {
                cx.store
                    .write(token, &[put(&a, v), put(&b, v)])
                    .await
                    .unwrap();
            }
        }
        Probe::Wrote
    });
    let reader: Job<'_, Probe> = Box::pin(async {
        // The cap is a second safety; the writer's guard normally ends the loop.
        for _ in 0..MAX_READS {
            let finished = done.load(Ordering::SeqCst);
            let mut got = cx.store.get(&[k(&a), k(&b)]).await.unwrap().into_iter();
            let (x, y) = (got.next().unwrap().unwrap(), got.next().unwrap().unwrap());
            if x != y {
                return Probe::Torn(x, y);
            }
            if finished {
                return Probe::Consistent;
            }
        }
        Probe::CapReached
    });
    let results = super::in_parallel(vec![writer, reader]).await;
    match &results[1] {
        Probe::Torn(x, y) => panic!("a reader saw a half-applied batch: {x:?} and {y:?}"),
        Probe::CapReached => panic!(
            "the reader reached its cap of {MAX_READS} reads before the writer was done: the probe proved nothing"
        ),
        probe => assert_eq!(probe, &Probe::Consistent),
    }
}
