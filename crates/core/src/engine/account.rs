//! Platform account resolution (design rule 2, decision 14).

use crate::engine::{CALL_TIMEOUT, bounded};
use crate::error::{ErrorClass, PortError, PortErrorKind};
use crate::ids::{AccountId, FencingToken};
use crate::ports::datastore::{Datastore, StoreKey, StoreOp};
use crate::ports::stripe::StripeApi;
use crate::state::keys;
use crate::time::Clock;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AccountError {
    /// Transient or permanent per its class.
    #[error("stripe: {0}")]
    Stripe(PortError),
    #[error("store: {0}")]
    Store(PortError),
    /// Halts.
    #[error("key belongs to {}, settings expect {}", fetched.0, expected.0)]
    Mismatch {
        expected: AccountId,
        fetched: AccountId,
    },
    /// Halts.
    #[error("the key may not read its account and no expected_account is set")]
    Unknown,
    /// Halts.
    #[error("pipeline was first run for {}, key now belongs to {}", stored.0, now.0)]
    Changed { stored: AccountId, now: AccountId },
}

impl AccountError {
    /// Whether the pipeline must halt rather than retry. A fenced store write only
    /// means the lease was lost: the caller goes to standby.
    pub fn halts(&self) -> bool {
        match self {
            AccountError::Mismatch { .. }
            | AccountError::Unknown
            | AccountError::Changed { .. } => true,
            // A body that is not an account: the next try may be better.
            AccountError::Stripe(e) if e.kind == PortErrorKind::Other => false,
            AccountError::Stripe(e) | AccountError::Store(e) => {
                e.class() == ErrorClass::Permanent && e.kind != PortErrorKind::Fenced
            }
        }
    }
}

