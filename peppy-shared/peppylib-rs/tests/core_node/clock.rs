use std::time::Duration;

use config::node::{QoSProfile, TopicRetention};
use config::runtime::{
    ClockBinding, ClockDomainId, ClockIncarnation, CoreNodeName, Name, ProducerRef,
};
use core_node_api::encoding::{ClockResponse, ClockTick};
use core_node_api::{ServiceId, TopicId, names};
use futures::FutureExt;
use peppylib::clock;
use peppylib::messaging::{MessengerHandle, SenderTarget, TopicBuffer, TopicMessenger};
use peppylib::testing::EphemeralRouter;
use tempfile::TempDir;

use super::common::{
    CORE_NODE, SERVER_INSTANCE, listen_as_core_node, publish_once, start_router_and_runner,
    start_router_and_runner_with_clock, test_node_target, wait_for_topic_subscriber,
    wait_until_reachable,
};

/// Spins up a single-shot `clock` service listener that returns `response`
/// verbatim. The handler decodes the inbound `ClockRequest` to assert wire
/// shape, even though it ignores the value.
async fn spawn_clock_stub_listener(server: MessengerHandle, response: ClockResponse) {
    let mut endpoint = listen_as_core_node(&server, ServiceId::Clock).await;

    tokio::spawn(async move {
        endpoint
            .handle_next_request(async |request| {
                let payload = request.message().payload();
                let _inbound = core_node_api::encoding::ClockRequest::decode(payload.as_ref())
                    .expect("decode ClockRequest");
                Ok(response.encode().expect("encode ClockResponse"))
            })
            .await
            .expect("handle_next_request should succeed");
    });
}

