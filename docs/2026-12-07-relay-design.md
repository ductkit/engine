# Relay: design

Date: 2026-12-07. Status: draft 2, not yet approved. Draft 2 replaces draft 1 fully.

The relay lets the engine use a customer's Postgres database. The customer does not give us the database credentials, and does not open a firewall port. The customer runs one or more agents in their own network. Each agent makes an outbound connection to a relay. The engine opens streams through the relay to an agent, and the agent connects each stream to Postgres.

A customer can also trust us with the database credentials. Then the customer runs no agent and no relay. The engine runs a private relay and an agent in its own process, and that agent connects to the database. There is no network between the engine and the agent. This is the direct access mode (section 6.5).

Every decision here is marked as one of:

- **[D]** decided by Violet in the design conversation;
- **[C]** a call made while writing, to be reviewed with this document.

Section 15 lists all of them in one place.

## 1. Purpose

The engine must read from and write to a customer's Postgres database. Usually that database is in a private network. A direct connection has two problems:

1. The customer must open an inbound path through their firewall.
2. The customer must give us the database credentials.

The relay removes both problems. The agent is the only component that reaches the database, and the only component that knows the credentials. All connections from the customer network are outbound.

## 2. Requirements

1. The agent does the Postgres authentication. The credentials stay in the customer network. **[D]** The direct access mode (section 6.5) is the exception: there, the customer gives us the credentials.
2. More than one agent can be connected to a relay at the same time. **[D]**
3. The relay is very simple. It shows which agents are connected, and it moves bytes to and from them. **[D]**
4. The transport can change: in-memory, WebSocket, TCP or QUIC. **[D]**
5. The agent enforces rules, for example which databases the engine can open. **[D]**
6. The throughput is high. The relay is not the bottleneck, except at very large scale. **[D]**
7. The host trait is simple. **[D]**
8. The agent is generic over the transport: `Agent::new(config, transport)`, then `agent.start().await`. **[D]**
9. The engine sees agent IDs only. There is no source ID. **[D]**
10. The relay cannot read the traffic. The customer gives the agent one token, and the agent uses it to authenticate with the relay. **[D]**

**The model [D]**

- One engine instance syncs into one database.
- All agents that an engine instance can reach have the same configuration, and they all serve that database.
- All those agents share one token.

**Not in this design**

- Protocols other than Postgres.
- Replication connections. Change data capture is not necessary now. **[D]**
- Connection pooling in the agent. Each session has its own connection to Postgres.
- Rules at the level of queries, for example read-only access.
- Moving a live session from one agent to another.
- Certificates, a certificate authority and an enrollment API. The token replaces them.

## 3. Architecture

```
        engine side                                    customer network
 ┌─────────────────────────────┐              ┌──────────────────────────────┐
 │                             │              │                              │
 │  engine ──► Relay ◄─────────┼── outbound ──┼── agent ──┐                  │
 │            (host trait)     │     from     │           ├──► Postgres      │
 │               ▲             │   customer   │           │   (local         │
 │               └─────────────┼──────────────┼── agent ──┘    credentials)  │
 │                             │              │                              │
 └─────────────────────────────┘              └──────────────────────────────┘
```

There are four layers. Each layer knows nothing about the layer above it.

| Layer             | Between             | What it does                                                         |
|-------------------|---------------------|----------------------------------------------------------------------|
| 1. Transport      | agent and relay     | Carries many byte streams on one connection (section 5).             |
| 2. Relay          | engine and agent    | Authenticates agents, lists them, and copies bytes (section 6).      |
| 3. Secure channel | engine and agent    | Encrypts each stream end to end with a key from the token (section 7).|
| 4. Postgres       | engine and Postgres | The agent logs in, then copies the wire protocol (section 8).        |

**Opening a session**

1. The engine reads the list of connected agents from `Relay::agents`.
2. The engine picks an agent at random and calls `Relay::open` with its agent ID.
3. The relay opens a stream on the connection of that agent, and copies bytes in both directions.
4. The engine and the agent do the handshake of the secure channel inside the stream.
5. The engine runs `tokio-postgres` over the secure channel.
6. The agent reads the Postgres start-up, checks its rules, logs in to Postgres, and then copies bytes.
7. If a step fails in a way that a different agent can fix, the engine tries the next agent (section 9).

## 4. The host trait

`docs/2026-12-13-observer-design.md` changed this section. Before that design, `Relay`, `RelayError`, `RelayExt`, `RelaySession`, `ConnectError` and the pool were in `ductkit-engine`, and `Engine::new` got an `Arc<dyn Observer>`. `docs/2026-12-14-supervisor-design.md` changed this section too: the second argument of `Engine::new` is the host's `Arc<dyn Observer<Event>>` again, not an `Emitter<Event>`.

The engine gets its relay from the host, in the same way as `ConfigProvider` and `StripeApi`. `Engine::new` gets an `Arc<dyn Relay>` as its third argument, after the config provider and the host's `Arc<dyn Observer<Event>>` of the engine's events. **[C]** The engine has no store of secrets: the relay holds its own token or Postgres credentials.

`Relay` and `RelayError` are in `ductkit-relay-proto`, with `AgentId`, `Duplex`, `ChannelKey`, `SecureStream` and `SessionStats`. `RelayExt`, its blanket implementation, `RelaySession` and `ConnectError` are in `ductkit-relay-pool`. The session pool (`RelayPool`, `PooledSession`, `PoolConfig`, `PoolError`, `PoolStatus`) is there too (section 9.1). `ductkit-relay-pool` exports `Relay` and `RelayError` again. `ductkit-engine` exports all of these types again (section 13).

```rust
/// One connected agent. The relay gives each agent connection a new ID.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AgentId(pub String);

/// A byte stream.
pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Duplex for T {}

#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    /// The agent is not connected.
    #[error("agent {0:?} is not connected")]
    NotConnected(AgentId),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// A Postgres session through the relay.
pub struct RelaySession {
    pub client: tokio_postgres::Client,
    /// The caller spawns this, as for each `tokio-postgres` connection.
    pub connection: tokio_postgres::Connection<SecureStream, NoTlsStream>,
    /// The agent that serves the session. A cancel goes to this agent.
    pub agent: AgentId,
    /// The bytes that the session sent and received. The secure channel counts them.
    pub stats: SessionStats,
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("no agent is connected")]
    NoAgents,
    /// The handshake of the secure channel failed. From `connect`: for at least one agent,
    /// and no agent with the right key was full or could not reach Postgres (section 9).
    /// From `cancel`: with the agent of the session. If the stream closed during the
    /// handshake, the message names each cause: a wrong key, or an agent that stops or is busy.
    #[error("the secure channel failed: {0}")]
    Channel(String),
    #[error(transparent)]
    Relay(#[from] RelayError),
    #[error(transparent)]
    Postgres(#[from] tokio_postgres::Error),
}

/// The host implements this trait. It gives the engine its agents.
#[async_trait]
pub trait Relay: Send + Sync + 'static {
    /// Returns a receiver that holds the agents that are connected now.
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>>;

    /// Opens one new byte stream to an agent. The stream is not encrypted yet.
    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError>;

    /// Returns the current key of the secure channel (section 7).
    fn channel_key(&self) -> ChannelKey;
}

/// The engine calls only this trait. Each `Relay` gets it automatically.
#[async_trait]
pub trait RelayExt: Relay {
    /// Picks an agent, opens a stream, does the secure channel, and logs in to Postgres.
    async fn connect(&self, config: &SessionConfig) -> Result<RelaySession, ConnectError>;

    /// Cancels the query that runs on a session.
    async fn cancel(
        &self,
        agent: &AgentId,
        token: tokio_postgres::CancelToken,
    ) -> Result<(), ConnectError>;

    /// Makes a pool of Postgres sessions through this relay (section 9.1).
    fn make_pool(self: Arc<Self>, config: PoolConfig) -> RelayPool;
}

#[async_trait]
impl<R: Relay + ?Sized> RelayExt for R { /* section 9 */ }
```

- The traits have no source ID and no address. **[D]** The host gives the engine a relay that reaches only the agents of the engine's project.
- An implementation of `Relay` writes three methods: the agent list, the byte stream, and the key. **[D]**
- `RelayExt` has the encryption and the Postgres connection. The only implementation is the blanket implementation in `ductkit-relay-pool`, so no `Relay` can replace or skip the encryption. **[D]**
- The host's relay object holds the `ChannelKey`. **[D]** The engine does not store the key. To rotate the key, the object returns the new key from `channel_key`.
- `RelayExt` works on `Arc<dyn Relay>`, so the engine keeps its relay in the same way as its other host traits. `make_pool` takes the `Arc`, because the pool keeps the relay for its tasks.

## 5. Transport

A transport gives connections, and each connection carries many independent byte streams. The agent, the relay and the relay client are generic over these traits. The traits are in `ductkit-relay-proto`.

```rust
/// One connection between two parts. Each side can open and accept streams.
#[async_trait]
pub trait Connection: Send + Sync + 'static {
    type Stream: Duplex;
    async fn open(&self) -> io::Result<Self::Stream>;
    async fn accept(&self) -> io::Result<Self::Stream>;
}

/// The side that dials: the agent, and the relay client.
#[async_trait]
pub trait Transport: Send + Sync + 'static {
    type Connection: Connection;
    async fn connect(&self) -> io::Result<Self::Connection>;
}

/// The side that listens: the relay.
#[async_trait]
pub trait Listener: Send + 'static {
    type Connection: Connection;
    async fn accept(&mut self) -> io::Result<Self::Connection>;
}
```

Each transport must do these things:

1. Give each stream its own flow control, so a slow stream does not stop the other streams.
2. Find a dead connection, and then fail `open` and `accept`. The transport sends its own keep-alive messages.
3. On a network, encrypt the connection and authenticate the relay server. The hello message of section 6.1 carries a key.

**The transports [C]**

| Transport  | Connection                    | Streams         | Notes                                                    |
|------------|-------------------------------|-----------------|----------------------------------------------------------|
| In-memory  | A channel in one process      | `tokio::io::duplex` | For tests, and for an agent in the engine process.   |
| TCP        | TLS 1.3 over TCP              | HTTP/2 (`h2`)   | The default. Port 443.                                   |
| WebSocket  | `wss://`                      | HTTP/2 (`h2`)   | For customers whose proxy permits only HTTP.             |
| QUIC       | QUIC (`quinn`)                | QUIC streams    | The best throughput. Many firewalls block UDP.           |

The in-memory transport and the TCP transport come first. The WebSocket and QUIC transports can come later, and they need no change to the agent or the relay.

### 5.1 The TCP transport **[C]**

