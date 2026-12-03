//! Caching wrappers for the secrets and configuration ports.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use crate::error::{ErrorClass, PortError};
use crate::ports::config::{ConfigProvider, VersionedSettings};
use crate::ports::secrets::{Secret, SecretVersion, Secrets};
use crate::settings::SecretRef;
use crate::time::{Clock, Timestamp};

fn is_fresh(fetched_at: Timestamp, now: Timestamp, ttl: Duration) -> bool {
    let ttl = chrono::Duration::from_std(ttl).unwrap_or(chrono::Duration::MAX);
    now < fetched_at
        .checked_add_signed(ttl)
        .unwrap_or(Timestamp::MAX_UTC)
}

#[derive(Default)]
struct SecretCache {
    entries: HashMap<SecretRef, (Timestamp, Secret)>,
    /// Versions reported rejected, per reference, until a `get` returns another version.
    rejected: HashMap<SecretRef, HashSet<SecretVersion>>,
}

impl SecretCache {
    fn is_rejected(&self, r: &SecretRef, version: &SecretVersion) -> bool {
        self.rejected
            .get(r)
            .is_some_and(|set| set.contains(version))
    }
}

/// Serves each secret from memory until `ttl` has passed on the clock. A version
/// reported rejected is never cached or served from the cache.
pub struct CachingSecrets<S> {
    inner: S,
    clock: Arc<dyn Clock>,
    ttl: Duration,
    cache: Mutex<SecretCache>,
    /// One async lock per reference: provider `get`s of a reference never overlap.
    fetching: Mutex<HashMap<SecretRef, Arc<tokio::sync::Mutex<()>>>>,
}

impl<S: Secrets> CachingSecrets<S> {
    pub fn new(inner: S, clock: Arc<dyn Clock>, ttl: Duration) -> Self {
        Self {
            inner,
            clock,
            ttl,
            cache: Mutex::new(SecretCache::default()),
            fetching: Mutex::new(HashMap::new()),
        }
    }

    fn cached(&self, r: &SecretRef, now: Timestamp) -> Option<Secret> {
        let cache = self.cache.lock().unwrap();
        match cache.entries.get(r) {
            Some((fetched_at, secret))
                if is_fresh(*fetched_at, now, self.ttl)
                    && !cache.is_rejected(r, &secret.version) =>
            {
                Some(secret.clone())
            }
            _ => None,
        }
    }
}

#[async_trait]
impl<S: Secrets> Secrets for CachingSecrets<S> {
    async fn get(&self, r: &SecretRef) -> Result<Secret, PortError> {
        if let Some(secret) = self.cached(r, self.clock.now()) {
            return Ok(secret);
        }
        let lock = self
            .fetching
            .lock()
            .unwrap()
            .entry(r.clone())
            .or_default()
            .clone();
        let _fetching = lock.lock().await;
        // A caller that waited may find the value its predecessor fetched.
        let now = self.clock.now();
        if let Some(secret) = self.cached(r, now) {
            return Ok(secret);
        }
        let secret = self.inner.get(r).await?;
        let mut cache = self.cache.lock().unwrap();
        if cache.is_rejected(r, &secret.version) {
            // The caller still gets what the provider said, but it is not kept.
            cache.entries.remove(r);
        } else {
            cache.rejected.remove(r);
            cache.entries.insert(r.clone(), (now, secret.clone()));
        }
        Ok(secret)
    }

    async fn report_rejected(
        &self,
        r: &SecretRef,
        version: &SecretVersion,
    ) -> Result<(), PortError> {
        let result = self.inner.report_rejected(r, version).await;
        let mut cache = self.cache.lock().unwrap();
        cache.entries.remove(r);
        cache
            .rejected
            .entry(r.clone())
            .or_default()
            .insert(version.clone());
        result
    }
}

/// Serves the settings from memory until `ttl` has passed on the clock. If the inner
/// provider fails with a transient error, the last value it gave is served, however
/// old; a permanent error propagates even when a value is cached.
pub struct CachingConfig<C> {
    inner: C,
    clock: Arc<dyn Clock>,
    ttl: Duration,
    cache: Mutex<Option<(Timestamp, Arc<VersionedSettings>)>>,
}

impl<C: ConfigProvider> CachingConfig<C> {
    pub fn new(inner: C, clock: Arc<dyn Clock>, ttl: Duration) -> Self {
        Self {
            inner,
            clock,
            ttl,
            cache: Mutex::new(None),
        }
    }
}

