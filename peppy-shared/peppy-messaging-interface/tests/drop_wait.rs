//! How long a link holds a message of a QoS profile that drops, over the real
//! transport: a session with [`DropWait::Harness`] holds the message until the
//! link has room, for 1 s at most, where a session with
//! [`DropWait::Deployed`] drops it after 1 ms.
//!
//! A link has no room for a message when its transmit queue is full and the
//! task that writes the queue to the link does not run. Each case makes that
//! state itself, with [`TransmitHold`], and ends it itself, so no case waits
//! for a load of the host and no case sleeps. Every read is bounded by a
//! timeout that only a failure reaches.
//!
//! The hold stops the transmission of every session of the process. The cases
//! are alone in this test binary for that reason, and they take
//! [`common::ZENOH_SERIAL`], so one case holds the transmission at a time.
//! Gated on `build_zenoh` because each case spawns a zenohd process.

#![cfg(feature = "build_zenoh")]

mod common;
use common::{RECV_TIMEOUT, ZENOH_SERIAL, next_message, receiver, test_node_target};

use bytes::Bytes;
use config::node::TopicRetention;
use pmi::{
    DropWait, MessengerBackend, MessengerPublisher, PublisherQoS, SubscriberBufferSizes,
    SubscriberQoS, Subscription, TopicBuffer, TopicWireSender, ZenohAdapter, ZenohNetProtocol,
    ZenohdInstance,
};
use std::time::{Duration, Instant};
use zenoh::internal::runtime::ZRuntime;

/// How many messages a publisher sends while no link has room: more than the
/// transmit queue of a link takes for one priority when each message takes a
/// batch of its own. By zenoh's own config the queue holds two batches. Each
/// case checks that the burst is too long for the queue: zenoh waits for room
/// before it drops a message of the deployed session.
const BURST: u8 = 3;

/// A QoS profile that drops, and a payload size at which each message of the
/// profile takes a batch of its own.
#[derive(Debug, Clone, Copy)]
struct DroppingProfile {
    publisher: PublisherQoS,
    subscriber: SubscriberQoS,
    payload_len: usize,
}

impl DroppingProfile {
    /// `sensor_data`: zenoh sends each message at once, in a batch of its
    /// own, whatever its size.
    const SENSOR_DATA: Self = Self {
        publisher: PublisherQoS::BestEffort,
        subscriber: SubscriberQoS::HighThroughput,
        payload_len: 8,
    };

    /// `standard`: zenoh puts the messages that fit into one batch. A batch
    /// holds 65535 bytes, so no two messages of 48 KiB share one.
    const STANDARD: Self = Self {
        publisher: PublisherQoS::Standard,
        subscriber: SubscriberQoS::Standard,
        payload_len: 48 * 1024,
    };

    /// The payload of the message `index` of a burst: `index` in each byte.
    fn payload(self, index: u8) -> Bytes {
        Bytes::from(vec![index; self.payload_len])
    }
}

/// Holds every worker of the runtime on which zenoh runs the transmit task of
/// each link of this process. While the hold is on, no batch leaves a
/// transmit queue and none comes back to it. Dropping the hold ends it.
struct TransmitHold {
    _release: flume::Sender<()>,
}

impl TransmitHold {
    /// Takes the hold: returns once every worker of the transmit runtime
    /// waits in it.
    async fn take() -> Self {
        let workers = ZRuntime::TX.metrics().num_workers();
        let (release, held) = flume::bounded::<()>(0);
        let (waiting, waits) = flume::unbounded();
        for _ in 0..workers {
            let (held, waiting) = (held.clone(), waiting.clone());
            drop(ZRuntime::TX.spawn(async move {
                let _ = waiting.send(());
                // A wait that blocks the worker, not only this task: the
                // worker runs no transmit task until the sender drops.
                let _ = held.recv();
            }));
        }
        // A worker in the wait runs no second task, so `workers` reports come
        // from `workers` workers.
        for _ in 0..workers {
            waits
                .recv_async()
                .await
                .expect("a worker of the transmit runtime takes the hold");
        }
        Self { _release: release }
    }
}

/// A router as a test harness starts it.
async fn start_harness_router() -> ZenohdInstance {
    ZenohAdapter::start_router_ephemeral_in_mode(
        "127.0.0.1",
        None,
        true,
        SubscriberBufferSizes::default(),
        None,
        DropWait::Harness,
    )
    .await
    .expect("zenohd should start")
}

/// A client session against `router`, with `drop_wait`. A client has one
/// link, to the router, so each of its messages goes through one transmit
/// queue.
async fn open_client(router: &ZenohdInstance, drop_wait: DropWait) -> ZenohAdapter {
    let mut adapter = ZenohAdapter::connect_to_with_discovery(
        ZenohNetProtocol::Tcp,
        &router.host,
        router.port,
        Vec::new(),
        false,
        SubscriberBufferSizes::default(),
        None,
    )
    .expect("adapter")
    .with_drop_wait(drop_wait);
    adapter.start_session().await.expect("session should start");
    adapter
}

/// The topic `topic` as the instance `instance` publishes it.
fn sender_from(instance: &str, topic: &str) -> TopicWireSender {
    TopicWireSender::new(
        "test_core_node",
        instance,
        test_node_target("test_node"),
        None,
        topic,
    )
    .expect("valid wire fields")
}

