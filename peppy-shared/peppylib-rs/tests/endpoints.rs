//! A node that offers several endpoints of one contract, over a real router:
//! what is served at one endpoint reaches the consumers of that endpoint alone,
//! and it ends when the endpoint is withdrawn.

use config::node::{NodeConfigParser, QoSProfile, TopicRetention, WriteAccess};
use config::write_access::{ContractEndpoint, ContractKey};
use futures::FutureExt;
use peppylib::PeppyError;
use peppylib::messaging::{
    ActionMessenger, CancelCause, ConcurrentAction, DEFAULT_FEEDBACK_BOUND, GoalContext,
    MessengerHandle, NonEmptyPayload, ProducerRef, SenderTarget, ServiceMessenger, ServiceTarget,
    TopicPublisher,
};
use peppylib::runtime::{
    BoundSetSubscription, CancellationToken, CommandSubscription, NodeRunner, Processor,
    StandaloneConfig, declare_endpoint_publisher, expose_at_endpoint, listen_at_endpoint,
    subscribe_bound_set, subscribe_commands,
};
use peppylib::testing::{EphemeralRouter, HarnessCore, STANDALONE_CORE_NODE};
use peppylib::types::Payload;
use peppylib::write_access::{DeviceEndpoint, EndpointGroup};
use std::assert_matches;
use std::collections::BTreeMap;
use std::time::Duration;

const SIMULATOR: &str = r#"{
    peppy_schema: "node/v1",
    manifest: {
        name: "simulation", tag: "v1", description: ["A simulator."],
        implements: [
            { name: "arm_link", tag: "v1", link_id: "left" },
            { name: "arm_link", tag: "v1", link_id: "right" },
            { name: "arm_link", tag: "v1", link_id: "arms", cardinality: "zero_or_more" },
        ],
    },
    interfaces: {
        topics: {
            emits: [
                { link_id: "left", name: "positions" },
                { link_id: "right", name: "positions" },
                { link_id: "arms", name: "positions" },
            ],
            consumes: [
                { link_id: "left", name: "setpoints" },
                { link_id: "right", name: "setpoints" },
                { link_id: "arms", name: "setpoints" },
            ],
        },
        services: { exposes: [
            { link_id: "left", name: "status" },
            { link_id: "right", name: "status" },
            { link_id: "arms", name: "status" },
        ] },
        actions: { exposes: [
            { link_id: "left", name: "home" },
            { link_id: "right", name: "home" },
            { link_id: "arms", name: "home" },
        ] },
    },
    execution: { language: "rust", run_cmd: ["simulation"] },
}"#;

const READER: &str = r#"{
    peppy_schema: "node/v1",
    manifest: {
        name: "reader", tag: "v1", description: ["A reader of arms."],
        depends_on: { contracts: [
            { name: "arm_link", tag: "v1", link_id: "arms", cardinality: "zero_or_more" },
        ] },
    },
    interfaces: { topics: { consumes: [{ link_id: "arms", name: "positions" }] } },
    execution: { language: "rust", run_cmd: ["reader"] },
}"#;

const SIMULATION: &str = "simulation_inst";
const TIMEOUT: Duration = Duration::from_secs(10);
/// A joining reader gets the last position of an arm at once.
const LATEST: TopicRetention = match TopicRetention::latest(1) {
    Ok(retention) => retention,
    Err(_) => panic!("1 is in range"),
};

fn arm_link() -> SenderTarget {
    SenderTarget::contract("arm_link", "v1").expect("a contract")
}

/// The address of the endpoint `name` of the simulator.
fn arm(name: &str) -> ProducerRef {
    ProducerRef::new(STANDALONE_CORE_NODE, SIMULATION).at(name.parse().expect("an endpoint"))
}

fn payload(text: &str) -> Payload {
    Payload::from(text.as_bytes().to_vec())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("text")
}

/// What the simulator serves at one endpoint. Its service answers with the name
/// of the endpoint.
struct Arm {
    endpoint: DeviceEndpoint,
    positions: TopicPublisher,
    setpoints: CommandSubscription,
    home: ConcurrentAction,
    serving: tokio::task::JoinHandle<()>,
}