#[async_trait]
impl<C: ConfigProvider> ConfigProvider for CachingConfig<C> {
    async fn current(&self) -> Result<Arc<VersionedSettings>, PortError> {
        let now = self.clock.now();
        let cached = self.cache.lock().unwrap().clone();
        if let Some((fetched_at, value)) = &cached
            && is_fresh(*fetched_at, now, self.ttl)
        {
            return Ok(value.clone());
        }
        match self.inner.current().await {
            Ok(value) => {
                *self.cache.lock().unwrap() = Some((now, value.clone()));
                Ok(value)
            }
            Err(e) => match cached {
                Some((_, value)) if e.class() == ErrorClass::Transient => Ok(value),
                _ => Err(e),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{PortError, PortErrorKind};
    use crate::fakes::{FakeClock, StaticConfig, StaticSecrets};
    use crate::ports::config::{ConfigProvider, VersionedSettings};
    use crate::ports::secrets::Secrets;
    use crate::rules::testutil::t;
    use crate::settings::{SecretRef, Settings, SettingsVersion};
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Duration;

    fn settings() -> Settings {
        serde_json::from_value(serde_json::json!({
            "stripe": { "key": "env:STRIPE_KEY", "sources": { "webhooks": false, "poll_v1": true, "poll_v2": false } },
            "mappings": {} }))
        .unwrap()
    }

    #[tokio::test]
    async fn caching_secrets_refresh_on_ttl_and_on_rejection() {
        let inner = StaticSecrets::new();
        inner.set("k", &["v1"]);
        let clock = FakeClock::new(t(0));
        let c = CachingSecrets::new(
            inner.clone(),
            Arc::new(clock.clone()),
            Duration::from_secs(60),
        );
        let r = SecretRef("k".into());
        let first = c.get(&r).await.unwrap();
        c.get(&r).await.unwrap();
        assert_eq!(inner.gets(), 1);
        inner.set("k", &["v2"]);
        assert_eq!(c.get(&r).await.unwrap().values[0].expose(), "v1"); // still cached
        c.report_rejected(&r, &first.version).await.unwrap();
        assert_eq!(inner.rejected().len(), 1);
        assert_eq!(c.get(&r).await.unwrap().values[0].expose(), "v2"); // asked again
        clock.advance(Duration::from_secs(61));
        c.get(&r).await.unwrap();
        assert_eq!(inner.gets(), 3);
    }

    /// A secrets provider whose `get` reads its answer at once but returns it only
    /// when the gate has a permit.
    struct Gated {
        inner: StaticSecrets,
        gate: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait]
    impl Secrets for Gated {
        async fn get(&self, r: &SecretRef) -> Result<Secret, PortError> {
            let answer = self.inner.get(r).await?;
            self.gate.acquire().await.unwrap().forget();
            Ok(answer)
        }

        async fn report_rejected(
            &self,
            r: &SecretRef,
            version: &crate::ports::secrets::SecretVersion,
        ) -> Result<(), PortError> {
            self.inner.report_rejected(r, version).await
        }
    }

    #[tokio::test]
    async fn a_rejected_version_that_arrives_late_is_returned_but_not_cached() {
        let inner = StaticSecrets::new();
        inner.set("k", &["v1"]);
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let c = Arc::new(CachingSecrets::new(
            Gated {
                inner: inner.clone(),
                gate: gate.clone(),
            },
            Arc::new(FakeClock::new(t(0))),
            Duration::from_secs(60),
        ));
        let r = SecretRef("k".into());

        // A get is in flight: the provider has answered v1 but not yet returned it.
        let late = {
            let (c, r) = (c.clone(), r.clone());
            tokio::spawn(async move { c.get(&r).await.unwrap() })
        };
        while inner.gets() < 1 {
            tokio::task::yield_now().await;
        }
        // v1 is rejected meanwhile, and the provider moves on to v2.
        let v1 = crate::ports::secrets::SecretVersion("1".into());
        c.report_rejected(&r, &v1).await.unwrap();
        inner.set("k", &["v2"]);
        gate.add_permits(1);
        let late = late.await.unwrap();
        assert_eq!(late.values[0].expose(), "v1"); // the provider is the authority
        assert_eq!(late.version, v1);

        // Not cached: the next get asks the provider again and sees v2.
        gate.add_permits(1);
        assert_eq!(c.get(&r).await.unwrap().values[0].expose(), "v2");
        assert_eq!(inner.gets(), 2);
        // v2 is cached normally.
        c.get(&r).await.unwrap();
        assert_eq!(inner.gets(), 2);
    }

    /// A provider that holds `get`s of one reference until released.
    struct BlockOne {
        inner: StaticSecrets,
        blocked: SecretRef,
        gate: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait]
    impl Secrets for BlockOne {
        async fn get(&self, r: &SecretRef) -> Result<Secret, PortError> {
            if *r == self.blocked {
                self.gate.acquire().await.unwrap().forget();
            }
            self.inner.get(r).await
        }

        async fn report_rejected(
            &self,
            r: &SecretRef,
            version: &crate::ports::secrets::SecretVersion,
        ) -> Result<(), PortError> {
            self.inner.report_rejected(r, version).await
        }
    }

    #[tokio::test]
    async fn concurrent_gets_at_expiry_call_the_provider_once() {
        let inner = StaticSecrets::new();
        inner.set("k", &["v1"]);
        let clock = FakeClock::new(t(0));
        let c = Arc::new(CachingSecrets::new(
            inner.clone(),
            Arc::new(clock.clone()),
            Duration::from_secs(60),
        ));
        let r = SecretRef("k".into());
        c.get(&r).await.unwrap();
        clock.advance(Duration::from_secs(61));
        inner.faults().hold();
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let (c, r) = (c.clone(), r.clone());
                tokio::spawn(async move { c.get(&r).await.unwrap() })
            })
            .collect();
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        inner.faults().release();
        for task in tasks {
            assert_eq!(task.await.unwrap().values[0].expose(), "v1");
        }
        assert_eq!(inner.gets(), 2); // the first fill, then one refresh
    }

    #[tokio::test]
    async fn gets_of_different_references_do_not_wait_for_each_other() {
        let inner = StaticSecrets::new();
        inner.set("a", &["va"]);
        inner.set("b", &["vb"]);
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let c = Arc::new(CachingSecrets::new(
            BlockOne {
                inner: inner.clone(),
                blocked: SecretRef("a".into()),
                gate: gate.clone(),
            },
            Arc::new(FakeClock::new(t(0))),
            Duration::from_secs(60),
        ));
        let a = {
            let c = c.clone();
            tokio::spawn(async move { c.get(&SecretRef("a".into())).await.unwrap() })
        };
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        let b = c.get(&SecretRef("b".into())).await.unwrap();
        assert_eq!(b.values[0].expose(), "vb");
        assert!(!a.is_finished());
        gate.add_permits(1);
        assert_eq!(a.await.unwrap().values[0].expose(), "va");
    }

    #[tokio::test]
    async fn a_rejection_reported_during_a_fetch_is_not_cached_by_it() {
        let inner = StaticSecrets::new();
        inner.set("k", &["v1"]);
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let c = Arc::new(CachingSecrets::new(
            Gated {
                inner: inner.clone(),
                gate: gate.clone(),
            },
            Arc::new(FakeClock::new(t(0))),
            Duration::from_secs(60),
        ));
        let r = SecretRef("k".into());
        let fetch = {
            let (c, r) = (c.clone(), r.clone());
            tokio::spawn(async move { c.get(&r).await.unwrap() })
        };
        while inner.gets() < 1 {
            tokio::task::yield_now().await;
        }
        let v1 = crate::ports::secrets::SecretVersion("1".into());
        c.report_rejected(&r, &v1).await.unwrap();
        gate.add_permits(1);
        assert_eq!(fetch.await.unwrap().version, v1);
        gate.add_permits(1);
        c.get(&r).await.unwrap();
        assert_eq!(inner.gets(), 2);
    }

    /// A provider that fails on demand and counts its calls.
    struct Flaky {
        inner: StaticConfig,
        failing: Arc<AtomicBool>,
        calls: Arc<AtomicU64>,
    }

    #[async_trait]
    impl ConfigProvider for Flaky {
        async fn current(&self) -> Result<Arc<VersionedSettings>, PortError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.failing.load(Ordering::SeqCst) {
                return Err(PortError::new(PortErrorKind::Unavailable, "down"));
            }
            self.inner.current().await
        }
    }