async fn setup_synchronize_stub(
    response: ClockResponse,
) -> (EphemeralRouter, TempDir, peppylib::runtime::NodeRunner) {
    let (router, temp_dir, node_runner, server) = start_router_and_runner().await;
    spawn_clock_stub_listener(server, response).await;
    wait_until_reachable(node_runner.messenger(), ServiceId::Clock.name()).await;
    (router, temp_dir, node_runner)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn synchronize_returns_typed_clock_sync() {
    // Canned t1/t2 are far smaller than the live `t0` from SystemTime::now(),
    // so the local clock leads the server and the offset must come out negative.
    let response = ClockResponse::new(0, 2_000_000_000_000, 2_000_000_000_005);

    let (_router, _temp_dir, node_runner) =
        Box::pin(setup_synchronize_stub(response.clone())).await;

    let sync = clock::synchronize(&node_runner, Some(Duration::from_secs(3)))
        .await
        .expect("synchronize should succeed");

    assert_eq!(sync.raw.server_recv_time, 2_000_000_000_000);
    assert_eq!(sync.raw.server_send_time, 2_000_000_000_005);
    assert!(
        sync.offset_ns < 0,
        "expected local clock to lead canned server time, got offset {} ns",
        sync.offset_ns,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_clock_yields_typed_ticks() {
    let (_router, _temp_dir, node_runner, server) = start_router_and_runner().await;

    // Subscribe via the high-level helper *before* publishing. Otherwise the
    // first tick can land before honez discovery routes the subscription, and
    // the test races against propagation. With the subscription up first, any
    // tick published after the await point is delivered.
    let mut sub = clock::subscribe(&node_runner, TopicBuffer::Backpressure)
        .await
        .expect("subscribe_clock should succeed");

    // Deterministically wait until the publisher's session sees the subscription
    // (peer-mode discovery is not instantaneous) instead of guessing a fixed
    // settle delay, so the emit below cannot be dropped before routing.
    wait_for_topic_subscriber(
        &server,
        CORE_NODE,
        SERVER_INSTANCE,
        test_node_target(CORE_NODE),
        TopicId::Clock.name(),
    )
    .await;

    let canned = ClockTick::new(1_700_000_000_123_456_789);
    publish_once(
        &server,
        CORE_NODE,
        SERVER_INSTANCE,
        test_node_target(CORE_NODE),
        TopicId::Clock.name(),
        QoSProfile::SensorData,
        canned.encode().expect("encode tick"),
    )
    .await
    .expect("emit should succeed");

    let tick = tokio::time::timeout(Duration::from_secs(2), sub.on_next_tick())
        .await
        .expect("tick should arrive within 2 s")
        .expect("on_next_tick should not error")
        .expect("subscription should not have closed");

    assert_eq!(tick, canned);
}

/// The instance a domain declaration names as its publisher.
const SOURCE_INSTANCE: &str = "sim_inst";

/// A domain on this test's machine, at the given lifetime.
fn domain(incarnation: u64) -> ClockDomainId {
    ClockDomainId::new(
        Name::new("robot").expect("valid name"),
        CoreNodeName::new(CORE_NODE).expect("valid core node name"),
        ClockIncarnation::try_from(incarnation).expect("non-zero"),
    )
}

fn source_ref() -> ProducerRef {
    ProducerRef::new(CORE_NODE, SOURCE_INSTANCE)
}

/// Publishes one tick on `domain`'s stream as the instance that supplies it,
/// once a subscriber for that exact stream is routed. Reports whether one was.
async fn publish_domain_tick(
    observer: &MessengerHandle,
    domain: &ClockDomainId,
    time_ns: u64,
) -> bool {
    let link_id = domain.link_id();
    let target =
        SenderTarget::node(domain.core_node.as_str(), names::CORE_NODE_TAG).expect("valid target");
    let routed = TopicMessenger::wait_for_subscriber_with_link_id(
        observer,
        CORE_NODE,
        SOURCE_INSTANCE,
        target.clone(),
        Some(&link_id),
        TopicId::Clock.name(),
        Duration::from_secs(2),
    )
    .await
    .expect("waiting for a subscriber is not an error");
    let publisher = TopicMessenger::declare_publisher(
        observer,
        CORE_NODE,
        SOURCE_INSTANCE,
        target,
        Some(&link_id),
        TopicId::Clock.name(),
        QoSProfile::SensorData,
        TopicRetention::LiveOnly,
    )
    .await
    .expect("declare the domain's publisher");
    publisher
        .publish(ClockTick::new(time_ns).encode().expect("encode tick"))
        .await
        .expect("publish the tick");
    routed
}

/// How long a test waits for the instance's clock to read a tick it published:
/// the bound prices the failure path, never the happy path.
const DELIVERY: Duration = Duration::from_secs(5);

/// The next step of `steps`, which the ticks read so far make due.
async fn next_step(steps: &mut clock::Steps) -> clock::Step {
    tokio::time::timeout(DELIVERY, steps.next_step())
        .await
        .expect("the ticks read so far make the step due")
}

/// Publishes the tick `time_ns` as the domain's source and waits until
/// `clock` has read it.
async fn publish_and_read(observer: &MessengerHandle, clock: &mut clock::PeppyClock, time_ns: u64) {
    assert!(
        publish_domain_tick(observer, &domain(1), time_ns).await,
        "the consumer's subscription must be routed before the tick goes out"
    );
    let read = tokio::time::timeout(DELIVERY, clock.next_tick())
        .await
        .expect("the consumer reads the tick");
    assert_eq!(read, time_ns);
}

/// A consumer reads the instants its domain's publisher supplies, and reads
/// nothing before the first one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_reads_the_ticks_of_its_domain() {
    const SIM_NS: u64 = 42_000_000_000;
    let (_router, _dir, runner, observer) =
        start_router_and_runner_with_clock(ClockBinding::consumer(domain(1), source_ref())).await;

    let clock = clock::for_node(&runner).await.expect("build the clock");
    assert!(
        clock.now_ns().is_err(),
        "a domain that has not ticked is not ready"
    );

    assert!(
        publish_domain_tick(&observer, &domain(1), SIM_NS).await,
        "the consumer's subscription must be routed before the tick goes out"
    );

    tokio::time::timeout(DELIVERY, clock.started())
        .await
        .expect("the first tick starts the consumer's clock");
    assert_eq!(
        clock.now_ns().expect("started"),
        SIM_NS,
        "the consumer reads the instant its publisher supplied"
    );
}

/// A publisher that restarts and resets its time does not strand the waits
/// of its consumers: the reset is a step back that passes no time, and the
/// time the restarted publisher passes counts on from there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumers_waits_resume_across_a_publisher_that_restarts_and_resets_its_time() {
    const SECOND_NS: u64 = 1_000_000_000;
    const BEFORE_RESTART_NS: u64 = 100 * SECOND_NS;
    const AFTER_RESTART_NS: u64 = SECOND_NS;
    let (router, _dir, runner, observer) =
        start_router_and_runner_with_clock(ClockBinding::consumer(domain(1), source_ref())).await;
    let mut clock = clock::for_node(&runner).await.expect("build the clock");

    publish_and_read(&observer, &mut clock, BEFORE_RESTART_NS).await;
    let start = clock.monotonic();
    let deadline = start + Duration::from_secs(3);
    let mut steps = clock
        .steps(Duration::from_secs(1))
        .expect("a period longer than zero");
    publish_and_read(&observer, &mut clock, BEFORE_RESTART_NS + SECOND_NS).await;
    assert_eq!(
        next_step(&mut steps).await.at,
        start + Duration::from_secs(1)
    );

    // The publisher's session ends; its restart publishes from a reset time.
    drop(observer);
    let restarted = router
        .connect()
        .await
        .expect("the restarted publisher's session");
    publish_and_read(&restarted, &mut clock, AFTER_RESTART_NS).await;
    assert_eq!(clock.steps_back(), 1);
    assert_eq!(clock.monotonic(), start + Duration::from_secs(1));

    publish_and_read(&restarted, &mut clock, AFTER_RESTART_NS + SECOND_NS).await;
    assert_eq!(
        next_step(&mut steps).await,
        clock::Step {
            at: start + Duration::from_secs(2),
            late: Duration::ZERO,
        }
    );
    let sleeper = clock.clone();
    let mut sleep = Box::pin(sleeper.sleep_until(deadline));
    assert!(
        (&mut sleep).now_or_never().is_none(),
        "two of the three seconds have passed"
    );
    publish_and_read(&restarted, &mut clock, AFTER_RESTART_NS + 2 * SECOND_NS).await;
    tokio::time::timeout(DELIVERY, sleep)
        .await
        .expect("the third second passed after the restart");
    assert_eq!(next_step(&mut steps).await.at, deadline);
}

/// Reusing a domain name mints a new lifetime, and a consumer left on the old
/// one reads nothing from it: the replacement's ticks address a stream the old
/// consumer never subscribed to. This is what stops a replacement from
/// silently rebinding the consumers of the domain it replaces.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_of_an_earlier_lifetime_reads_nothing_from_the_replacement() {
    let (_router, _dir, runner, observer) =
        start_router_and_runner_with_clock(ClockBinding::consumer(domain(1), source_ref())).await;

    let clock = clock::for_node(&runner).await.expect("build the clock");

    // The replacement publishes under the same name on the same machine.
    publish_domain_tick(&observer, &domain(2), 99_000_000_000).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(
        clock.now_ns().is_err(),
        "a replacement's ticks must not reach a consumer of the earlier lifetime"
    );
}

