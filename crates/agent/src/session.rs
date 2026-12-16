//! The handling of one stream from the engine (sections 8.3 to 8.5 of the design).

use std::io;
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use ductkit_relay_proto::{AgentId, Duplex, SecureStream};
use postgres_protocol::authentication::md5_hash;
use postgres_protocol::authentication::sasl::{ChannelBinding, SCRAM_SHA_256, ScramSha256};
use postgres_protocol::message::frontend;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::{Instant, timeout, timeout_at};

use crate::agent::Shared;
use crate::parameters::{Refusal, login_parameters};
use crate::tls::{self, SSL_REQUEST_CODE};

/// The time for the handshake and the first Postgres message.
const FIRST_MESSAGE_TIME: Duration = Duration::from_secs(10);
/// The time for the full login, from the start of the stream.
const LOGIN_TIME: Duration = Duration::from_secs(30);
/// The largest first message that the agent reads. Postgres uses the same limit.
const MAX_STARTUP_LEN: usize = 10_000;
/// The largest server message that the agent reads during the login.
const MAX_LOGIN_MESSAGE_LEN: usize = 1 << 20;
/// The size of the copy buffer for each direction.
const COPY_BUFFER: usize = 64 * 1024;

/// The request code of a `GSSENCRequest`.
const GSSENC_REQUEST_CODE: u32 = 80877104;
/// The request code of a `CancelRequest`.
const CANCEL_REQUEST_CODE: u32 = 80877102;
/// The protocol version 3.0 in a `StartupMessage`.
const PROTOCOL_3_0: u32 = 3 << 16;

/// The cancel key that the Postgres server gave for a session.
#[derive(Debug, Clone)]
pub(crate) struct ServerKey {
    process_id: [u8; 4],
    /// The secret key. It is 4 bytes in protocol 3.0, and up to 256 bytes in protocol 3.2.
    secret: Vec<u8>,
}

/// The first Postgres message on a stream, after any `SSLRequest` or `GSSENCRequest`.
enum FirstMessage {
    /// A `StartupMessage` with protocol 3.0, and its parameters.
    Startup(Vec<(String, String)>),
    /// A `CancelRequest`, with the process ID and the secret key as one byte string.
    Cancel(Vec<u8>),
    /// A message that the agent does not accept. The text tells why.
    Bad(&'static str),
}

/// Handles one stream: the secure channel, the first message, the login and the copy.
///
/// `pending` is the permit of a stream that is not yet a session.
pub(crate) async fn handle_stream(
    shared: Arc<Shared>,
    agent_id: AgentId,
    stream: Box<dyn Duplex>,
    pending: OwnedSemaphorePermit,
) {
    let deadline = Instant::now() + LOGIN_TIME;
    let first = timeout(FIRST_MESSAGE_TIME, async {
        let mut secure = SecureStream::accept(stream, &shared.channel_key, &agent_id).await?;
        let message = read_first_message(&mut secure).await?;
        Ok::<_, io::Error>((secure, message))
    })
    .await;
    let (mut engine, message) = match first {
        Err(_) => {
            tracing::info!("the agent closes a stream: no first message in 10 seconds");
            return;
        }
        Ok(Err(error)) => {
            tracing::info!(%error, "a stream fails before its first message");
            return;
        }
        Ok(Ok(first)) => first,
    };
    match message {
        FirstMessage::Bad(reason) => {
            tracing::info!(reason, "the agent refuses a stream with SQLSTATE 08P01");
            send_error(&mut engine, "08P01", reason).await;
        }
        FirstMessage::Cancel(key) => {
            if timeout_at(deadline, cancel(&shared, &key)).await.is_err() {
                tracing::info!("the cancel request does not finish in 30 seconds");
            }
        }
        FirstMessage::Startup(params) => {
            serve_session(&shared, engine, params, pending, deadline).await;
        }
    }
}

/// Reads the first message. It answers `N` to each `SSLRequest` and `GSSENCRequest`.
async fn read_first_message<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
) -> io::Result<FirstMessage> {
    let mut answered_ssl = false;
    let mut answered_gssenc = false;
    loop {
        let len = stream.read_u32().await? as usize;
        if !(8..=MAX_STARTUP_LEN).contains(&len) {
            return Ok(FirstMessage::Bad(
                "the length of the first message is not correct",
            ));
        }
        let mut body = vec![0u8; len - 4];
        stream.read_exact(&mut body).await?;
        let code = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
        match code {
            SSL_REQUEST_CODE | GSSENC_REQUEST_CODE => {
                let answered = if code == SSL_REQUEST_CODE {
                    &mut answered_ssl
                } else {
                    &mut answered_gssenc
                };
                if len != 8 || *answered {
                    return Ok(FirstMessage::Bad("the encryption request is not correct"));
                }
                *answered = true;
                // The stream is already encrypted by the secure channel.
                stream.write_all(b"N").await?;
                stream.flush().await?;
            }
            CANCEL_REQUEST_CODE => {
                if len < 16 {
                    return Ok(FirstMessage::Bad("the cancel request is too short"));
                }
                return Ok(FirstMessage::Cancel(body[4..].to_vec()));
            }
            PROTOCOL_3_0 => {
                return Ok(match parse_parameters(&body[4..]) {
                    Some(params) => FirstMessage::Startup(params),
                    None => FirstMessage::Bad("the startup message is not correct"),
                });
            }
            _ => return Ok(FirstMessage::Bad("the agent accepts only protocol 3.0")),
        }
    }
}

