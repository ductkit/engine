//! Tests for the handling of a stream that need no real Postgres server:
//! the first message, the refusals before the login, the limits, and `sslmode`
//! against a fake server.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use ductkit_agent::SslMode;
use ductkit_relay_proto::memory;
use ductkit_relay_proto::{SecureStream, Token};
use tokio::time::timeout;

#[tokio::test(start_paused = true)]
async fn a_bad_first_message_gets_08p01_and_the_stream_closes() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    // A message with an unknown request code.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &[0, 0, 0, 8, 0, 0, 0, 1]).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");
    timeout(STEP, wait_closed(&mut stream)).await.unwrap();

    // A `StartupMessage` with protocol 3.2.
    let mut stream = relay.open_secure().await;
    let mut message = startup_message(&[("user", "u"), ("database", "app")]);
    message[4..8].copy_from_slice(&196610u32.to_be_bytes());
    send(&mut stream, &message).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");
    timeout(STEP, wait_closed(&mut stream)).await.unwrap();

    // A length that is too small.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &[0, 0, 0, 2]).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");
    timeout(STEP, wait_closed(&mut stream)).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_ssl_or_gssenc_request_gets_n_and_the_agent_reads_the_next_message() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    for requests in [
        vec![ssl_request()],
        vec![gssenc_request()],
        vec![gssenc_request(), ssl_request()],
    ] {
        let mut stream = relay.open_secure().await;
        for request in requests {
            send(&mut stream, &request).await;
            let mut answer = [0u8; 1];
            timeout(
                STEP,
                tokio::io::AsyncReadExt::read_exact(&mut stream, &mut answer),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(&answer, b"N");
        }
        // The next message is read as the first message: a database that is not permitted.
        send(
            &mut stream,
            &startup_message(&[("user", "u"), ("database", "secret")]),
        )
        .await;
        assert_eq!(read_error_code(&mut stream).await, "3D000");
    }
}

#[tokio::test(start_paused = true)]
async fn a_database_that_is_not_permitted_gets_3d000() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay
        .connect_pg(&engine_config("postgres"))
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&error), "3D000");
}

#[tokio::test(start_paused = true)]
async fn a_replication_parameter_gets_0a000() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    for value in ["database", "true", "false"] {
        let mut stream = relay.open_secure().await;
        send(
            &mut stream,
            &startup_message(&[("user", "u"), ("database", "app"), ("replication", value)]),
        )
        .await;
        assert_eq!(read_error_code(&mut stream).await, "0A000");
        timeout(STEP, wait_closed(&mut stream)).await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_with_no_free_session_gets_53300() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", 1);
    config.rules.max_sessions = 0;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "53300");
}

#[tokio::test(start_paused = true)]
async fn the_handshake_and_the_first_message_must_arrive_in_10_seconds() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    // No handshake.
    let mut raw = relay.open_raw().await;
    assert!(
        timeout(Duration::from_millis(9_900), wait_closed(&mut raw))
            .await
            .is_err(),
        "the agent closes the stream before 10 seconds"
    );
    timeout(Duration::from_millis(200), wait_closed(&mut raw))
        .await
        .expect("the agent closes the stream after 10 seconds");

    // A handshake, but no message.
    let mut stream = relay.open_secure().await;
    assert!(
        timeout(Duration::from_millis(9_900), wait_closed(&mut stream))
            .await
            .is_err(),
        "the agent closes the stream before 10 seconds"
    );
    timeout(Duration::from_millis(200), wait_closed(&mut stream))
        .await
        .expect("the agent closes the stream after 10 seconds");

    // An `SSLRequest`, but no next message.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &ssl_request()).await;
    assert!(
        timeout(Duration::from_millis(9_900), wait_closed(&mut stream))
            .await
            .is_err(),
        "the agent closes the stream before 10 seconds"
    );
    timeout(Duration::from_millis(200), wait_closed(&mut stream))
        .await
        .expect("the agent closes the stream after 10 seconds");
}

#[tokio::test(start_paused = true)]
async fn the_login_must_finish_in_30_seconds() {
    // A server that accepts TCP connections and never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();

    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", port), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let mut stream = relay.open_secure().await;
    send(
        &mut stream,
        &startup_message(&[("user", "u"), ("database", "app")]),
    )
    .await;
    assert!(
        timeout(Duration::from_secs(29), wait_closed(&mut stream))
            .await
            .is_err(),
        "the agent closes the stream before 30 seconds"
    );
    timeout(Duration::from_secs(2), wait_closed(&mut stream))
        .await
        .expect("the agent closes the stream after 30 seconds");
    drop(silent);
}