/// The instance a domain names supplies its time: it reads back what it
/// committed before anything returns through the transport, its own waits
/// resolve as it commits, and its domain carries that same instant to
/// whoever reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publisher_reads_its_committed_time_and_its_domain_carries_it() {
    const SIM_NS: u64 = 7_000_000_000;
    let (_router, _dir, runner, _observer) =
        start_router_and_runner_with_clock(ClockBinding::publisher(domain(1))).await;

    let publisher = clock::ClockPublisher::for_node(&runner)
        .await
        .expect("asking is not an error")
        .expect("the binding names this instance the publisher");
    assert_eq!(publisher.domain(), &domain(1));

    let mut reader = clock::for_node(&runner).await.expect("build the clock");
    assert!(
        reader.now_ns().is_err(),
        "a publisher that has committed nothing is not ready"
    );
    let mut started = Box::pin(reader.started());
    assert!((&mut started).now_or_never().is_none());

    // Its own subscription, which must see exactly what it sends.
    let mut ticks = clock::subscribe(&runner, TopicBuffer::Backpressure)
        .await
        .expect("subscribe");

    publisher
        .publish(SIM_NS)
        .await
        .expect("publish the instant");

    started
        .now_or_never()
        .expect("the commit starts the publisher's own clock");
    assert_eq!(
        reader.now_ns().expect("the committed instant reads back"),
        SIM_NS,
        "a source reads its own clock without waiting for a transport echo"
    );
    assert_eq!(reader.next_tick().now_or_never(), Some(SIM_NS));

    let tick = tokio::time::timeout(Duration::from_secs(5), ticks.on_next_tick())
        .await
        .expect("a tick arrives within 5 s")
        .expect("on_next_tick should not error")
        .expect("the subscription stays open");
    assert_eq!(tick.time(), SIM_NS);
}