/// Reads the parameters of a `StartupMessage`: pairs of strings that end with a zero byte.
fn parse_parameters(mut bytes: &[u8]) -> Option<Vec<(String, String)>> {
    let mut params = Vec::new();
    loop {
        let (name, rest) = split_cstr(bytes)?;
        if name.is_empty() {
            return rest.is_empty().then_some(params);
        }
        let (value, rest) = split_cstr(rest)?;
        params.push((name, value));
        bytes = rest;
    }
}

/// Splits a string that ends with a zero byte from the start of `bytes`.
fn split_cstr(bytes: &[u8]) -> Option<(String, &[u8])> {
    let end = bytes.iter().position(|b| *b == 0)?;
    let text = std::str::from_utf8(&bytes[..end]).ok()?;
    Some((text.to_string(), &bytes[end + 1..]))
}

/// Returns the value of a parameter.
fn param<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

/// Checks the rules, logs in to Postgres, and copies bytes until either side closes.
async fn serve_session(
    shared: &Arc<Shared>,
    mut engine: SecureStream,
    params: Vec<(String, String)>,
    pending: OwnedSemaphorePermit,
    deadline: Instant,
) {
    // Postgres uses the user name as the database name if the database is not given.
    let Some(database) = param(&params, "database")
        .or(param(&params, "user"))
        .map(str::to_string)
    else {
        tracing::info!(result = "refused: 3D000", "a login names no database");
        send_error(
            &mut engine,
            "3D000",
            "the startup message names no database",
        )
        .await;
        return;
    };
    if !shared.config.rules.databases.contains(&database) {
        tracing::info!(%database, result = "refused: 3D000", "a login is refused");
        send_error(
            &mut engine,
            "3D000",
            &format!("the agent does not permit the database \"{database}\""),
        )
        .await;
        return;
    }
    if param(&params, "replication").is_some() {
        tracing::info!(%database, result = "refused: 0A000", "a login is refused");
        send_error(
            &mut engine,
            "0A000",
            "the agent does not permit replication connections",
        )
        .await;
        return;
    }
    let parameters = match login_parameters(&params, &shared.config.rules) {
        Ok(parameters) => parameters,
        Err(refusal) => {
            let code = refusal.sqlstate();
            if matches!(refusal, Refusal::Rules(_)) {
                // A fault of the host or the operator: the agent refuses each login.
                tracing::error!(%database, result = %format!("refused: {code}"), reason = refusal.reason(), "the rules of the agent are not valid");
            } else {
                tracing::info!(%database, result = %format!("refused: {code}"), reason = refusal.reason(), "a login is refused");
            }
            send_error(&mut engine, code, refusal.message()).await;
            return;
        }
    };
    let Ok(session) = shared.sessions.clone().try_acquire_owned() else {
        tracing::info!(%database, result = "refused: 53300", "a login is refused");
        send_error(&mut engine, "53300", "the agent has no free session").await;
        return;
    };
    // The stream is a session now (section 8.4).
    drop(pending);

    // The engine can close the stream during the login, for example when a different agent
    // gave it a session first. The login reads only from Postgres, so a second future
    // watches the engine side. When it ends, the drop of the login closes the connection
    // to Postgres, and the session is free again.
    let (mut engine_read, mut engine_write) = tokio::io::split(engine);
    let mut early = BytesMut::new();
    let result = tokio::select! {
        result = timeout_at(deadline, login(shared, &mut engine_write, &database, &parameters)) => {
            Some(result)
        }
        () = engine_closed(&mut engine_read, &mut early) => None,
    };
    match result {
        None => {
            tracing::info!(%database, result = "closed by the engine", "a login stops");
        }
        Some(Err(_)) => {
            tracing::info!(%database, result = "timed out", "the login does not finish in 30 seconds");
        }
        Some(Ok(Err(failure))) => {
            tracing::info!(%database, result = %failure, "a login fails");
        }
        Some(Ok(Ok((server, cancel_key)))) => {
            tracing::info!(%database, result = "ok", "a session starts");
            let engine = engine_read.unsplit(engine_write);
            copy_both_ways(engine, server, &early).await;
            drop(cancel_key);
            tracing::info!(%database, "a session ends");
        }
    }
    drop(session);
}

