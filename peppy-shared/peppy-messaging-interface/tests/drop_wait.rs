//! How long a link holds a message of a QoS profile that drops, over the real
//! transport: a session with a long [`DropWait`] holds the message until the
//! link has room, where a session with [`DropWait::Deployed`] drops it after
//! honez's own wait.
//!
//! A link has no room for a message when its transmit queue is full and the
//! task that writes the queue to the link does not run. Each case makes that
//! state itself, with [`TransmitHold`], and ends it itself, so no case waits
//! for a load of the host and no case sleeps. The held session and the router
//! wait [`HELD_WAIT`] for room, a wait that only a failure reaches, so the
//! result of a case does not depend on how fast the host ends the hold.
//! Every read is bounded by a timeout that only a failure reaches.
//!
//! The suite proves the honez behaviour that each [`DropWait`] relies on. The
//! config tests of `pmi` prove that [`DropWait::Harness`] renders its 1 s under
//! the key whose wait the suite proves.
//!
//! The hold stops the transmission of every session of the process. The cases
//! are alone in this test binary for that reason, and they take
//! [`common::HONEZ_SERIAL`], so one case holds the transmission at a time.
//! Gated on `build_honez` because each case spawns a honezd process.

#![cfg(feature = "build_honez")]

mod common;
use common::{HONEZ_SERIAL, RECV_TIMEOUT, next_message, receiver, sender_as};

use bytes::Bytes;
use config::node::TopicRetention;
use honez::internal::runtime::ZRuntime;
use pmi::{
    DropWait, HonezAdapter, HonezNetProtocol, HonezdInstance, MessengerBackend, MessengerPublisher,
    PublisherQoS, SubscriberBufferSizes, SubscriberQoS, Subscription, TopicBuffer,
};
use std::time::Duration;
use tokio::sync::oneshot;

/// The wait of the held session and of the router: so long that only a
/// failure of a case reaches it. A case can then end the hold at any time,
/// and the held session and the router drop no message.
const HELD_WAIT: Duration = Duration::from_hours(1);

/// How many batches the transmit queue of a link holds for one priority, by
/// honez's own config. While the hold is on, the messages `1..=QUEUE_BATCHES`
/// of a burst fill the queue, and their publishes return.
const QUEUE_BATCHES: u8 = 2;

/// The message of a burst that finds no room while the hold is on: the one
/// after the messages that fill the queue.
const WAITING_MESSAGE: u8 = QUEUE_BATCHES + 1;

/// A QoS profile that drops, and a payload size at which each message of the
/// profile takes a batch of its own.
#[derive(Debug, Clone, Copy)]
struct DroppingProfile {
    publisher: PublisherQoS,
    subscriber: SubscriberQoS,
    payload_len: usize,
}

impl DroppingProfile {
    /// `sensor_data`: honez sends each message at once, in a batch of its
    /// own.
    const SENSOR_DATA: Self = Self {
        publisher: PublisherQoS::BestEffort,
        subscriber: SubscriberQoS::HighThroughput,
        payload_len: 8,
    };

    /// `standard`: honez puts the messages that fit into one batch. The batch
    /// of a TCP link over IPv4 holds the largest multiple of half the MSS of
    /// its socket that is under 65495 bytes: between 43664 and 65494 bytes,
    /// whatever the MSS of the host. A message of 38 KiB fits in each such
    /// batch, and no two share one.
    const STANDARD: Self = Self {
        publisher: PublisherQoS::Standard,
        subscriber: SubscriberQoS::Standard,
        payload_len: 38 * 1024,
    };

    /// The payload of the message `index` of a burst: `index` in each byte.
    fn payload(self, index: u8) -> Bytes {
        Bytes::from(vec![index; self.payload_len])
    }
}

/// Holds every worker of the runtime on which honez runs the transmit task of
/// each link of this process. While the hold is on, no batch leaves a
/// transmit queue and none comes back to it. Dropping the hold ends it.
struct TransmitHold {
    _release: flume::Sender<()>,
}

impl TransmitHold {
    /// Takes the hold: returns once every worker of the transmit runtime
    /// waits in it. A worker takes the hold only between two polls of the
    /// transmit task, which puts a batch back in its queue in the poll that
    /// writes the batch. So a message that a subscriber received before the
    /// hold left its batch free.
    async fn take() -> Self {
        let workers = ZRuntime::TX.metrics().num_workers();
        // Dropped on a panic too, which ends the hold of each worker that
        // took it.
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
        let every_worker_waits = async {
            for _ in 0..workers {
                waits
                    .recv_async()
                    .await
                    .expect("a worker of the transmit runtime takes the hold");
            }
        };
        tokio::time::timeout(RECV_TIMEOUT, every_worker_waits)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "each of the {workers} workers of the transmit runtime takes the hold \
                     within {RECV_TIMEOUT:?}"
                )
            });
        Self { _release: release }
    }
}