/// An instance whose deployment named it no domain gets no publisher, and with
/// it no way to drive anyone's time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_named_no_domain_cannot_publish() {
    let (_router, _temp_dir, node_runner, _server) = start_router_and_runner().await;

    let publisher = clock::ClockPublisher::for_node(&node_runner)
        .await
        .expect("asking is not an error");
    assert!(
        publisher.is_none(),
        "a wall-time instance must get no publisher"
    );
}

/// A consumer is bound to a domain, not granted authority over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_cannot_publish_its_domain() {
    let (_router, _dir, runner, _observer) =
        start_router_and_runner_with_clock(ClockBinding::consumer(domain(1), source_ref())).await;

    let publisher = clock::ClockPublisher::for_node(&runner)
        .await
        .expect("asking is not an error");
    assert!(
        publisher.is_none(),
        "binding to a domain grants no authority to supply it"
    );
}

/// A wall-time instance reads its daemon's ticks and nobody else's. A domain
/// hosted on the same machine publishes on the same topic and target, under
/// its own `link_id`, and a wall subscription pinned to the daemon's reserved
/// segment neither routes to it nor carries its instants.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wall_subscription_reads_only_its_daemons_ticks() {
    const WALL_NS: u64 = 1_700_000_000_123_456_789;
    const DOMAIN_NS: u64 = 42_000_000_000;
    let (_router, _dir, runner, observer) =
        start_router_and_runner_with_clock(ClockBinding::Wall).await;

    let mut ticks = clock::subscribe(&runner, TopicBuffer::Backpressure)
        .await
        .expect("subscribe");

    assert!(
        !publish_domain_tick(&observer, &domain(1), DOMAIN_NS).await,
        "a wall subscription must not route to a domain's stream"
    );

    wait_for_topic_subscriber(
        &observer,
        CORE_NODE,
        SERVER_INSTANCE,
        test_node_target(CORE_NODE),
        TopicId::Clock.name(),
    )
    .await;
    publish_once(
        &observer,
        CORE_NODE,
        SERVER_INSTANCE,
        test_node_target(CORE_NODE),
        TopicId::Clock.name(),
        QoSProfile::SensorData,
        ClockTick::new(WALL_NS).encode().expect("encode tick"),
    )
    .await
    .expect("publish the wall tick");

    // The domain's tick went out first, so a subscription that matched its
    // stream would deliver it before the wall tick published here.
    let tick = tokio::time::timeout(Duration::from_secs(5), ticks.on_next_tick())
        .await
        .expect("a tick arrives within 5 s")
        .expect("on_next_tick should not error")
        .expect("the subscription stays open");
    assert_eq!(
        tick.time(),
        WALL_NS,
        "a wall subscription read a simulated domain's instant"
    );
}