/// Returns when the engine closes its stream, or when the stream fails.
///
/// The engine sends nothing during the login. If it does, the bytes go to `early` for the
/// Postgres server, and the watch stops: this future then never returns.
async fn engine_closed<R: AsyncRead + Unpin>(engine: &mut R, early: &mut BytesMut) {
    match engine.read_buf(early).await {
        Ok(0) | Err(_) => {}
        Ok(_) => std::future::pending().await,
    }
}

/// Why a login failed. The agent already told the engine.
#[derive(Debug, thiserror::Error)]
enum LoginFailure {
    /// The agent cannot reach Postgres.
    #[error("cannot reach Postgres: {0}")]
    Unreachable(io::Error),
    /// Postgres sent an `ErrorResponse`.
    #[error("Postgres error {0}")]
    Server(String),
    /// The agent cannot do the login with the server.
    #[error("{0}")]
    Agent(String),
    /// The connection to Postgres failed.
    #[error("the connection to Postgres failed: {0}")]
    Io(#[from] io::Error),
    /// The stream to the engine failed.
    #[error("the stream to the engine failed: {0}")]
    Engine(io::Error),
}

/// Does steps 5 to 9 of the login. Returns the Postgres connection and the cancel key of the session.
///
/// On a failure, it sends an `ErrorResponse` to the engine and closes the stream.
async fn login<W: AsyncWrite + Unpin>(
    shared: &Arc<Shared>,
    engine: &mut W,
    database: &str,
    parameters: &[(String, String)],
) -> Result<(Box<dyn Duplex>, CancelKeyEntry), LoginFailure> {
    let result = try_login(shared, engine, database, parameters).await;
    if let Err(failure) = &result {
        match failure {
            LoginFailure::Unreachable(error) => {
                send_error(
                    engine,
                    "08001",
                    &format!("the agent cannot connect to Postgres: {error}"),
                )
                .await;
            }
            LoginFailure::Agent(reason) => send_error(engine, "28000", reason).await,
            LoginFailure::Io(error) => {
                send_error(
                    engine,
                    "08006",
                    &format!("the connection to Postgres failed: {error}"),
                )
                .await;
            }
            // The agent already sent the server's `ErrorResponse`, or the engine stream failed.
            LoginFailure::Server(_) | LoginFailure::Engine(_) => {
                engine.shutdown().await.ok();
            }
        }
    }
    result
}

/// Does the work of [`login`], with no error message to the engine.
async fn try_login<W: AsyncWrite + Unpin>(
    shared: &Arc<Shared>,
    engine: &mut W,
    database: &str,
    parameters: &[(String, String)],
) -> Result<(Box<dyn Duplex>, CancelKeyEntry), LoginFailure> {
    let config = &shared.config.postgres;
    let mut server = tls::connect(config, &shared.tls)
        .await
        .map_err(LoginFailure::Unreachable)?;

    // Step 6: the configured user, the requested database, and the run-time parameters:
    // those of the engine that the rules permit, and those of the rules.
    let mut startup: Vec<(&str, &str)> = vec![("user", &config.user), ("database", database)];
    startup.extend(
        parameters
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    let mut buf = BytesMut::new();
    frontend::startup_message(startup, &mut buf)?;
    write_flush(&mut server, &buf).await?;

    // Step 7: the authentication that the server asks for.
    if let Auth::ServerError(message) =
        authenticate(&mut server, &config.user, &config.password).await?
    {
        engine
            .write_all(&message)
            .await
            .map_err(LoginFailure::Engine)?;
        engine.flush().await.map_err(LoginFailure::Engine)?;
        return Err(LoginFailure::Server(sqlstate_of(&message)));
    }

    // Step 8.
    write_flush(engine, &[b'R', 0, 0, 0, 8, 0, 0, 0, 0])
        .await
        .map_err(LoginFailure::Engine)?;

    // Step 9: copy each message until `ReadyForQuery`, and replace the `BackendKeyData`.
    let mut cancel_key = None;
    loop {
        let message = read_message(&mut server).await?;
        let forward = match message[0] {
            b'K' if message.len() >= 10 => {
                let server_key = ServerKey {
                    process_id: [message[5], message[6], message[7], message[8]],
                    secret: message[9..].to_vec(),
                };
                let entry = CancelKeyEntry::new(shared, server_key);
                let mut ours = vec![b'K', 0, 0, 0, 12];
                ours.extend_from_slice(&entry.key);
                cancel_key = Some(entry);
                ours
            }
            _ => message,
        };
        engine
            .write_all(&forward)
            .await
            .map_err(LoginFailure::Engine)?;
        match forward[0] {
            b'Z' => break,
            b'E' => {
                engine.flush().await.map_err(LoginFailure::Engine)?;
                return Err(LoginFailure::Server(sqlstate_of(&forward)));
            }
            _ => {}
        }
    }
    engine.flush().await.map_err(LoginFailure::Engine)?;
    let cancel_key = cancel_key.unwrap_or_else(|| CancelKeyEntry::none(shared));
    Ok((server, cancel_key))
}

/// The end of the authentication with the server.
enum Auth {
    /// The server sent `AuthenticationOk`.
    Done,
    /// The server sent this `ErrorResponse`.
    ServerError(Vec<u8>),
}

/// Does the authentication that the server asks for: SCRAM-SHA-256, MD5 or cleartext password.
async fn authenticate<S: AsyncRead + AsyncWrite + Unpin>(
    server: &mut S,
    user: &str,
    password: &str,
) -> Result<Auth, LoginFailure> {
    let mut scram: Option<ScramSha256> = None;
    loop {
        let message = read_message(server).await?;
        let mut buf = BytesMut::new();
        match message[0] {
            b'R' if message.len() >= 9 => {
                let code = i32::from_be_bytes([message[5], message[6], message[7], message[8]]);
                let data = &message[9..];
                match code {
                    0 => return Ok(Auth::Done),
                    3 => frontend::password_message(password.as_bytes(), &mut buf)?,
                    5 if data.len() == 4 => {
                        let salt = [data[0], data[1], data[2], data[3]];
                        let hash = md5_hash(user.as_bytes(), password.as_bytes(), salt);
                        frontend::password_message(hash.as_bytes(), &mut buf)?;
                    }
                    10 => {
                        let offers_scram = data
                            .split(|b| *b == 0)
                            .any(|mechanism| mechanism == SCRAM_SHA_256.as_bytes());
                        if !offers_scram {
                            return Err(LoginFailure::Agent(
                                "the Postgres server offers no SASL mechanism that the agent supports".into(),
                            ));
                        }
                        // The secure channel protects the engine side, so the agent does not use channel binding.
                        let state =
                            ScramSha256::new(password.as_bytes(), ChannelBinding::unsupported());
                        frontend::sasl_initial_response(SCRAM_SHA_256, state.message(), &mut buf)?;
                        scram = Some(state);
                    }
                    11 => {
                        let state = scram.as_mut().ok_or_else(scram_order_error)?;
                        state.update(data).map_err(|error| {
                            LoginFailure::Agent(format!("the SCRAM exchange failed: {error}"))
                        })?;
                        frontend::sasl_response(state.message(), &mut buf)?;
                    }
                    12 => {
                        let state = scram.as_mut().ok_or_else(scram_order_error)?;
                        state.finish(data).map_err(|error| {
                            LoginFailure::Agent(format!("the SCRAM exchange failed: {error}"))
                        })?;
                        continue;
                    }
                    _ => {
                        return Err(LoginFailure::Agent(
                            "the Postgres server asks for an authentication method that the agent does not support"
                                .into(),
                        ));
                    }
                }
                write_flush(server, &buf).await?;
            }
            b'E' => return Ok(Auth::ServerError(message)),
            // A notice or a protocol negotiation before the authentication. The engine does not need it.
            b'N' | b'v' => {}
            _ => {
                return Err(LoginFailure::Agent(
                    "the Postgres server sent an unexpected message during the authentication"
                        .into(),
                ));
            }
        }
    }
}

/// The error for a SCRAM message that comes before the start of SCRAM.
fn scram_order_error() -> LoginFailure {
    LoginFailure::Agent("the Postgres server sent a SASL message before the SASL start".into())
}

/// Reads one typed message from the server: the type byte, the length and the body.
async fn read_message<S: AsyncRead + Unpin>(server: &mut S) -> io::Result<Vec<u8>> {
    let kind = server.read_u8().await?;
    let len = server.read_u32().await? as usize;
    if !(4..=MAX_LOGIN_MESSAGE_LEN).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a message from the Postgres server has a length that is not correct",
        ));
    }
    let mut message = vec![0u8; len + 1];
    message[0] = kind;
    message[1..5].copy_from_slice(&(len as u32).to_be_bytes());
    server.read_exact(&mut message[5..]).await?;
    Ok(message)
}