/// Design rule 2. Needs a writable lease: stores the ID on first run with `token`.
/// Each store call is bounded by `CALL_TIMEOUT` on `clock`. The Stripe call is as
/// bounded as `stripe` is: the engine passes its throttled stack, bounded under the
/// throttle (`bounded_stripe`), so time spent waiting for a token does not count. A
/// timeout is a transient error and does not halt.
pub async fn resolve_platform_account(
    stripe: &dyn StripeApi,
    store: &dyn Datastore,
    clock: &dyn Clock,
    expected: Option<&AccountId>,
    token: FencingToken,
) -> Result<AccountId, AccountError> {
    let resolved = match stripe.account().await {
        Ok(fetched) => match expected {
            Some(expected) if *expected != fetched => {
                return Err(AccountError::Mismatch {
                    expected: expected.clone(),
                    fetched,
                });
            }
            _ => fetched,
        },
        Err(e) if e.kind == PortErrorKind::NotPermitted => {
            expected.cloned().ok_or(AccountError::Unknown)?
        }
        Err(e) => return Err(AccountError::Stripe(e)),
    };

    let key = StoreKey(keys::PIPELINE_ACCOUNT.to_string());
    let keys = std::slice::from_ref(&key);
    let stored = bounded(clock, CALL_TIMEOUT, "account id read", store.get(keys))
        .await
        .map_err(AccountError::Store)?
        .into_iter()
        .next()
        .flatten();
    match stored {
        Some(bytes) => {
            let stored: AccountId = serde_json::from_slice(&bytes).map_err(|e| {
                AccountError::Store(PortError::new(
                    PortErrorKind::Invalid,
                    format!("{} is not a JSON string: {e}", keys::PIPELINE_ACCOUNT),
                ))
            })?;
            if stored != resolved {
                return Err(AccountError::Changed {
                    stored,
                    now: resolved,
                });
            }
        }
        None => {
            let value = serde_json::to_vec(&resolved.0).expect("a string serializes");
            let ops = [StoreOp::Put { key, value }];
            bounded(
                clock,
                CALL_TIMEOUT,
                "account id write",
                store.write(token, &ops),
            )
            .await
            .map_err(AccountError::Store)?;
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{CALL_TIMEOUT, bounded_stripe, testutil::finish};
    use crate::error::PortErrorKind;
    use crate::fakes::{FakeClock, FakeStripe, MemoryDatastore};
    use crate::ports::datastore::{StoreKey, StoreOp};
    use crate::rules::testutil::t;
    use crate::state::keys;
    use std::sync::Arc;
    use std::time::Duration;

    const TOKEN: FencingToken = FencingToken(7);

    fn acct(id: &str) -> AccountId {
        AccountId(id.into())
    }

    fn clock() -> FakeClock {
        FakeClock::new(t(0))
    }

    fn key() -> StoreKey {
        StoreKey(keys::PIPELINE_ACCOUNT.into())
    }

    async fn stored(store: &MemoryDatastore) -> Option<serde_json::Value> {
        store.get(&[key()]).await.unwrap()[0]
            .as_ref()
            .map(|v| serde_json::from_slice(v).unwrap())
    }

    #[tokio::test]
    async fn the_fetched_account_is_stored_on_first_run() {
        let stripe = FakeStripe::new(acct("acct_A"));
        let store = MemoryDatastore::new();
        let id = resolve_platform_account(&stripe, &store, &clock(), None, TOKEN)
            .await
            .unwrap();
        assert_eq!(id, acct("acct_A"));
        assert_eq!(stored(&store).await, Some(serde_json::json!("acct_A")));
        // A later start for the same account agrees with the stored ID.
        let again =
            resolve_platform_account(&stripe, &store, &clock(), Some(&acct("acct_A")), TOKEN)
                .await
                .unwrap();
        assert_eq!(again, acct("acct_A"));
    }

    #[tokio::test]
    async fn a_mismatch_with_expected_halts() {
        let stripe = FakeStripe::new(acct("acct_B"));
        let store = MemoryDatastore::new();
        let err = resolve_platform_account(&stripe, &store, &clock(), Some(&acct("acct_A")), TOKEN)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            AccountError::Mismatch {
                expected: acct("acct_A"),
                fetched: acct("acct_B"),
            }
        );
        assert!(err.halts());
        assert_eq!(stored(&store).await, None);
    }

    #[tokio::test]
    async fn a_malformed_account_body_does_not_halt() {
        let stripe = FakeStripe::new(acct("acct_A"));
        stripe
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::Other, "not an account"));
        let store = MemoryDatastore::new();
        let err = resolve_platform_account(&stripe, &store, &clock(), None, TOKEN)
            .await
            .unwrap_err();
        assert!(matches!(&err, AccountError::Stripe(e) if e.kind == PortErrorKind::Other));
        assert!(!err.halts());
    }

    #[tokio::test]
    async fn not_permitted_falls_back_to_expected() {
        let stripe = FakeStripe::new(acct("acct_B"));
        stripe
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::NotPermitted, "no"));
        let store = MemoryDatastore::new();
        let id = resolve_platform_account(&stripe, &store, &clock(), Some(&acct("acct_A")), TOKEN)
            .await
            .unwrap();
        assert_eq!(id, acct("acct_A"));
        assert_eq!(stored(&store).await, Some(serde_json::json!("acct_A")));
    }

    #[tokio::test]
    async fn not_permitted_without_expected_is_unknown() {
        let stripe = FakeStripe::new(acct("acct_B"));
        stripe
            .faults()
            .fail_next(1, PortError::new(PortErrorKind::NotPermitted, "no"));
        let store = MemoryDatastore::new();
        let err = resolve_platform_account(&stripe, &store, &clock(), None, TOKEN)
            .await
            .unwrap_err();
        assert_eq!(err, AccountError::Unknown);
        assert!(err.halts());
        assert_eq!(stored(&store).await, None);
    }

    #[tokio::test]
    async fn a_changed_account_halts_and_writes_nothing() {
        let store = MemoryDatastore::new();
        store
            .write(
                FencingToken(1),
                &[StoreOp::Put {
                    key: key(),
                    value: serde_json::to_vec("acct_A").unwrap(),
                }],
            )
            .await
            .unwrap();
        let stripe = FakeStripe::new(acct("acct_B"));
        let writes_before = store.faults().calls();
        let err = resolve_platform_account(&stripe, &store, &clock(), None, TOKEN)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            AccountError::Changed {
                stored: acct("acct_A"),
                now: acct("acct_B"),
            }
        );
        assert!(err.halts());
        // One get, no write.
        assert_eq!(store.faults().calls(), writes_before + 1);
        assert_eq!(stored(&store).await, Some(serde_json::json!("acct_A")));
    }

    #[tokio::test]
    async fn a_transient_stripe_error_does_not_halt() {
        let stripe = FakeStripe::new(acct("acct_A"));
        let unavailable = PortError::new(PortErrorKind::Unavailable, "down");
        stripe.faults().fail_next(1, unavailable.clone());
        let store = MemoryDatastore::new();
        let err = resolve_platform_account(&stripe, &store, &clock(), None, TOKEN)
            .await
            .unwrap_err();
        assert_eq!(err, AccountError::Stripe(unavailable));
        assert!(!err.halts());
        assert_eq!(stored(&store).await, None);
    }

    #[test]
    fn port_errors_halt_when_permanent_except_fenced() {
        let e = |kind| PortError::new(kind, "x");
        assert!(AccountError::Stripe(e(PortErrorKind::Unauthorized)).halts());
        assert!(AccountError::Store(e(PortErrorKind::Other)).halts());
        assert!(!AccountError::Store(e(PortErrorKind::Fenced)).halts());
        assert!(!AccountError::Stripe(e(PortErrorKind::Fenced)).halts());
        assert!(!AccountError::Store(e(PortErrorKind::Timeout)).halts());
    }

    #[tokio::test]
    async fn a_fenced_first_write_is_a_store_error() {
        let stripe = FakeStripe::new(acct("acct_A"));
        let store = MemoryDatastore::new();
        store.write(FencingToken(9), &[]).await.unwrap();
        let err = resolve_platform_account(&stripe, &store, &clock(), None, TOKEN)
            .await
            .unwrap_err();
        assert!(matches!(&err, AccountError::Store(e) if e.kind == PortErrorKind::Fenced));
        assert!(!err.halts());
    }

    /// Resolves in a task while the clock is driven; returns the result and the time
    /// it took on the clock.
    /// The Stripe call goes through `bounded_stripe`, as the engine wires it.
    async fn resolve_driven(
        stripe: &FakeStripe,
        store: &MemoryDatastore,
    ) -> (Result<AccountId, AccountError>, Duration) {
        let clock = clock();
        let s = bounded_stripe(
            Arc::new(stripe.clone()),
            Arc::new(clock.clone()),
            CALL_TIMEOUT,
        );
        let (d, c) = (store.clone(), clock.clone());
        let task =
            tokio::spawn(async move { resolve_platform_account(&*s, &d, &c, None, TOKEN).await });
        let result = finish(&clock, task, Duration::from_secs(61)).await;
        (result, (clock.now() - t(0)).to_std().unwrap())
    }

    #[tokio::test]
    async fn a_hung_stripe_call_times_out_without_halting() {
        let stripe = FakeStripe::new(acct("acct_A"));
        stripe.faults().hold();
        let store = MemoryDatastore::new();
        let (result, took) = resolve_driven(&stripe, &store).await;
        let err = result.unwrap_err();
        assert!(matches!(&err, AccountError::Stripe(e) if e.kind == PortErrorKind::Timeout));
        assert!(!err.halts());
        assert_eq!(took, CALL_TIMEOUT);
        assert_eq!(stored(&store).await, None);
    }

    #[tokio::test]
    async fn a_hung_store_call_times_out_without_halting() {
        let stripe = FakeStripe::new(acct("acct_A"));
        let store = MemoryDatastore::new();
        store.faults().hold();
        let (result, took) = resolve_driven(&stripe, &store).await;
        let err = result.unwrap_err();
        assert!(matches!(&err, AccountError::Store(e) if e.kind == PortErrorKind::Timeout));
        assert!(!err.halts());
        assert_eq!(took, CALL_TIMEOUT);
        store.faults().release();
        assert_eq!(stored(&store).await, None);
    }
}
