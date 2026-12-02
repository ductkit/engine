//! The contract every `Lock` implementation must pass.
//!
//! Every block uses a fresh pipeline ID, so the lock may be shared and non-empty. The
//! suite never reads a clock: `advance` moves the lock's own time forward.

use std::collections::hash_map::RandomState;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::Job;
use crate::error::PortErrorKind;
use crate::ids::PipelineId;
use crate::ports::lock::{Lease, Lock};

const TTL: Duration = Duration::from_secs(30);

/// Needs a multi-thread runtime (`#[tokio::test(flavor = "multi_thread")]`) for its
/// concurrency probes.
/// Runs every contract block. `advance(d)` moves the lock's time forward by `d`.
pub async fn run<L: Lock, F, Fut>(lock: &L, advance: F)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let cx = Cx::new(lock, &advance);
    acquire_of_a_free_lock_grants_a_lease(&cx).await;
    acquire_while_held_returns_none(&cx).await;
    pipelines_are_independent(&cx).await;
    acquire_after_expiry_takes_over_with_a_greater_token(&cx).await;
    renew_extends_the_lease_with_the_same_token(&cx).await;
    renew_after_takeover_or_expiry_is_fenced(&cx).await;
    release_frees_the_lock_cleanly(&cx).await;
    expiry_without_release_is_not_clean(&cx).await;
    release_of_a_lost_lease_is_ok_and_harmless(&cx).await;
    stale_lease_of_the_same_holder_is_not_the_current_one(&cx).await;
    concurrent_acquires_grant_exactly_one_lease(&cx).await;
    release_after_expiry_is_not_clean(&cx).await;
}

struct Cx<'a, L, F> {
    lock: &'a L,
    advance: &'a F,
    tag: String,
    blocks: AtomicU64,
}

impl<'a, L: Lock, F, Fut> Cx<'a, L, F>
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    fn new(lock: &'a L, advance: &'a F) -> Self {
        static RUNS: AtomicU64 = AtomicU64::new(0);
        let random = RandomState::new().build_hasher().finish();
        Cx {
            lock,
            advance,
            tag: format!(
                "contract-{random:x}-{}",
                RUNS.fetch_add(1, Ordering::Relaxed)
            ),
            blocks: AtomicU64::new(0),
        }
    }

    /// A pipeline no other block (or run) has used.
    fn pipeline(&self) -> PipelineId {
        PipelineId(format!(
            "{}-p{}",
            self.tag,
            self.blocks.fetch_add(1, Ordering::Relaxed)
        ))
    }

    async fn advance(&self, d: Duration) {
        (self.advance)(d).await
    }

    async fn acquire(&self, pipeline: &PipelineId, holder: &str) -> Option<Lease> {
        self.lock.acquire(pipeline, holder, TTL).await.unwrap()
    }

    async fn must_acquire(&self, pipeline: &PipelineId, holder: &str) -> Lease {
        self.acquire(pipeline, holder)
            .await
            .unwrap_or_else(|| panic!("{holder} should have acquired {pipeline:?}"))
    }
}

macro_rules! secs {
    ($n:expr) => {
        Duration::from_secs($n)
    };
}

async fn acquire_of_a_free_lock_grants_a_lease<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let p = cx.pipeline();
    let lease = cx.must_acquire(&p, "a").await;
    assert_eq!(lease.pipeline, p);
    assert_eq!(lease.holder, "a");
    assert_eq!(
        lease.expires_at - lease.acquired_at,
        chrono::Duration::from_std(TTL).unwrap(),
        "expires_at is now + ttl"
    );
    assert!(
        lease.previous_released_cleanly,
        "the very first acquisition is clean"
    );
}