#[tokio::test(start_paused = true)]
async fn the_agent_closes_each_stream_above_32_that_are_not_yet_sessions() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", 1), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let mut pending = Vec::new();
    for _ in 0..32 {
        pending.push(relay.open_raw().await);
    }
    let mut extra = relay.open_raw().await;
    timeout(Duration::from_secs(1), wait_closed(&mut extra))
        .await
        .expect("the agent closes the 33rd stream at once");

    // The first 32 streams are still open.
    let first = pending.remove(0);
    let mut stream = timeout(
        STEP,
        SecureStream::connect(Box::new(first), &relay.key, &relay.agent_id),
    )
    .await
    .unwrap()
    .expect("the first stream is still open");
    send(&mut stream, &[0, 0, 0, 8, 0, 0, 0, 1]).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");
    timeout(STEP, wait_closed(&mut stream)).await.unwrap();

    // The first stream is closed now, so one more stream can start.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &[0, 0, 0, 8, 0, 0, 0, 1]).await;
    assert_eq!(read_error_code(&mut stream).await, "08P01");
}

#[tokio::test(start_paused = true)]
async fn the_limit_of_32_streams_is_shared_by_all_connections() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", 1);
    config.connections = 2;
    let _agent = start_agent(config, transport);
    let a = accept_agent(&mut listener, &token).await;
    let b = accept_agent(&mut listener, &token).await;

    let mut pending = Vec::new();
    for _ in 0..32 {
        pending.push(a.open_raw().await);
    }
    let mut extra = b.open_raw().await;
    timeout(Duration::from_secs(1), wait_closed(&mut extra))
        .await
        .expect("the agent closes the 33rd stream at once");
}

#[tokio::test]
async fn an_unreachable_postgres_gets_08001() {
    // A port with no server.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", port), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "08001");
}

/// The engine gives each agent 10 seconds. So the agent must answer before that time.
#[tokio::test]
async fn a_postgres_that_does_not_answer_gets_08001_after_5_seconds() {
    // A server that accepts the connection, then never answers the `SSLRequest`.
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut sockets = Vec::new();
        while let Ok((socket, _)) = server.accept().await {
            sockets.push(socket);
        }
    });
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::Require;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let start = std::time::Instant::now();
    let error = timeout(
        Duration::from_secs(20),
        relay.connect_pg(&engine_config("app")),
    )
    .await
    .expect("the agent answers in time")
    .unwrap_err();
    let waited = start.elapsed();
    assert_eq!(sqlstate(&error), "08001");
    assert!(
        (Duration::from_secs(5)..Duration::from_secs(9)).contains(&waited),
        "the agent answered after {waited:?}"
    );
}

/// The engine tries the next agent on this code (section 9 of the design).
#[tokio::test]
async fn a_postgres_connection_that_fails_during_the_login_gets_08006() {
    use tokio::io::AsyncReadExt;

    // A server that reads the `StartupMessage`, then closes the connection.
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = server.accept().await else {
                return;
            };
            let len = socket.read_u32().await.unwrap() as usize;
            let mut body = vec![0u8; len - 4];
            socket.read_exact(&mut body).await.unwrap();
        }
    });
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", port), transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "08006");
}

#[tokio::test]
async fn sslmode_prefer_uses_plain_text_when_the_server_answers_n() {
    let port = fake_postgres(None).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::Prefer;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    // The fake server answers the login with XX000, so the agent reached it in plain text.
    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "XX000");
}

#[tokio::test]
async fn sslmode_require_refuses_a_server_with_no_tls() {
    let port = fake_postgres(None).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::Require;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "08001");
}

/// Makes a TLS acceptor with a new self-signed certificate for `127.0.0.1`.
fn self_signed_acceptor() -> (tokio_rustls::TlsAcceptor, String) {
    self_signed_acceptor_for("127.0.0.1")
}

/// Makes a TLS acceptor with a new self-signed certificate for the name `name`.
/// Returns the acceptor and the PEM text of the certificate.
fn self_signed_acceptor_for(name: &str) -> (tokio_rustls::TlsAcceptor, String) {
    let certified = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
    let cert = rustls::pki_types::CertificateDer::from(certified.cert.der().to_vec());
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    (
        tokio_rustls::TlsAcceptor::from(Arc::new(config)),
        certified.cert.pem(),
    )
}

#[tokio::test]
async fn sslmode_require_uses_tls_with_no_certificate_check() {
    let (acceptor, _pem) = self_signed_acceptor();
    let port = fake_postgres(Some(acceptor)).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::Require;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "XX000");
}

