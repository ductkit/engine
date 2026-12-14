//! A stress test of the session pool (section 9.1 of the relay design): many consumers on
//! several threads, while a task makes faults.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{Behaviour, FakeRelay, Recorder, emitter, key};
use ductkit_relay_pool::{PoolConfig, PoolStatus, Relay, RelayEvent, RelayExt, RelayPool};
use ductkit_relay_proto::AgentId;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const ROUNDS: u64 = 6;
const CONSUMERS: u64 = 12;
const MAX_SIZE: usize = 4;
const WARM: usize = 2;
/// How long the fault task works in one round.
const FAULT_TIME: Duration = Duration::from_millis(1200);
/// The limit for one `get` and for one query.
const STEP_LIMIT: Duration = Duration::from_secs(10);

/// A small random number generator, so that a failure is easy to repeat.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }
}

fn serve(process_id: i32) -> Behaviour {
    Behaviour::Serve {
        process_id,
        secret_key: process_id * 1000 + 7,
    }
}

fn pg_config(database: &str) -> tokio_postgres::Config {
    let mut config = tokio_postgres::Config::new();
    config.dbname(database);
    config
}

fn count(recorder: &Recorder, predicate: fn(&RelayEvent) -> bool) -> usize {
    recorder.events().iter().filter(|e| predicate(e)).count()
}

fn opened(event: &RelayEvent) -> bool {
    matches!(event, RelayEvent::SessionOpened { .. })
}

fn closed(event: &RelayEvent) -> bool {
    matches!(event, RelayEvent::SessionClosed { .. })
}

/// What the consumers saw. The test reads it at the end of a round.
#[derive(Default)]
struct Seen {
    queries_ok: AtomicUsize,
    /// The queries that failed during the faults. This is permitted.
    queries_failed_in_faults: AtomicUsize,
    /// A `get` or a query that did not finish in time.
    hangs: std::sync::Mutex<Vec<String>>,
    /// A `get` that failed. This is never permitted: the pool tries a connect again when a
    /// fault breaks it.
    get_errors: std::sync::Mutex<Vec<String>>,
    /// A query that failed after the faults stopped. This is never permitted.
    late_query_errors: std::sync::Mutex<Vec<String>>,
}

/// One consumer: gets a session, runs `SELECT 1`, sometimes keeps the session, drops it.
async fn consume(
    pool: RelayPool,
    seen: Arc<Seen>,
    stop: Arc<AtomicBool>,
    strict: Arc<AtomicBool>,
    seed: u64,
) {
    let mut rng = Rng(seed * 7919 + 1);
    while !stop.load(Ordering::SeqCst) {
        // Read the flag before `get`: no fault can happen after the flag is set.
        let strict_now = strict.load(Ordering::SeqCst);
        let session = match tokio::time::timeout(STEP_LIMIT, pool.get()).await {
            Err(_) => {
                seen.hangs.lock().unwrap().push("get".to_owned());
                return;
            }
            Ok(Err(error)) => {
                seen.get_errors.lock().unwrap().push(format!("{error:?}"));
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
            Ok(Ok(session)) => session,
        };
        match tokio::time::timeout(STEP_LIMIT, session.simple_query("SELECT 1")).await {
            Err(_) => {
                seen.hangs.lock().unwrap().push("query".to_owned());
                return;
            }
            Ok(Ok(_)) => {
                seen.queries_ok.fetch_add(1, Ordering::SeqCst);
            }
            Ok(Err(error)) if strict_now => {
                seen.late_query_errors
                    .lock()
                    .unwrap()
                    .push(error.to_string());
            }
            Ok(Err(_)) => {
                seen.queries_failed_in_faults.fetch_add(1, Ordering::SeqCst);
            }
        }
        if rng.below(3) == 0 {
            tokio::time::sleep(Duration::from_millis(1 + rng.below(5) as u64)).await;
        }
        drop(session);
        tokio::task::yield_now().await;
    }
}

/// Makes faults for `FAULT_TIME`. At least one agent stays connected.
async fn make_faults(
    relay: Arc<FakeRelay>,
    config: Arc<watch::Sender<tokio_postgres::Config>>,
    mut agents: Vec<AgentId>,
    mut next_process: i32,
    seed: u64,
) {
    let mut rng = Rng(seed * 104_729 + 1);
    let mut database = 0;
    let end = Instant::now() + FAULT_TIME;
    while Instant::now() < end {
        match rng.below(5) {
            0 => {
                database += 1;
                config.send_replace(pg_config(&format!("app{database}")));
            }
            1 | 2 => {
                // Close one of the newest streams of an agent. The older streams are
                // closed already. A new stream can be in the middle of a connect.
                let agent = agents[rng.below(agents.len())].clone();
                let streams = relay.stream_count(&agent);
                if streams > 0 {
                    relay.try_close_stream(&agent, streams - 1 - rng.below(streams.min(4)));
                }
            }
            3 => {
                // Add the new agent before the removal, so that one agent stays.
                next_process += 1;
                let (id, _) = relay.add_agent(key(1), serve(next_process));
                agents.push(id);
                if agents.len() > 3 {
                    let old = agents.remove(rng.below(agents.len() - 1));
                    relay.remove_agent(&old);
                }
            }
            _ => relay.replace_agent_list(),
        }
        tokio::time::sleep(Duration::from_millis(10 + rng.below(20) as u64)).await;
    }
}

/// Waits until the open and close counts stop changing and the status stops changing.
async fn settle(pool: &RelayPool, recorder: &Recorder) -> PoolStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let before = (
            count(recorder, opened),
            count(recorder, closed),
            pool.status(),
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        let after = (
            count(recorder, opened),
            count(recorder, closed),
            pool.status(),
        );
        if (before.0, before.1, before.2.size) == (after.0, after.1, after.2.size)
            && after.2.waiting == 0
        {
            return after.2;
        }
        assert!(Instant::now() < deadline, "the pool did not become quiet");
    }
}