async fn acquire_while_held_returns_none<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let p = cx.pipeline();
    cx.must_acquire(&p, "a").await;
    assert!(
        cx.acquire(&p, "b").await.is_none(),
        "another holder's unexpired lease blocks acquire"
    );
    cx.advance(TTL / 2).await;
    assert!(
        cx.acquire(&p, "b").await.is_none(),
        "still blocked before the lease expires"
    );
    assert!(
        cx.acquire(&p, "a").await.is_none(),
        "the holder's own acquire is refused while its lease is unexpired (it must renew)"
    );
    let q = cx.pipeline();
    let lease = cx.must_acquire(&q, "a").await;
    cx.lock.renew(&lease, TTL).await.unwrap();
    assert!(
        cx.acquire(&q, "a").await.is_none(),
        "the holder's own acquire is refused after a renew as well"
    );
}

async fn pipelines_are_independent<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let (p, q) = (cx.pipeline(), cx.pipeline());
    cx.must_acquire(&p, "a").await;
    cx.must_acquire(&q, "b").await;
}

async fn acquire_after_expiry_takes_over_with_a_greater_token<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let p = cx.pipeline();
    let first = cx.must_acquire(&p, "a").await;
    cx.advance(TTL + secs!(1)).await;
    let second = cx.must_acquire(&p, "b").await;
    assert!(
        second.token > first.token,
        "a new lease has a strictly greater token"
    );
    assert_eq!(second.holder, "b");
    assert_eq!(
        second.expires_at - second.acquired_at,
        chrono::Duration::from_std(TTL).unwrap()
    );
    assert!(second.acquired_at >= first.expires_at);
    // The same holder coming back after its own expiry also gets a greater token.
    cx.advance(TTL + secs!(1)).await;
    let third = cx.must_acquire(&p, "b").await;
    assert!(third.token > second.token);
}

async fn renew_extends_the_lease_with_the_same_token<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let p = cx.pipeline();
    let lease = cx.must_acquire(&p, "a").await;
    cx.advance(TTL / 2).await;
    let renewed = cx.lock.renew(&lease, TTL).await.unwrap();
    assert_eq!(renewed.token, lease.token, "renew keeps the token");
    assert_eq!(renewed.holder, "a");
    assert_eq!(renewed.pipeline, p);
    assert!(
        renewed.expires_at > lease.expires_at,
        "renew moves expires_at later"
    );
    // The original expiry passes, yet the renewed lease still blocks others.
    cx.advance(TTL / 2 + secs!(1)).await;
    assert!(
        cx.acquire(&p, "b").await.is_none(),
        "a renewed lease holds past the original expiry"
    );
    // Renewing again from the renewed lease works too.
    let again = cx.lock.renew(&renewed, TTL).await.unwrap();
    assert_eq!(again.token, lease.token);
}

async fn renew_after_takeover_or_expiry_is_fenced<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    // After another holder acquired.
    let p = cx.pipeline();
    let a = cx.must_acquire(&p, "a").await;
    cx.advance(TTL + secs!(1)).await;
    let b = cx.must_acquire(&p, "b").await;
    let err = cx.lock.renew(&a, TTL).await.unwrap_err();
    assert_eq!(
        err.kind,
        PortErrorKind::Fenced,
        "renew after another holder acquired is fenced"
    );
    cx.lock
        .renew(&b, TTL)
        .await
        .expect("the current holder is not disturbed by a stale renew");

    // After expiry, with nobody else having acquired.
    let q = cx.pipeline();
    let lease = cx.must_acquire(&q, "a").await;
    cx.advance(TTL + secs!(1)).await;
    let err = cx.lock.renew(&lease, TTL).await.unwrap_err();
    assert_eq!(
        err.kind,
        PortErrorKind::Fenced,
        "renew after expiry is fenced"
    );
}

async fn release_frees_the_lock_cleanly<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let p = cx.pipeline();
    let a = cx.must_acquire(&p, "a").await;
    cx.lock.release(&a).await.unwrap();
    let b = cx
        .acquire(&p, "b")
        .await
        .expect("after release the next acquire succeeds at once");
    assert!(b.token > a.token);
    assert!(
        b.previous_released_cleanly,
        "after release the next lease reports a clean release"
    );
    // A release that was clean does not make a later expiry look clean.
    cx.advance(TTL + secs!(1)).await;
    let c = cx.must_acquire(&p, "c").await;
    assert!(!c.previous_released_cleanly);
}