#[tokio::test]
async fn sslmode_verify_full_accepts_a_certificate_from_sslrootcert() {
    let (acceptor, pem) = self_signed_acceptor();
    let dir = std::env::temp_dir().join(format!("ductkit-agent-test-{}", Token::generate().id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("root.pem");
    std::fs::write(&path, pem).unwrap();

    let port = fake_postgres(Some(acceptor)).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::VerifyFull;
    config.postgres.sslrootcert = Some(path);
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(sqlstate(&error), "XX000");
}

#[tokio::test]
async fn sslmode_verify_full_refuses_a_certificate_that_the_web_roots_do_not_trust() {
    let (acceptor, _pem) = self_signed_acceptor();
    let port = fake_postgres(Some(acceptor)).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::VerifyFull;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    assert_eq!(sqlstate(&error), "08001");
}

/// Writes `pem` to a new file in a new temporary directory. Returns the directory and the file.
fn write_root(pem: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("ductkit-agent-test-{}", Token::generate().id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("root.pem");
    std::fs::write(&path, pem).unwrap();
    (dir, path)
}

#[tokio::test]
async fn sslmode_verify_full_refuses_a_trusted_certificate_for_a_different_host_name() {
    // `sslrootcert` trusts the certificate, but the certificate names only `localhost`.
    let (acceptor, pem) = self_signed_acceptor_for("localhost");
    let (dir, path) = write_root(&pem);

    let port = fake_postgres(Some(acceptor)).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::VerifyFull;
    config.postgres.sslrootcert = Some(path);
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(sqlstate(&error), "08001");
}

#[tokio::test]
async fn a_failed_login_releases_its_session() {
    // The fake server answers each login with an `ErrorResponse`, as for a wrong password.
    let port = fake_postgres(None).await;
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.postgres.sslmode = SslMode::Prefer;
    config.rules.max_sessions = 1;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;

    for _ in 0..3 {
        let error = relay.connect_pg(&engine_config("app")).await.unwrap_err();
        assert_eq!(
            sqlstate(&error),
            "XX000",
            "the failed login keeps its session"
        );
    }
}

/// The engine can close a stream during the login, for example when a different agent
/// gave the session first (section 9 of the design). The agent must not wait for the end
/// of the login to see this.
#[tokio::test]
async fn a_stream_that_the_engine_closes_during_the_login_releases_its_session() {
    use tokio::io::AsyncReadExt;
    use tokio::sync::mpsc;

    // A server that accepts each connection and never answers. It tells when a connection
    // opens and when the agent closes it.
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let (opened, mut opens) = mpsc::unbounded_channel();
    let (closed, mut closes) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = server.accept().await {
            opened.send(()).ok();
            let closed = closed.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while matches!(socket.read(&mut buf).await, Ok(n) if n > 0) {}
                closed.send(()).ok();
            });
        }
    });
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let mut config = config(&token, "127.0.0.1", port);
    config.rules.max_sessions = 1;
    let _agent = start_agent(config, transport);
    let relay = accept_agent(&mut listener, &token).await;
    let startup = startup_message(&[("user", "u"), ("database", "app")]);

    // The login is in progress: the agent has a connection to the server.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &startup).await;
    timeout(Duration::from_secs(5), opens.recv())
        .await
        .expect("the agent connects to the server");

    // The engine closes the stream. The agent closes its connection to the server at once,
    // not after the 30 seconds of the login.
    drop(stream);
    timeout(Duration::from_secs(5), closes.recv())
        .await
        .expect("the agent closes its connection to the server");

    // The only session of the agent is free again: a new login reaches the server.
    let mut stream = relay.open_secure().await;
    send(&mut stream, &startup).await;
    timeout(Duration::from_secs(5), opens.recv())
        .await
        .expect("the agent starts a new login");
}

/// The agent watches the engine side during the login. Bytes that the engine sends in
/// that time must still reach the server, after the login.
#[tokio::test]
async fn bytes_that_the_engine_sends_during_the_login_reach_the_server() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // A query that is longer than one read of the agent, to check the order of the bytes.
    let text = format!("SELECT '{}'", "0123456789".repeat(100));
    let mut query = vec![b'Q'];
    query.extend_from_slice(&((text.len() + 5) as u32).to_be_bytes());
    query.extend_from_slice(text.as_bytes());
    query.push(0);
    let expected = query.clone();
    // A server that reads the `StartupMessage`, waits, logs in, then reads one query.
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let (received, mut queries) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (mut socket, _) = server.accept().await.unwrap();
        let len = socket.read_u32().await.unwrap() as usize;
        let mut body = vec![0u8; len - 4];
        socket.read_exact(&mut body).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        // `AuthenticationOk` and `ReadyForQuery`.
        socket
            .write_all(b"R\x00\x00\x00\x08\x00\x00\x00\x00Z\x00\x00\x00\x05I")
            .await
            .unwrap();
        let mut got = vec![0u8; query.len()];
        socket.read_exact(&mut got).await.unwrap();
        received.send(got).ok();
        // Keep the connection open until the test ends.
        let _ = socket.read_u8().await;
    });
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let _agent = start_agent(config(&token, "127.0.0.1", port), transport);
    let relay = accept_agent(&mut listener, &token).await;

    // The engine sends the query at once, before the login ends.
    let mut stream = relay.open_secure().await;
    send(
        &mut stream,
        &startup_message(&[("user", "u"), ("database", "app")]),
    )
    .await;
    send(&mut stream, &expected).await;

    let got = timeout(Duration::from_secs(5), queries.recv())
        .await
        .expect("the server gets the query")
        .unwrap();
    assert_eq!(got, expected);
    // The login reached the engine also.
    let (kind, _) = timeout(Duration::from_secs(5), read_message(&mut stream))
        .await
        .expect("the engine gets the answer of the login");
    assert_eq!(kind, b'R');
}