- **TLS.** The transport uses `rustls` with TLS 1.3 only. The ALPN protocol is `ductkit-relay/1`.
- **Key exchange.** The transport uses the hybrid post-quantum group `X25519MLKEM768` (section 7.3).
- **Trust.** The dialing side checks the relay certificate against the public web roots and the host name. A config option gives a different root certificate, for a relay with a private certificate.
- **TLS name.** An optional config value gives the name that the relay certificate must have. The dialing side sends this name in the handshake (SNI) and checks the certificate against it, but connects to the host. So the engine can connect to one relay instance by its IP address (section 6.8).
- **The relay side.** The listener gets its certificate and its private key from its config.
- **A new certificate.** The certificate of a running listener can change. The host keeps a `ServerCertificate` and calls `replace` with the new PEM, for example after a renewal. Each new handshake uses the new certificate, and the open connections continue. A certificate that is not valid, or a key that does not match, gives an error, and the old certificate stays. `watch_files` reads two PEM files at an interval and replaces the certificate when they change.
- **Streams.** The transport carries the streams in HTTP/2, with the `h2` crate. The dialing side is the HTTP/2 client, and the listener is the HTTP/2 server. Each stream is one request and its response.
- **Streams that the listener opens.** In HTTP/2, only the client opens streams. So the dialing side keeps a small number of spare requests that the listener does not answer yet. The listener opens a stream when it answers a spare request. Then the dialing side makes a new spare. The listener limits the number of spare requests that it holds.
- **Stream limit.** Each side can have at most 224 open streams that it opened. An `open` above the limit fails, and the connection continues. A stream that one side has closed can stay open at the other side until its application drops it. So just after a stream closes, the other side can refuse a new stream. Then the first read of the new stream fails.
- **End of a stream.** A stream that the peer ends (`END_STREAM`) gives the end of the data. A reset stream (`RST_STREAM`) or a failed connection gives an error after the bytes that arrived. A stream that a side drops before its end is reset.
- **Windows.** The receive window of each stream is 1 MiB. The receive window of the connection is 224 MiB, which is the full window of each stream that one side can open. So streams whose reader is slow do not stop the other streams, if one side opened all of them. The window is for the streams of both directions, so slow streams of both sides together can fill it. On each connection of the relay, only one side opens the streams of the sessions. A side opens the window again only when the application reads the bytes, so these windows limit the memory that a peer can use. The benchmark of section 11 can change these values.
- **Keep-alive.** Each side sends an HTTP/2 `PING` every 15 seconds. If no answer comes in 30 seconds, it closes the connection.
- **No client certificate.** The token authenticates the agent (section 6.1).
- **HTTP proxy.** The dialing side can connect through an HTTP proxy. **[D]** The proxy address is an option of the transport. If the option is set, the transport connects to the proxy and sends `CONNECT <relay host>:<port>`. After a `200` answer, it does the TLS handshake with the relay through the proxy. Each other answer is a failed connection.
- **The proxy address.** The agent binary reads it from the environment variable `HTTPS_PROXY`, and gives it to the transport. The agent library does not read the environment. **[C]**
- **No proxy password** in the first version. **[C]**

## 6. The relay

The relay has three jobs: authenticate each connection, keep the list of connected agents, and copy bytes. It does not understand the secure channel or Postgres. It keeps no session count and enforces no limit.

### 6.1 Agent connections

1. The agent connects and opens the first stream of the connection. This is the control stream.
2. The agent sends a hello frame. A frame is a 4-byte big-endian length, then a JSON body.

   ```json
   { "v": 1, "role": "agent", "token_id": "…", "auth_key": "…" }
   ```

3. The relay checks the `auth_key` (section 7.1). If the check passes, it makes a new random agent ID and answers:

   ```json
   { "v": 1, "type": "welcome", "agent_id": "agt_…" }
   { "v": 1, "type": "refused", "reason": "bad_token" | "bad_version" | "unavailable" }
   ```

4. The relay adds the agent ID to the list of the token's project (section 6.3). When the connection closes, the relay removes the agent ID.
5. The control stream stays open. In this version, it carries no more frames for an agent, but the agent continues to read it (section 6.7). If no hello arrives in 10 seconds, the relay closes the connection.

The relay makes the agent ID, so two connections never have the same ID. **[C]** An agent gets a new agent ID each time it connects. **[C]**

### 6.2 Streams

For `open(agent_id)`, the relay opens a new stream on the connection of that agent. It sends no frame of its own on the stream. It copies bytes in both directions until one side closes, then it closes the other side. **[C]**

If the agent ID is not in the list, the relay returns `RelayError::NotConnected`.

The relay gives the connection of the agent 10 seconds to open the stream. After that time, the relay answers a relay client with `not_connected` and closes its stream, and `RelayServer::open` returns an I/O error. So an agent that gives no stream does not keep the streams of the engine open. **[C]**

### 6.3 Tokens and projects

A relay can serve many projects. Each token belongs to one project, and the relay learns the project from the token. **[D]** The relay gets its token records from a small trait. **[C]**

```rust
/// The tenant of the relay: one engine instance and its agents.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProjectId(pub String);

pub struct TokenRecord {
    pub project: ProjectId,
    pub agent_auth_hash: [u8; 32],
    pub engine_auth_hash: [u8; 32],
}

#[async_trait]
pub trait TokenStore: Send + Sync + 'static {
    /// `None` means that the token is unknown or removed. An error means that the store
    /// cannot answer now.
    async fn lookup(&self, token_id: &str) -> io::Result<Option<TokenRecord>>;
}
```

- The relay keeps one list of agents for each project. An engine sees only the list of its own project.
- The project ID stays in the relay and the host. The engine and the agent never see it.
- A token record holds hashes only, so the relay cannot make the channel key (section 7.1).
- A project can have two tokens for a short time, during a rotation (section 7.1).

A `TokenStore` can read from a config file or from a database. **[D]**

When a token is removed, the relay closes the connections of that token. To find a removed token, the relay calls `lookup` again every 30 seconds for each token that has a connection. **[C]**

`lookup` can fail, for example when the database of the store is down. A failure does not say that the token is removed. So the relay keeps the open connections of the token, and asks again at the next check. It refuses a new connection with `unavailable`, because it cannot check the token. **[D]**

### 6.4 Agent events **[C]**

The relay calls a second small trait each time an agent connects or disconnects. A relay service uses it to write its agents to a database (section 6.8).

```rust
#[async_trait]
pub trait AgentEvents: Send + Sync + 'static {
    /// If this fails, the relay refuses the agent.
    async fn connected(&self, project: &ProjectId, agent: &AgentId) -> io::Result<()>;
    async fn disconnected(&self, project: &ProjectId, agent: &AgentId);
}
```

The trait is optional. A relay without it keeps its agents only in memory.

### 6.5 The forms of the relay

**Local relay.** The relay runs in the engine process. The host makes it, gives it a `Listener`, and gives the engine a handle. The host makes the handle from one project and the channel key of that project. The handle implements `Relay` directly.

**Relay service.** The relay runs as a separate process. The engine process uses the **relay client**, which implements `Relay` and is generic over `Transport`. It uses the same connection and frame rules as an agent:

1. The relay client connects and sends a hello frame with `"role": "engine"` and the engine `auth_key`.
2. On the control stream, the relay sends an `agents` frame at once, and again each time the list of the project changes.
3. For `open`, the relay client opens a stream and sends `{ "v": 1, "type": "open", "agent_id": "agt_…" }`. The relay answers `ok` or `not_connected`. After `ok`, the stream carries only bytes.
4. If the connection is lost, the relay client connects again.

The relay client (`RelayClient`) uses one token for its life. It has the methods `agents`, `open` and `channel_key` itself, and it also implements `Relay`. A host that can change the token implements `Relay` itself, and keeps the token in its own store (section 4). When the token or the settings change, it drops the old client and makes a new one. The old client closes its connection when it is dropped, and its list of agents becomes empty. The sessions that were open through the old client then fail, and the engine runs that work again (section 10). **[C]**

**Direct access.** Some customers trust us with the database credentials, and the engine can reach the database. Then the customer runs no agent and no relay. **[D]** The host turns on the feature `direct-access` of `ductkit-relay-client` and calls `LocalRelay::in_memory(settings)`. It starts a private relay server and one agent in the engine process, on the in-memory transport. The only network connection is the one from the agent to Postgres. The engine code does not change: it uses the same `Relay`, the same `RelayExt`, the same secure channel and the same rules of the agent. **[C]**

- `settings` is a `watch::Receiver<(PostgresConfig, Rules)>`. `PostgresConfig` and `Rules` are the types of `ductkit-agent` (section 8.2), so the host also depends on `ductkit-agent`. The host keeps the credentials in its own store and sends them on the watch channel. The agent checks the parameters of the `Rules` at each login, as for a config file (section 8.2). The engine's session config still gives only the database name, the application name and the run-time parameters (decision 41, section 9).
- `in_memory` makes its own token and the project `local`. The host does not see them.
- The agent has one connection to the relay. The in-memory transport does not cross a network, so more connections are not necessary (section 11).
- `in_memory` returns when the agent is in the list of agents.
- Each new value on the watch channel stops the agent and starts a new one with the new value. The new agent has a new agent ID. The sessions of the old agent fail, and the engine runs that work again (section 10). The pool opens new sessions through the new agent.
- If the host drops the sender of the watch channel, the agent keeps running with the last value.
- When the host drops the `LocalRelay`, the relay server and the agent stop. Their Postgres connections close.

The relay joins an engine to the agents of the same project. There is no other binding. **[C]**

### 6.6 Stopping

When a relay stops, its streams fail. Agents and relay clients connect again. There is no drain protocol in this version. **[C]** The engine can run each unit of sync work again (section 10).

### 6.7 Frames **[C]**

This section gives the exact frames. Two parts from different implementers must agree on them.

- A frame is a 4-byte big-endian length, then a JSON body in UTF-8. The body is at most 1 MiB. A side closes the connection if a frame is larger.
- Each body has `"v": 1`. If the relay gets a hello with a different `v`, it answers `refused` with `bad_version`.
- A side ignores each JSON field that it does not know.
- The agent and the relay client read the control stream for as long as the connection is open. **[D]**
- After the hello and its answer, a side ignores each frame whose `type` it does not know. It does not close the connection. **[D]**

The last two rules let a later version add frames to the control stream, for example for a drain protocol (section 14). Agents run in customer networks and are hard to upgrade. With these rules, a new relay can send a new frame to an old agent safely.

**On the control stream**

| From         | Frame                                                                              |
|--------------|------------------------------------------------------------------------------------|
| Agent        | `{ "v": 1, "role": "agent", "token_id": "…", "auth_key": "…" }`                    |
| Relay client | `{ "v": 1, "role": "engine", "token_id": "…", "auth_key": "…" }`                   |
| Relay        | `{ "v": 1, "type": "welcome", "agent_id": "agt_…" }` to an agent                   |
| Relay        | `{ "v": 1, "type": "welcome" }` to a relay client                                  |
| Relay        | `{ "v": 1, "type": "refused", "reason": "…" }`, then it closes the connection      |
| Relay        | `{ "v": 1, "type": "agents", "agents": ["agt_…", "agt_…"] }` to a relay client     |

- The `reason` is `bad_token`, `bad_version` or `unavailable`. The relay sends `unavailable` when `TokenStore::lookup` or `AgentEvents::connected` fails.
- `bad_token` is the answer to an unknown token ID and to a wrong `auth_key`. The answer does not say which one.
- Each `agents` frame holds the full list of the project.
- An agent ID is `agt_` and 32 lowercase hexadecimal characters, from 16 random bytes.

**On a stream that a relay client opens**

