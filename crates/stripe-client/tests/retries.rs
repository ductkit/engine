//! The classification of each response and the retry loop (design section 8). These tests use
//! the scripted adapter and the paused Tokio time.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use ductkit_stripe_client::ratelimit::{LimiterEvent, RetryBudgetConfig, full_jitter};
use ductkit_stripe_client::{
    Account, AccountId, ClientError, ClientEvent, Fetched, ListParams, Resource, Scope,
    StripeClient, StripeTransportError, Work,
};
use rand::SeedableRng;
use rand::rngs::StdRng;

fn fetch() -> Scope {
    Scope::new(Work::EntityFetch)
}

fn connected(id: &str) -> Account {
    Account::Connected(AccountId::new(id).unwrap())
}

/// The test config, with a concurrency limit on the endpoint template too.
fn client_with_endpoint_concurrency(api: Arc<Scripted>, events: &Events) -> StripeClient {
    let mut c = config();
    let account_conc = c.limiter.limit_templates["account:"].concurrency.clone();
    c.limiter
        .limit_templates
        .get_mut("endpoint:")
        .unwrap()
        .concurrency = account_conc;
    StripeClient::new(api, c, events.emitter()).unwrap()
}

/// Sends one retrieve of a customer in a scope. Each request gets the reply of `reply`.
async fn retrieve_with(
    scope: Scope,
    reply: impl Fn() -> Reply + Send + Sync + 'static,
) -> (
    Result<Fetched, ClientError>,
    Arc<Scripted>,
    StripeClient,
    Events,
) {
    let api = Scripted::new(move |_| reply());
    let events = Events::default();
    let client = client_with_endpoint_concurrency(api.clone(), &events);
    let r = client
        .scope(scope)
        .retrieve(Resource::Customer, "cus_1")
        .await;
    (r, api, client, events)
}

fn rate(client: &StripeClient, key: &str) -> f64 {
    client.snapshot().limit(key).unwrap().rate.unwrap()
}

fn concurrency(client: &StripeClient, key: &str) -> u32 {
    client.snapshot().limit(key).unwrap().concurrency.unwrap()
}

const ACCOUNT: &str = "account:platform";
const ENDPOINT: &str = "endpoint:platform:/v1/customers/{id}";

#[tokio::test(start_paused = true)]
async fn a_2xx_is_returned_after_one_attempt_and_changes_no_limit() {
    let (r, api, client, _) = retrieve_with(fetch(), || ok(obj("customer", "cus_1"))).await;
    assert!(matches!(r.unwrap(), Fetched::Found(o) if o.id == "cus_1"));
    assert_eq!(api.sent().len(), 1);
    assert_eq!(rate(&client, ACCOUNT), 10_000.0);
}

#[tokio::test(start_paused = true)]
async fn a_429_with_no_reason_or_global_rate_decreases_the_account_rate_and_is_retried() {
    for headers in [
        &[][..],
        &[("stripe-rate-limited-reason", "global-rate")][..],
        // A reason that this crate does not know is a 429 with no reason.
        &[("stripe-rate-limited-reason", "something-new")][..],
    ] {
        let (r, api, client, _) = retrieve_with(fetch(), move || {
            error_with(429, Some("rate_limit"), None, headers)
        })
        .await;
        assert!(
            matches!(r, Err(ClientError::Api { attempts: 3, .. })),
            "{r:?}"
        );
        assert_eq!(api.sent().len(), 3);
        assert!(rate(&client, ACCOUNT) < 10_000.0);
        assert_eq!(rate(&client, ENDPOINT), 10_000.0);
        assert_eq!(concurrency(&client, ACCOUNT), 1000);
    }
}

