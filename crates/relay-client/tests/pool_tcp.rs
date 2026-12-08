//! The pool on a real relay over TCP, with a relay that stops and starts again.
//!
//! One real agent and one relay client connect to a relay server over the TCP transport (TLS).
//! The test stops the relay server. Then it starts a new relay server on the same address with
//! the same token store, and checks that the pool works again.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::pg::*;
use common::*;
use ductkit_engine::{
    Event, Observer, PoolConfig, PoolStatus, RelayExt, RelayPool, async_trait, watch,
};
use ductkit_relay::RelayServer;
use ductkit_relay_client::RelayClient;
use ductkit_relay_proto::Token;
use ductkit_relay_transport::{TcpListener, TcpListenerConfig, TcpTransport, TcpTransportConfig};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

/// Records each event. A test can wait for a condition on the events.
#[derive(Clone)]
struct Recorder(Arc<Mutex<Vec<Event>>>, Arc<watch::Sender<usize>>);

impl Recorder {
    fn new() -> Self {
        Recorder(Arc::default(), Arc::new(watch::Sender::new(0)))
    }

    fn events(&self) -> Vec<Event> {
        self.0.lock().unwrap().clone()
    }

    fn opened(&self) -> usize {
        let events = self.events();
        events
            .iter()
            .filter(|event| matches!(event, Event::RelaySessionOpened { .. }))
            .count()
    }

    fn closed(&self) -> usize {
        let events = self.events();
        events
            .iter()
            .filter(|event| matches!(event, Event::RelaySessionClosed { .. }))
            .count()
    }

    /// Waits until the events satisfy `check`.
    async fn wait_until(&self, what: &str, check: impl Fn(&Recorder) -> bool) {
        let mut receiver = self.1.subscribe();
        let waited = timeout(Duration::from_secs(60), receiver.wait_for(|_| check(self))).await;
        assert!(
            waited.is_ok(),
            "the events do not show {what} in time: {:?}",
            self.events()
        );
    }
}

#[async_trait]
impl Observer for Recorder {
    async fn observe(&self, event: Event) {
        self.0.lock().unwrap().push(event);
        self.1.send_modify(|n| *n += 1);
    }
}

/// A test certificate authority and a certificate for `localhost`.
struct TestCerts {
    ca_pem: Vec<u8>,
    chain_pem: Vec<u8>,
    key_pem: Vec<u8>,
}

fn test_certs() -> TestCerts {
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca = params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(params, ca_key);
    let leaf = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = leaf.signed_by(&key, &issuer).unwrap();
    TestCerts {
        ca_pem: ca.pem().into_bytes(),
        chain_pem: cert.pem().into_bytes(),
        key_pem: key.serialize_pem().into_bytes(),
    }
}

/// A relay server on a TCP listener. `stop` ends it and waits until the listener is closed.
struct RunningRelay(JoinHandle<()>);

impl RunningRelay {
    async fn stop(self) {
        self.0.abort();
        let _ = self.0.await;
    }
}

/// Binds the address. If the port is still in use, tries again for 20 seconds.
async fn bind(certs: &TestCerts, address: SocketAddr) -> TcpListener {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let config =
            TcpListenerConfig::new(address, certs.chain_pem.clone(), certs.key_pem.clone());
        match TcpListener::bind(config).await {
            Ok(listener) => return listener,
            Err(error) if Instant::now() < deadline => {
                eprintln!("the bind of {address} fails, trying again: {error}");
                sleep(Duration::from_millis(250)).await;
            }
            Err(error) => panic!("the bind of {address} fails: {error}"),
        }
    }
}

fn run_relay(server: &RelayServer, listener: TcpListener) -> RunningRelay {
    let server = server.clone();
    RunningRelay(tokio::spawn(async move { server.serve(listener).await }))
}