| From         | Frame                                                                              |
|--------------|------------------------------------------------------------------------------------|
| Relay client | `{ "v": 1, "type": "open", "agent_id": "agt_…" }`                                  |
| Relay        | `{ "v": 1, "type": "ok" }`, then only bytes                                        |
| Relay        | `{ "v": 1, "type": "refused", "reason": "not_connected" }`, then it closes the stream |

A stream that the relay opens to an agent has no frame. Its first bytes are the handshake of section 7.2.

### 6.8 More than one instance

A relay service can have more than one instance. **[D]** Each instance is the relay of sections 6.1 to 6.7, with no change. The instances do not connect to each other. **[C]**

**The instances**

1. Agents connect to any instance, for example through a load balancer.
2. All instances read the token records from one database, through `TokenStore`. **[D]**
3. Each instance writes its agents to the same database, through `AgentEvents`. **[D]** A row holds the project, the agent ID and the address of the instance. The instance adds the row when the agent connects, and deletes it when the agent disconnects.
4. Agent IDs are random, so two instances never make the same agent ID.

**The engine side [C]**

The engine side does the routing, in the host. `ductkit-relay-client` gives only `RelayClient`, one client for one instance and one token. The host implements `Relay` itself, and keeps one `RelayClient` for each instance:

- The host reads the instance addresses of its project from the database.
- It makes one `RelayClient` for each address. The transport of each client dials the address, and checks the certificate against the relay name (the TLS name of section 5.1).
- Its `agents` gives the lists of all the clients as one list.
- Its `open` goes to the client whose list has the agent.

So the host uses the database only to find the instances. The list of agents comes from the instances, and it is always current.

**Consequences**

- The engine must be able to reach the address of each instance.
- If an instance stops without a clean end, its rows stay in the database. This causes no wrong routing: the `RelayClient` for that address cannot connect, so it lists no agents. To clean the table, each instance writes a heartbeat, and a job deletes the rows of an instance with an old heartbeat. **[C]**
- The other option is that an instance sends a stream to a different instance. Then the engine needs only one address, but each relay needs a client for its peers and a database query for each `open`. This design does not use that option, because of requirement 3.

## 7. The token and the secure channel

### 7.1 The token **[C]**

The host or the control plane makes each token, for one project. **[D]** A token has a public ID and a 32-byte random secret:

```
dkr_<token_id>_<secret>
```

HKDF-SHA256 makes three keys from the secret. Each key has its own `info` string.

| Key               | Who has it                    | Use                                                        |
|-------------------|-------------------------------|------------------------------------------------------------|
| `agent_auth_key`  | The agent. The relay has its SHA-256 hash. | The agent authenticates with the relay.       |
| `engine_auth_key` | The relay client. The relay has its SHA-256 hash. | The relay client authenticates with the relay service. |
| `channel_key`     | The agent and the engine.     | The secure channel between the engine and the agent.       |

- The relay sees the two auth keys. It cannot make the `channel_key` from them.
- The agent has the full token, and makes its keys from it.
- The host puts the `channel_key` in its relay object, and `Relay::channel_key` returns it (section 4).
- Whoever has the token can read the traffic. **[D]** The host or the control plane shows the token to the customer one time. After that, it keeps only the token record and the `channel_key`. An engine that uses a relay service is an exception: `RelayClient` needs the engine auth key, so that host keeps the token.

**The exact values [C]**

- The `token_id` is 16 lowercase hexadecimal characters, from 8 random bytes.
- The `secret` is 64 lowercase hexadecimal characters, from 32 random bytes.
- HKDF-SHA256 uses the 32 bytes of the secret as the input key, and no salt. Each output is 32 bytes.
- The `info` strings are `ductkit-relay/1 agent-auth`, `ductkit-relay/1 engine-auth` and `ductkit-relay/1 channel`.
- In a hello frame, the `auth_key` is 64 lowercase hexadecimal characters.
- The relay makes the SHA-256 hash of the 32 bytes of the `auth_key`, and compares it with the hash in the token record in constant time.
- The `Debug` output of the token and of each key does not show the value.

To revoke access, remove the token record from the relay. The relay then also closes the relay client connections of that token.

To rotate, make a new token for the project, and give it to the agents and to the host. During the rotation, the project has agents with the old key and agents with the new key. The handshake fails for an agent with the other key, and `connect` tries the next agent (section 9). If the agents with the engine's key are down at that time, for example while they restart, `connect` returns `ConnectError::Channel`, although the key of the engine is correct. So its message also tells the number of failed handshakes and the last other error. **[C]**

### 7.2 The secure channel **[C]**

Inside each stream, the engine and the agent use the Noise protocol `Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s` (the `snow` crate). The engine starts the handshake.

- The pre-shared key is the `channel_key`. Only a part that has the key can finish the handshake, so each side authenticates the other side.
- The prologue is `ductkit-relay/1` and the agent ID. If the relay connects the stream to a different agent, the handshake fails.
- Each handshake uses new ephemeral keys. A key that leaks later does not decrypt old sessions. This is true against a classical attacker only (section 7.3).
- After the handshake, each record is a 2-byte length and at most 65535 bytes of ciphertext.

**The exact values [C]**

- The prologue is the ASCII bytes of `ductkit-relay/1`, then one zero byte, then the ASCII bytes of the agent ID.
- The agent uses the agent ID from the `welcome` frame of the connection that the stream is on.
- The handshake has two messages with an empty payload. Each message has a 2-byte big-endian length before it, as a record has.
- The length of a record is big-endian. A record holds at most 65519 bytes of plaintext, because the tag is 16 bytes.
- `SecureStream` does the handshake and then implements `AsyncRead` and `AsyncWrite`. It counts the plaintext bytes for `SessionStats`.

**Not verified.** No one confirmed yet that the `snow` crate supports this exact pattern. Confirm it first. If it does not, stop and ask, because a different pattern changes the security properties.

The secure channel code is in `ductkit-relay-proto`. The engine and the agent use the same code.

**What an attacker with control of the relay can do.** The attacker can stop or slow the traffic, and can see how many bytes go to each agent. The attacker cannot read or change the traffic, and cannot open a session to Postgres.

**The limit of the shared key.** All agents of a token have the same key. So the engine cannot tell one agent of the token from another by cryptography. This is correct for the model, because the agents are identical.

### 7.3 Post-quantum security **[C]**

A quantum computer can break X25519, ECDSA and RSA. None exists yet. But an attacker can record traffic now and decrypt it later ("harvest now, decrypt later"). So the key exchange must change first. The signatures can wait, because an attacker must break them during a live connection.

The standard for a post-quantum key exchange is ML-KEM (NIST FIPS 203, from Kyber). TLS uses it in the hybrid group `X25519MLKEM768`: the connection is safe if X25519 or ML-KEM-768 holds.

**The state of each layer**

| Layer                                  | Key exchange                    | Safe against a recording now?                                  |
|----------------------------------------|---------------------------------|----------------------------------------------------------------|
| TLS of the TCP transport (section 5.1) | `X25519MLKEM768`                | Yes.                                                           |
| Secure channel (section 7.2)           | X25519 and the `channel_key`    | Yes, while the token stays secret. No, after the token leaks.  |
| Agent to Postgres (section 8)          | The agent offers `X25519MLKEM768` | Usually no. The server needs Postgres 18 with `X25519MLKEM768` in its setting `ssl_groups`, and OpenSSL 3.5 or later. Postgres 14 to 17 permit one classical curve. With `sslmode` `disable` or `prefer`, the connection can have no TLS. The customer controls all of this. |
| Certificates of the relay              | ECDSA or RSA signatures         | Not applicable. A signature protects only a live connection.   |

**TLS.** `rustls` 0.23 with the `aws_lc_rs` provider offers `X25519MLKEM768` first, because it is first in the default list of groups of the provider (`DEFAULT_KX_GROUPS`). The feature `prefer-post-quantum` of `rustls` has no effect now. Both sides of the TCP transport use `rustls`, so they agree on `X25519MLKEM768` with no `HelloRetryRequest`. The test `the_handshake_uses_the_post_quantum_key_exchange` in `crates/relay-transport/src/tcp/tls.rs` checks the group and the kind of handshake. If a change of the provider, of the default list of `rustls`, or of the config removes `X25519MLKEM768` or puts it later, this test fails.

**The secure channel.** `NNpsk0` mixes the 32-byte `channel_key` into every key of the channel. A quantum attacker who breaks X25519 still needs the `channel_key`, and a 256-bit key keeps about 128 bits of security against a quantum computer. But the claim of section 7.2, "a key that leaks later does not decrypt old sessions", is true only against a classical attacker. With a recording, a quantum computer and a leaked token, an attacker can decrypt old sessions. Version 2 of the channel, below, removes this gap.

**Certificates.** Do nothing now. The public certificate authorities do not issue ML-DSA (FIPS 204) certificates yet. When they do and `rustls` supports them, use them. A relay with a private certificate (section 5.1) can change earlier.

**The hashes of the token.** SHA-256 and HKDF-SHA256 need no change. A quantum computer only halves their security, to 128 bits.

#### When to upgrade the secure channel

Do the upgrade **before the first release of the agent to customers**. Agents run in customer networks and are hard to upgrade (section 6.7). Before the first release, version 2 can replace version 1, with no negotiation and no downgrade path.

If version 1 is already released, do the upgrade when one of these becomes true:

- A customer or a compliance rule asks for post-quantum forward secrecy.
- The risk of a leaked token grows, for example when tokens are kept in more places.
- Credible estimates put a quantum computer that breaks X25519 within the life of the data that the relay carries.

Then use the negotiation that follows the steps below.

#### How to upgrade: version 2 of the secure channel

The pattern becomes `Noise_NNpsk0+psk2_25519_ChaChaPoly_BLAKE2s`. `psk0` is the `channel_key`, as before. `psk2` is the shared secret of a new ML-KEM-768 exchange for each handshake. Noise mixes both keys and the X25519 result into its key chain. So the keys of the channel are safe while one of these holds: the `channel_key` is secret, or X25519 holds, or ML-KEM-768 holds. Forward secrecy then needs only X25519 or ML-KEM-768.

1. The engine makes a new ML-KEM-768 key pair for each handshake.
2. The engine sends Noise message 1 (`psk`, `e`). Its payload is the encapsulation key (1184 bytes). The `psk0` key encrypts and authenticates the payload, so a relay cannot change the encapsulation key.
3. The agent reads message 1 and encapsulates to the key. This gives a ciphertext (1088 bytes) and a shared secret (32 bytes).
4. The agent sets the shared secret as `psk2` with `HandshakeState::set_psk(2, …)`.
5. The agent sends one record: the ciphertext, then Noise message 2 (`e`, `ee`, `psk`) with an empty payload. The ciphertext is not encrypted, because a KEM ciphertext is public, as in TLS.
6. The engine decapsulates the ciphertext and sets the shared secret as `psk2`. Then it reads message 2. If the relay changed the ciphertext, the shared secret is different and message 2 fails its authentication tag.
7. Both sides drop the ML-KEM keys and the shared secret, and go to transport mode as in section 7.2.

**The exact values**

