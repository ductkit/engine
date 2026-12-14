//! The transport suite against the in-memory transport of `ductkit-relay-proto`.
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod suite;

use ductkit_relay_proto::memory;

#[tokio::test(flavor = "multi_thread")]
async fn streams_go_in_both_directions() {
    let (t, l) = memory::pair();
    suite::streams_go_in_both_directions(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_streams_at_once() {
    let (t, l) = memory::pair();
    suite::many_streams_at_once(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn large_transfer() {
    let (t, l) = memory::pair();
    suite::large_transfer(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_stream_does_not_stop_others() {
    let (t, l) = memory::pair();
    suite::slow_stream_does_not_stop_others(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_dialer_fails_the_listener_side() {
    let (t, l) = memory::pair();
    suite::dropping_the_dialer_fails_the_listener_side(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_listener_side_fails_the_dialer() {
    let (t, l) = memory::pair();
    suite::dropping_the_listener_side_fails_the_dialer(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn data_before_a_drop_arrives() {
    let (t, l) = memory::pair();
    suite::data_before_a_drop_arrives(t, l).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_connections_to_one_listener() {
    let (t, l) = memory::pair();
    suite::many_connections_to_one_listener(t, l).await;
}
