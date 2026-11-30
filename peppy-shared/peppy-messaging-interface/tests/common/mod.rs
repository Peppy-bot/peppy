//! Shared helpers for the `tests/*.rs` integration tests.
//!
//! Each `tests/*.rs` file is its own test binary, so this module is compiled
//! into each one separately, and each one uses a part of it.
//!
//! No test sleeps but the federation relay of `zenoh_tls.rs`, which waits
//! with [`wait_for_subscriber_discovery`] while the link probe reports a link
//! that is up and not yet routing. Each other wait ends on the event that it
//! waits for, and each timeout is a bound that only a failure reaches.
//!
//! - A session reaches its own subscribers and queryables with no discovery:
//!   zenoh calls them inside the put or the query. A test that runs both ends
//!   on one session publishes or calls at once.
//! - Across two sessions, the publishing or calling session waits until it
//!   knows the other end: [`wait_for_subscriber`] and [`wait_for_queryable`]
//!   wait on zenoh's matching status.

#![cfg(feature = "build_zenoh")]
#![allow(dead_code, reason = "each test binary uses a part of this module")]

use pmi::{
    IncomingRequest, MessengerBackend, Namespace, SenderTarget, ServiceQueryable,
    ServiceWireReceiver, SubscriberBufferSizes, Subscription, TopicMessage, TopicWireReceiver,
    TopicWireSender, ZenohAdapter, ZenohNetProtocol,
};
use std::time::Duration;
use tokio::sync::Mutex;

/// Each integration test spawns a zenohd process. Their transient handshakes
/// step on each other when run in parallel, so each test takes this mutex
/// before starting its router. Within-binary serialization only: cargo test
/// already runs different test binaries sequentially.
pub(crate) static ZENOH_SERIAL: Mutex<()> = Mutex::const_new(());

pub(crate) const RECV_TIMEOUT: Duration = Duration::from_secs(5);

/// The next message `subscription` reads, within `bound`. Panics, naming
/// `label`, when the bound elapses first or the subscription closes.
pub(crate) async fn next_message_within(
    bound: Duration,
    subscription: &Subscription,
    label: &str,
) -> TopicMessage {
    tokio::time::timeout(bound, subscription.rx.recv_async())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
        .unwrap_or_else(|_| panic!("the subscription closed before {label}"))
}

/// The next message `subscription` reads, within [`RECV_TIMEOUT`].
pub(crate) async fn next_message(subscription: &Subscription, label: &str) -> TopicMessage {
    next_message_within(RECV_TIMEOUT, subscription, label).await
}

/// The next request `queryable` receives, within [`RECV_TIMEOUT`]. Panics,
/// naming `label`, when the bound elapses first or the queryable closes.
pub(crate) async fn next_request(queryable: &ServiceQueryable, label: &str) -> IncomingRequest {
    tokio::time::timeout(RECV_TIMEOUT, queryable.rx.recv_async())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
        .unwrap_or_else(|_| panic!("the queryable closed before {label}"))
}

pub(crate) fn test_node_target(name: &str) -> SenderTarget {
    SenderTarget::node(name, "v1").expect("test node target")
}

/// A wire sender publishing as `as_topic_name` from a fixed test node identity.
/// Shared by the plaintext and TLS round-trip tests so the wire-field shape lives
/// in one place.
pub(crate) fn sender(as_topic_name: &str) -> TopicWireSender {
    sender_as("test_instance", as_topic_name)
}

/// [`sender`] from the instance `instance` of the fixed test node, for a test
/// whose publishers must not share one instance. [`receiver`] matches each.
pub(crate) fn sender_as(instance: &str, as_topic_name: &str) -> TopicWireSender {
    TopicWireSender::new(
        "test_core_node",
        instance,
        test_node_target("test_node"),
        None,
        as_topic_name,
    )
    .expect("valid wire fields")
}

/// A wire receiver subscribing to `to_topic` from the same fixed test node
/// identity as [`sender`].
pub(crate) fn receiver(to_topic: &str) -> TopicWireReceiver {
    TopicWireReceiver::new(
        "test_core_node",
        "test_instance",
        None,
        None,
        Some(test_node_target("test_node")),
        None,
        to_topic,
    )
    .expect("valid wire fields")
}

/// Starts the session of `adapter` and returns the adapter.
pub(crate) async fn started(mut adapter: ZenohAdapter) -> ZenohAdapter {
    adapter.start_session().await.expect("session should start");
    adapter
}

/// Opens a non-reconnecting peer session (gossip on) seeded by the router at
/// `host:port`, under `namespace` when one is given.
pub(crate) async fn open_peer(host: &str, port: u16, namespace: Option<&str>) -> ZenohAdapter {
    started(
        ZenohAdapter::connect_to(ZenohNetProtocol::Tcp, host, port)
            .expect("peer adapter")
            .with_namespace(namespace.map(parse_namespace)),
    )
    .await
}

/// Opens a non-reconnecting client session (gossip off) against the router
/// at `host:port`, under `namespace` when one is given. A client session has
/// no link but the one to its router: it learns only what the router knows,
/// and every message it publishes or receives relays through the router.
pub(crate) async fn open_client(host: &str, port: u16, namespace: Option<&str>) -> ZenohAdapter {
    started(
        ZenohAdapter::connect_to_with_discovery(
            ZenohNetProtocol::Tcp,
            host,
            port,
            Vec::new(),
            false,
            SubscriberBufferSizes::default(),
            None,
        )
        .expect("client adapter")
        .with_namespace(namespace.map(parse_namespace)),
    )
    .await
}

fn parse_namespace(namespace: &str) -> Namespace {
    Namespace::parse(namespace).expect("valid namespace")
}

/// Sleeps long enough for zenoh's subscriber discovery to propagate before
/// publishing. The value is empirical: shorter sleeps surface as missed
/// first messages in CI.
pub(crate) async fn wait_for_subscriber_discovery() {
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// Waits until `publisher`'s session routes the topic of `sender` to a
/// subscriber. With one subscriber declared, the next publish reaches it.
pub(crate) async fn wait_for_subscriber(publisher: &ZenohAdapter, sender: &TopicWireSender) {
    assert!(
        publisher
            .wait_for_topic_subscriber(sender, RECV_TIMEOUT)
            .await
            .expect("matching status"),
        "no subscriber matched the topic of {sender:?}"
    );
}

/// Waits until `caller`'s session knows the queryable that `receiver`
/// declares. The next call of the caller that the queryable matches reaches
/// it.
pub(crate) async fn wait_for_queryable(caller: &ZenohAdapter, receiver: &ServiceWireReceiver) {
    assert!(
        caller
            .wait_for_service_queryable(receiver, RECV_TIMEOUT)
            .await
            .expect("matching status"),
        "the caller did not learn the queryable of {receiver:?}"
    );
}
