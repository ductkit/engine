//! Tests for more than one relay instance (section 13, test item 6), with the
//! in-memory transport: two relays with one token store, and a `MultiRelayClient`.

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use ductkit_engine::{AgentId, Relay, RelayError};
use ductkit_relay::RelayServer;
use ductkit_relay_client::MultiRelayClient;
use ductkit_relay_proto::frame::{self, Frame};
use ductkit_relay_proto::memory::{self, MemoryTransport};
use ductkit_relay_proto::{Connection, Listener, Token};
use tokio::sync::watch;
use tokio::time::timeout;

fn addr(text: &str) -> SocketAddr {
    text.parse().unwrap()
}

/// Two relay instances with one token store, and a client for both.
struct Setup {
    token: Token,
    transports: Vec<MemoryTransport>,
    servings: Vec<Option<Serving>>,
    addrs: Vec<SocketAddr>,
    instances: watch::Sender<Vec<SocketAddr>>,
    client: MultiRelayClient<MemoryTransport>,
}

impl Setup {
    fn new() -> Setup {
        let token = Token::generate();
        let tokens = Tokens::with("p", &token);
        let mut transports = Vec::new();
        let mut servings = Vec::new();
        for _ in 0..2 {
            let server = RelayServer::new(tokens.clone());
            let (transport, serving) = serve(&server);
            transports.push(transport);
            servings.push(Some(serving));
        }
        let addrs = vec![addr("10.0.0.1:443"), addr("10.0.0.2:443")];
        let map: HashMap<SocketAddr, MemoryTransport> = addrs
            .iter()
            .copied()
            .zip(transports.iter().cloned())
            .collect();
        let instances = watch::Sender::new(addrs.clone());
        let client = MultiRelayClient::new(
            instances.subscribe(),
            move |addr| map[&addr].clone(),
            token.id().to_string(),
            token.engine_auth_key(),
            token.channel_key(),
        );
        Setup {
            token,
            transports,
            servings,
            addrs,
            instances,
            client,
        }
    }

    /// Connects a raw agent to instance `i`.
    async fn agent(&self, i: usize) -> RawAgent {
        RawAgent::connect(&self.transports[i], &self.token).await
    }
}

async fn assert_not_connected(relay: &dyn Relay, agent: &AgentId) {
    let result = timeout(WAIT, relay.open(agent)).await.unwrap();
    assert!(
        matches!(&result, Err(RelayError::NotConnected(id)) if id == agent),
        "{:?}",
        result.err()
    );
}

#[tokio::test(start_paused = true)]
async fn the_client_lists_all_agents_and_opens_a_stream_to_each() {
    let setup = Setup::new();
    let a = setup.agent(0).await;
    let b = setup.agent(0).await;
    let c = setup.agent(1).await;
    wait_agents(&setup.client, &[&a.id, &b.id, &c.id]).await;

    for agent in [&a, &b, &c, &a] {
        open_and_round_trip(&setup.client, agent).await;
    }
    assert_not_connected(&setup.client, &AgentId::generate()).await;
    assert_eq!(
        setup.client.channel_key().as_bytes(),
        setup.token.channel_key().as_bytes()
    );
}

#[tokio::test(start_paused = true)]
async fn the_list_follows_agents_on_each_instance() {
    let setup = Setup::new();
    let a = setup.agent(0).await;
    wait_agents(&setup.client, &[&a.id]).await;
    let c = setup.agent(1).await;
    wait_agents(&setup.client, &[&a.id, &c.id]).await;
    drop(a);
    wait_agents(&setup.client, &[&c.id]).await;
}

#[tokio::test(start_paused = true)]
async fn the_agents_of_an_instance_that_stops_leave_the_list() {
    let mut setup = Setup::new();
    let a = setup.agent(0).await;
    let c = setup.agent(1).await;
    wait_agents(&setup.client, &[&a.id, &c.id]).await;

    setup.servings[0] = None;
    wait_agents(&setup.client, &[&c.id]).await;
    assert_not_connected(&setup.client, &a.id).await;
    open_and_round_trip(&setup.client, &c).await;
}

#[tokio::test(start_paused = true)]
async fn the_agents_of_an_address_that_goes_away_leave_the_list() {
    let setup = Setup::new();
    let a = setup.agent(0).await;
    let c = setup.agent(1).await;
    wait_agents(&setup.client, &[&a.id, &c.id]).await;

    // Instance 0 still runs, but the host no longer lists its address.
    setup.instances.send_replace(vec![setup.addrs[1]]);
    wait_agents(&setup.client, &[&c.id]).await;
    assert_not_connected(&setup.client, &a.id).await;
    open_and_round_trip(&setup.client, &c).await;

    // The address comes back.
    setup.instances.send_replace(setup.addrs.clone());
    wait_agents(&setup.client, &[&a.id, &c.id]).await;
    open_and_round_trip(&setup.client, &a).await;
}

#[tokio::test(start_paused = true)]
async fn an_address_that_goes_away_loses_its_connection() {
    let token = Token::generate();
    let (transport, mut listener) = memory::pair();
    let instances = watch::Sender::new(vec![addr("10.0.0.3:443")]);
    let client = MultiRelayClient::new(
        instances.subscribe(),
        move |_| transport.clone(),
        token.id().to_string(),
        token.engine_auth_key(),
        token.channel_key(),
    );
    let client = Arc::new(client);
    let conn = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let mut control = timeout(WAIT, conn.accept()).await.unwrap().unwrap();
    frame::read_frame(&mut control).await.unwrap();
    frame::write_frame(&mut control, &Frame::Welcome { agent_id: None }.encode())
        .await
        .unwrap();
    let x = AgentId::generate();
    let agents = Frame::Agents {
        agents: vec![x.clone()],
    };
    frame::write_frame(&mut control, &agents.encode())
        .await
        .unwrap();
    wait_agents(&*client, &[&x]).await;

    instances.send_replace(Vec::new());
    wait_agents(&*client, &[]).await;
    assert_ends(&mut control).await;
}

#[tokio::test(start_paused = true)]
async fn dropping_the_client_closes_the_connection_of_each_instance() {
    let token = Token::generate();
    let (first, mut first_listener) = memory::pair();
    let (second, mut second_listener) = memory::pair();
    let instances = watch::Sender::new(vec![addr("10.0.0.1:443"), addr("10.0.0.2:443")]);
    // The test keeps the transports, so the listeners stay open after the drop.
    let kept = (first.clone(), second.clone());
    let client = MultiRelayClient::new(
        instances.subscribe(),
        move |addr| {
            if addr == "10.0.0.1:443".parse().unwrap() {
                first.clone()
            } else {
                second.clone()
            }
        },
        token.id().to_string(),
        token.engine_auth_key(),
        token.channel_key(),
    );
    let mut controls = Vec::new();
    for listener in [&mut first_listener, &mut second_listener] {
        let conn = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        let mut control = timeout(WAIT, conn.accept()).await.unwrap().unwrap();
        frame::read_frame(&mut control).await.unwrap();
        frame::write_frame(&mut control, &Frame::Welcome { agent_id: None }.encode())
            .await
            .unwrap();
        controls.push((conn, control));
    }

    drop(client);
    for (_conn, control) in &mut controls {
        assert_ends(control).await;
    }

    // The tasks stopped: no client connects again, also after the longest backoff.
    for listener in [&mut first_listener, &mut second_listener] {
        let again = timeout(Duration::from_secs(120), listener.accept()).await;
        assert!(again.is_err(), "a dropped client connected again");
    }
    drop(kept);
}