async fn expiry_without_release_is_not_clean<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let p = cx.pipeline();
    cx.must_acquire(&p, "a").await;
    cx.advance(TTL + secs!(1)).await;
    let b = cx.must_acquire(&p, "b").await;
    assert!(
        !b.previous_released_cleanly,
        "after an expiry without release the flag is false"
    );
}

async fn release_of_a_lost_lease_is_ok_and_harmless<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let p = cx.pipeline();
    let a = cx.must_acquire(&p, "a").await;
    cx.advance(TTL + secs!(1)).await;
    let b = cx.must_acquire(&p, "b").await;
    cx.lock
        .release(&a)
        .await
        .expect("release of a lost lease is Ok");
    assert!(
        cx.acquire(&p, "c").await.is_none(),
        "a lost lease's release must not free the current holder's lease"
    );
    cx.lock
        .renew(&b, TTL)
        .await
        .expect("the current holder is undisturbed");
    // Releasing twice is fine, and the second release frees nothing new.
    cx.lock.release(&b).await.unwrap();
    cx.lock.release(&b).await.unwrap();
    let c = cx.must_acquire(&p, "c").await;
    cx.lock.release(&b).await.unwrap();
    assert!(
        cx.acquire(&p, "d").await.is_none(),
        "a stale release of b must not free c's lease"
    );
    assert!(c.token > b.token);
}

async fn stale_lease_of_the_same_holder_is_not_the_current_one<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    // Fencing is by token, not by holder name: `b` holds an old and a new lease.
    let p = cx.pipeline();
    let old_b = cx.must_acquire(&p, "b").await;
    cx.advance(TTL + secs!(1)).await;
    let new_b = cx.must_acquire(&p, "b").await;
    assert!(new_b.token > old_b.token);
    let err = cx.lock.renew(&old_b, TTL).await.unwrap_err();
    assert_eq!(
        err.kind,
        PortErrorKind::Fenced,
        "renew of an old lease is fenced even for the same holder name"
    );
    cx.lock.release(&old_b).await.expect("stale release is Ok");
    assert!(
        cx.acquire(&p, "c").await.is_none(),
        "releasing an old lease must not free the new one"
    );
    cx.lock
        .renew(&new_b, TTL)
        .await
        .expect("the new lease is undisturbed");
}

/// Best effort: needs a multi-threaded runtime to race for real.
async fn concurrent_acquires_grant_exactly_one_lease<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    const CONTENDERS: usize = 16;
    let p = cx.pipeline();
    let lock = cx.lock;
    let jobs: Vec<Job<'_, Option<Lease>>> = (0..CONTENDERS)
        .map(|i| {
            let (p, holder) = (p.clone(), format!("h{i}"));
            Box::pin(async move { lock.acquire(&p, &holder, TTL).await.unwrap() })
                as Job<'_, Option<Lease>>
        })
        .collect();
    let granted = super::in_parallel(jobs).await.into_iter().flatten().count();
    assert_eq!(granted, 1, "exactly one concurrent acquire may win");
}

async fn release_after_expiry_is_not_clean<L: Lock, F, Fut>(cx: &Cx<'_, L, F>)
where
    F: Fn(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let p = cx.pipeline();
    let a = cx.must_acquire(&p, "a").await;
    cx.advance(TTL + secs!(1)).await;
    cx.lock
        .release(&a)
        .await
        .expect("a release after expiry is Ok");
    let b = cx.must_acquire(&p, "b").await;
    assert!(
        !b.previous_released_cleanly,
        "a lease released only after it expired was not handed over cleanly, even with no takeover"
    );
}
