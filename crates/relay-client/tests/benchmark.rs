//! The throughput benchmark of section 11: one large `COPY` through the in-memory transport
//! and through the TCP transport, compared with a direct connection to Postgres.
//!
//! There is no target number yet (section 14), so the test asserts only the byte counts.
//! Run it in release:
//!
//! ```sh
//! cargo test -p ductkit-relay-client --release --test benchmark -- --ignored --nocapture
//! ```

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use common::pg::*;
use common::*;
use ductkit_engine::{Relay, RelayExt, RelaySession};
use ductkit_relay::RelayServer;
use ductkit_relay_client::{LocalRelay, RelayClient};
use ductkit_relay_proto::Token;
use ductkit_relay_transport::{TcpListener, TcpListenerConfig, TcpTransport, TcpTransportConfig};
use futures::{SinkExt, StreamExt};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::time::timeout;
use tokio_postgres::NoTls;

/// The number of rows of each `COPY`.
const ROWS: usize = 5_000_000;
/// The text of each row, without its newline.
const ROW_TEXT_LEN: usize = 100;
/// The bytes of each `COPY`: each row and its newline.
const COPY_BYTES: usize = ROWS * (ROW_TEXT_LEN + 1);
/// The rows that one message of `COPY ... FROM STDIN` carries.
const ROWS_PER_CHUNK: usize = 1000;

/// The result of one case.
struct Measured {
    name: &'static str,
    copy_out: Duration,
    copy_in: Duration,
}

fn mb_per_s(duration: Duration) -> f64 {
    COPY_BYTES as f64 / 1e6 / duration.as_secs_f64()
}

/// Runs `COPY ... TO STDOUT` and `COPY ... FROM STDIN` on `client`, and checks the byte counts.
async fn measure(name: &'static str, client: &tokio_postgres::Client) -> Measured {
    let table = format!(
        "bench_{}",
        name.replace(|c: char| !c.is_alphanumeric(), "_")
    );

    let query = format!(
        "COPY (SELECT repeat('x', {ROW_TEXT_LEN}) FROM generate_series(1, {ROWS})) TO STDOUT"
    );
    let start = Instant::now();
    let stream = client.copy_out(query.as_str()).await.unwrap();
    let mut stream = std::pin::pin!(stream);
    let mut received = 0usize;
    while let Some(chunk) = stream.next().await {
        received += chunk.unwrap().len();
    }
    let copy_out = start.elapsed();
    assert_eq!(received, COPY_BYTES, "{name}: the bytes of COPY TO STDOUT");

    client
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS {table}; CREATE UNLOGGED TABLE {table} (t text)"
        ))
        .await
        .unwrap();
    let mut line = "x".repeat(ROW_TEXT_LEN);
    line.push('\n');
    let chunk = Bytes::from(line.repeat(ROWS_PER_CHUNK));
    let start = Instant::now();
    let sink = client
        .copy_in::<_, Bytes>(format!("COPY {table} FROM STDIN").as_str())
        .await
        .unwrap();
    let mut sink = std::pin::pin!(sink);
    let mut sent = 0usize;
    for _ in 0..ROWS / ROWS_PER_CHUNK {
        sink.send(chunk.clone()).await.unwrap();
        sent += chunk.len();
    }
    let rows = sink.finish().await.unwrap();
    let copy_in = start.elapsed();
    assert_eq!(sent, COPY_BYTES, "{name}: the bytes of COPY FROM STDIN");
    assert_eq!(rows, ROWS as u64, "{name}: the rows of COPY FROM STDIN");
    client
        .batch_execute(&format!("DROP TABLE {table}"))
        .await
        .unwrap();

    Measured {
        name,
        copy_out,
        copy_in,
    }
}

/// Connects through `relay` and spawns the connection of the session.
async fn relay_session(relay: &dyn Relay) -> tokio_postgres::Client {
    let RelaySession {
        client, connection, ..
    } = relay
        .connect(&engine_config("benchmark"))
        .await
        .expect("connect gives a session");
    tokio::spawn(connection);
    client
}

/// Waits until `relay` lists one agent.
async fn wait_one_agent(relay: &dyn Relay) {
    let mut list = relay.agents().await;
    wait_list(&mut list, |list| list.len() == 1).await;
}

async fn direct(pg: Pg) -> Measured {
    let (client, connection) = tokio_postgres::Config::new()
        .host("127.0.0.1")
        .port(pg.port)
        .user("postgres")
        .password("postgres")
        .dbname("postgres")
        .connect(NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    measure("direct", &client).await
}

async fn in_memory(pg: Pg) -> Measured {
    let token = Token::generate();
    let server = RelayServer::new(Tokens::with("p", &token));
    let (transport, _serving) = serve(&server);
    let _agent = start_agent(agent_config(&token, pg, 10), transport);
    let relay = LocalRelay::new(&server, project("p"), token.channel_key());
    wait_one_agent(&relay).await;
    let client = relay_session(&relay).await;
    measure("in-memory", &client).await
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

async fn tcp(pg: Pg) -> Measured {
    let certs = test_certs();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let listener = TcpListener::bind(TcpListenerConfig::new(
        bind,
        certs.chain_pem.clone(),
        certs.key_pem.clone(),
    ))
    .await
    .unwrap();
    let port = listener.local_addr().port();
    let token = Token::generate();
    let server = RelayServer::new(Tokens::with("p", &token));
    let serving = tokio::spawn({
        let server = server.clone();
        async move { server.serve(listener).await }
    });
    let dial = || {
        let mut config = TcpTransportConfig::new("localhost", port);
        config.root_certificate_pem = Some(certs.ca_pem.clone());
        TcpTransport::new(config).unwrap()
    };
    let _agent = start_agent(agent_config(&token, pg, 10), dial());
    let relay = Arc::new(RelayClient::new(
        dial(),
        token.id().to_string(),
        token.engine_auth_key(),
        token.channel_key(),
    ));
    wait_one_agent(&*relay).await;
    let client = relay_session(&*relay).await;
    let measured = measure("tcp", &client).await;
    serving.abort();
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a benchmark; run it in release with --ignored --nocapture"]
async fn copy_throughput() {
    let (container, pg) = start_postgres().await;
    let run = async move {
        let mut results = vec![direct(pg).await];
        results.push(in_memory(pg).await);
        results.push(tcp(pg).await);
        results
    };
    let results = tokio::spawn(timeout(Duration::from_secs(1800), run)).await;
    container.rm().await.ok();
    let results = match results {
        Ok(Ok(results)) => results,
        Ok(Err(_)) => panic!("the benchmark does not finish in 30 minutes"),
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    };

    let mb = COPY_BYTES as f64 / 1e6;
    println!();
    println!("COPY of {ROWS} rows, {mb:.0} MB in each direction (MB = 10^6 bytes):");
    println!(
        "| {:<10} | {:>14} | {:>14} | {:>14} | {:>14} |",
        "path", "TO STDOUT s", "TO STDOUT MB/s", "FROM STDIN s", "FROM STDIN MB/s"
    );
    println!(
        "|{:-<12}|{:->16}|{:->16}|{:->16}|{:->17}|",
        "", "", "", "", ""
    );
    for result in &results {
        println!(
            "| {:<10} | {:>14.2} | {:>14.1} | {:>14.2} | {:>15.1} |",
            result.name,
            result.copy_out.as_secs_f64(),
            mb_per_s(result.copy_out),
            result.copy_in.as_secs_f64(),
            mb_per_s(result.copy_in),
        );
    }
}