- The prologue is `ductkit-relay/2`, then one zero byte, then the ASCII bytes of the agent ID. A side of version 1 and a side of version 2 fail the handshake.
- Message 1 is a 2-byte big-endian length, then the Noise message (`32 + 1184 + 16` bytes).
- The record of step 5 is a 2-byte big-endian length, then 1088 bytes of ciphertext, then the Noise message (`32 + 16` bytes).
- The records after the handshake do not change.
- ML-KEM-768 comes from `aws-lc-rs` (`aws_lc_rs::kem::ML_KEM_768`). Each binary with the TCP transport builds this crate already, through `rustls`. It has a FIPS-validated ML-KEM.
- The cost is about 2.3 KB and well under 1 ms of CPU for each stream. A pooled session does one handshake, so this does not change the throughput of section 11.

**Checked in the sources (2026-12-11).** `snow` 0.10.3 parses `NNpsk0+psk2` and runs the test vectors of `Noise_NNpsk0+psk2_25519_ChaChaPoly_BLAKE2s`. Its `Builder` accepts a missing `psk2`, and `HandshakeState::set_psk` sets a key at any time before Noise uses it. `aws-lc-rs` 1.19.0 has `kem::ML_KEM_768` with `DecapsulationKey::generate`, `EncapsulationKey::encapsulate` and `DecapsulationKey::decapsulate`, and the sizes above. `ductkit-relay-proto` must add `aws-lc-rs` as a direct dependency. If a later version of `snow` drops the pattern, stop and ask, because a different construction changes the security properties. Do not derive the keys from the handshake hash and the ML-KEM secret alone: the handshake hash does not contain the X25519 result, so the channel would lose the hybrid property.

**Tests**

- The engine and the agent finish the handshake and move bytes in both directions.
- A wrong `channel_key`, a wrong agent ID, a changed encapsulation key and a changed ciphertext each fail the handshake.
- A record of step 5 that is shorter than 1088 bytes fails the handshake, and does not panic.
- The sizes of message 1 and of the record of step 5 are the exact values above.

#### Negotiation, if version 1 is released

Skip this part if version 2 replaces version 1 before the first release.

1. The hello of a version 2 agent has a new field: `"channels": [1, 2]`. Old relays ignore it (section 6.7).
2. The relay keeps the field for each agent. The `agents` frame gets a new field, `"channels"`, that maps each agent ID to its list. Old relay clients ignore it.
3. `Relay::agents` returns agent IDs only, so the engine cannot see the lists. Change the host trait: each entry of the agent list also holds the channel versions of the agent. This is a change of the public API of `ductkit-relay-proto`, and of the re-export in `ductkit-engine` (section 4). (`docs/2026-12-13-observer-design.md` changed this item: `Relay` was in `ductkit-engine` before.)
4. `connect` uses version 2 with an agent that lists it, and version 1 with each other agent.
5. A stream to an agent has no frame (section 6.7), so the agent finds the version from the length of message 1. A length of 48 bytes is version 1. A length of 1232 bytes is version 2. The agent closes the stream for each other length.
6. A relay controls these lists, so a relay can force version 1. Version 1 still needs the `channel_key`, so the only loss is post-quantum forward secrecy. Add a setting to `RelayExt` that refuses version 1. The host turns it on when all agents are upgraded.
7. After all customers upgrade, remove version 1.

## 8. The agent

### 8.1 Use **[D]**

```rust
let agent = Agent::new(config, transport);
agent.start().await;
```

`Agent<T: Transport>` is generic over the transport. `start` has no result and no end. To stop the agent, the caller drops the future of `start`. This closes the connections to the relay and to Postgres. **[C]** It connects, serves streams, and connects again when the connection is lost. It waits 1 second before it connects again, then doubles the wait each time, to at most 60 seconds, with a random part of up to 20%.

The agent keeps no state on disk. **[C]**

### 8.2 Config **[C]**

`AgentConfig` is a plain struct. The agent binary reads it from a TOML file. Secrets can come from environment variables.

```toml
token_env = "DUCTKIT_AGENT_TOKEN"
connections = 1                        # connections to the relay (section 11)

[postgres]
host = "db.internal"
port = 5432
user = "ductkit_sync"
password_env = "DUCTKIT_PG_PASSWORD"
sslmode = "verify-full"                # disable | prefer | require | verify-full

[rules]
databases = ["app"]                    # the databases that the engine can open
max_sessions = 10
allowed_parameters = ["statement_timeout", "search_path"]   # default: none

[rules.parameters]                     # set at each login; default: none
default_transaction_read_only = "on"
```

`parameters` holds the run-time parameters of Postgres that the agent sets at each login. Each value overrides the value of the engine for the same parameter. `allowed_parameters` holds the run-time parameters that the engine can set. With no list, the engine can set none, so the defaults of the role (`ALTER ROLE ... SET`) stay in effect. The engine can always set `application_name` and `client_encoding`, and a parameter of `parameters` (the agent then replaces its value). **[D]** A name has one or more parts with a `.` between them. Each part starts with an ASCII letter or `_`, and has only ASCII letters, digits and `_`. The names are not case sensitive, and the agent reads them in lowercase. A name of the login (`user`, `database`, `options`, `replication`, `_pq_…`) is not permitted, and `parameters` cannot set `client_encoding`, because the engine needs UTF8. **[C]** `AgentConfig::from_toml` checks the two lists. The agent checks them again at each login, because a host can give the rules in code (`LocalRelay::in_memory`, section 6.5). If they are not valid, the agent refuses each login with SQLSTATE `F0000`, and its log tells why. **[C]**

`sslmode` has no default. The operator must write it, so a connection with no TLS, or with no certificate check, is always a conscious choice. **[D]**

The address of the relay is part of the transport, not of this config.

### 8.3 Handling a stream

The agent accepts each stream that the relay opens. It does the handshake of the secure channel as the responder. Then it reads the first Postgres message:

| First message                     | What the agent does                                                    |
|-----------------------------------|------------------------------------------------------------------------|
| `SSLRequest`, `GSSENCRequest`     | Sends `N`. The stream is already encrypted. Reads the next message.    |
| `CancelRequest`                   | Handles the cancel (section 8.5). Closes the stream.                   |
| `StartupMessage`, protocol 3.0    | Logs in (below).                                                       |
| Anything else                     | Sends an `ErrorResponse` with SQLSTATE `08P01` and closes the stream.  |

**Logging in**

1. If the `database` parameter is not in `rules.databases`, send an `ErrorResponse` with SQLSTATE `3D000` and close.
2. If the `replication` parameter is present, send an `ErrorResponse` with SQLSTATE `0A000` and close.
3. Read the run-time parameters of the engine: the switches `-c name=value`, `-cname=value` and `--name=value` of `options` (split as Postgres does), then the other parameters of the startup message. `user`, `database`, `options` and `replication` are names of the login only with this case, as in Postgres; in another case, they are run-time parameters. A name is not case sensitive. In a switch of `options`, `-` in a name is `_`, as in Postgres. If `options` has another switch, or a parameter is not permitted (section 8.2), send an `ErrorResponse` with SQLSTATE `42501` and close. If a switch has no `name=value`, or the message has `options` more than one time, send `22023` and close. The error shows the name of a parameter only if the name is valid and has 64 bytes or less, and it never shows a value. **[C]**
4. If the agent already has `max_sessions` sessions, send an `ErrorResponse` with SQLSTATE `53300` and close.
5. Open a connection to Postgres with the configured `sslmode`.
6. Send a `StartupMessage` with protocol 3.0. Use the configured `user`, the requested `database`, the run-time parameters of step 3 that are not in `rules.parameters`, and then the parameters of `rules.parameters`. Postgres applies the parameters in this order, so a value of the rules comes last, also when the engine uses another name for the same parameter (for example `vacuum_mem` for `maintenance_work_mem`). Each run-time parameter is a separate parameter of the message, with no `options`, so no text of the engine can change how Postgres reads the values of the rules. The agent ignores the `user` from the engine.
7. Do the authentication that the server asks for: SCRAM-SHA-256, MD5 or cleartext password. If it fails, send the server's `ErrorResponse` to the engine and close.
8. Send `AuthenticationOk` to the engine.
9. Copy each message from the server to the engine, until `ReadyForQuery`. Replace the `BackendKeyData` (section 8.5).
10. From now on, copy bytes in both directions without inspecting them. When either side closes, close the other side.

The agent refuses with a normal `ErrorResponse`, so the engine sees a normal Postgres error.

The rules of the parameters set the values at the start of a session. They are not a security boundary: a session can change a parameter that its user can set, with `SET`. Only the privileges of the Postgres user stop this. The reset of the pool (`RESET ALL`, section 9.1) gives each parameter its value at the start of the session again, so the values of the rules come back.

### 8.4 Limits **[C]**

- A session starts at step 5 and ends when its Postgres connection closes. The agent permits `max_sessions` sessions.
- The limits and the cancel map are for the agent process. With `connections` greater than 1, all the connections share them.
- The handshake and the first Postgres message must arrive in 10 seconds. The login must finish in 30 seconds. If not, the agent closes the stream.
- During the login, the agent watches the engine side of the stream. If the engine closes the stream, the agent stops the login at once, closes its connection to Postgres and frees the session. **[D]** So an attempt that `connect` drops (section 9) does not hold a session of the agent. If the engine sends bytes during the login, the agent keeps them and sends them to Postgres after the login. After such bytes, the agent does not watch for a close until the login ends. The engine sends nothing during the login, so this case does not occur with it.
- The agent gives each connect to Postgres 5 seconds: the TCP connection, the `SSLRequest` and the TLS handshake. After that time, it sends `08001`. The limit is less than the 10 seconds of the engine, so the engine gets the error of the agent. **[D]**
- The agent permits at most 32 streams that are not yet sessions. It closes each stream above that number.

### 8.5 Cancel requests

A Postgres cancel opens a new connection and sends the `BackendKeyData` of the session. This is a process ID and a secret key, 8 bytes in total. The agent replaces the two values with random values of its own, and keeps a map from its values to the server's values. When a `CancelRequest` arrives with values in the map, the agent opens a new connection to Postgres and sends the `CancelRequest` with the server's values.

The map is in the memory of one agent process. So the engine sends a cancel to the agent ID of the session. If that agent ID is not connected, the session is already lost, and no cancel is necessary.

### 8.6 Postgres versions

The agent supports Postgres 14 to Postgres 18. **[D]**

- Postgres 18 adds protocol 3.2, which has cancel keys of up to 256 bytes. A Postgres 18 server also accepts protocol 3.0, and the agent asks for protocol 3.0. So the agent needs no protocol change for Postgres 18. **[C]**
- The agent has two independent sides: the engine side and the server side. The agent makes its own keys for the engine side, so the two sides can use different protocol versions.
- The map of section 8.5 keeps the server's key as bytes of any length. So the server side can change to protocol 3.2 later, and the engine side does not change. **[C]**
- Postgres 18 deprecates MD5 passwords but still accepts them. The agent keeps MD5 for older servers, and SCRAM-SHA-256 is the usual method.
- The agent tests run against Postgres 14 and Postgres 18 (section 13). They confirm the first point. **[D]**

## 9. `RelayExt`

`docs/2026-12-13-observer-design.md` changed this section.

The engine calls only the methods of `RelayExt`: `connect`, `cancel` and `make_pool`. Their code is in `ductkit-relay-pool`, not in `ductkit-engine`, and it uses the three methods of `Relay`. **[D]** The engine code will call `make_pool` one time, and get each session from that pool (section 9.1). The pool calls `connect`.