/// A publisher of `topic` on `session`, once `session` knows the subscriber
/// of the topic, so no message is published to nobody.
async fn declare_matched(
    session: &ZenohAdapter,
    instance: &str,
    topic: &str,
    profile: DroppingProfile,
) -> MessengerPublisher {
    let sender = sender_from(instance, topic);
    let publisher = session
        .declare_topic_publisher(&sender, profile.publisher, TopicRetention::LiveOnly)
        .map(MessengerPublisher::Zenoh)
        .expect("declare the publisher");
    let matched = session
        .wait_for_topic_subscriber(&sender, RECV_TIMEOUT)
        .await
        .expect("wait for the subscriber");
    assert!(matched, "the publisher of `{topic}` finds its subscriber");
    publisher
}

async fn subscribe(session: &ZenohAdapter, topic: &str, profile: DroppingProfile) -> Subscription {
    session
        .subscribe_topic(
            &receiver(topic),
            profile.subscriber,
            TopicRetention::LiveOnly,
            TopicBuffer::KeepLatest,
        )
        .await
        .expect("subscribe")
}

/// Publishes the messages `indexes` of a burst of `profile`, in order.
async fn publish_burst(
    publisher: &MessengerPublisher,
    profile: DroppingProfile,
    indexes: std::ops::RangeInclusive<u8>,
) {
    for index in indexes {
        publisher
            .publish(profile.payload(index))
            .await
            .expect("publish");
    }
}

/// Reads the next message of `subscription` and checks it is the message
/// `index` of a burst of `profile`.
async fn expect_burst_message(subscription: &Subscription, profile: DroppingProfile, index: u8) {
    let message = next_message(subscription, &format!("message {index} of the burst")).await;
    let payload = message.payload().as_bytes();
    assert_eq!(
        (payload.first().copied(), payload.len()),
        (Some(index), profile.payload_len),
        "message {index} of the burst comes next: none before it is lost"
    );
}

/// Zenoh's own wait before it drops a message that finds no room, which a
/// session with [`DropWait::Deployed`] has.
fn zenoh_wait_before_drop() -> Duration {
    let micros = zenoh::config::Config::default()
        .get_json("transport/link/tx/queue/congestion_control/drop/wait_before_drop")
        .expect("zenoh has a wait of its own")
        .parse()
        .expect("zenoh gives its wait in microseconds");
    Duration::from_micros(micros)
}

/// Two sessions publish a burst of `profile` each while no link has room: one
/// with the wait of a test harness, on a thread of its own, and one with the
/// wait of a deployment. The burst of the harness session arrives whole.
///
/// The deployed session is the clock of the case. Its last publish returns
/// while the hold is on, which a publish does only when zenoh gave the
/// message up after its own wait. The hold ends after that, so a harness
/// session that had only zenoh's wait would have lost its last message too.
///
/// The harness wait is the failure bound of the hold: the hold lasts one
/// wait of zenoh, a thousandth of the harness wait.
async fn a_harness_session_holds_its_burst_until_its_link_has_room(profile: DroppingProfile) {
    let _serial = ZENOH_SERIAL.lock().await;
    let router = start_harness_router().await;
    let subscriber = open_client(&router, DropWait::Harness).await;
    let held_session = open_client(&router, DropWait::Harness).await;
    let shed_session = open_client(&router, DropWait::Deployed).await;

    let held_messages = subscribe(&subscriber, "held", profile).await;
    let shed_messages = subscribe(&subscriber, "shed", profile).await;
    let held = declare_matched(&held_session, "held_instance", "held", profile).await;
    let shed = declare_matched(&shed_session, "shed_instance", "shed", profile).await;

    // One message of each publisher reaches the subscriber before the hold:
    // each route carries messages, and each transmit queue is at rest.
    publish_burst(&held, profile, 0..=0).await;
    publish_burst(&shed, profile, 0..=0).await;
    expect_burst_message(&held_messages, profile, 0).await;
    expect_burst_message(&shed_messages, profile, 0).await;

    let hold = TransmitHold::take().await;

    // The burst of the harness session, on a thread of its own: its last
    // publish does not return while the hold is on.
    let (starting, started) = tokio::sync::oneshot::channel();
    let (burst_done, burst_outcome) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("burst runtime");
        let _ = starting.send(());
        runtime.block_on(publish_burst(&held, profile, 1..=BURST));
        let _ = burst_done.send(());
    });
    started.await.expect("the burst thread starts");

    // The burst of the deployed session finds no room either. It returns:
    // zenoh waited its own wait for room, then dropped the last message.
    let shed_from = Instant::now();
    publish_burst(&shed, profile, 1..=BURST).await;
    assert!(
        shed_from.elapsed() >= zenoh_wait_before_drop(),
        "the hold must leave no room for the last message of a burst, so that \
         zenoh waits before it drops it: the burst returned in {:?}",
        shed_from.elapsed()
    );

    drop(hold);

    tokio::time::timeout(RECV_TIMEOUT, burst_outcome)
        .await
        .expect("the held burst publishes once its link has room")
        .expect("the burst thread reports");
    for index in 1..=BURST {
        expect_burst_message(&held_messages, profile, index).await;
    }

    drop((subscriber, held_session, shed_session));
    drop(router);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_harness_session_holds_a_sensor_data_burst_until_its_link_has_room() {
    a_harness_session_holds_its_burst_until_its_link_has_room(DroppingProfile::SENSOR_DATA).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_harness_session_holds_a_standard_burst_until_its_link_has_room() {
    a_harness_session_holds_its_burst_until_its_link_has_room(DroppingProfile::STANDARD).await;
}