async fn run(pg: Pg) {
    // A table with real data, made by a direct connection.
    let direct = admin(pg).await.unwrap();
    direct
        .batch_execute(
            "CREATE TABLE pool_tcp (id int4 PRIMARY KEY, name text NOT NULL);
             INSERT INTO pool_tcp VALUES (1, 'one'), (2, 'two');",
        )
        .await
        .unwrap();

    let certs = test_certs();
    let token = Token::generate();
    let tokens = Tokens::with("p", &token);
    let server = RelayServer::new(tokens.clone());
    let listener = bind(&certs, "127.0.0.1:0".parse().unwrap()).await;
    let address = listener.local_addr();
    let relay_task = run_relay(&server, listener);

    let dial = || {
        let mut config = TcpTransportConfig::new("localhost", address.port());
        config.root_certificate_pem = Some(certs.ca_pem.clone());
        TcpTransport::new(config).unwrap()
    };
    let _agent = start_agent(agent_config(&token, pg, 10), dial());
    let relay = Arc::new(RelayClient::new(dial(), &token));
    wait_agents_listed(&*relay).await;

    let recorder = Recorder::new();
    let pg_config = watch::Sender::new(engine_config("pool-tcp"));
    let mut pool_config = PoolConfig::new(pg_config.subscribe(), Arc::new(recorder.clone()));
    pool_config.warm = 1;
    pool_config.agent_wait = Duration::from_secs(60);
    let pool = relay.make_pool(pool_config);

    // A session reads the real data.
    let session = pool.get().await.expect("the pool gives a session");
    let agent = session.agent().clone();
    assert_eq!(read_names(&session).await, vec!["one", "two"]);
    recorder
        .wait_until("an opened session", |r| r.opened() >= 1)
        .await;
    assert!(recorder.events().contains(&Event::RelaySessionOpened {
        agent: agent.clone()
    }));

    // The relay stops. The session in use fails, and the pool reports the close.
    relay_task.stop().await;
    let error = timeout(
        Duration::from_secs(30),
        session.query("SELECT id FROM pool_tcp", &[]),
    )
    .await
    .expect("the query of the broken session ends in time")
    .expect_err("the session fails when the relay stops");
    eprintln!("the session fails with: {error}");
    drop(session);
    recorder
        .wait_until("a closed session", |r| r.closed() >= 1)
        .await;
    assert!(
        recorder.events().iter().any(
            |event| matches!(event, Event::RelaySessionClosed { agent: a, .. } if *a == agent)
        )
    );

    // No session can open while the relay is stopped.
    let opened_before = recorder.opened();

    // A new relay server starts on the same address with the same token store.
    let listener = bind(&certs, address).await;
    let relay_task = run_relay(&RelayServer::new(tokens.clone()), listener);

    // The agent and the client connect again, and the pool gives a working session.
    let session = timeout(Duration::from_secs(90), pool.get())
        .await
        .expect("the pool gives a session in time")
        .expect("the pool gives a session after the relay restarts");
    assert_eq!(read_names(&session).await, vec!["one", "two"]);
    drop(session);
    recorder
        .wait_until("a new opened session", |r| r.opened() > opened_before)
        .await;

    // The relay stops again. No session is in use, so each session of the pool closes.
    relay_task.stop().await;
    wait_status(&pool, "no session", |status| status.size == 0).await;
    let opened_before = recorder.opened();

    // The relay starts again. No consumer calls `get`, so only the task of the pool can
    // open a session: the pool has its warm session again.
    let listener = bind(&certs, address).await;
    let relay_task = run_relay(&RelayServer::new(tokens), listener);
    recorder
        .wait_until("a warm session", |r| r.opened() > opened_before)
        .await;
    wait_status(&pool, "a warm session", |status| {
        status.size >= 1 && status.idle >= 1
    })
    .await;

    pool.close();
    relay_task.stop().await;
}

/// Waits until the status of the pool matches `check`.
async fn wait_status(pool: &RelayPool, what: &str, check: impl Fn(&PoolStatus) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let status = pool.status();
        if check(&status) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the pool does not have {what}: {status:?}"
        );
        sleep(Duration::from_millis(100)).await;
    }
}

/// Reads the names of the test table through a session.
async fn read_names(client: &tokio_postgres::Client) -> Vec<String> {
    let rows = timeout(
        Duration::from_secs(30),
        client.query("SELECT name FROM pool_tcp ORDER BY id", &[]),
    )
    .await
    .expect("the query ends in time")
    .expect("the query works");
    rows.iter().map(|row| row.get(0)).collect()
}

/// Waits until the client lists one agent.
async fn wait_agents_listed(relay: &dyn ductkit_engine::Relay) {
    let mut list = relay.agents().await;
    wait_list(&mut list, |list| list.len() == 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pool_works_again_after_the_relay_restarts_over_tcp() {
    let (container, pg) = start_postgres().await;
    let result = tokio::spawn(timeout(Duration::from_secs(150), run(pg))).await;
    container.rm().await.ok();
    match result {
        Ok(Ok(())) => {}
        Ok(Err(_)) => panic!("the test does not finish in 150 seconds"),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}
