//! A contract whose consumers command its implementer, over a real router: the
//! device, its writers and a reader each run in a session of their own.

use config::node::{NodeConfigParser, QoSProfile, WriteAccess};
use config::write_access::{ContractEndpoint, ContractKey, WriterRef};
use futures::FutureExt;
use peppylib::PeppyError;
use peppylib::messaging::{MessengerHandle, ProducerRef};
use peppylib::runtime::{
    CancellationToken, CommandSubscription, NodeRunner, Processor, StandaloneConfig,
    declare_granted_publisher, declare_linked_publisher, subscribe_commands, subscribe_written,
};
use peppylib::testing::{
    EphemeralRouter, HarnessCore, HarnessDevice, MockTurns, STANDALONE_CORE_NODE,
};
use peppylib::types::Payload;
use std::sync::Arc;

const TOPIC: &str = "drive_setpoints";
const MOCK_CORE: &str = "mock-core";

const DEVICE: &str = r#"{
    peppy_schema: "node/v1",
    manifest: {
        name: "backbone", tag: "v1", description: ["A base."],
        implements: [{ name: "drive_link", tag: "v1", link_id: "drive_link" }],
    },
    interfaces: { topics: { consumes: [{ link_id: "drive_link", name: "drive_setpoints" }] } },
    execution: { language: "rust", run_cmd: ["backbone"] },
}"#;

fn consumer(section: &str, write_access: &str) -> String {
    format!(
        r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "consumer", tag: "v1", description: ["A consumer."],
                depends_on: {{ contracts: [{{
                    name: "drive_link", tag: "v1", link_id: "base", cardinality: "zero_or_more"
                    {write_access}
                }}] }},
            }},
            interfaces: {{ topics: {{ {section}: [{{ link_id: "base", name: "drive_setpoints" }}] }} }},
            execution: {{ language: "rust", run_cmd: ["consumer"] }},
        }}"#
    )
}

fn drive_link() -> ContractKey {
    ContractKey::new("drive_link", "v1")
}

fn base_1() -> ProducerRef {
    ProducerRef::new(MOCK_CORE, "base_1").at("drive_link".parse().expect("an endpoint"))
}

fn text(message: &peppylib::Message) -> String {
    String::from_utf8(message.payload_bytes().into_owned()).expect("text")
}

fn payload(text: &str) -> Payload {
    Payload::from(text.as_bytes().to_vec())
}

struct Node {
    runner: Arc<NodeRunner>,
    identity: ProducerRef,
}

impl Node {
    async fn start(
        router: &EphemeralRouter,
        manifest: &str,
        instance_id: &str,
        bound: &[&ContractEndpoint],
    ) -> Self {
        let mut config = StandaloneConfig::new()
            .with_messaging(router.host(), router.port())
            .with_instance_id(instance_id);
        for endpoint in bound {
            config = config.with_bound_producer(
                "base",
                endpoint.device().core_node.as_str(),
                endpoint.device().link_target(),
            );
        }
        let manifest = NodeConfigParser::from_content(manifest).expect("the manifest parses");
        let processor =
            Processor::standalone_from_manifest(manifest, &config).expect("a processor");
        Self {
            runner: Arc::new(
                NodeRunner::in_harness(processor, CancellationToken::new())
                    .await
                    .expect("the node connects"),
            ),
            identity: ProducerRef::new(STANDALONE_CORE_NODE, instance_id),
        }
    }
}

/// A device whose setup subscribes to its commands and takes the writers that
/// `admit` takes.
struct Backbone {
    core: HarnessCore,
    device: HarnessDevice,
    commands: CommandSubscription,
    _manifest: tempfile::TempDir,
}

