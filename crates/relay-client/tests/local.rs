//! Tests for `LocalRelay`, with the in-memory transport and raw agents.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use common::*;
use ductkit_relay::RelayServer;
use ductkit_relay_client::LocalRelay;
use ductkit_relay_proto::Token;
use ductkit_relay_proto::{AgentId, Relay, RelayError};
use tokio::time::timeout;

#[tokio::test]
async fn the_list_follows_the_agents_of_the_project() {
    let token = Token::generate();
    let server = RelayServer::new(Tokens::with("p", &token));
    let (transport, _serving) = serve(&server);
    let relay = LocalRelay::new(&server, project("p"), token.channel_key());
    assert!(relay.agents().await.borrow().is_empty());

    let a = RawAgent::connect(&transport, &token).await;
    let b = RawAgent::connect(&transport, &token).await;
    wait_agents(&relay, &[&a.id, &b.id]).await;

    drop(a.control);
    drop(a.conn);
    wait_agents(&relay, &[&b.id]).await;
}

#[tokio::test]
async fn open_gives_a_stream_with_bytes_in_both_directions() {
    let token = Token::generate();
    let server = RelayServer::new(Tokens::with("p", &token));
    let (transport, _serving) = serve(&server);
    let relay = LocalRelay::new(&server, project("p"), token.channel_key());
    let a = RawAgent::connect(&transport, &token).await;
    let b = RawAgent::connect(&transport, &token).await;
    wait_agents(&relay, &[&a.id, &b.id]).await;

    open_and_round_trip(&relay, &a).await;
    open_and_round_trip(&relay, &b).await;
}

#[tokio::test]
async fn open_to_an_unknown_agent_is_not_connected() {
    let token = Token::generate();
    let server = RelayServer::new(Tokens::with("p", &token));
    let (_transport, _serving) = serve(&server);
    let relay = LocalRelay::new(&server, project("p"), token.channel_key());
    let unknown = AgentId::generate();

    let result = timeout(WAIT, relay.open(&unknown)).await.unwrap();
    assert!(matches!(result, Err(RelayError::NotConnected(id)) if id == unknown));
}

#[tokio::test]
async fn an_agent_of_another_project_is_not_connected_and_not_listed() {
    let mine = Token::generate();
    let theirs = Token::generate();
    let tokens = Tokens::with("p", &mine);
    tokens.add("q", &theirs);
    let server = RelayServer::new(tokens);
    let (transport, _serving) = serve(&server);
    let relay = LocalRelay::new(&server, project("p"), mine.channel_key());
    let other_relay = LocalRelay::new(&server, project("q"), theirs.channel_key());

    let own = RawAgent::connect(&transport, &mine).await;
    let other = RawAgent::connect(&transport, &theirs).await;
    wait_agents(&other_relay, &[&other.id]).await;
    wait_agents(&relay, &[&own.id]).await;

    let result = timeout(WAIT, relay.open(&other.id)).await.unwrap();
    assert!(matches!(result, Err(RelayError::NotConnected(id)) if id == other.id));
}

#[tokio::test]
async fn channel_key_gives_the_key() {
    let token = Token::generate();
    let server = RelayServer::new(Tokens::with("p", &token));
    let relay = LocalRelay::new(&server, project("p"), token.channel_key());
    assert_eq!(
        relay.channel_key().as_bytes(),
        token.channel_key().as_bytes()
    );
}
