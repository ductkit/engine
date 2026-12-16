//! Test helpers: a tiny test relay on the in-memory transport, and raw Postgres messages.

#![allow(dead_code)]

use std::time::Duration;

use ductkit_agent::{Agent, AgentConfig, PostgresConfig, Rules, SslMode};
use ductkit_relay_proto::frame::{Frame, Hello, RefuseReason, Role, read_frame, write_frame};
use ductkit_relay_proto::memory::{MemoryConnection, MemoryListener, MemoryTransport};
use ductkit_relay_proto::{
    AgentId, ChannelKey, Connection, Listener, SecureStream, Token, verify_auth_key,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// The longest wait for one step of a test.
pub const STEP: Duration = Duration::from_secs(20);

/// Makes a config with the given Postgres address, `sslmode = disable` and the database `app`.
pub fn config(token: &Token, host: &str, port: u16) -> AgentConfig {
    AgentConfig {
        token: token.clone(),
        connections: 1,
        postgres: PostgresConfig {
            host: host.to_string(),
            port,
            user: "scram_user".to_string(),
            password: "scram_pw".to_string(),
            sslmode: SslMode::Disable,
            sslrootcert: None,
        },
        rules: Rules {
            databases: vec!["app".to_string()],
            max_sessions: 10,
            ..Default::default()
        },
    }
}

/// A running agent. Dropping it stops the agent.
pub struct RunningAgent(JoinHandle<()>);

impl Drop for RunningAgent {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Starts an agent on the in-memory transport.
pub fn start_agent(config: AgentConfig, transport: MemoryTransport) -> RunningAgent {
    RunningAgent(tokio::spawn(async move {
        let agent = Agent::new(config, transport);
        agent.start().await;
    }))
}

/// One agent connection on the test relay.
pub struct TestRelay {
    pub conn: MemoryConnection,
    pub control: DuplexStream,
    pub agent_id: AgentId,
    pub key: ChannelKey,
}

/// Accepts the next agent connection and reads its hello. Checks the hello against the token.
pub async fn accept_hello(
    listener: &mut MemoryListener,
    token: &Token,
) -> (MemoryConnection, DuplexStream) {
    let conn = timeout(Duration::from_secs(600), listener.accept())
        .await
        .expect("the agent connects")
        .expect("the agent connects");
    let mut control = timeout(STEP, conn.accept())
        .await
        .expect("the agent opens the control stream")
        .expect("the agent opens the control stream");
    let body = timeout(STEP, read_frame(&mut control))
        .await
        .expect("the agent sends a hello")
        .expect("the agent sends a hello");
    let hello = Hello::decode(&body).expect("the hello is correct");
    assert_eq!(hello.role, Role::Agent);
    assert_eq!(hello.token_id, token.id());
    assert!(verify_auth_key(
        &hello.auth_key,
        &token.agent_auth_key().hash()
    ));
    (conn, control)
}

/// Accepts the next agent connection and answers `welcome`.
pub async fn accept_agent(listener: &mut MemoryListener, token: &Token) -> TestRelay {
    let (conn, mut control) = accept_hello(listener, token).await;
    let agent_id = AgentId::generate();
    let welcome = Frame::Welcome {
        agent_id: Some(agent_id.clone()),
    };
    write_frame(&mut control, &welcome.encode()).await.unwrap();
    TestRelay {
        conn,
        control,
        agent_id,
        key: token.channel_key(),
    }
}

/// Accepts the next agent connection and answers `refused`.
pub async fn refuse_agent(listener: &mut MemoryListener, token: &Token) {
    let (_conn, mut control) = accept_hello(listener, token).await;
    let refused = Frame::Refused {
        reason: RefuseReason::BadToken,
    };
    write_frame(&mut control, &refused.encode()).await.unwrap();
}

impl TestRelay {
    /// Opens a stream to the agent, with no handshake.
    pub async fn open_raw(&self) -> DuplexStream {
        self.conn.open().await.expect("the relay opens a stream")
    }

    /// Opens a stream to the agent and does the handshake of the secure channel.
    pub async fn open_secure(&self) -> SecureStream {
        let raw = self.open_raw().await;
        timeout(
            STEP,
            SecureStream::connect(Box::new(raw), &self.key, &self.agent_id),
        )
        .await
        .expect("the handshake finishes in time")
        .expect("the handshake succeeds")
    }

    /// Logs in to Postgres through the agent, as the engine does.
    pub async fn connect_pg(
        &self,
        pg: &tokio_postgres::Config,
    ) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
        let stream = self.open_secure().await;
        let (client, connection) = timeout(STEP, pg.connect_raw(stream, tokio_postgres::NoTls))
            .await
            .expect("the login finishes in time")?;
        tokio::spawn(connection);
        Ok(client)
    }
}

/// The engine-side Postgres config for `user` and `database`.
pub fn engine_config(database: &str) -> tokio_postgres::Config {
    let mut config = tokio_postgres::Config::new();
    config.user("engine_user").dbname(database);
    config
}

/// Returns the SQLSTATE of a Postgres error, or a description of the error.
pub fn sqlstate(error: &tokio_postgres::Error) -> String {
    match error.code() {
        Some(code) => code.code().to_string(),
        None => format!("no SQLSTATE: {error}"),
    }
}

/// Returns the bytes of a `StartupMessage` with protocol 3.0.
pub fn startup_message(params: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196608u32.to_be_bytes());
    for (name, value) in params {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut message = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    message.extend_from_slice(&body);
    message
}

/// Returns the bytes of an `SSLRequest`.
pub fn ssl_request() -> Vec<u8> {
    let mut message = 8u32.to_be_bytes().to_vec();
    message.extend_from_slice(&80877103u32.to_be_bytes());
    message
}

/// Returns the bytes of a `GSSENCRequest`.
pub fn gssenc_request() -> Vec<u8> {
    let mut message = 8u32.to_be_bytes().to_vec();
    message.extend_from_slice(&80877104u32.to_be_bytes());
    message
}

/// Reads one typed backend message: the type byte and the body.
pub async fn read_message<S: AsyncRead + Unpin>(stream: &mut S) -> (u8, Vec<u8>) {
    let kind = stream.read_u8().await.expect("a message type");
    let len = stream.read_u32().await.expect("a message length") as usize;
    let mut body = vec![0u8; len - 4];
    stream.read_exact(&mut body).await.expect("a message body");
    (kind, body)
}

/// Reads an `ErrorResponse` and returns its SQLSTATE.
pub async fn read_error_code<S: AsyncRead + Unpin>(stream: &mut S) -> String {
    let (kind, body) = timeout(STEP, read_message(stream))
        .await
        .expect("an answer arrives in time");
    assert_eq!(kind, b'E', "expected an ErrorResponse");
    let mut fields = body.split(|b| *b == 0);
    for field in &mut fields {
        if let Some((b'C', code)) = field.split_first() {
            return String::from_utf8(code.to_vec()).unwrap();
        }
    }
    panic!("the ErrorResponse has no SQLSTATE");
}

/// Writes bytes and flushes.
pub async fn send<S: AsyncWrite + Unpin>(stream: &mut S, bytes: &[u8]) {
    stream.write_all(bytes).await.unwrap();
    stream.flush().await.unwrap();
}

/// Waits until the other side closes the stream. Ignores the bytes before the end.
pub async fn wait_closed<S: AsyncRead + Unpin>(stream: &mut S) {
    let mut buf = [0u8; 1024];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

/// A fake Postgres server. It answers each `SSLRequest` with `S` (if it has TLS) or `N`,
/// reads the `StartupMessage`, and answers an `ErrorResponse` with SQLSTATE `XX000`.
///
/// Returns its port. The server stops when the test runtime stops.
pub async fn fake_postgres(tls: Option<tokio_rustls::TlsAcceptor>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let tls = tls.clone();
            tokio::spawn(async move {
                let len = socket.read_u32().await.unwrap();
                let code = socket.read_u32().await.unwrap();
                if code == 80877103 {
                    assert_eq!(len, 8);
                    match tls {
                        Some(tls) => {
                            socket.write_all(b"S").await.unwrap();
                            let Ok(mut socket) = tls.accept(socket).await else {
                                return;
                            };
                            fake_login(&mut socket).await;
                        }
                        None => {
                            socket.write_all(b"N").await.unwrap();
                            fake_login(&mut socket).await;
                        }
                    }
                } else {
                    panic!("the fake server expects an SSLRequest first");
                }
            });
        }
    });
    port
}