The engine gives `connect` a `SessionConfig`: the Postgres settings that the engine can change. **[D]** The agent has the host, the port, the user, the password and the TLS settings, so the engine has no setting for them.

```rust
/// Each setting is checked when it is set, so a `SessionConfig` is always valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfig { /* the database, the application name, the parameters */ }
impl SessionConfig {
    /// The database must not be empty.
    pub fn new(database: impl Into<String>) -> Result<Self, SessionConfigError>;
    pub fn with_application_name(self, name: impl Into<String>) -> Result<Self, SessionConfigError>;
    /// A run-time parameter, as `SET name = value`. The name is not case sensitive, and a
    /// second value for the same name replaces the first.
    pub fn with_parameter(
        self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, SessionConfigError>;
    pub fn database(&self) -> &str;
    pub fn application_name(&self) -> Option<&str>;
    pub fn parameters(&self) -> impl Iterator<Item = (&str, &str)>;
}
```

A parameter name has the form of section 8.2, and cannot be a name of the login, `client_encoding` or `application_name` (`with_application_name` sets it). No setting can have a zero byte. **[C]** The login sends the parameters in `options` as `-c name=value`, with a backslash before each white-space character (the characters of C's `isspace`) and each backslash of a value. It sends the fixed user `ductkit`, because `tokio-postgres` needs one, and asks for no TLS and no channel binding. The agent replaces the user, and the rules of the agent decide which parameters the engine can set (section 8.2).

`connect` does these steps:

1. Read the key from `Relay::channel_key` and the current list from `Relay::agents`. Put the list in a random order.
2. For an agent ID of the list, in order: call `open`, do the handshake, and log in with `connect_raw` of `tokio-postgres` and `NoTls`. Each agent has 10 seconds for this step. **[D]**
3. Start the next agent ID at once if `open` fails, if the handshake fails, if the stream closes before the login finishes, if the login fails with SQLSTATE `53300`, `08001` or `08006`, or if the 10 seconds of the agent end. Also start the next agent ID when no agent started in the last 500 ms and no agent gave a session (a staggered start). **[D]** Then more than one agent is in step 2 at the same time. So an agent that does not answer delays `connect` by 500 ms, not by 10 seconds. The first session wins. `connect` drops the other attempts, which closes their streams. If a login needs more than 500 ms, a second agent starts the same login. So a login that Postgres refuses slowly can count as two failed logins or more. The agent stops its login when the engine closes the stream (section 8.4), so the attempt does not hold a session of the agent.
4. Return each other Postgres error to the caller. A different agent gives the same error, because the agents are identical.
5. If the list is empty, return `ConnectError::NoAgents`. If no agent accepts, return the first of these: the `53300` error of a full agent, then the `08001` or `08006` error of an agent that cannot reach Postgres, then `ConnectError::Channel` if a handshake failed, then the last error. An agent that sends `53300`, `08001` or `08006` has the right key, so its error is the true answer. A failed handshake usually means a wrong key, and a timeout or a stopped agent must not hide it.

The agent sends `08001` when it cannot connect to Postgres, and `08006` when its connection to Postgres fails during the login. The agents are identical, but their network paths to Postgres are not. So one agent with a bad path costs one more attempt, as a full agent does. **[D]**

`08001` also covers a TLS fault between the agent and Postgres, for example a certificate that the agent does not trust. This fault is the same on each agent. Then `connect` tries each agent, and returns the `08001` error.

The engine cannot tell a wrong key from an agent that closes the stream during the handshake for a different reason: an agent that stops, or an agent that has 32 streams that are not yet sessions (section 8.4). So the message of `ConnectError::Channel` names each of these causes. **[D]**

`cancel` opens a stream to the agent of the session, does the handshake, and sends the `CancelRequest`. It has the same limit of 10 seconds.

`connect` and `cancel` send no event. The session pool sends the events of section 12 to the `Emitter` that `make_pool` gets in its config (`PoolConfig::events`). **[D]**

```rust
let session = relay.connect(&SessionConfig::new("app")?).await?;
tokio::spawn(session.connection);
// Use session.client as a normal tokio-postgres client.

relay.cancel(&session.agent, session.client.cancel_token()).await?;
```

The engine picks the agent. The relay does not. So the relay needs no status from the agents, and a full agent costs one more attempt. **[C]**

### 9.1 The session pool

`docs/2026-12-13-observer-design.md` changed this section. `docs/2026-12-14-supervisor-design.md` changed it too (section 12.1): `PoolConfig::follow`, and the pool of the child `stack`.

One `connect` gives one session, and a session cannot move to a different agent (section 10). So the engine code does not keep one session. It gets each session from a pool. **[D]** The pool uses the `deadpool` crate (`deadpool::managed`) with its own manager. **[D]** The manager calls `RelayExt::connect` for each new session.

`RelayExt::make_pool` makes the pool. **[D]** Its one argument holds the session config, the emitter of the events and the settings of the pool. **[D]** The child `stack` of the engine calls `make_pool` at each of its starts, with `PoolConfig::follow` on the `Config` channel (`Config::postgres`). It closes the pool with `close_and_wait` before it returns, so a restart of `stack` gives a new pool (supervisor design, sections 7 and 8.1). **[D]** `Engine` has no method for the pool.

```rust
pub trait RelayExt: Relay {
    // …
    /// Makes a pool of Postgres sessions through this relay. Call it in a Tokio runtime.
    fn make_pool(self: Arc<Self>, config: PoolConfig) -> RelayPool;
}

#[derive(Clone)]
pub struct PoolConfig {
    /// The session config, and each change to it. `new` and `follow` set it.
    /// (`docs/2026-12-14-supervisor-design.md` made this field private, section 12.1.)
    session: /* a watch channel and a selector */,
    /// The emitter of the events of section 12. The pool sends each event with
    /// `send_and_wait`, so it waits until the observer has the event.
    pub events: Emitter<RelayEvent>,
    /// The largest number of sessions. The minimum is 1. Default: 8.
    pub max_size: usize,
    /// The number of sessions that the pool keeps open. 0 is permitted. Default: 0.
    pub warm: usize,
    /// How long `get` waits for an agent when no agent is connected. Default: 10 seconds.
    pub agent_wait: Duration,
    /// How many times `get` tries to open one session. The minimum is 1. Default: 3.
    pub connect_attempts: usize,
}
impl PoolConfig {
    /// Makes a config with the default settings.
    pub fn new(
        session: watch::Receiver<SessionConfig>,
        events: Emitter<RelayEvent>,
    ) -> Self;
    /// Makes a config with the default settings. `select` takes the session config out of
    /// a larger value, for example the engine's `Config`, as a reference. The pool reads the
    /// channel in its own task, so no task copies the values. A change of another part of the value has
    /// no effect. (Added by `docs/2026-12-14-supervisor-design.md`, section 12.1.)
    pub fn follow<T: Send + Sync + 'static>(
        config: watch::Receiver<T>,
        select: impl Fn(&T) -> &SessionConfig + Send + Sync + 'static,
        events: Emitter<RelayEvent>,
    ) -> Self;
}

/// A clone is a second handle to the same pool.
#[derive(Clone)]
pub struct RelayPool { /* … */ }
impl RelayPool {
    pub async fn get(&self) -> Result<PooledSession, PoolError>;
    pub fn status(&self) -> PoolStatus;
    pub fn close(&self);
    /// Does what `close` does, then waits until each task of the pool has stopped.
    pub fn close_and_wait(&self) -> impl Future<Output = ()> + Send + use<>;
}

/// Derefs to `tokio_postgres::Client`. Goes back to the pool when it drops.
pub struct PooledSession { /* … */ }
impl PooledSession {
    /// The agent that serves the session. A cancel goes to this agent.
    pub fn agent(&self) -> &AgentId;
}

pub enum PoolError {
    Connect(ConnectError),
    Closed,
}

pub struct PoolStatus {
    pub max_size: usize,
    /// The idle sessions and the sessions in use.
    pub size: usize,
    /// One lower for each `get` that opens a session at this moment.
    pub idle: usize,
    /// The calls to `get` that have no session yet, more than the idle sessions can serve.
    /// A `get` that opens a session counts, also the `get` of the pool for a warm session.
    pub waiting: usize,
}
```

**`get`**

1. If the pool has an idle session, `get` gives it. The pool does not give a session that is closed or that has an old session config. It closes that session and looks at the next one.
2. If the pool has no idle session and has fewer than `max_size` sessions, `get` opens a session with `RelayExt::connect`. Each call to `connect` uses the session config of that moment.
3. If the pool has `max_size` sessions, `get` waits until a consumer returns a session. `get` has no time limit for this wait. A consumer that wants one puts `get` in a timeout.
4. If `connect` returns `ConnectError::NoAgents`, `get` waits for an agent for the time of `agent_wait`, then calls `connect` again. **[C]** The time of `agent_wait` runs only during this wait, not during an attempt of `connect`. **[D]** If one call waits more than one time, the waits have the time of `agent_wait` together. With a very long `agent_wait` (for example `Duration::MAX`), the wait has no limit. So a short restart of the relay or of the agents does not fail `get`. If the host's `Relay` drops the sender of its agent list (it made a new relay client), the pool asks `Relay::agents` for a new receiver.
5. If a fault breaks `connect`, `get` waits 100 ms and calls `connect` again. `get` makes `connect_attempts` attempts at most (default 3), then it returns the last error as `PoolError::Connect`. **[D]** A fault gives `ConnectError::Channel`, `ConnectError::Relay`, or a `ConnectError::Postgres` with no SQLSTATE (the connection broke). So `get` does not fail when an agent or the relay stops during the connect. The wait for an agent (step 4) is not an attempt. A time limit ends the attempts: if an agent did not answer in its 10 seconds (section 9) during an attempt, `get` returns the error of that attempt and makes no new attempt. **[D]** A new attempt can use that time again.
6. `get` returns each other error of `connect` at once, as `PoolError::Connect`: an answer of Postgres or of the agent with an SQLSTATE, for example a wrong password. A different agent gives the same answer (section 9, step 4), and attempts with a wrong password can lock an account. The pool sends one `ConnectFailed` event for a `get` that fails, and no event for an attempt that fails before one that works.

**The return of a session [D]**

When the consumer drops a `PooledSession`, the pool resets the session, in a task. Then the session is idle. The reset removes the session state of the consumer: the cursors, the settings, the prepared statements of the consumer, the temporary tables, the sequence state, the `LISTEN` registrations and the advisory locks. The pool does this when the session comes back, not when the next consumer gets it. **[C]** So `get` has no round trip through the relay, and the session holds no locks while it is idle.

The reset is one simple query with these statements **[C]**:

```sql
SELECT 1 / (pg_catalog.transaction_timestamp() = pg_catalog.statement_timestamp())::int;
CLOSE ALL;
SET SESSION AUTHORIZATION DEFAULT;
RESET ALL;
DO $$ DECLARE s record; BEGIN
  FOR s IN SELECT name FROM pg_catalog.pg_prepared_statements WHERE from_sql LOOP
    EXECUTE 'DEALLOCATE ' || pg_catalog.quote_ident(s.name);
  END LOOP;
END $$;
UNLISTEN *;
SELECT pg_catalog.pg_advisory_unlock_all();
DISCARD TEMP;
DISCARD SEQUENCES
```

- The statements after the first one are the statements of `DISCARD ALL`, with two differences: `DISCARD PLANS` is not there, and the `DO` block is in the place of `DEALLOCATE ALL`. `DISCARD PLANS` removes only cached query plans, which a consumer cannot see. The pool cannot send `DISCARD ALL` or `DEALLOCATE ALL`. A `tokio_postgres::Client` keeps prepared statements for its type cache for its whole life, and it does not prepare them again. After `DEALLOCATE ALL`, each query with a new type that is not built in fails with `26000`.
- The `DO` block removes each statement that the consumer made with the SQL command `PREPARE` (`from_sql`). `tokio-postgres` closes each statement that the consumer made with `Client::prepare` when the consumer drops it. The `DO` block needs PL/pgSQL, which each Postgres database has unless an operator removed it. Without it, each reset fails, and the pool closes each session that comes back.
- The first statement fails if the consumer left a transaction open. `DISCARD ALL` fails in a transaction, but the other statements do not. Without a transaction, Postgres starts one for the message, and its start time is the time of the message. In a transaction that the consumer left open, the start time is earlier. Then the statement divides by zero.

The pool closes the session instead **[C]**:

- if the reset fails. This is the result for a session that the consumer left in a transaction. Postgres rolls the transaction back.
- if the reset does not finish in 5 seconds. This is the result for a session with a query that still runs.
- if the session is closed, if the session config changed, or if the pool is closed.

When the pool closes a session, it drops the client. `tokio-postgres` keeps a connection open while a query has no answer. So the pool gives the connection 1 second to end, then it drops the connection. **[C]** The stream closes, and the agent closes its connection to Postgres.

**Warm sessions [D]**

The pool keeps `warm` sessions open, as long as agents are connected. The sessions in use count. With no agent connected, the task of the pool waits for an agent. During this wait, it has no place of the pool, and it sends no event. **[C]** If `warm` is more than `max_size`, the pool uses `max_size`. With `warm = 0`, the pool opens a session only for a `get`.

One task for each pool does this work. It runs when the pool starts, when a session closes, and when the session config changes. It removes each idle session that is closed or has an old config, then it opens sessions until the pool has `warm` sessions. It does not hold an idle session while it waits for a connect, so a consumer can get each idle session during that time. If consumers that connect have each free place of the pool, the task cannot open a session. It handles this as a connect that fails. The task also runs when a session leaves the pool, for example a session that closed while a consumer had it. The task opens a session as `get` does, with the same attempts (steps 5 and 6) and one event for a connect that fails. If a connect fails, the task tries again after 250 ms. Each failure makes this wait two times longer, up to 30 seconds. **[C]** After a session closes, the task waits 250 ms before it starts. **[C]** So an agent that closes each new session does not make the pool connect in a fast loop.

**Changes**

| Change | What the pool does |
|---|---|
| An agent stops, or the relay restarts | The sessions on the lost streams close. A query in progress fails. The next `get` opens a session on an agent that is connected. The task opens the warm sessions again. |
| An agent connects | Nothing. `connect` picks agents in a random order, so new sessions also go to the new agent. |
| The session config changes | The idle sessions close. A session in use works until its consumer drops it, then it closes. **[C]** Each new session uses the new config. |
| The channel key changes | Nothing. Only the handshake uses the key, and each `connect` reads `Relay::channel_key` again. |
| The login fails (for example a wrong password) | `get` returns the error. The pool does not try again for a `get`. For warm sessions, the task tries again with the backoff. |

The pool closes when the last `RelayPool` handle drops, or when a handle calls `close`. Then the idle sessions close, and `get` returns `PoolError::Closed`. A `get` that is in progress returns this error too: a `get` that waits for a session, that waits for an agent, or that connects. A session in use works until its consumer drops it.

`close_and_wait` does what `close` does. Then it waits until each task of the pool has stopped: the task that keeps the warm sessions, each task that gives a session back, and each session task. The pool spawns these tasks on a `tokio_util::task::TaskTracker` for this. When the future completes, the pool has sent `SessionClosed` for each session that it opened. The pool closes when the caller calls `close_and_wait`, not when the caller first polls the future. A session in use works until its consumer drops it, so `close_and_wait` also waits for each consumer. Then each session closes in 1 second or less. A `get` in a task of the caller is not a task of the pool, and it can open a session after the close. So the caller stops each `get` before it calls `close_and_wait`.

```rust
// `events` is an `Emitter<RelayEvent>`, for example `engine_events.map(Event::Relay)`.
let mut config = PoolConfig::new(session_config_receiver, events);
config.warm = 2;
let pool = relay.clone().make_pool(config);

let session = pool.get().await?;
session.query("SELECT 1", &[]).await?;
// The drop of `session` gives it back to the pool.
```

## 10. Failures

| Failure                         | What happens                                                                                    |
|---------------------------------|-------------------------------------------------------------------------------------------------|
| An agent stops                  | Its sessions fail. Its agent ID leaves the list. New sessions go to the other agents.           |
| The relay stops                 | All its sessions fail. Agents and relay clients connect again with backoff.                     |
| One of many instances stops     | Its sessions fail. Its agents connect to a different instance and get new agent IDs.            |
| The agent cannot reach Postgres | The agent sends `08001` or `08006` as an `ErrorResponse`, and `connect` tries the next agent.   |
| No agent can reach Postgres     | `connect` returns the `08001` or `08006` error, if no agent is full.                           |
| Postgres does not answer an agent | The agent stops its connect after 5 seconds and sends `08001`. `connect` tries the next agent. |
| The token store fails           | The relay keeps the open connections, and refuses new connections with `unavailable` (section 6.3). |
| An agent is at its limit        | The login fails with `53300`, and `connect` tries the next agent.                               |
| All agents are at their limit   | `connect` returns the `53300` error.                                                            |
| A wrong `channel_key`           | The handshake fails. If no agent with the right key is full or cannot reach Postgres, `connect` returns `ConnectError::Channel`. |
| No agent is connected           | `connect` returns `ConnectError::NoAgents` at once.                                             |

A session cannot move to a different agent. If a session fails during a transaction, Postgres rolls the transaction back. So the engine must be able to run each unit of sync work again. **[C]** For the next attempt, the engine code gets a new session from the pool (section 9.1).

## 11. Throughput

The design keeps the cost for each byte low:

- The relay copies bytes and does nothing more. It does no encryption above the transport.
- Each stream has its own flow control. A slow session does not stop the other sessions.
- The secure channel uses ChaCha20-Poly1305 with records of up to 64 KiB.
- The agent copies bytes after the login and does not parse them.

Two things limit throughput on the TCP and WebSocket transports:

1. **The HTTP/2 window.** The default window of HTTP/2 is small for bulk data. The transport sets a larger window (section 5.1). **[C]**
2. **One TCP connection.** All streams of a connection share it, so one lost packet delays all of them. To reduce this, set `connections` in the agent config. The agent then keeps that number of connections. Each connection has its own agent ID, and the engine spreads sessions across them at random. This needs no change to the relay. **[C]**

QUIC has neither limit.

A benchmark measures one large `COPY` through the in-memory transport and the TCP transport on one machine, and compares it with a direct connection. **[C]** Section 14 lists the target as an open question.

## 12. Observability

`docs/2026-12-13-observer-design.md` changed this section. `docs/2026-12-14-supervisor-design.md` changed it too: it added `AgentsLost` and `AgentsBack`.

The session pool sends each `RelayEvent` to the `Emitter` of its config (`PoolConfig::events`), for the audit trail and for billing **[C]**. `RelayEvent` is in `ductkit-relay-pool`. The engine will give `events.map(Event::Relay)` to `make_pool`, so the relay events go to the host's `Observer` in one order with the other events of the engine. A different caller can give a different emitter. The events are:

- `SessionOpened { agent }`
- `SessionClosed { agent, bytes_sent, bytes_received, duration }`
- `ConnectFailed { error }`
- `AgentsLost`
- `AgentsBack { agents }`

The pool does not send `AgentsLost` and `AgentsBack`. The health child of the relay in the engine sends them with `send` (supervisor design, section 7.1). `AgentsLost` tells that the list of the connected agents became empty, or was empty at the start. `AgentsBack` tells that an agent connected again, with the number of the connected agents. The rest of this section is about the three events of the pool.

The pool sends each event with `Emitter::send_and_wait`, so it continues only after the observer has the event. `get` returns a session only after the observer has its `SessionOpened`, and returns an error only after the observer has its `ConnectFailed`. The observer design (section 4.6) gives the exceptions.

The code that calls `RelayExt::connect` sends these events. **[D]** This code is the session pool (section 9.1). It sends `SessionOpened` after `connect` returns a session, and `ConnectFailed` after the last attempt of `connect` returns an error (section 9.1, steps 5 and 6), also for a warm session. An attempt that fails before a new attempt sends no event. For `ConnectError::NoAgents`, it sends the event after the wait for an agent. It sends `SessionClosed` when the `connection` of the session ends, with the byte counts from `RelaySession::stats`. One task for each session sends the two events, so a `SessionClosed` follows each `SessionOpened`, also when the caller stops `get` during the first event. A session that goes back to the pool stays open, so it sends no event.

The relay and the agent write their own logs. The agent logs each session with the database name and the result of the login. It never logs the token, credentials or query text.

## 13. Crates and tests

**Crates [C]**

`docs/2026-12-13-observer-design.md` changed this section. It added `ductkit-relay-pool`, and moved `Relay` and `RelayError` to `ductkit-relay-proto`.

| Crate                    | Package                    | Contents                                                                              |
|--------------------------|----------------------------|---------------------------------------------------------------------------------------|
| `crates/relay-proto`     | `ductkit-relay-proto`      | The transport traits, the in-memory transport, the frames, the token, the secure channel, the `Relay` trait and `RelayError`. |
| `crates/relay-pool`      | `ductkit-relay-pool`       | `RelayExt`, `RelaySession`, `ConnectError`, the session pool and `RelayEvent`. |
| `crates/relay-transport` | `ductkit-relay-transport`  | The TCP, WebSocket and QUIC transports, each behind a feature.                        |
| `crates/relay`           | `ductkit-relay`            | The relay: the server, the registry, `TokenStore`, `AgentEvents`. A thin binary for a relay with a config file. |
| `crates/relay-client`    | `ductkit-relay-client`     | The `Relay` implementations: the local relay handle, its direct access mode, and `RelayClient`. |
| `crates/agent`           | `ductkit-agent`            | The agent: config, the Postgres login, the rules, cancel. A thin binary.              |

`ductkit-relay-proto` has the `Relay` trait and `RelayError`, because they use only its own types (`AgentId`, `ChannelKey`, `Duplex`), a `watch` channel and `async-trait`. `ductkit-relay-pool` has the `RelayExt` trait (section 9), `RelaySession`, `ConnectError`, the session pool (section 9.1) and `RelayEvent` (section 12). It depends on `ductkit-relay-proto` for the `Relay` trait and the secure channel, and on `ductkit-observer` for the `Emitter`. It also depends on `tokio-postgres`, on `deadpool` for the pool, on `futures-util` for the staggered start of `connect`, and on `tokio-util` for the `TaskTracker` of `close_and_wait`. It exports `Relay` and `RelayError` again. `ductkit-engine` depends on `ductkit-relay-pool` and exports its public items again.

`ductkit-relay` does not depend on `ductkit-engine` or on `ductkit-relay-pool`, so a relay service has no engine code and no Postgres code. For this, `AgentId` and `Duplex` are in `ductkit-relay-proto`, and `ductkit-engine` exports them again. `ductkit-relay-client` depends on `ductkit-relay` and `ductkit-relay-proto`, not on `ductkit-engine`. So its normal dependencies have no `tokio-postgres` and no `deadpool`. Its tests use `ductkit-relay-pool` as a dev-dependency, and its end-to-end test also uses `ductkit-engine` as a dev-dependency. For the direct access mode, it also depends on `ductkit-agent`, behind its feature `direct-access`. The feature is off by default. With it, a host also builds the agent and its TLS code for Postgres. **[C]**

A relay service with a database is a host binary. It uses `ductkit-relay` as a library, with its own `TokenStore` and `AgentEvents`. The agent uses the `postgres-protocol` crate for the Postgres messages and for SCRAM.

**The API of each crate [C]**

These signatures are the plan. An implementer can add private items, but must ask before a change to a public item.

```rust
// ductkit-relay
pub struct RelayServer { /* … */ }
impl RelayServer {
    pub fn new(tokens: Arc<dyn TokenStore>) -> Self;
    /// Makes the relay call `events` for each agent that connects or disconnects.
    pub fn with_events(self, events: Arc<dyn AgentEvents>) -> Self;
    /// Accepts connections from one listener, with no end. Call it one time for each listener.
    pub async fn serve<L: Listener>(&self, listener: L);
}
/// A `TokenStore` with a fixed map from token ID to token record.
pub struct StaticTokens { /* … */ }

// ductkit-relay-client
/// A `Relay` for an engine in the process of the `RelayServer`.
pub struct LocalRelay { /* … */ }
impl LocalRelay {
    pub fn new(server: &RelayServer, project: ProjectId, key: ChannelKey) -> Self;
    /// The direct access mode: a private relay server and one agent in this process.
    /// It needs the feature `direct-access`.
    pub async fn in_memory(settings: watch::Receiver<(PostgresConfig, Rules)>) -> Self;
}
/// A client of one relay service instance, for one token. It also implements `Relay`.
pub struct RelayClient<T: Transport> { /* … */ }
impl<T: Transport> RelayClient<T> {
    pub fn new(transport: T, token: &Token) -> Self;
    pub async fn agents(&self) -> watch::Receiver<Vec<AgentId>>;
    pub async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError>;
    pub fn channel_key(&self) -> ChannelKey;
}

// ductkit-relay-proto
pub struct Token { /* … */ }
impl Token {
    pub fn generate() -> Self;
    pub fn parse(text: &str) -> Result<Self, TokenError>;
    pub fn id(&self) -> &str;
    pub fn agent_auth_key(&self) -> AgentAuthKey;
    pub fn engine_auth_key(&self) -> EngineAuthKey;
    pub fn channel_key(&self) -> ChannelKey;
}

// ductkit-agent
pub struct Agent<T: Transport> { /* … */ }
impl<T: Transport> Agent<T> {
    pub fn new(config: AgentConfig, transport: T) -> Self;
    pub async fn start(&self);
}
```

`ductkit-relay` needs a way for `LocalRelay` to read the list of a project and to open a stream to an agent. These two functions are public in `ductkit-relay`, and only `ductkit-relay-client` uses them.

The relay binary reads a TOML file with the listen address, the paths of the certificate and the private key, and a list of token records for `StaticTokens`. It checks the two certificate files every `cert_check_interval_secs` (default 300), and uses new files without a restart.

**Tests**

1. **Relay tests**, with the in-memory transport: the list of agents, `open`, a bad token, a frame with an unknown `type` that the agent and the relay client ignore, an agent that disconnects, a removed token, a token store that fails, an agent that gives no stream in 10 seconds, two projects that cannot see each other, two tokens of one project.
2. **Secure channel tests**: a wrong key, a wrong agent ID, a relay that changes one byte. Each one must fail.
3. **Agent tests**, with a real Postgres server in Docker (`testcontainers`) **[D]**, on Postgres 14 and on Postgres 18: each row of the table in section 8.3, each refusal, each limit, each authentication method and a cancel. Without Docker: a config with no `sslmode`, the `08001` and `08006` errors, and a Postgres that does not answer. Also, with a fake server: a stream that the engine closes during the login (the agent closes its Postgres connection and frees the session), and bytes that the engine sends during the login. The rules of the parameters (section 8.2): with a fake server, a parameter that is not permitted in each form (`-c`, `--`, a separate parameter, another case or `-` in the name) gives `42501` before the agent connects, another switch gives `42501`, a switch with no `name=value` gives `22023`, the permitted parameters reach the server as separate parameters, and the values of the rules replace the values of the engine in each form and come last, the names of the login in another case need permission, two `options` give `22023`, a refusal shows no value and no name that is not valid, the rules of a host are not case sensitive, and rules of a host that are not valid give `F0000`. With Postgres: the values of the rules win, also after `RESET ALL`. The config tests check the names and the values of the two lists.
4. **`RelayExt` tests** (`relay.rs` in `ductkit-relay-pool`): a full agent, an agent that cannot reach Postgres, an agent that stops, no agents, an agent with a different key, and a cancel that reaches the correct agent. Also the order of the errors when no agent accepts: a wrong key, a full agent or an agent that cannot reach Postgres together with an agent that stops, is silent or closes the stream, a full agent together with an agent that cannot reach Postgres, and the count and the other error in the message of the channel error. Also the staggered start: an agent that does not answer delays `connect` by 500 ms at most, an agent that fails does not delay it, a fast agent is the only agent that `connect` uses, a slow first agent that wins while `connect` closes the stream of the other attempt, the 500 ms that start again after an agent fails, and agents that do not answer fail `connect` after their time limits. Also the login of a `SessionConfig`: the database, the fixed user, the application name and the escaped parameters in `options`. The unit test `the_login_config_asks_for_no_tls_and_has_the_fixed_user` in `src/relay.rs` checks that the login asks for no TLS and no channel binding. The tests of `SessionConfig` (`session_config.rs`) check each setting and each error.
5. **Transport tests**: one set of tests that runs against each transport. For the TCP transport, also a connection through a test HTTP proxy, a proxy that refuses, the TLS name, the post-quantum key exchange (section 7.3), and a certificate that changes while the listener runs (with `replace` and with `watch_files`).
6. **Tests of the relay client**, with the in-memory transport: the client uses the keys of its token, its methods work without the `Relay` trait, a bad token, a lost connection, the drop of the client (also during an update of the list), and two instances with one token store and one client for each instance.
7. **End-to-end test**, on Postgres 14 and on Postgres 18: a session pool from `make_pool`, the local relay, two agents and Postgres in one process, with the in-memory transport. The engine does not make the pool yet (section 9.1), so the test calls `make_pool`. Also the reset with a real Postgres: a temporary table and a setting that are gone after the session goes back to the pool, a query with a new enum type after the reset, a statement from the SQL command `PREPARE` that is gone, a cancel of a query that runs on a pooled session (`57014`, and the session works again), and a session with an open transaction that the pool closes.
8. **Pool tests** (`pool.rs` in `ductkit-relay-pool`), with a fake relay and fake agents: a session that works, a pool from an `Arc<dyn Relay>`, the default settings, `max_size = 0`, a returned session that the pool gives again, the statements of the reset, a session whose reset fails, a session whose reset does not finish in 5 seconds, an agent that stops (with an idle session and with a session in use), a new session config (with an idle session, with an idle session that a `get` finds first, and with a session in use), warm sessions (at the start, after an agent stops, after a new config, with a late first agent, with `warm = 0`, with `warm` more than `max_size`, with more than 128 sessions, with a `get` at the same time and no agent, with sessions in use, with sessions that close at once, with a session that closes in use, the longer wait after each refused login and its limit of 30 seconds, an idle session that a consumer gets during a slow connect, no loop when consumers have each free place), the wait for an agent (also with a new agent list, with a new config during the wait, and with the longest `agent_wait`), the `NoAgents` error after the wait, a refused login, a connect that a fault breaks and that `get` tries again (three times by default for a connection that breaks, an agent that stopped and a handshake that fails, the configured number of times, the wait of 100 ms, an agent that does not answer, an attempt that works, a wait for an agent between two attempts, the time of `agent_wait` that starts with the wait, two waits in one call, and no new attempt after a refused login), `max_size`, the events with the byte counts, a `get` that stops during the opened event, `close` (also with a `get` that waits for a session, for an agent or for a connect), and the drop of the pool (also with a second handle).
9. **Pool cancel tests** (`pool_cancel.rs` in `ductkit-relay-pool`), with fake agents: a cancel of a pooled session reaches the agent of that session with its key data, also after a reconnect to a different agent, and for a session that the pool gave again.
10. **Pool stress test** (`pool_stress.rs` in `ductkit-relay-pool`), on four threads with fake agents: 12 consumers on a pool of 4 sessions, while a task changes the config, closes streams, removes and adds agents and replaces the agent list. No `get` and no query hangs, the size stays at `max_size` or less, each `get` and each query works after the faults, the warm sessions open again with no consumer, and each opened event has its closed event. During the faults a query can fail, but no `get` fails.
11. **Pool test over TCP** (`pool_tcp.rs` in `ductkit-relay-client`): a pool on `RelayClient` with a real relay server on the TCP transport, a real agent and Postgres. The relay server stops and a new one starts on the same address. The session in use fails, and the next `get` gives a session that works. After a second restart with no consumer, the pool has its warm session again.
12. **Pool test with the session config** (`pool_session_config.rs` in `ductkit-relay-client`): through a real agent and Postgres, a pool with a session config that has only a database gives a session that reads a table, and the session has the user of the agent. The application name and the run-time parameters reach Postgres, also values with spaces, a backslash, a tab and characters that are not ASCII. A parameter of the rules of the agent wins over the value of the engine. A parameter that the rules do not permit gives `42501`, and a database that is not in the rules gives `3D000`.
13. **Direct access tests** (`in_memory.rs` in `ductkit-relay-client`): `in_memory` returns with one agent in the list. A new value on the watch channel gives a new agent, and the new rules apply to the next login. After the host drops the sender, with and without a new value first, the agent keeps running with the last value. The drop of the relay stops the agent task. With a real Postgres: a session works with the user of the settings, a new password closes the open session and gives `28P01` to the next login, a pool from `make_pool` gives a session with the new user after new credentials, and the drop of the relay closes the Postgres connections.
14. **Pool event tests** (`events.rs` in `ductkit-relay-pool`), with a fake relay and an observer that waits: `get` returns a session only after the observer returns from `SessionOpened`, and returns its error only after the observer returns from `ConnectFailed`. `close_and_wait` completes only after the observer returns from `SessionClosed`.
15. **Pool close tests** (`close.rs` in `ductkit-relay-pool`): `close_and_wait` with idle sessions, with warm sessions, with a session in use, and with a session in use whose connection ended. With a session in use, it completes only after the consumer drops the session. After it, the events have a `SessionClosed` for each `SessionOpened`.

Tests 4, 8, 9 and 10 moved from `ductkit-engine` to `ductkit-relay-pool`, and tests 14 and 15 are new. Tests 11 to 13 and the benchmark use `ductkit-relay-proto` and `ductkit-relay-pool`. The end-to-end test (test 7) uses `ductkit-engine`.

## 14. Open questions

1. **Throughput target.** There is no number yet for the benchmark of section 11.
2. **Drain.** A relay or an agent that stops fails its sessions. A drain protocol can come later. It needs new frames on the control stream, and the rules of section 6.7 make them safe for old agents.
3. **Post-quantum secure channel.** When does version 2 of the secure channel replace version 1 (section 7.3)? The recommendation is: before the first release of the agent.

## 15. Decision record

**Decided by Violet [D]**

1. The agent does the Postgres authentication.
2. More than one agent can be connected at the same time.
3. The relay is very simple: it lists agents and moves bytes.
4. The transport can change: in-memory, WebSocket, TCP, QUIC.
5. The agent enforces rules, for example the allowed databases.
6. High throughput.
7. A simple host trait.
8. `Agent::new(config, transport)` and `agent.start().await`.
9. The engine sees agent IDs only. There is no source ID.
10. The relay cannot read the traffic. One token authenticates the agent with the relay.
11. The relay moves byte streams, not packets.
12. One engine instance syncs into one database. All its agents are identical.
13. All agents of an engine share one token.
14. The end-to-end key comes from the token.
15. Each token belongs to one project, and a multi-tenant relay learns the project from the token.
16. The host or the control plane makes the token.
17. `ductkit-relay-pool` has the encryption (it was `ductkit-engine`. `docs/2026-12-13-observer-design.md` changed this decision.). An implementation writes only the transport and the agent connections. `connect` returns a `tokio-postgres` connection.
18. The host's relay object holds the channel key.
19. `connect` and `cancel` are in a second trait, `RelayExt`, that each `Relay` gets automatically.
20. A relay service can have more than one instance. The instances read the tokens from a database, and write to it which instance has each agent of each project.
21. Change data capture is not necessary now. The agent refuses replication connections.
22. The tests get Postgres from Docker.
23. The agent supports Postgres 14 to Postgres 18. The agent tests run on the two versions.
24. The engine sends the `Observer` events itself. `RelayExt` does not. (Decision 36 changes this: the pool from `RelayExt::make_pool` sends them. `docs/2026-12-13-observer-design.md` changed the observer to an emitter.)
25. `connect` gives each agent 10 seconds.
26. The TCP transport supports an HTTP proxy.
27. No drain protocol now. The agent and the relay client read the control stream and ignore each frame type that they do not know, so a drain can come later.
28. The agent config has no default `sslmode`. The operator must choose it.
29. `TokenStore::lookup` can fail. Then the relay keeps the open connections, and refuses new connections with `unavailable`.
30. `connect` tries the next agent on `08001` and `08006`, the errors of an agent that cannot reach Postgres.
31. The agent gives each connect to Postgres 5 seconds, then it sends `08001`.
32. The message of `ConnectError::Channel` names each cause of a stream that closes during the handshake: a wrong key, or an agent that stops or is busy.
33. The engine gets its sessions from a pool. A consumer checks a session out, and the session goes back to the pool when the consumer drops it. The pool uses `deadpool`.
34. The pool resets each session that a consumer returns. The request was `DISCARD ALL`. The pool sends the statements of `DISCARD ALL` with a replacement for `DEALLOCATE ALL` and without `DISCARD PLANS`, because `DEALLOCATE ALL` breaks the type cache of `tokio-postgres` (call 36). Violet accepted this reset (decision 40).
35. The pool keeps a configurable number of warm sessions. 0 is permitted.
36. `RelayExt::make_pool(config)` makes the pool. `Engine` has no method for it. The config is one object with the session config, the settings of the pool and the emitter of the events (it was the observer. `docs/2026-12-13-observer-design.md` changed this decision.). The child `stack` of the engine calls `make_pool` at each of its starts, with `PoolConfig::follow` (`docs/2026-12-14-supervisor-design.md` changed this decision, section 12.1).
37. `get` tries a connect again, up to a configured number of times, before it fails. The time limit of an agent ends the attempts.
38. `connect` has a staggered start: the next agent starts when an agent is slow, and the first session wins.
39. The time of `agent_wait` starts when the wait for an agent starts.
40. The reset of call 36 is accepted in place of a literal `DISCARD ALL`.
41. The engine gets its Postgres settings later. It needs only the database name and optional parameters, because the agent has the host, the user and the password (see decision 44).
42. The agent stops a login when the engine closes the stream.
43. The direct access mode: when a customer gives us the database credentials, the customer runs no agent and no relay, and there is no network between the engine and the agent (section 6.5).
44. The engine's Postgres config is a `SessionConfig` (section 9): the database, the application name and run-time parameters as name and value pairs. It replaces `tokio_postgres::Config`, whose other settings have no effect through the agent. The agent's rules override the run-time parameters of the engine, and an allowlist in the rules decides which parameters the engine can set; with no allowlist, none (section 8.2).

**Calls made while writing [C]**

1. `Relay::channel_key` is a third method of `Relay`, and it returns the current key.
2. Three transport traits: `Connection`, `Transport`, `Listener`. In-memory and TCP come first.
3. The relay makes the agent ID. Each connection gets a new ID.
4. The relay sends no frame on a session stream.
5. The relay gets token records from a `TokenStore`. A removed token closes its connections.
6. The relay service joins an engine and agents by project. The relay client authenticates with its own key from the token. During a rotation, `connect` skips the agents with the other key.
7. No drain protocol.
8. The token format, and three keys from HKDF-SHA256.
9. Noise `NNpsk0` with the agent ID in the prologue.
10. The agent keeps no state on disk.
11. The agent config, its time limits, and its limit of 32 streams before login.
12. The engine picks the agent at random, and tries the next agent on `53300` (and on `08001` and `08006`, decision 30 of Violet).
13. A larger HTTP/2 window, and the `connections` setting for throughput.
14. Relay events go to the engine's `Observer`. (Decision 36 of Violet changes this: they go to the emitter in the config of `make_pool`. `docs/2026-12-13-observer-design.md` changed the observer to an emitter.)
15. Five new crates. The `Relay` trait is in `ductkit-engine`. `ductkit-relay` does not depend on `ductkit-engine`. (`docs/2026-12-13-observer-design.md` changed this decision: the `Relay` trait is now in `ductkit-relay-proto`, and the pool is in a sixth crate, `ductkit-relay-pool`.)
16. The engine must be able to run each unit of sync work again.
17. The relay calls `lookup` again every 30 seconds to find a removed token.
18. The `AgentEvents` trait.
19. Instances do not connect to each other. The engine side does the routing, in the host's own `Relay`, with one `RelayClient` for each instance.
20. A heartbeat for each instance cleans the rows of an instance that stopped.
21. The agent asks Postgres for protocol 3.0, also on Postgres 18. The cancel map keeps keys of any length.
22. `Engine::new` gets the relay as its third argument (it was the fourth until the engine's `SecretStore` was replaced by `StripeApi`). `RelaySession` has the byte counts of the session.
23. The TCP transport: `rustls`, the public web roots, the windows of 1 MiB and 224 MiB, and the keep-alive times (section 5.1).
24. The exact frames, and the format of the agent ID (section 6.7).
25. The exact values of the token, the keys and the secure channel (sections 7.1 and 7.2).
26. To stop the agent, the caller drops the future of `start`. The limits of the agent are for the process.
27. The public API of each crate (section 13).
28. The agent binary reads `HTTPS_PROXY`, and the library does not. No proxy password in the first version.
29. The TCP transport uses HTTP/2 (`h2`), not yamux. yamux 0.14 does not report the end of a stream, has no fixed window for each stream, and has no keep-alive. HTTP/2 has all three.
30. `RelayClient` takes the whole token, and uses it for its life. The host implements `Relay`, changes the token by a new client, and does the routing across instances. There is no `MultiRelayClient`.
31. The TCP transport has an optional TLS name, so the engine can dial a relay instance by its IP address and check the certificate against the relay name.
32. The certificate of a running listener can change (`ServerCertificate`). The relay binary checks its certificate files every `cert_check_interval_secs` (default 300).
33. When no agent accepts, `connect` returns the `53300` error first, then the `08001` or `08006` error, then `ConnectError::Channel`, then the last error. A timeout or a stopped agent does not hide a wrong key. The channel error tells the number of failed handshakes and the last other error, so a rotation with the right agents down is visible too.
34. The relay gives an agent connection 10 seconds to open a stream (section 6.2).
35. `Engine::connect_database` is gone. The pool sends the relay events (it was "the `Observer` events". `docs/2026-12-13-observer-design.md` changed this decision.). The session config in `PoolConfig` is a `watch::Receiver`, so the pool sees each change. (`PoolConfig::follow` takes a channel of a larger value and a selector; `docs/2026-12-14-supervisor-design.md` changed this, section 12.1.) `PoolConfig::new` gives the default settings.
36. The pool resets a session when it comes back, not at the next `get`. The reset is the list of statements in section 9.1, not `DISCARD ALL`, and its first statement fails in an open transaction. The pool closes a session whose reset fails or does not finish in 5 seconds. A closed session gets 1 second to end its connection.
37. After a change of the session config, the idle sessions close, and a session in use closes when its consumer drops it.
38. `get` waits for an agent for `agent_wait` (default 10 seconds) when no agent is connected. The waits of one call have that time together.
39. The defaults of the pool: `max_size` 8, `warm` 0. The task for the warm sessions tries again after 250 ms, up to 30 seconds.
40. `connect_attempts` has the default 3, and 100 ms between the attempts. `get` tries again only after an error that a fault can cause, not after an answer with an SQLSTATE. `get` sees the time limit of an agent by the time of the attempt: 10 seconds or more.
41. The direct access mode uses `LocalRelay::in_memory`: a private relay server and one agent in the engine process, on the in-memory transport, so the engine code does not change. The settings come on a watch channel. Each new value starts a new agent and fails the open sessions. A closed sender keeps the last value. The drop of the relay stops the server and the agent (section 6.5). The mode is behind the feature `direct-access` of `ductkit-relay-client`, which is off by default, so a host without it does not build the agent.
42. The TCP transport uses the hybrid post-quantum key exchange `X25519MLKEM768`, and a test checks it (sections 5.1 and 7.3).
43. Version 2 of the secure channel: `Noise_NNpsk0+psk2`, with an ML-KEM-768 exchange in the handshake as `psk2`, from `aws-lc-rs`. It replaces version 1 before the first release of the agent, or comes with a negotiation after it (section 7.3).
44. No post-quantum certificates until the public certificate authorities issue them (section 7.3).
45. The agent sends each run-time parameter as a separate parameter of the startup message, with the parameters of the rules last. It always permits `application_name` and `client_encoding`. It refuses a parameter or a switch that is not permitted with `42501`, an `options` text that is not correct with `22023`, and rules that are not valid with `F0000`. `SessionConfig` and the rules of the agent use one name rule (section 8.2).