impl Backbone {
    async fn start(
        router: &EphemeralRouter,
        session: &MessengerHandle,
        admit: fn(&WriterRef) -> Result<(), String>,
    ) -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        let manifest = directory.path().join("peppy.json5");
        std::fs::write(&manifest, DEVICE).expect("the manifest is written");
        let (subscribed, commands) = tokio::sync::oneshot::channel();
        let core = HarnessCore::start::<serde_json::Map<String, serde_json::Value>, _, _>(
            &manifest,
            StandaloneConfig::new()
                .with_messaging(router.host(), router.port())
                .with_instance_id("backbone_inst"),
            &[],
            &[],
            async move |_, node| {
                let endpoint = node.device_endpoint("drive_link")?;
                endpoint.admit_writers(move |writer, _| admit(writer));
                let commands =
                    subscribe_commands(&node, &endpoint, TOPIC, QoSProfile::Reliable).await?;
                let _ = subscribed.send(commands);
                Ok(())
            },
        )
        .await
        .expect("the node starts");
        let device = core.device(session, "drive_link").expect("a slot");
        Self {
            core,
            device,
            commands: commands.await.expect("the setup subscribed"),
            _manifest: directory,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_takes_the_commands_of_one_writer_at_a_time() {
    let router = EphemeralRouter::start().await.expect("a router");
    let session = router.connect().await.expect("a session");
    let Backbone {
        core,
        device,
        mut commands,
        _manifest,
    } = Backbone::start(&router, &session, |_| Ok(())).await;

    let mut writers = Vec::new();
    for name in ["headset", "console"] {
        let writer = device
            .writer_as(name, WriteAccess::OnDemand)
            .await
            .expect("linked");
        let publisher = writer
            .publisher(TOPIC, QoSProfile::Reliable)
            .await
            .expect("a publisher");
        writers.push((writer, publisher));
    }
    let [(headset, headset_commands), (console, console_commands)] =
        <[_; 2]>::try_from(writers).expect("two writers");

    let grant = headset.acquire().await.expect("granted");
    assert_eq!(device.turn(), Some(grant.turn()));
    match console.acquire().await {
        Err(PeppyError::WriteAccessHeld { holder, .. }) => assert_eq!(&*holder, headset.identity()),
        other => panic!("not held: {other:?}"),
    }
    console_commands.publish(payload("no turn")).await.unwrap();
    let old = grant.turn();
    headset_commands
        .publish_in_turn(old, payload("forward"))
        .await
        .unwrap();
    let (turn, command) = commands.on_next_message().await.expect("a command");
    assert_eq!(text(&command), "forward");
    assert_eq!(turn.writer(), headset.identity());
    assert!(turn.try_apply().is_some());

    grant.release().await;
    assert!(!turn.is_active());
    assert_eq!(device.writer(), None);
    let grant = console.acquire().await.expect("granted");
    headset_commands
        .publish_in_turn(old, payload("a late command"))
        .await
        .unwrap();
    console_commands
        .publish_in_turn(grant.turn(), payload("stop"))
        .await
        .unwrap();
    let (turn, command) = commands.on_next_message().await.expect("a command");
    assert_eq!(text(&command), "stop");
    assert_eq!(turn.writer(), console.identity());
    core.shutdown().await.expect("a clean end");
}

#[tokio::test]
async fn a_mocked_turn_ends_as_a_turn_of_a_daemon_does() {
    let turns = MockTurns::default();
    let first = turns.start("first").await;
    assert!(first.is_active());
    assert_eq!(first.writer().instance.instance_id, "first");

    let permit = first.try_apply().expect("active");
    let mut handover = Box::pin(turns.start("second"));
    assert!(handover.as_mut().now_or_never().is_none());
    drop(permit);
    let second = handover.await;
    assert!(!first.is_active());
    assert!(first.try_apply().is_none());
    assert!(second.id() > first.id());

    turns.end().await;
    assert!(!second.is_active());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_refuses_a_writer_with_its_own_reason() {
    let router = EphemeralRouter::start().await.expect("a router");
    let session = router.connect().await.expect("a session");
    let Backbone { core, device, .. } = Backbone::start(&router, &session, |writer| {
        match writer.instance.instance_id.as_str() {
            "headset" => Ok(()),
            other => Err(format!("this base does not take `{other}`")),
        }
    })
    .await;
    device
        .writer_as("headset", WriteAccess::OnDemand)
        .await
        .expect("taken");
    let error = device
        .writer_as("console", WriteAccess::OnDemand)
        .await
        .expect_err("refused")
        .to_string();
    assert!(
        error.contains("this base does not take `console`"),
        "{error}"
    );
    core.shutdown().await.expect("a clean end");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mocked_writer_that_starts_again_is_another_writer() {
    let router = EphemeralRouter::start().await.expect("a router");
    let session = router.connect().await.expect("a session");
    let mock = HarnessDevice::mock(&session, &base_1(), drive_link())
        .await
        .expect("a device");
    let start = async |instance_id| {
        mock.writer_as(instance_id, WriteAccess::OnDemand)
            .await
            .expect("linked")
    };
    let console = start("console").await;

    let mut headset = start("headset").await;
    for crashes in [false, true] {
        let first = headset.acquire().await.expect("granted").turn();
        let ended = headset.identity().clone();
        if crashes {
            headset.crash();
        } else {
            headset.stop().await.expect("unlinked");
        }

        headset = start("headset").await;
        assert_ne!(headset.identity(), &ended);
        let grant = headset.acquire().await.expect("a turn of its own");
        assert!(grant.turn() > first);
        match console.acquire().await {
            Err(PeppyError::WriteAccessHeld { holder, .. }) => {
                assert_eq!(&*holder, headset.identity());
            }
            other => panic!("not held: {other:?}"),
        }
        grant.release().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_on_demand_node_writes_under_its_grant_until_it_ends() {
    let router = EphemeralRouter::start().await.expect("a router");
    let session = router.connect().await.expect("a session");
    let mock = HarnessDevice::mock(&session, &base_1(), drive_link())
        .await
        .expect("a device");
    let mut commands = mock.commands(TOPIC, QoSProfile::Reliable).await.unwrap();
    let node = Node::start(
        &router,
        &consumer("emits", r#", write_access: "on_demand""#),
        "commander",
        &[mock.endpoint()],
    )
    .await;
    mock.link(&node.identity, "base", WriteAccess::OnDemand)
        .await
        .expect("linked");
    let publisher =
        declare_granted_publisher(&node.runner, "base", TOPIC, QoSProfile::Reliable).unwrap();
    let writer = node
        .runner
        .endpoint_writer("base", mock.endpoint().device())
        .await
        .expect("a bound device");
    assert_eq!(mock.writer(), None);

    let grant = writer.acquire().await.expect("granted");
    assert_eq!(mock.writer().expect("a writer").instance, node.identity);
    // The first publish of a session can leave before the mesh routes it, so
    // the node repeats its command as a stream of commands does.
    let command = loop {
        publisher.publish(&grant, payload("forward")).await.unwrap();
        tokio::select! {
            command = commands.on_next_message() => break command,
            () = tokio::task::yield_now() => {}
        }
    };
    assert_eq!(text(&command.expect("a command").1), "forward");

    mock.free().await;
    grant.ended().await;
    match publisher.publish(&grant, payload("late")).await {
        Err(PeppyError::NoWriteAccess { endpoint }) => {
            assert_eq!(endpoint, "`base_1/drive_link` (`drive_link:v1`)");
        }
        other => panic!("published: {other:?}"),
    }

    let grant = writer.acquire().await.expect("granted again");
    grant.release().await;
    assert_eq!(mock.writer(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_linked_node_may_write_from_its_first_message_on() {
    let router = EphemeralRouter::start().await.expect("a router");
    let session = router.connect().await.expect("a session");
    let mock = HarnessDevice::mock(&session, &base_1(), drive_link())
        .await
        .expect("a device");
    let device = mock.endpoint().device();
    let mut commands = mock.commands(TOPIC, QoSProfile::Reliable).await.unwrap();
    mock.link(
        &ProducerRef::new(STANDALONE_CORE_NODE, "navigator"),
        "base",
        WriteAccess::WhileLinked,
    )
    .await
    .expect("linked");
    let node = Node::start(
        &router,
        &consumer("emits", ""),
        "navigator",
        &[mock.endpoint()],
    )
    .await;
    let publisher =
        declare_linked_publisher(&node.runner, "base", TOPIC, QoSProfile::Reliable).unwrap();

    publisher
        .publish(device, payload("forward"))
        .await
        .expect("the link has its turn");
    let (_, command) = commands.on_next_message().await.expect("a command");
    assert_eq!(text(&command), "forward");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_while_linked_node_writes_for_as_long_as_its_link() {
    let router = EphemeralRouter::start().await.expect("a router");
    let session = router.connect().await.expect("a session");
    let mock = HarnessDevice::mock(&session, &base_1(), drive_link())
        .await
        .expect("a device");
    let mut commands = mock.commands(TOPIC, QoSProfile::Reliable).await.unwrap();
    let node = Node::start(
        &router,
        &consumer("emits", ""),
        "navigator",
        &[mock.endpoint()],
    )
    .await;
    let device = mock.endpoint().device();
    let publisher =
        declare_linked_publisher(&node.runner, "base", TOPIC, QoSProfile::Reliable).unwrap();
    match publisher.publish(device, payload("too early")).await {
        Err(PeppyError::NoWriteAccess { .. }) => {}
        other => panic!("published: {other:?}"),
    }

    mock.link(&node.identity, "base", WriteAccess::WhileLinked)
        .await
        .expect("linked");
    let writer = node.runner.endpoint_writer("base", device).await.unwrap();
    assert!(writer.wait_linked().await);
    let command = loop {
        publisher.publish(device, payload("forward")).await.unwrap();
        tokio::select! {
            command = commands.on_next_message() => break command,
            () = tokio::task::yield_now() => {}
        }
    };
    assert_eq!(text(&command.expect("a command").1), "forward");

    let other = ProducerRef::new(MOCK_CORE, "other").with_endpoint(device.endpoint.clone());
    match publisher.publish(&other, payload("astray")).await {
        Err(PeppyError::NoWriteAccess { .. } | PeppyError::TargetNotBound { .. }) => {}
        published => panic!("published: {published:?}"),
    }

    let mut unlinked = Box::pin(writer.wait_unlinked());
    assert!(unlinked.as_mut().now_or_never().is_none(), "still linked");
    mock.free().await;
    assert!(unlinked.await);
    match publisher.publish(device, payload("too late")).await {
        Err(PeppyError::NoWriteAccess { .. }) => {}
        published => panic!("published: {published:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writer_that_the_daemon_was_not_asked_about_yet_did_not_lose_its_link() {
    let router = EphemeralRouter::start().await.expect("a router");
    let session = router.connect().await.expect("a session");
    let mock = HarnessDevice::mock(&session, &base_1(), drive_link())
        .await
        .expect("a device");
    let node = Node::start(
        &router,
        &consumer("emits", ""),
        "navigator",
        &[mock.endpoint()],
    )
    .await;
    let device = mock.endpoint().device();
    mock.link(&node.identity, "base", WriteAccess::WhileLinked)
        .await
        .expect("linked");

    let writer = node.runner.endpoint_writer("base", device).await.unwrap();
    let mut unlinked = Box::pin(writer.wait_unlinked());
    assert!(unlinked.as_mut().now_or_never().is_none(), "not asked yet");
    assert!(writer.wait_linked().await);
    assert!(unlinked.as_mut().now_or_never().is_none(), "linked");
    mock.free().await;
    assert!(unlinked.await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_sees_the_commands_that_the_device_takes_and_who_sends_them() {
    let router = EphemeralRouter::start().await.expect("a router");
    let session = router.connect().await.expect("a session");
    let mock = HarnessDevice::mock(&session, &base_1(), drive_link())
        .await
        .expect("a device");
    let _device_reads = mock.commands(TOPIC, QoSProfile::Reliable).await.unwrap();
    let node = Node::start(
        &router,
        &consumer("consumes", ""),
        "monitor",
        &[mock.endpoint()],
    )
    .await;
    let device = mock.endpoint().device();
    let mut read = subscribe_written(&node.runner, "base", TOPIC, QoSProfile::Reliable)
        .await
        .expect("subscribed");
    let mut watch = node
        .runner
        .watch_writer("base", device)
        .await
        .expect("known");
    assert_eq!(watch.writer(), None);

    let writer = mock
        .writer_as("headset", WriteAccess::OnDemand)
        .await
        .expect("linked");
    let publisher = writer.publisher(TOPIC, QoSProfile::Reliable).await.unwrap();
    publisher.publish(payload("no turn")).await.unwrap();
    let grant = writer.acquire().await.expect("granted");
    assert_eq!(watch.changed().await.as_ref(), Some(writer.identity()));

    let command = loop {
        publisher
            .publish_in_turn(grant.turn(), payload("forward"))
            .await
            .unwrap();
        tokio::select! {
            command = read.on_next_message() => break command,
            () = tokio::task::yield_now() => {}
        }
    };
    let (from, command) = command.expect("a command");
    assert_eq!(&from, device);
    assert_eq!(command.instance_id(), "headset");
    assert_eq!(text(&command), "forward");

    grant.release().await;
    assert_eq!(watch.changed().await, None);
}
