//! Caching wrappers for the secrets and configuration ports.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use crate::error::PortError;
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

/// Serves each secret from memory until `ttl` has passed on the clock.
pub struct CachingSecrets<S> {
    inner: S,
    clock: Arc<dyn Clock>,
    ttl: Duration,
    cache: Mutex<HashMap<SecretRef, (Timestamp, Secret)>>,
}

impl<S: Secrets> CachingSecrets<S> {
    pub fn new(inner: S, clock: Arc<dyn Clock>, ttl: Duration) -> Self {
        Self {
            inner,
            clock,
            ttl,
            cache: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl<S: Secrets> Secrets for CachingSecrets<S> {
    async fn get(&self, r: &SecretRef) -> Result<Secret, PortError> {
        let now = self.clock.now();
        {
            let cache = self.cache.lock().unwrap();
            if let Some((fetched_at, secret)) = cache.get(r)
                && is_fresh(*fetched_at, now, self.ttl)
            {
                return Ok(secret.clone());
            }
        }
        let secret = self.inner.get(r).await?;
        self.cache
            .lock()
            .unwrap()
            .insert(r.clone(), (now, secret.clone()));
        Ok(secret)
    }

    async fn report_rejected(
        &self,
        r: &SecretRef,
        version: &SecretVersion,
    ) -> Result<(), PortError> {
        self.cache.lock().unwrap().remove(r);
        self.inner.report_rejected(r, version).await
    }
}

/// Serves the settings from memory until `ttl` has passed on the clock. If the inner
/// provider fails, the last value it gave is served, however old.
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
                Some((_, value)) => Ok(value),
                None => Err(e),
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
    use std::sync::atomic::{AtomicBool, Ordering};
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

    /// A provider that fails on demand.
    struct Flaky {
        inner: StaticConfig,
        failing: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ConfigProvider for Flaky {
        async fn current(&self) -> Result<Arc<VersionedSettings>, PortError> {
            if self.failing.load(Ordering::SeqCst) {
                return Err(PortError::new(PortErrorKind::Unavailable, "down"));
            }
            self.inner.current().await
        }
    }

    #[tokio::test]
    async fn caching_config_serves_the_last_value_through_an_outage() {
        let inner = StaticConfig::new(settings());
        let failing = Arc::new(AtomicBool::new(false));
        let clock = FakeClock::new(t(0));
        let c = CachingConfig::new(
            Flaky {
                inner: inner.clone(),
                failing: failing.clone(),
            },
            Arc::new(clock.clone()),
            Duration::from_secs(10),
        );
        let first = c.current().await.unwrap();
        c.current().await.unwrap();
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

        let cold = CachingConfig::new(
            Flaky { inner, failing },
            Arc::new(clock),
            Duration::from_secs(10),
        );
        assert_eq!(
            cold.current().await.unwrap_err().kind,
            PortErrorKind::Unavailable
        );
    }
}