/// A client session against `router`, with `drop_wait`. A client has one
/// link, to the router, so each of its messages goes through one transmit
/// queue.
async fn open_client(router: &HonezdInstance, drop_wait: DropWait) -> HonezAdapter {
    let mut adapter = HonezAdapter::connect_to_with_discovery(
        HonezNetProtocol::Tcp,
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

/// A publisher of `topic` on `session`, once `session` knows the subscriber
/// of the topic, so no message is published to nobody.
async fn declare_matched(
    session: &HonezAdapter,
    instance: &str,
    topic: &str,
    profile: DroppingProfile,
) -> MessengerPublisher {
    let sender = sender_as(instance, topic);
    let publisher = session
        .declare_topic_publisher(&sender, profile.publisher, TopicRetention::LiveOnly)
        .map(MessengerPublisher::Honez)
        .expect("declare the publisher");
    let matched = session
        .wait_for_topic_subscriber(&sender, RECV_TIMEOUT)
        .await
        .expect("wait for the subscriber");
    assert!(matched, "the publisher of `{topic}` finds its subscriber");
    publisher
}

async fn subscribe(session: &HonezAdapter, topic: &str, profile: DroppingProfile) -> Subscription {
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
        "message {index} of the burst comes next"
    );
}

/// Two sessions publish a burst of `profile` each while no link has room: one
/// with [`HELD_WAIT`], on a thread of its own, and one with the wait of a
/// deployment. The burst of the held session arrives whole, and the deployed
/// session drops the message that found no room.
///
/// The publishes of the held burst that fill the queue return, so the held
/// thread reports when only [`WAITING_MESSAGE`] is left to publish. The
/// publish of that message does not return while the hold is on, which the
/// case checks after the deployed burst. A held session that drops the
/// message after honez's own wait, as the deployed one does, fails that
/// check or loses the message, unless its publish starts within honez's wait
/// of the end of the hold.
///
/// The deployed session proves that the hold leaves no room: the message
/// after its burst comes right after the messages that filled its queue.
async fn a_session_holds_its_burst_until_its_link_has_room(profile: DroppingProfile) {
    let _serial = HONEZ_SERIAL.lock().await;
    let router = HonezAdapter::start_router_ephemeral("127.0.0.1", None, DropWait::UpTo(HELD_WAIT))
        .await
        .expect("honezd should start");
    // The subscriber publishes nothing, so its wait plays no part.
    let subscriber = open_client(&router, DropWait::Deployed).await;
    let held_session = open_client(&router, DropWait::UpTo(HELD_WAIT)).await;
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

    // The burst of the held session, on a thread of its own: the publish of
    // its waiting message does not return while the hold is on.
    let (queue_filled, held_queue_full) = oneshot::channel();
    let (burst_done, mut burst_outcome) = oneshot::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("burst runtime");
        runtime.block_on(async {
            publish_burst(&held, profile, 1..=QUEUE_BATCHES).await;
            let _ = queue_filled.send(());
            publish_burst(&held, profile, WAITING_MESSAGE..=WAITING_MESSAGE).await;
        });
        let _ = burst_done.send(());
    });
    tokio::time::timeout(RECV_TIMEOUT, held_queue_full)
        .await
        .expect("the held burst fills the queue: each of those messages finds room")
        .expect("the burst thread reports");

    // The burst of the deployed session finds no room either. It returns:
    // honez waited its own wait for room, then dropped the waiting message.
    publish_burst(&shed, profile, 1..=WAITING_MESSAGE).await;

    assert!(
        matches!(
            burst_outcome.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ),
        "the publish of message {WAITING_MESSAGE} of the held burst waits for room while the \
         hold is on: it returned, or the burst thread failed"
    );
    drop(hold);

    tokio::time::timeout(RECV_TIMEOUT, burst_outcome)
        .await
        .expect("the held burst publishes once its link has room")
        .expect("the burst thread reports");
    for index in 1..=WAITING_MESSAGE {
        expect_burst_message(&held_messages, profile, index).await;
    }

    // The subscriber has the last message that filled the queue once the
    // link wrote its batch. The link puts each batch back in the queue before
    // it writes the next one, so the queue then has room for the message
    // after the burst, and the deployed session does not drop it.
    for index in 1..=QUEUE_BATCHES {
        expect_burst_message(&shed_messages, profile, index).await;
    }
    let after_the_burst = WAITING_MESSAGE + 1;
    publish_burst(&shed, profile, after_the_burst..=after_the_burst).await;
    expect_burst_message(&shed_messages, profile, after_the_burst).await;

    drop((subscriber, held_session, shed_session));
    drop(router);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_holds_a_sensor_data_burst_until_its_link_has_room() {
    a_session_holds_its_burst_until_its_link_has_room(DroppingProfile::SENSOR_DATA).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_holds_a_standard_burst_until_its_link_has_room() {
    a_session_holds_its_burst_until_its_link_has_room(DroppingProfile::STANDARD).await;
}