async fn round(number: u64) {
    let relay = FakeRelay::new(key(1));
    let mut agents = Vec::new();
    for process in 1..=2 {
        agents.push(relay.add_agent(key(1), serve(process)).0);
    }
    let recorder = Recorder::default();
    let config = Arc::new(watch::Sender::new(pg_config("app")));
    let mut pool_config = PoolConfig::new(config.subscribe(), emitter(&recorder));
    pool_config.max_size = MAX_SIZE;
    pool_config.warm = WARM;
    let pool = relay.clone().make_pool(pool_config);

    let seen = Arc::new(Seen::default());
    let stop = Arc::new(AtomicBool::new(false));
    let strict = Arc::new(AtomicBool::new(false));
    let too_big = Arc::new(AtomicUsize::new(0));

    // Invariant 3: the size is never more than `max_size`.
    let sampler = {
        let (pool, stop, too_big) = (pool.clone(), stop.clone(), too_big.clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::SeqCst) {
                too_big.fetch_max(pool.status().size, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    };
    let consumers: Vec<JoinHandle<()>> = (0..CONSUMERS)
        .map(|index| {
            tokio::spawn(consume(
                pool.clone(),
                seen.clone(),
                stop.clone(),
                strict.clone(),
                number * 100 + index,
            ))
        })
        .collect();
    let faults = tokio::spawn(make_faults(
        relay.clone(),
        config.clone(),
        agents,
        10,
        number,
    ));

    tokio::time::timeout(Duration::from_secs(30), faults)
        .await
        .expect("the fault task did not finish")
        .expect("the fault task panicked");
    // After the faults: let the pool see the last fault, then require that all work.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let ok_before = seen.queries_ok.load(Ordering::SeqCst);
    strict.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.store(true, Ordering::SeqCst);
    for consumer in consumers {
        tokio::time::timeout(Duration::from_secs(30), consumer)
            .await
            .expect("a consumer did not finish")
            .expect("a consumer panicked");
    }
    sampler.await.unwrap();

    let ctx = format!("round {number}");
    eprintln!(
        "{ctx}: {} queries worked and {} failed in the faults",
        seen.queries_ok.load(Ordering::SeqCst),
        seen.queries_failed_in_faults.load(Ordering::SeqCst)
    );
    assert!(
        seen.hangs.lock().unwrap().is_empty(),
        "{ctx}: {:?}",
        seen.hangs
    );
    assert!(
        seen.get_errors.lock().unwrap().is_empty(),
        "{ctx}: get failed: {:?}",
        seen.get_errors
    );
    assert!(
        seen.late_query_errors.lock().unwrap().is_empty(),
        "{ctx}: a query failed after the faults: {:?}",
        seen.late_query_errors
    );
    assert!(
        seen.queries_ok.load(Ordering::SeqCst) > ok_before,
        "{ctx}: no query worked after the faults"
    );
    assert!(
        too_big.load(Ordering::SeqCst) <= MAX_SIZE,
        "{ctx}: the size was {}",
        too_big.load(Ordering::SeqCst)
    );

    // Invariant 4: the pool opens its warm sessions again. No consumer runs now, so only
    // the task of the pool can open a session. Close each stream, then wait for the new
    // sessions.
    settle(&pool, &recorder).await;
    let opened_before = count(&recorder, opened);
    let connected = relay.agents().await.borrow().clone();
    for agent in &connected {
        for index in 0..relay.stream_count(agent) {
            relay.try_close_stream(agent, index);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while count(&recorder, opened) < opened_before + WARM {
        assert!(
            Instant::now() < deadline,
            "{ctx}: the warm sessions did not open again: {:?}",
            pool.status()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Invariant 5: the quiet pool has only its warm sessions, and its events match.
    let status = settle(&pool, &recorder).await;
    assert_eq!(status.size, WARM, "{ctx}: {status:?}");
    let (open, close) = (count(&recorder, opened), count(&recorder, closed));
    assert_eq!(
        open - close,
        status.size,
        "{ctx}: {open} opened, {close} closed, {status:?}"
    );

    // Invariant 6: after `close`, each opened session is closed.
    pool.close();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (open, close) = (count(&recorder, opened), count(&recorder, closed));
        if open == close {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{ctx}: after close, {open} opened and {close} closed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(pool.status().size, 0, "{ctx}: the closed pool has sessions");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pool_works_under_load_and_faults() {
    let start = Instant::now();
    for number in 0..ROUNDS {
        round(number).await;
    }
    assert!(
        start.elapsed() < Duration::from_secs(25),
        "the test is too slow"
    );
}