impl Arm {
    async fn serve(node: &NodeRunner, endpoint: &DeviceEndpoint) -> Self {
        let positions =
            declare_endpoint_publisher(node, endpoint, "positions", QoSProfile::Reliable, LATEST)
                .await
                .expect("a publisher");
        let setpoints = subscribe_commands(node, endpoint, "setpoints", QoSProfile::Reliable)
            .await
            .expect("a subscription");
        let home = expose_at_endpoint(node, endpoint, "home", true)
            .await
            .expect("an action");
        let mut status = listen_at_endpoint(node, endpoint, "status")
            .await
            .expect("a service");
        let name = endpoint.name().to_string();
        let serving = tokio::spawn(async move {
            while let Some((_, responder)) = status.recv_next_request().await.expect("a request") {
                responder.respond(payload(&name)).await.expect("answered");
            }
        });
        Self {
            endpoint: endpoint.clone(),
            positions,
            setpoints,
            home,
            serving,
        }
    }

    async fn publish(&self, position: &str) {
        self.positions
            .publish(payload(position))
            .await
            .expect("published");
    }

    /// The next goal, accepted with the name of the endpoint.
    async fn next_goal(&mut self) -> GoalContext {
        let goal = self.home.recv_next_goal().await.expect("a goal");
        let name = self.endpoint.name().to_string();
        let goal = goal.expect("the action runs");
        goal.accept(payload(&name)).await.expect("accepted")
    }
}

struct Simulator {
    core: HarnessCore,
    session: MessengerHandle,
    _manifest: tempfile::TempDir,
}

impl Simulator {
    async fn start(router: &EphemeralRouter) -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        let manifest = directory.path().join("peppy.json5");
        std::fs::write(&manifest, SIMULATOR).expect("the manifest is written");
        let core = HarnessCore::start::<serde_json::Map<String, serde_json::Value>, _, _>(
            &manifest,
            StandaloneConfig::new()
                .with_messaging(router.host(), router.port())
                .with_instance_id(SIMULATION),
            &[],
            &[],
            async |_, _| Ok(()),
        )
        .await
        .expect("the node starts");
        Self {
            core,
            session: router.connect().await.expect("a session"),
            _manifest: directory,
        }
    }

    /// Opens the arm `grip` of `copy` and serves it.
    async fn attach(&self, copy: &str) -> (EndpointGroup, Arm) {
        let parts = BTreeMap::from([("arms".to_owned(), vec!["grip".to_owned()])]);
        let node = self.core.node_runner();
        let group = node.open_endpoints(Some(copy), &parts).expect("opened");
        let endpoint = group.endpoint("arms", "grip").expect("the arm");
        let arm = Arm::serve(node, &endpoint).await;
        group.offer().await.expect("offered");
        (group, arm)
    }

    async fn status(&self, of: &ProducerRef) -> Result<String, PeppyError> {
        let answer = ServiceMessenger::poll(
            &self.session,
            "cn-caller",
            "caller",
            arm_link(),
            "status",
            ServiceTarget::Producer(of),
            Payload::new(),
            TIMEOUT,
        )
        .await?;
        Ok(text(&answer.payload_bytes()))
    }
}

/// A node whose slot `arms` is bound to `arms`.
async fn reader_of(router: &EphemeralRouter, arms: &[&ProducerRef]) -> NodeRunner {
    let config = arms.iter().fold(
        StandaloneConfig::new()
            .with_messaging(router.host(), router.port())
            .with_instance_id("reader_inst"),
        |config, arm| config.with_bound_producer("arms", &arm.core_node, arm.link_target()),
    );
    let manifest = NodeConfigParser::from_content(READER).expect("the manifest parses");
    let processor = Processor::standalone_from_manifest(manifest, &config).expect("a processor");
    NodeRunner::in_harness(processor, CancellationToken::new())
        .await
        .expect("the node connects")
}

async fn positions_of(reader: &NodeRunner) -> BoundSetSubscription {
    subscribe_bound_set(
        reader,
        "arms",
        arm_link(),
        "positions",
        QoSProfile::Reliable,
        LATEST,
    )
    .await
    .expect("subscribed")
}