/// Reads a `StartupMessage` and answers an `ErrorResponse` with SQLSTATE `XX000`.
async fn fake_login<S: AsyncRead + AsyncWrite + Unpin>(socket: &mut S) {
    let len = socket.read_u32().await.unwrap() as usize;
    let mut body = vec![0u8; len - 4];
    socket.read_exact(&mut body).await.unwrap();
    assert_eq!(&body[..4], &196608u32.to_be_bytes());
    let mut fields = Vec::new();
    for (kind, value) in [(b'S', "FATAL"), (b'C', "XX000"), (b'M', "the fake server")] {
        fields.push(kind);
        fields.extend_from_slice(value.as_bytes());
        fields.push(0);
    }
    fields.push(0);
    let mut message = vec![b'E'];
    message.extend_from_slice(&((fields.len() + 4) as u32).to_be_bytes());
    message.extend_from_slice(&fields);
    socket.write_all(&message).await.unwrap();
    socket.shutdown().await.ok();
}

/// The process ID that the fake login server gives in its `BackendKeyData`.
pub const FAKE_PID: u32 = 4242;
/// The secret key that the fake login server gives: 32 bytes, as protocol 3.2 permits.
pub const FAKE_SECRET: [u8; 32] = [0xab; 32];

/// A fake Postgres server that accepts each login with no password (no TLS).
///
/// For a `StartupMessage`, it sends `AuthenticationOk`, a `BackendKeyData` with
/// [`FAKE_PID`] and [`FAKE_SECRET`], and `ReadyForQuery`. Then it reads until the end.
/// For a `CancelRequest`, it sends the process ID and the key on the channel.
pub async fn fake_login_server() -> (u16, tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) {
    let (port, cancels, _startups) = recording_login_server().await;
    (port, cancels)
}