/// Returns the SQLSTATE of an `ErrorResponse`, or an empty string.
fn sqlstate_of(message: &[u8]) -> String {
    message
        .get(5..)
        .unwrap_or_default()
        .split(|b| *b == 0)
        .find_map(|field| match field.split_first() {
            Some((b'C', code)) => Some(String::from_utf8_lossy(code).into_owned()),
            _ => None,
        })
        .unwrap_or_default()
}

/// Writes bytes and flushes.
async fn write_flush<S: AsyncWrite + Unpin + ?Sized>(
    stream: &mut S,
    bytes: &[u8],
) -> io::Result<()> {
    stream.write_all(bytes).await?;
    stream.flush().await
}

/// Sends a FATAL `ErrorResponse` to the engine and closes the stream. It ignores write errors.
async fn send_error<W: AsyncWrite + Unpin>(engine: &mut W, code: &str, message: &str) {
    let mut fields = Vec::new();
    for (kind, value) in [
        (b'S', "FATAL"),
        (b'V', "FATAL"),
        (b'C', code),
        (b'M', message),
    ] {
        fields.push(kind);
        fields.extend_from_slice(value.as_bytes());
        fields.push(0);
    }
    fields.push(0);
    let mut out = vec![b'E'];
    out.extend_from_slice(&((fields.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(&fields);
    if write_flush(engine, &out).await.is_ok() {
        engine.shutdown().await.ok();
    }
}

/// The entry of one session in the cancel map. Dropping it removes the entry.
struct CancelKeyEntry {
    shared: Arc<Shared>,
    /// The agent's process ID and secret key, as the engine sees them.
    key: [u8; 8],
    /// False if the server gave no key. Then the map has no entry.
    registered: bool,
}

impl CancelKeyEntry {
    /// Makes a random key of the agent and adds it to the map with the server's key.
    fn new(shared: &Arc<Shared>, server_key: ServerKey) -> Self {
        let mut map = shared
            .cancel_keys
            .lock()
            .expect("the cancel map is not poisoned");
        loop {
            let mut key = [0u8; 8];
            getrandom::fill(&mut key).expect("the operating system gives random bytes");
            // A process ID is positive.
            key[0] &= 0x7f;
            if let std::collections::hash_map::Entry::Vacant(entry) = map.entry(key) {
                entry.insert(server_key);
                return CancelKeyEntry {
                    shared: shared.clone(),
                    key,
                    registered: true,
                };
            }
        }
    }

    /// An entry for a session with no cancel key.
    fn none(shared: &Arc<Shared>) -> Self {
        CancelKeyEntry {
            shared: shared.clone(),
            key: [0; 8],
            registered: false,
        }
    }
}

impl Drop for CancelKeyEntry {
    fn drop(&mut self) {
        if self.registered
            && let Ok(mut map) = self.shared.cancel_keys.lock()
        {
            map.remove(&self.key);
        }
    }
}

/// Handles a `CancelRequest`: if the key is in the map, sends the server's key to Postgres.
async fn cancel(shared: &Arc<Shared>, key: &[u8]) {
    let server_key = <[u8; 8]>::try_from(key).ok().and_then(|key| {
        shared
            .cancel_keys
            .lock()
            .expect("the cancel map is not poisoned")
            .get(&key)
            .cloned()
    });
    let Some(server_key) = server_key else {
        tracing::info!("a cancel request has a key of no session");
        return;
    };
    let mut server = match tls::connect(&shared.config.postgres, &shared.tls).await {
        Ok(server) => server,
        Err(error) => {
            tracing::warn!(%error, "the agent cannot connect to Postgres for a cancel request");
            return;
        }
    };
    let len = 12 + server_key.secret.len();
    let mut message = (len as u32).to_be_bytes().to_vec();
    message.extend_from_slice(&CANCEL_REQUEST_CODE.to_be_bytes());
    message.extend_from_slice(&server_key.process_id);
    message.extend_from_slice(&server_key.secret);
    if let Err(error) = write_flush(&mut server, &message).await {
        tracing::warn!(%error, "the agent cannot send a cancel request to Postgres");
        return;
    }
    // Postgres closes the connection after it reads the request.
    let mut rest = Vec::new();
    server.read_to_end(&mut rest).await.ok();
    tracing::info!("the agent sends a cancel request to Postgres");
}

/// Copies bytes in both directions without inspecting them. When either side closes, it closes the other side.
///
/// `early` holds the bytes that the engine sent during the login. They go to the server first.
async fn copy_both_ways(engine: SecureStream, server: Box<dyn Duplex>, early: &[u8]) {
    let (mut engine_read, mut engine_write) = tokio::io::split(engine);
    let (mut server_read, mut server_write) = tokio::io::split(server);
    let to_server = async {
        if server_write.write_all(early).await.is_ok() {
            pump(&mut engine_read, &mut server_write).await;
        }
        server_write.shutdown().await.ok();
    };
    let to_engine = async {
        pump(&mut server_read, &mut engine_write).await;
        engine_write.shutdown().await.ok();
    };
    tokio::select! {
        () = to_server => {}
        () = to_engine => {}
    }
}

/// Copies bytes from `reader` to `writer` until the end or an error.
async fn pump<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(reader: &mut R, writer: &mut W) {
    let mut buf = vec![0u8; COPY_BUFFER];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if write_flush(writer, &buf[..n]).await.is_err() {
            return;
        }
    }
}