async fn next(positions: &mut BoundSetSubscription) -> (ProducerRef, String) {
    let (from, message) = tokio::time::timeout(TIMEOUT, positions.on_next_message())
        .await
        .expect("a message in time")
        .expect("the stream runs");
    (from, text(&message.payload_bytes()))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_consumer_tells_two_endpoints_of_one_instance_apart() {
    let router = EphemeralRouter::start().await.expect("a router");
    let simulator = Simulator::start(&router).await;
    let (_alpha_group, alpha) = simulator.attach("alpha").await;
    let (_beta_group, beta) = simulator.attach("beta").await;
    let (of_alpha, of_beta) = (arm("arms/alpha.grip"), arm("arms/beta.grip"));
    alpha.publish("alpha at 1").await;
    beta.publish("beta at 1").await;

    let reader = reader_of(&router, &[&of_alpha, &of_beta]).await;
    let mut positions = positions_of(&reader).await;
    let mut first = [next(&mut positions).await, next(&mut positions).await];
    first.sort();
    assert_eq!(
        first,
        [
            (of_alpha.clone(), "alpha at 1".to_owned()),
            (of_beta.clone(), "beta at 1".to_owned()),
        ]
    );
    beta.publish("beta at 2").await;
    assert_eq!(
        next(&mut positions).await,
        (of_beta, "beta at 2".to_owned())
    );
    alpha.publish("alpha at 2").await;
    assert_eq!(
        next(&mut positions).await,
        (of_alpha, "alpha at 2".to_owned())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_reaches_the_endpoint_that_it_names_alone() {
    let router = EphemeralRouter::start().await.expect("a router");
    let simulator = Simulator::start(&router).await;
    let node = simulator.core.node_runner();
    let mut left = Arm::serve(node, &node.device_endpoint("left").expect("a slot")).await;
    let mut right = Arm::serve(node, &node.device_endpoint("right").expect("a slot")).await;
    let (_group, mut grip) = simulator.attach("alpha").await;

    let names = ["left", "right", "arms/alpha.grip"];
    for (called, serves) in names.into_iter().zip([&mut left, &mut right, &mut grip]) {
        let address = arm(called);
        assert_eq!(simulator.status(&address).await.unwrap(), called);

        let send = ActionMessenger::send_goal(
            &simulator.session,
            "cn-caller",
            "caller",
            arm_link(),
            "home",
            Some(&address),
            Payload::new(),
            DEFAULT_FEEDBACK_BOUND,
            TIMEOUT,
        );
        let (sent, goal) = tokio::join!(send, serves.next_goal());
        let mut sent = sent.expect("sent");
        assert!(sent.goal_reply().is_accepted());
        goal.publish_feedback(NonEmptyPayload::try_new(payload(called)).expect("not empty"))
            .await
            .expect("published");
        let feedback = sent.on_next_feedback().await.expect("feedback");
        assert_eq!(text(&feedback.payload_bytes()), called);
        goal.complete(Payload::new()).await.expect("completed");
    }
    for idle in [&mut left, &mut right, &mut grip] {
        assert!(
            idle.home.recv_next_goal().now_or_never().is_none(),
            "a goal of another endpoint arrived"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_reaches_the_endpoint_that_its_writer_is_linked_to_alone() {
    let router = EphemeralRouter::start().await.expect("a router");
    let simulator = Simulator::start(&router).await;
    let (_alpha_group, mut alpha) = simulator.attach("alpha").await;
    let (_beta_group, mut beta) = simulator.attach("beta").await;
    for (called, takes) in [("alpha", &mut alpha), ("beta", &mut beta)] {
        let device = simulator
            .core
            .device(&simulator.session, &format!("arms/{called}.grip"))
            .expect("the arm");
        let writer = device
            .writer_as(&format!("driver_of_{called}"), WriteAccess::WhileLinked)
            .await
            .expect("a writer of another endpoint keeps nobody out");
        let publisher = writer
            .publisher("setpoints", QoSProfile::Reliable)
            .await
            .expect("a publisher");
        publisher.publish(payload(called)).await.expect("published");
        let (turn, command) = takes.setpoints.on_next_message().await.expect("a command");
        assert_eq!(text(&command.payload_bytes()), called);
        assert_eq!(turn.writer(), writer.identity());
    }
    for idle in [&mut alpha, &mut beta] {
        assert!(idle.setpoints.on_next_message().now_or_never().is_none());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_withdrawn_endpoint_serves_nothing_and_leaves_the_others_alone() {
    let router = EphemeralRouter::start().await.expect("a router");
    let simulator = Simulator::start(&router).await;
    let (alpha_group, mut alpha) = simulator.attach("alpha").await;
    let (_beta_group, beta) = simulator.attach("beta").await;
    let (of_alpha, of_beta) = (arm("arms/alpha.grip"), arm("arms/beta.grip"));
    alpha.publish("the last one before").await;
    beta.publish("beta at 1").await;
    assert_eq!(
        simulator.status(&of_alpha).await.unwrap(),
        "arms/alpha.grip"
    );

    let send = ActionMessenger::send_goal(
        &simulator.session,
        "cn-caller",
        "caller",
        arm_link(),
        "home",
        Some(&of_alpha),
        Payload::new(),
        DEFAULT_FEEDBACK_BOUND,
        TIMEOUT,
    );
    let (sent, goal) = tokio::join!(send, alpha.next_goal());
    let _sent = sent.expect("sent");
    let device = simulator
        .core
        .device(&simulator.session, "arms/alpha.grip")
        .expect("the arm");
    let _writer = device
        .writer_as("driver", WriteAccess::WhileLinked)
        .await
        .expect("linked");
    assert!(alpha.endpoint.writer().is_some());

    alpha_group.withdraw().await;
    assert_eq!(alpha.endpoint.writer(), None);
    assert_matches!(
        alpha.positions.publish(payload("too late")).await,
        Err(PeppyError::EndpointWithdrawn { endpoint })
            if endpoint == "`simulation_inst/arms/alpha.grip` (`arm_link:v1`)"
    );
    alpha.serving.await.expect("the stream of requests ended");
    assert!(alpha.setpoints.on_next_message().await.is_none());
    goal.cancel_signal().await;
    assert_eq!(goal.cancel_cause(), Some(CancelCause::EndpointWithdrawn));
    assert!(alpha.home.recv_next_goal().await.expect("ended").is_none());

    let (_group, again) = simulator.attach("alpha").await;
    let reader = reader_of(&router, &[&of_alpha, &of_beta]).await;
    let mut positions = positions_of(&reader).await;
    assert_eq!(
        next(&mut positions).await,
        (of_beta, "beta at 1".to_owned()),
        "the position before the withdrawal is gone"
    );
    again.publish("the first one after").await;
    assert_eq!(
        next(&mut positions).await,
        (of_alpha.clone(), "the first one after".to_owned())
    );
    assert_eq!(
        simulator.status(&of_alpha).await.unwrap(),
        "arms/alpha.grip"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_endpoint_works_from_its_first_reader_to_its_last() {
    let router = EphemeralRouter::start().await.expect("a router");
    let simulator = Simulator::start(&router).await;
    let waiting = simulator
        .core
        .reader_as("early", "arms/alpha.grip")
        .await
        .expect("a reader may come before the robot");
    let (alpha_group, alpha) = simulator.attach("alpha").await;
    let (_beta_group, beta) = simulator.attach("beta").await;
    let mut links = alpha.endpoint.watch_links();
    if !links.is_linked() {
        assert!(links.changed().await);
    }
    assert!(!beta.endpoint.is_linked(), "nobody reads the other robot");

    let second = simulator
        .core
        .reader_as("second", "arms/alpha.grip")
        .await
        .expect("linked");
    drop(waiting);
    drop(second);
    assert!(!links.changed().await);
    let _third = simulator
        .core
        .reader_as("third", "arms/alpha.grip")
        .await
        .expect("linked");
    assert!(links.changed().await);

    alpha_group.withdraw().await;
    assert!(!alpha.endpoint.is_linked());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writer_of_a_robot_that_left_has_its_turn_when_the_robot_is_back() {
    let router = EphemeralRouter::start().await.expect("a router");
    let simulator = Simulator::start(&router).await;
    let (group, first) = simulator.attach("alpha").await;
    let contract = ContractKey::new("arm_link", "v1");
    let endpoint = ContractEndpoint::at(arm("arms/alpha.grip"), contract).expect("an endpoint");
    let device = simulator
        .core
        .device(&simulator.session, "arms/alpha.grip")
        .expect("the arm");
    assert_eq!(device.endpoint(), &endpoint);
    let writer = device
        .writer_as("driver", WriteAccess::WhileLinked)
        .await
        .expect("linked");
    let before = first.endpoint.writer().expect("a writer");
    group.withdraw().await;

    let (_group, again) = simulator.attach("alpha").await;
    assert_eq!(first.endpoint.writer(), None);
    assert_eq!(again.endpoint.writer(), Some(before));
    drop(writer);
}

/// A node reads an endpoint from a text, and a text that names none gives its
/// reason through the error of the library.
#[test]
fn an_endpoint_is_read_from_a_text() {
    let address = |endpoint: &str| -> Result<ProducerRef, PeppyError> {
        Ok(ProducerRef::new(STANDALONE_CORE_NODE, SIMULATION).at(endpoint.parse()?))
    };

    let camera = address("cameras/alpha.head").expect("an endpoint");
    assert_eq!(
        camera.link_target(),
        format!("{SIMULATION}/cameras/alpha.head")
    );
    assert_matches!(address("cameras/"), Err(PeppyError::Parsing(_)));
}