/// The parameters of one `StartupMessage`, in their order.
pub type Startup = Vec<(String, String)>;

/// As [`fake_login_server`], and also sends the parameters of each `StartupMessage` on the
/// third value.
pub async fn recording_login_server() -> (
    u16,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    tokio::sync::mpsc::UnboundedReceiver<Startup>,
) {
    let (startups, recorded) = tokio::sync::mpsc::unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (cancels, received) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let cancels = cancels.clone();
            let startups = startups.clone();
            tokio::spawn(async move {
                let len = socket.read_u32().await.unwrap() as usize;
                let mut body = vec![0u8; len - 4];
                socket.read_exact(&mut body).await.unwrap();
                if body[..4] == 80877102u32.to_be_bytes() {
                    cancels.send(body[4..].to_vec()).ok();
                    return;
                }
                assert_eq!(&body[..4], &196608u32.to_be_bytes());
                startups.send(startup_parameters(&body[4..])).ok();
                let mut out = vec![b'R', 0, 0, 0, 8, 0, 0, 0, 0];
                out.push(b'K');
                out.extend_from_slice(&((8 + FAKE_SECRET.len()) as u32).to_be_bytes());
                out.extend_from_slice(&FAKE_PID.to_be_bytes());
                out.extend_from_slice(&FAKE_SECRET);
                out.extend_from_slice(&[b'Z', 0, 0, 0, 5, b'I']);
                socket.write_all(&out).await.unwrap();
                let mut rest = Vec::new();
                socket.read_to_end(&mut rest).await.ok();
            });
        }
    });
    (port, received, recorded)
}

/// Reads the parameters of a `StartupMessage` body after the protocol code.
fn startup_parameters(body: &[u8]) -> Startup {
    let mut texts = body
        .split(|b| *b == 0)
        .map(|text| String::from_utf8(text.to_vec()).unwrap());
    let mut parameters = Vec::new();
    while let Some(name) = texts.next() {
        if name.is_empty() {
            break;
        }
        parameters.push((name, texts.next().unwrap()));
    }
    parameters
}

/// Logs in through the agent with raw messages and returns the `SQLSTATE` of the
/// `ErrorResponse` that the agent sends, or `"ok"` if the login works.
pub async fn login_result(relay: &TestRelay, params: &[(&str, &str)]) -> String {
    login_answer(relay, params).await.0
}

/// As [`login_result`], and also returns the whole `ErrorResponse` as text, or an empty
/// text if the login works.
pub async fn login_answer(relay: &TestRelay, params: &[(&str, &str)]) -> (String, String) {
    let mut stream = relay.open_secure().await;
    send(&mut stream, &startup_message(params)).await;
    loop {
        let (kind, body) = timeout(STEP, read_message(&mut stream))
            .await
            .expect("the login finishes in time");
        match kind {
            b'Z' => return ("ok".to_string(), String::new()),
            b'E' => {
                let text = String::from_utf8_lossy(&body).into_owned();
                for field in body.split(|b| *b == 0) {
                    if let Some((b'C', code)) = field.split_first() {
                        return (String::from_utf8(code.to_vec()).unwrap(), text);
                    }
                }
                panic!("the ErrorResponse has no SQLSTATE");
            }
            _ => {}
        }
    }
}

/// Logs in through the agent with raw messages, up to `ReadyForQuery`.
/// Returns the stream and the body of the `BackendKeyData` that the engine gets.
pub async fn raw_login(relay: &TestRelay, database: &str) -> (SecureStream, Vec<u8>) {
    let mut stream = relay.open_secure().await;
    send(
        &mut stream,
        &startup_message(&[("user", "u"), ("database", database)]),
    )
    .await;
    let mut key = None;
    loop {
        let (kind, body) = timeout(STEP, read_message(&mut stream))
            .await
            .expect("the login finishes in time");
        match kind {
            b'K' => key = Some(body),
            b'Z' => break,
            b'E' => panic!("the login fails"),
            _ => {}
        }
    }
    (stream, key.expect("the engine gets a BackendKeyData"))
}

/// Returns the bytes of a `CancelRequest` with the process ID and the secret key in `key`.
pub fn cancel_request(key: &[u8]) -> Vec<u8> {
    let mut message = ((8 + key.len()) as u32).to_be_bytes().to_vec();
    message.extend_from_slice(&80877102u32.to_be_bytes());
    message.extend_from_slice(key);
    message
}
