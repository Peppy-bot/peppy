//! Invariant: the three zenoh adapter integration points (`call_service`,
//! `subscribe_keyexpr`, `listen_service`) must use the callback handler, not
//! zenoh's default `flume::bounded` FIFO handler. The FIFO handler logs
//! `error=sending on a closed channel` at ERROR (`target =
//! zenoh::api::handlers::fifo`) when zenoh delivers a reply/sample/query
//! after the receiver is dropped, which happens routinely once a consumer
//! takes the first reply of a wildcard service call and drops its
//! `ReplyStream` while the query window stays open.
//!
//! This test runs that scenario end-to-end against a real zenohd process and
//! asserts zero `zenoh::api::handlers::fifo` ERROR events. Failure means an
//! integration point was reverted to the FIFO handler.
//!
//! The consumer and both producers run on the router's session. The session
//! calls its own queryables inside the query, and hands a reply of its own
//! queryable to the consumer inside the reply, so the late reply reaches the
//! dropped stream before the late producer's `respond_response` returns.

#![cfg(feature = "build_zenoh")]

mod common;
use common::{RECV_TIMEOUT, ZENOH_SERIAL, test_node_target};

use bytes::Bytes;
use pmi::{
    MessengerBackend, Payload, ServiceKind, ServiceQueryKind, ServiceWireReceiver,
    ServiceWireSender, ZenohAdapter,
};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::Registry;

/// Process-wide counter of `zenoh::api::handlers::fifo` ERROR events. The
/// global subscriber installed by [`install_subscriber_once`] increments this
/// from arbitrary zenoh worker threads; tests reset and read it under the
/// `ZENOH_SERIAL` mutex so each test owns a clean window.
static FIFO_ERROR_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Counts ERROR-level events whose `target` starts with
/// `zenoh::api::handlers::fifo`. Cheap (one atomic add per matching event)
/// and side-effect-free for every other event.
struct CountingLayer;

impl<S: Subscriber> Layer<S> for CountingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        if *metadata.level() == tracing::Level::ERROR
            && metadata.target().starts_with("zenoh::api::handlers::fifo")
        {
            FIFO_ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Tracing's global default subscriber can only be set once per process, so
/// we lazy-install on first test entry and the same subscriber serves every
/// subsequent test in this binary.
fn install_subscriber_once() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let subscriber = Registry::default().with(CountingLayer);
        tracing::subscriber::set_global_default(subscriber)
            .expect("no other tracing subscriber should be installed in this test binary");
    });
}

fn service_receiver(bound_core_node: &str, as_instance_id: &str) -> ServiceWireReceiver {
    ServiceWireReceiver::new(
        bound_core_node,
        as_instance_id,
        test_node_target("robot_arm"),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid wire fields")
}

fn wildcard_service_sender() -> ServiceWireSender {
    ServiceWireSender::new(
        "client_core",
        "client_inst",
        None,
        test_node_target("robot_arm"),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid wire fields")
}

/// Two distinct producers (different `bound_core_node`) listen on the same
/// service. Producer A responds immediately; producer B responds only after
/// the consumer has received A's reply and dropped the `ReplyStream`. With
/// the FIFO handler this layout produces one ERROR log per late reply. With
/// the callback handler, late replies hit a closure that silently no-ops on
/// a dropped consumer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wildcard_service_call_emits_no_fifo_errors() {
    let _lock = ZENOH_SERIAL.lock().await;
    install_subscriber_once();
    FIFO_ERROR_COUNT.store(0, Ordering::Relaxed);

    let mut instance =
        ZenohAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("start zenohd");
    instance.messenger().start_session().await.unwrap();

    let receiver_a = service_receiver("server_a_core", "server_a_inst");
    let receiver_b = service_receiver("server_b_core", "server_b_inst");

    let queryable_a = instance
        .messenger()
        .listen_service(&receiver_a)
        .await
        .unwrap();
    let queryable_b = instance
        .messenger()
        .listen_service(&receiver_b)
        .await
        .unwrap();

    // Server A: respond as soon as the query lands.
    let server_a = tokio::spawn(async move {
        let incoming = queryable_a
            .rx
            .recv_async()
            .await
            .expect("server A receives the wildcard query");
        incoming
            .token
            .respond_response(Payload::from_bytes(Bytes::from_static(b"reply_a")))
            .await
            .expect("server A respond");
    });

    // Server B: hold the response back until the consumer has dropped its
    // `ReplyStream`.
    let (stream_dropped_tx, stream_dropped_rx) = tokio::sync::oneshot::channel::<()>();
    let server_b = tokio::spawn(async move {
        let incoming = queryable_b
            .rx
            .recv_async()
            .await
            .expect("server B receives the wildcard query");
        stream_dropped_rx
            .await
            .expect("the consumer tells server B that it dropped its stream");
        incoming
            .token
            .respond_response(Payload::from_bytes(Bytes::from_static(b"reply_b_late")))
            .await
            .expect("server B respond");
    });

    let sender = wildcard_service_sender();
    let mut reply_stream = instance
        .messenger()
        .call_service(
            &sender,
            Payload::from_bytes(Bytes::from_static(b"ping?")),
            ServiceQueryKind::UserRequest,
            // No deadline: the query stays open until both servers have
            // replied, so server B's late reply lands on an open query and
            // reaches the dropped `ReplyStream` however slow the host is.
            None,
        )
        .await
        .unwrap();

    // Consumer side: take the first reply (server A's: server B replies only
    // after the drop) and drop the stream. This mirrors `discover_producer` /
    // health-monitor poll semantics, the call site where a FIFO handler logs
    // on every late reply.
    let first = tokio::time::timeout(RECV_TIMEOUT, reply_stream.rx.recv())
        .await
        .expect("first reply arrived within budget")
        .expect("reply stream did not close prematurely");
    assert_eq!(
        first.message().payload(),
        &Bytes::from_static(b"reply_a"),
        "the first reply is server A's",
    );
    drop(reply_stream);
    stream_dropped_tx
        .send(())
        .expect("server B waits for the drop");

    // Server B's task ends when its late reply was delivered to the dropped
    // stream: with a FIFO handler, the ERROR log fires inside that reply.
    server_a.await.expect("server A task did not panic");
    server_b.await.expect("server B task did not panic");

    let count = FIFO_ERROR_COUNT.load(Ordering::Relaxed);
    assert_eq!(
        count, 0,
        "expected zero `zenoh::api::handlers::fifo` ERROR events during a \
         wildcard service call with a late-replying sibling producer, but \
         observed {count}. This usually means one of the adapter's zenoh \
         integration points (`call_service`, `subscribe_keyexpr`, \
         `listen_service` in `peppy-messaging-interface/src/adapters/zenoh.rs`) \
         was reverted from the callback handler back to the default FIFO \
         handler — re-introducing log spam on every wildcard discovery."
    );
}