    #[tokio::test]
    async fn caching_config_serves_the_last_value_through_a_transient_outage_only() {
        let inner = StaticConfig::new(settings());
        let failing = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicU64::new(0));
        let clock = FakeClock::new(t(0));
        let c = CachingConfig::new(
            Flaky {
                inner: inner.clone(),
                failing: failing.clone(),
                calls: calls.clone(),
            },
            Arc::new(clock.clone()),
            Duration::from_secs(10),
        );
        let first = c.current().await.unwrap();
        c.current().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(inner.fetches(), 1);
        assert_eq!(first.version, SettingsVersion("1".into()));

        clock.advance(Duration::from_secs(11));
        inner.set(settings());
        let second = c.current().await.unwrap();
        assert_eq!(second.version, SettingsVersion("2".into()));
        assert_eq!(inner.fetches(), 2);

        failing.store(true, Ordering::SeqCst);
        clock.advance(Duration::from_secs(11));
        let through_outage = c.current().await.unwrap();
        assert!(Arc::ptr_eq(&second, &through_outage));
        assert_eq!(inner.fetches(), 2);
        // Every call after the ttl still tries the inner provider first.
        let tried = calls.load(Ordering::SeqCst);
        assert_eq!(tried, 3);
        let again = c.current().await.unwrap();
        assert!(Arc::ptr_eq(&second, &again));
        assert_eq!(calls.load(Ordering::SeqCst), tried + 1);
        let and_again = c.current().await.unwrap();
        assert!(Arc::ptr_eq(&second, &and_again));
        assert_eq!(calls.load(Ordering::SeqCst), tried + 2);

        // A permanent error is not an outage: it propagates despite the cached value.
        failing.store(false, Ordering::SeqCst);
        inner
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::Unauthorized, "revoked"));
        assert_eq!(
            c.current().await.unwrap_err().kind,
            PortErrorKind::Unauthorized
        );
        failing.store(true, Ordering::SeqCst);

        let cold = CachingConfig::new(
            Flaky {
                inner,
                failing,
                calls,
            },
            Arc::new(clock),
            Duration::from_secs(10),
        );
        assert_eq!(
            cold.current().await.unwrap_err().kind,
            PortErrorKind::Unavailable
        );
    }
}