#[tokio::test(start_paused = true)]
async fn a_429_reason_that_the_client_does_not_know_sends_one_event_for_each_value() {
    let api = Scripted::new(|r| {
        let reason = if r.path.starts_with("/v1/customers/cus_3") {
            "other-new"
        } else {
            "something-new"
        };
        error_with(
            429,
            Some("rate_limit"),
            None,
            &[("stripe-rate-limited-reason", reason)],
        )
    });
    let events = Events::default();
    let client = StripeClient::new(api.clone(), config(), events.emitter()).unwrap();
    for id in ["cus_1", "cus_2", "cus_3"] {
        let r = client.scope(fetch()).retrieve(Resource::Customer, id).await;
        assert!(matches!(r, Err(ClientError::Api { .. })), "{r:?}");
    }
    assert_eq!(api.sent().len(), 9);
    let unknown: Vec<_> = events
        .own()
        .await
        .into_iter()
        .filter(|e| matches!(e, ClientEvent::UnknownRateLimitReason { .. }))
        .collect();
    assert_eq!(
        unknown,
        vec![
            ClientEvent::UnknownRateLimitReason {
                reason: "something-new".into()
            },
            ClientEvent::UnknownRateLimitReason {
                reason: "other-new".into()
            },
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn the_client_sends_unknown_rate_limit_reason_for_at_most_1000_values() {
    // Each request gets a 429 with a reason of its own.
    let api = Scripted::new(|r| {
        let id = r
            .path
            .split('?')
            .next()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap();
        let reason = format!("new-{id}");
        let mut reply = error(429, Some("rate_limit"), None);
        if let Reply::Response(resp) = &mut reply {
            resp.headers
                .insert("stripe-rate-limited-reason", reason.parse().unwrap());
        }
        reply
    });
    let events = Events::default();
    let mut c = config();
    c.retry.entity_fetch.max_attempts = 1;
    let client = StripeClient::new(api.clone(), c, events.emitter()).unwrap();
    for i in 0..1001 {
        let r = client
            .scope(fetch())
            .retrieve(Resource::Customer, &format!("cus_{i}"))
            .await;
        assert!(matches!(r, Err(ClientError::Api { .. })), "{r:?}");
    }
    let unknown = events
        .own()
        .await
        .iter()
        .filter(|e| matches!(e, ClientEvent::UnknownRateLimitReason { .. }))
        .count();
    assert_eq!(unknown, 1000);
}

#[tokio::test(start_paused = true)]
async fn a_429_with_a_known_reason_or_no_reason_sends_no_unknown_reason_event() {
    for headers in [
        &[][..],
        &[("stripe-rate-limited-reason", "global-rate")][..],
        &[("stripe-rate-limited-reason", "global-concurrency")][..],
        &[("stripe-rate-limited-reason", "endpoint-rate")][..],
        &[("stripe-rate-limited-reason", "endpoint-concurrency")][..],
        &[("stripe-rate-limited-reason", "resource-specific")][..],
        // An empty value is no reason.
        &[("stripe-rate-limited-reason", "")][..],
        &[("stripe-rate-limited-reason", "  ")][..],
    ] {
        let (_, _, _, events) = retrieve_with(fetch(), move || {
            error_with(429, Some("rate_limit"), None, headers)
        })
        .await;
        assert!(
            !events
                .own()
                .await
                .iter()
                .any(|e| matches!(e, ClientEvent::UnknownRateLimitReason { .. })),
            "{headers:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_429_global_concurrency_decreases_the_account_concurrency() {
    let (r, api, client, _) = retrieve_with(fetch(), || {
        error_with(
            429,
            None,
            None,
            &[("stripe-rate-limited-reason", "global-concurrency")],
        )
    })
    .await;
    assert!(r.is_err());
    assert_eq!(api.sent().len(), 3);
    assert!(concurrency(&client, ACCOUNT) < 1000);
    assert_eq!(rate(&client, ACCOUNT), 10_000.0);
}

#[tokio::test(start_paused = true)]
async fn a_429_endpoint_rate_decreases_the_endpoint_rate() {
    let (r, api, client, _) = retrieve_with(fetch(), || {
        error_with(
            429,
            None,
            None,
            &[("stripe-rate-limited-reason", "endpoint-rate")],
        )
    })
    .await;
    assert!(r.is_err());
    assert_eq!(api.sent().len(), 3);
    assert!(rate(&client, ENDPOINT) < 10_000.0);
    assert_eq!(rate(&client, ACCOUNT), 10_000.0);
}

#[tokio::test(start_paused = true)]
async fn a_429_endpoint_concurrency_decreases_the_endpoint_concurrency() {
    let (r, api, client, _) = retrieve_with(fetch(), || {
        error_with(
            429,
            None,
            None,
            &[("stripe-rate-limited-reason", "endpoint-concurrency")],
        )
    })
    .await;
    assert!(r.is_err());
    assert_eq!(api.sent().len(), 3);
    assert!(concurrency(&client, ENDPOINT) < 1000);
    assert_eq!(concurrency(&client, ACCOUNT), 1000);
}

#[tokio::test(start_paused = true)]
async fn the_keys_of_a_connected_account_name_the_account() {
    let scope = fetch().on(connected("acct_7"));
    let (r, _, client, _) = retrieve_with(scope, || error(429, None, None)).await;
    assert!(r.is_err());
    assert!(rate(&client, "account:acct_7") < 10_000.0);
    assert!(client.snapshot().limit(ACCOUNT).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_lock_timeout_or_a_resource_specific_429_is_retried_with_the_lock_base_and_no_effect() {
    for lock in [true, false] {
        let (r, api, client, _) = retrieve_with(fetch(), move || {
            if lock {
                error(429, Some("lock_timeout"), None)
            } else {
                error_with(
                    429,
                    None,
                    None,
                    &[("stripe-rate-limited-reason", "resource-specific")],
                )
            }
        })
        .await;
        assert!(r.is_err());
        let sent = api.sent();
        assert_eq!(sent.len(), 3);
        // lock_base_ms is 10, not base_ms (100): the delays are full jitter with the base 10.
        let mut rng = StdRng::seed_from_u64(42);
        let (base, cap) = (Duration::from_millis(10), Duration::from_millis(1000));
        for i in 0..2 {
            let want = full_jitter(base, cap, i as u32, &mut rng);
            let got = sent[i + 1].at - sent[i].at;
            assert!(
                got >= want && got <= want + Duration::from_millis(1),
                "{got:?} for {want:?}"
            );
        }
        assert_eq!(rate(&client, ACCOUNT), 10_000.0);
        assert_eq!(rate(&client, ENDPOINT), 10_000.0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_409_and_a_424_are_retried_with_no_effect() {
    for status in [409, 424] {
        let (r, api, client, _) = retrieve_with(fetch(), move || error(status, None, None)).await;
        assert!(
            matches!(r, Err(ClientError::Api { attempts: 3, .. })),
            "{r:?}"
        );
        assert_eq!(api.sent().len(), 3);
        assert_eq!(rate(&client, ACCOUNT), 10_000.0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_5xx_is_a_fault_and_is_retried() {
    let (r, api, _, events) = retrieve_with(fetch(), || error(503, None, None)).await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 3, .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 3);
    // Three faults do not open the breaker of the platform (min_failures 5).
    assert!(
        !events
            .all()
            .await
            .iter()
            .any(|e| matches!(e, ClientEvent::Limiter(LimiterEvent::BreakerOpened { .. })))
    );
}

#[tokio::test(start_paused = true)]
async fn faults_open_the_breaker_and_rate_limits_do_not() {
    // Two requests of three attempts: six faults open the breaker of the platform.
    let api = Scripted::new(|_| error(500, None, None));
    let events = Events::default();
    let cl = common::client(api.clone(), &events);
    for _ in 0..2 {
        let _ = cl
            .scope(fetch())
            .retrieve(Resource::Customer, "cus_1")
            .await;
    }
    assert!(events.all().await.iter().any(|e| matches!(
        e,
        ClientEvent::Limiter(LimiterEvent::BreakerOpened { node, .. }) if node.as_str() == "platform"
    )));

    // Six 429s are neutral: no breaker opens.
    let api = Scripted::new(|_| error(429, None, None));
    let events = Events::default();
    let cl = common::client(api.clone(), &events);
    for _ in 0..2 {
        let _ = cl
            .scope(fetch())
            .retrieve(Resource::Customer, "cus_1")
            .await;
    }
    assert!(
        !events
            .all()
            .await
            .iter()
            .any(|e| matches!(e, ClientEvent::Limiter(LimiterEvent::BreakerOpened { .. })))
    );
}

#[tokio::test(start_paused = true)]
async fn a_retryable_transport_error_is_retried() {
    let (r, api, _, _) = retrieve_with(fetch(), || {
        Reply::Transport(StripeTransportError::new("reset"))
    })
    .await;
    assert!(
        matches!(r, Err(ClientError::Transport { attempts: 3, .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_permanent_transport_error_is_not_retried() {
    let (r, api, _, _) = retrieve_with(fetch(), || {
        Reply::Transport(StripeTransportError::permanent("no key"))
    })
    .await;
    assert!(
        matches!(r, Err(ClientError::Transport { attempts: 1, .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 1);

    // A permanent transport error is neutral: six of them open no breaker.
    let api = Scripted::new(|_| Reply::Transport(StripeTransportError::permanent("no key")));
    let events = Events::default();
    let cl = common::client(api.clone(), &events);
    for _ in 0..6 {
        let _ = cl
            .scope(fetch())
            .retrieve(Resource::Customer, "cus_1")
            .await;
    }
    assert_eq!(api.sent().len(), 6);
    assert!(
        !events
            .all()
            .await
            .iter()
            .any(|e| matches!(e, ClientEvent::Limiter(LimiterEvent::BreakerOpened { .. })))
    );
}

#[tokio::test(start_paused = true)]
async fn an_attempt_that_does_not_finish_in_time_is_a_fault_and_is_retried() {
    let start = tokio::time::Instant::now();
    let (r, api, _, _) = retrieve_with(fetch(), || Reply::Hang).await;
    assert!(
        matches!(r, Err(ClientError::TimedOut { attempts: 3 })),
        "{r:?}"
    );
    let sent = api.sent();
    assert_eq!(sent.len(), 3);
    // attempt_timeout_ms is 5000.
    assert!(sent[1].at - sent[0].at >= Duration::from_millis(5000));
    assert!(start.elapsed() >= Duration::from_millis(15_000));
}

#[tokio::test(start_paused = true)]
async fn a_slow_attempt_that_finishes_in_time_succeeds() {
    let (r, api, _, _) = retrieve_with(fetch(), || {
        Reply::After(
            Duration::from_millis(4000),
            Box::new(ok(obj("customer", "cus_1"))),
        )
    })
    .await;
    assert!(matches!(r, Ok(Fetched::Found(_))));
    assert_eq!(api.sent().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_404_resource_missing_on_a_retrieve_is_not_found_and_a_success() {
    // Open the breaker of the platform with faults.
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let f = failing.clone();
    let api = Scripted::new(move |_| {
        if f.load(std::sync::atomic::Ordering::SeqCst) {
            error(500, None, None)
        } else {
            error(404, Some("resource_missing"), Some("id"))
        }
    });
    let events = Events::default();
    let client = client(api.clone(), &events);
    for _ in 0..2 {
        let _ = client
            .scope(fetch())
            .retrieve(Resource::Customer, "cus_1")
            .await;
    }
    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(matches!(r, Ok(Fetched::NotFound)), "{r:?}");
    // The 404 was the probe of the half-open breaker. As a success, it closes the breaker.
    assert!(events.all().await.iter().any(|e| matches!(
        e,
        ClientEvent::Limiter(LimiterEvent::BreakerClosed { node }) if node.as_str() == "platform"
    )));
    let last = api.sent().len();
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(matches!(r, Ok(Fetched::NotFound)));
    assert_eq!(api.sent().len(), last + 1);
}

#[tokio::test(start_paused = true)]
async fn a_404_with_another_code_on_a_retrieve_is_an_api_error() {
    let (r, api, _, _) = retrieve_with(fetch(), || error(404, None, None)).await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 1, .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn another_400_or_404_backs_off_the_leaf_of_a_backfill_or_a_sweep_only() {
    for status in [400, 404] {
        for (work, backs_off) in [
            (Work::Backfill(Resource::Customer), true),
            (Work::Sweep(Resource::Customer), true),
            (Work::EntityFetch, false),
            (Work::EventPoll, false),
        ] {
            let api = Scripted::new(move |_| error(status, Some("parameter_unknown"), Some("foo")));
            let events = Events::default();
            let client = client(api.clone(), &events);
            let scope = Scope::new(work);
            let r = client
                .scope(scope.clone())
                .list(Resource::Customer, &ListParams::new())
                .await;
            assert!(
                matches!(r, Err(ClientError::Api { attempts: 1, .. })),
                "{r:?}"
            );
            assert_eq!(api.sent().len(), 1);
            let node = client.snapshot();
            let leaf = node.node(scope.path().as_str()).unwrap();
            assert_eq!(leaf.backoff_until.is_some(), backs_off, "{work:?} {status}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn account_invalid_on_a_connected_scope_backs_off_the_account() {
    for status in [401, 403] {
        let scope = Scope::new(Work::Backfill(Resource::Customer)).on(connected("acct_9"));
        let (r, api, client, events) =
            retrieve_with(scope, move || error(status, Some("account_invalid"), None)).await;
        match r {
            Err(ClientError::AccountInvalid { account, error }) => {
                assert_eq!(account.as_str(), "acct_9");
                assert_eq!(error.status.as_u16(), status);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(api.sent().len(), 1);
        assert!(events.own().await.contains(&ClientEvent::AccountInvalid {
            account: AccountId::new("acct_9").unwrap()
        }));
        let snap = client.snapshot();
        assert!(snap.node("connect/acct_9").unwrap().backoff_until.is_some());
        assert!(
            !events
                .own()
                .await
                .iter()
                .any(|e| matches!(e, ClientEvent::Unauthorized { .. }))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_401_on_the_platform_is_unauthorized_and_the_other_scopes_go_on() {
    let api = Scripted::new(|r| {
        if r.path.starts_with("/v1/customers") {
            error(401, Some("account_invalid"), None)
        } else {
            ok(obj("product", "prod_1"))
        }
    });
    let events = Events::default();
    let client = client(api.clone(), &events);
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(matches!(r, Err(ClientError::Unauthorized(_))), "{r:?}");
    assert_eq!(
        events.own().await,
        vec![ClientEvent::Unauthorized { scope: fetch() }]
    );
    // The client does not stop the other scopes.
    let r = client
        .scope(Scope::new(Work::EventPoll))
        .retrieve(Resource::Product, "prod_1")
        .await;
    assert!(matches!(r, Ok(Fetched::Found(_))));
}

#[tokio::test(start_paused = true)]
async fn a_403_and_other_4xx_are_not_retried_and_change_nothing() {
    for (status, code) in [
        (403, None),
        (403, Some("account_invalid")),
        (402, None),
        (405, None),
    ] {
        let (r, api, client, events) =
            retrieve_with(Scope::new(Work::Backfill(Resource::Customer)), move || {
                error(status, code, None)
            })
            .await;
        assert!(
            matches!(r, Err(ClientError::Api { attempts: 1, .. })),
            "{status}: {r:?}"
        );
        assert_eq!(api.sent().len(), 1);
        assert!(events.own().await.is_empty(), "{:?}", events.own().await);
        let snap = client.snapshot();
        let leaf = snap.node("platform/bulk/backfill/customer").unwrap();
        assert!(leaf.backoff_until.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn stripe_should_retry_wins_over_the_retry_column() {
    let (r, api, _, _) = retrieve_with(fetch(), || {
        error_with(500, None, None, &[("stripe-should-retry", "false")])
    })
    .await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 1, .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 1);

    let (r, api, _, _) = retrieve_with(fetch(), || {
        error_with(400, None, None, &[("stripe-should-retry", "true")])
    })
    .await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 3, .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn the_delays_follow_full_jitter_with_the_seed_and_each_retry_sends_an_event() {
    let (r, api, _, events) = retrieve_with(fetch(), || error(500, None, None)).await;
    assert!(r.is_err());
    let mut rng = StdRng::seed_from_u64(42);
    let (base, cap) = (Duration::from_millis(100), Duration::from_millis(1000));
    let want = [
        full_jitter(base, cap, 0, &mut rng),
        full_jitter(base, cap, 1, &mut rng),
    ];
    let sent = api.sent();
    // The Tokio timer has a resolution of 1 ms: a delay ends at most 1 ms later.
    for (i, w) in want.iter().enumerate() {
        let got = sent[i + 1].at - sent[i].at;
        assert!(
            got >= *w && got <= *w + Duration::from_millis(1),
            "{got:?} for {w:?}"
        );
    }
    let retries: Vec<_> = events
        .own()
        .await
        .into_iter()
        .filter_map(|e| match e {
            ClientEvent::Retry {
                scope,
                route,
                attempt,
                delay,
                error,
            } => {
                assert_eq!(scope, fetch());
                assert_eq!(route, "/v1/customers/{id}");
                assert!(error.contains("500"), "{error}");
                Some((attempt, delay))
            }
            _ => None,
        })
        .collect();
    assert_eq!(retries, vec![(1, want[0]), (2, want[1])]);
}

#[tokio::test(start_paused = true)]
async fn a_request_stops_after_max_attempts_with_the_last_error_and_gives_up() {
    let n = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let c = n.clone();
    let (r, api, _, events) = retrieve_with(fetch(), move || {
        let i = c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if i < 2 {
            error(500, None, None)
        } else {
            error(503, None, None)
        }
    })
    .await;
    match r {
        Err(ClientError::Api { error, attempts }) => {
            assert_eq!(attempts, 3);
            assert_eq!(error.status.as_u16(), 503);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(api.sent().len(), 3);
    let gave_up: Vec<_> = events
        .own()
        .await
        .into_iter()
        .filter(|e| matches!(e, ClientEvent::GaveUp { .. }))
        .collect();
    match &gave_up[..] {
        [
            ClientEvent::GaveUp {
                scope,
                route,
                attempts,
                error,
            },
        ] => {
            assert_eq!(scope, &fetch());
            assert_eq!(route, "/v1/customers/{id}");
            assert_eq!(*attempts, 3);
            assert!(error.contains("503"), "{error}");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_failure_with_no_retry_sends_no_give_up() {
    let (_, _, _, events) = retrieve_with(fetch(), || error(400, None, None)).await;
    assert!(events.own().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_retry_with_no_budget_gives_retry_budget_exhausted() {
    let api = Scripted::new(|_| error(500, None, None));
    let events = Events::default();
    let mut c = config();
    c.limiter.root.retry_budget = Some(RetryBudgetConfig {
        ratio: 0.0,
        min_per_second: 0.0,
        max: 1.0,
    });
    let client = StripeClient::new(api.clone(), c, events.emitter()).unwrap();
    let r = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    match r {
        Err(ClientError::RetryBudgetExhausted { node, last }) => {
            assert_eq!(node.as_str(), "");
            assert!(
                matches!(*last, ClientError::Api { attempts: 2, .. }),
                "{last:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(api.sent().len(), 2);
    let gave_up: Vec<_> = events
        .own()
        .await
        .into_iter()
        .filter(|e| matches!(e, ClientEvent::GaveUp { .. }))
        .collect();
    assert!(
        matches!(&gave_up[..], [ClientEvent::GaveUp { attempts: 2, .. }]),
        "{gave_up:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_budget_that_another_request_used_refuses_the_first_retry() {
    // The first request uses the only token of the budget on its retry, which succeeds. The
    // second request then fails once, and the budget refuses its first retry.
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let api =
        Scripted::new(
            move |_| match counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                1 => ok(obj("customer", "cus_1")),
                _ => error(500, None, None),
            },
        );
    let events = Events::default();
    let mut c = config();
    c.limiter.root.retry_budget = Some(RetryBudgetConfig {
        ratio: 0.0,
        min_per_second: 0.0,
        max: 1.0,
    });
    let client = StripeClient::new(api.clone(), c, events.emitter()).unwrap();
    let first = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(matches!(first, Ok(Fetched::Found(_))), "{first:?}");
    let second = client
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_2")
        .await;
    match second {
        Err(ClientError::RetryBudgetExhausted { node, last }) => {
            assert_eq!(node.as_str(), "");
            assert!(
                matches!(*last, ClientError::Api { attempts: 1, .. }),
                "{last:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(api.sent().len(), 3);
    let b = &api.sent()[2].request;
    assert!(b.path.starts_with("/v1/customers/cus_2?"), "{b:?}");
    let retries: Vec<_> = events
        .own()
        .await
        .into_iter()
        .filter(|e| matches!(e, ClientEvent::Retry { .. }))
        .collect();
    assert!(
        matches!(
            &retries[..],
            [
                ClientEvent::Retry { attempt: 1, .. },
                ClientEvent::Retry { attempt: 1, .. }
            ]
        ),
        "{retries:?}"
    );
    let gave_up: Vec<_> = events
        .own()
        .await
        .into_iter()
        .filter(|e| matches!(e, ClientEvent::GaveUp { .. }))
        .collect();
    assert!(
        matches!(&gave_up[..], [ClientEvent::GaveUp { attempts: 1, .. }]),
        "{gave_up:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_retry_settings_are_by_kind_of_work() {
    let api = Scripted::new(|_| error(500, None, None));
    let events = Events::default();
    let mut c = config();
    c.retry.sweep.max_attempts = 1;
    c.retry.backfill.max_attempts = 2;
    let client = StripeClient::new(api.clone(), c, events.emitter()).unwrap();
    let account = connected("acct_3");
    let cases = [
        (Scope::new(Work::Sweep(Resource::Customer)), 1),
        (Scope::new(Work::Backfill(Resource::Customer)), 2),
        (
            Scope::new(Work::Sweep(Resource::Customer)).on(account.clone()),
            1,
        ),
        (Scope::new(Work::EntityFetch).on(account), 3),
    ];
    for (scope, attempts) in cases {
        let r = client
            .scope(scope)
            .retrieve(Resource::Customer, "cus_1")
            .await;
        match r {
            Err(ClientError::Api { attempts: a, .. }) => assert_eq!(a, attempts),
            other => panic!("{other:?}"),
        }
    }
}

/// Sends `n` requests with `run`, and returns true if a breaker opened.
async fn breaker_opens<F, Fut>(
    reply: impl Fn(&ductkit_stripe_client::StripeRequest) -> Reply + Send + Sync + 'static,
    run: F,
) -> bool
where
    F: Fn(StripeClient) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let api = Scripted::new(reply);
    let events = Events::default();
    let cl = common::client(api.clone(), &events);
    for _ in 0..6 {
        run(cl.clone()).await;
    }
    assert!(api.sent().len() >= 6);
    events
        .all()
        .await
        .iter()
        .any(|e| matches!(e, ClientEvent::Limiter(LimiterEvent::BreakerOpened { .. })))
}

async fn retrieve_in(cl: StripeClient, scope: Scope) {
    let _ = cl.scope(scope).retrieve(Resource::Customer, "cus_1").await;
}

#[tokio::test(start_paused = true)]
async fn each_row_gives_its_health_to_the_breaker() {
    // Fault: a time-out and a transport error that can be retried open the breaker.
    assert!(breaker_opens(|_| Reply::Hang, |cl| retrieve_in(cl, fetch())).await);
    assert!(
        breaker_opens(
            |_| Reply::Transport(StripeTransportError::new(std::io::Error::other("reset"))),
            |cl| retrieve_in(cl, fetch())
        )
        .await
    );
    // Neutral: these replies open no breaker.
    for status in [409, 424, 400, 404, 401, 403, 422] {
        assert!(
            !breaker_opens(
                move |_| error(status, None, None),
                |cl| retrieve_in(cl, fetch())
            )
            .await,
            "{status}"
        );
    }
    for status in [401, 403] {
        assert!(
            !breaker_opens(
                move |_| error(status, Some("account_invalid"), None),
                |cl| retrieve_in(cl, fetch().on(connected("acct_1")))
            )
            .await,
            "{status}"
        );
    }
    // A 400 or 404 on a sweep: Neutral, with a backoff of the leaf.
    assert!(
        !breaker_opens(
            |_| error(404, None, None),
            |cl| retrieve_in(cl, Scope::new(Work::Sweep(Resource::Customer)))
        )
        .await
    );
    // ParentNotFound and CursorNotFound.
    assert!(
        !breaker_opens(
            |_| error(404, Some("resource_missing"), Some("customer")),
            |cl| async move {
                let p = ListParams::new().parent("cus_1");
                let r = cl.scope(fetch()).list(Resource::PaymentMethod, &p).await;
                assert!(
                    matches!(r, Err(ClientError::ParentNotFound { .. })),
                    "{r:?}"
                );
            }
        )
        .await
    );
    assert!(
        !breaker_opens(
            |_| error(400, Some("resource_missing"), Some("starting_after")),
            |cl| async move {
                let p = ListParams::new().after("cus_9");
                let r = cl.scope(fetch()).list(Resource::Customer, &p).await;
                assert!(
                    matches!(r, Err(ClientError::CursorNotFound { .. })),
                    "{r:?}"
                );
            }
        )
        .await
    );
    // A 400 or a 404 on a sub-list.
    for status in [400, 404] {
        assert!(
            !breaker_opens(
                move |r| {
                    if r.path.contains("/lines") {
                        error(status, Some("resource_missing"), None)
                    } else {
                        let mut inv = obj("invoice", "in_1");
                        inv["lines"] = list("/v1/invoices/in_1/lines", vec![], true);
                        ok(inv)
                    }
                },
                |cl| async move {
                    let r = cl.scope(fetch()).retrieve(Resource::Invoice, "in_1").await;
                    assert!(matches!(r, Err(ClientError::Api { .. })), "{r:?}");
                }
            )
            .await,
            "{status}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_limiter_error_during_a_retry_gives_up_with_the_limiter_error() {
    let api = Scripted::new(|_| error(500, None, None));
    let events = Events::default();
    let client = common::client(api.clone(), &events);
    let scoped = client.scope(fetch().on(connected("acct_1")));
    let request = tokio::spawn(async move { scoped.retrieve(Resource::Customer, "cus_1").await });
    // The first attempt fails at once; the retry waits for its delay in the limiter.
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(api.sent().len(), 1);
    client
        .forget_account(&AccountId::new("acct_1").unwrap())
        .unwrap();
    let r = request.await.unwrap();
    assert!(
        matches!(
            r,
            Err(ClientError::Limiter(
                ductkit_stripe_client::ratelimit::AcquireError::NodeRemoved(_)
            ))
        ),
        "{r:?}"
    );
    let gave_up: Vec<_> = events
        .own()
        .await
        .into_iter()
        .filter(|e| matches!(e, ClientEvent::GaveUp { .. }))
        .collect();
    assert!(
        matches!(&gave_up[..], [ClientEvent::GaveUp { attempts: 1, error, .. }] if error.contains("500")),
        "{gave_up:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_wait_for_a_backoff_is_not_an_attempt() {
    let n = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let c = n.clone();
    let api = Scripted::new(move |_| {
        if c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            error(400, None, None)
        } else {
            error(500, None, None)
        }
    });
    let client = common::client(api.clone(), &Events::default());
    let s = client.scope(Scope::new(Work::Backfill(Resource::Customer)));
    let first = s.list(Resource::Customer, &ListParams::new()).await;
    assert!(
        matches!(first, Err(ClientError::Api { attempts: 1, .. })),
        "{first:?}"
    );
    let path = "platform/bulk/backfill/customer";
    assert!(
        client
            .snapshot()
            .node(path)
            .unwrap()
            .backoff_until
            .is_some()
    );
    // The next request waits for the backoff, then makes all its attempts.
    let r = s.list(Resource::Customer, &ListParams::new()).await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 3, .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_connected_event_poll_lists_the_events_of_its_account() {
    let api = Scripted::new(|r| ok(list(&r.path, vec![obj("event", "evt_1")], false)));
    let client = common::client(api.clone(), &Events::default());
    let scope = Scope::new(Work::EventPoll).on(connected("acct_7"));
    let page = client
        .scope(scope)
        .list(Resource::Event, &ListParams::new().limit(1))
        .await
        .unwrap();
    assert_eq!(page.objects[0].id, "evt_1");
    let sent = api.sent();
    assert_eq!(sent[0].request.path, "/v1/events?limit=1");
    assert_eq!(sent[0].request.account.as_deref(), Some("acct_7"));
    assert_eq!(
        client
            .snapshot()
            .node("connect/acct_7/events")
            .unwrap()
            .grants,
        1
    );
}

#[tokio::test(start_paused = true)]
async fn the_wait_for_an_open_breaker_is_not_an_attempt() {
    let api = Scripted::new(|_| error(500, None, None));
    let events = Events::default();
    let cl = common::client(api.clone(), &events);
    // Two requests of three attempts: six faults open the breaker of the platform.
    for _ in 0..2 {
        let _ = cl
            .scope(fetch())
            .retrieve(Resource::Customer, "cus_1")
            .await;
    }
    assert!(
        events
            .all()
            .await
            .iter()
            .any(|e| matches!(e, ClientEvent::Limiter(LimiterEvent::BreakerOpened { .. })))
    );
    assert_eq!(api.sent().len(), 6);
    // The next request waits for the breaker before each send. Only the sends are attempts.
    let r = cl
        .scope(fetch())
        .retrieve(Resource::Customer, "cus_1")
        .await;
    assert!(
        matches!(r, Err(ClientError::Api { attempts: 3, .. })),
        "{r:?}"
    );
    assert_eq!(api.sent().len(), 9);
}
