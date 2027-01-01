//! Launches and joins whose links name the cameras that one simulator offers
//! for each robot. The simulator is a test that offers what it is told to, so
//! each step knows what the daemon knows.

use super::copies::{execute, fleet_launch, participant_request, robot_goal};
use super::*;
use config::node::Cardinality;
use core_node_api::encoding::{
    EndpointOfferRequest, OfferedSlot, StackListRequest, StackRemoveGoal,
};
use core_node_api::{InstanceState, SerializedInstance, SerializedNodeGraph};
use peppylib::core_node::transport::poll;
use peppylib::messaging::BoundSetState;
use peppylib::services::binding_update::BindingSlotChannel;

const CAMERA_LINK: &str = r#"{
    peppy_schema: "contract/v1",
    manifest: { name: "camera_link", tag: "v1", description: ["The frames of a camera."] },
    interfaces: { topics: { emits: [{
        name: "frames", description: "A test topic.", qos_profile: "sensor_data",
        message_format: { count: "u32" },
    }] } },
}"#;
const SIMULATOR: &str = "simulator";
const SIMULATOR_ID: &str = "sim_inst";
const RECORDER: &str = "recorder";
const RECORDER_ID: &str = "recorder_inst";
const RELAY: &str = "relay";

/// A stack of a simulator that offers cameras at `cams`, a recorder that reads
/// any number of them, and a `robot` axis:
///
/// - `real` runs a relay of its `chest` camera and adds that camera to the
///   recorder.
/// - `wrong_link` runs a relay of a `nose` camera.
/// - `wrong_member` runs a relay of its `chest` camera and adds a `nose` one to
///   the recorder.
///
/// `recorded` is what the recorder reads from the launch on.
fn fleet_with_a_simulator(
    started: &StartedCoreNode,
    recorded: &str,
) -> (tempfile::TempDir, PathBuf) {
    let directory = tempdir().unwrap();
    let reader = |name: &str, slot: &str, cardinality: Cardinality| {
        let depends_on = format!(
            r#"{{ contracts: [{{
                name: "camera_link", tag: "v1", link_id: "{slot}", cardinality: "{cardinality}",
            }}] }}"#
        );
        let interfaces =
            format!(r#"{{ topics: {{ consumes: [{{ link_id: "{slot}", name: "frames" }}] }} }}"#);
        let options = NodeConfigOptions {
            run_cmd: &["sleep", "300"],
            depends_on: &depends_on,
            interfaces: &interfaces,
            ..Default::default()
        };
        write_node_config_with_options(directory.path(), name, "v1", options)
    };
    let recorder = reader(RECORDER, "cameras", Cardinality::ZeroOrMore);
    let relay = reader(RELAY, "camera", Cardinality::One);
    let simulator = write_node_config_with_options(
        directory.path(),
        SIMULATOR,
        "v1",
        NodeConfigOptions {
            run_cmd: &["sleep", "300"],
            implements: r#"[{
                name: "camera_link", tag: "v1", link_id: "cams", cardinality: "zero_or_more",
            }]"#,
            interfaces: r#"{ topics: { emits: [{ link_id: "cams", name: "frames" }] } }"#,
            ..Default::default()
        },
    );
    let contract = directory.path().join("camera_link.json5");
    fs::write(&contract, CAMERA_LINK).unwrap();
    TestPackagesCache::new()
        .fs_entry(SIMULATOR, "v1", &simulator)
        .fs_entry(RECORDER, "v1", &recorder)
        .fs_entry(RELAY, "v1", &relay)
        .contract_fs_entry("camera_link", "v1", &contract, CAMERA_LINK)
        .write(&started.peppy_dirs);
    let option = |relayed: &str, added: &str| {
        format!(
            r#"{{
                deployments: [{{ source: {{ name: "{RELAY}", tag: "v1" }}, instances: [
                    {{ instance_id: "relay_inst", links: {{ camera: "{SIMULATOR_ID}/cams/{relayed}" }} }}
                ] }}],
                adjustments: [{{
                    target: "{RECORDER_ID}",
                    add_links: {{ cameras: ["{SIMULATOR_ID}/cams/{added}"] }},
                }}],
            }}"#
        )
    };
    let launcher = directory.path().join("fleet.json5");
    fs::write(
        &launcher,
        format!(
            r#"{{
                peppy_schema: "launcher/v1",
                description: ["A test launcher."],
                deployments: [
                    {{ source: {{ name: "{SIMULATOR}", tag: "v1" }}, instances: [
                        {{ instance_id: "{SIMULATOR_ID}" }}
                    ] }},
                    {{ source: {{ name: "{RECORDER}", tag: "v1" }}, instances: [
                        {{ instance_id: "{RECORDER_ID}", links: {{ cameras: [{recorded}] }} }}
                    ] }},
                ],
                components: [{{ name: "robot", cardinality: "zero_or_more", options: {{
                    real: {real},
                    wrong_link: {wrong_link},
                    wrong_member: {wrong_member},
                }} }}],
            }}"#,
            real = option("chest", "chest"),
            wrong_link = option("nose", "chest"),
            wrong_member = option("chest", "nose"),
        ),
    )
    .unwrap();
    (directory, launcher)
}

/// The simulator offers the cameras `parts` for `copy`, as the `group`th group
/// of its process.
async fn offer(started: &StartedCoreNode, group: u64, copy: Option<&str>, parts: &[&str]) {
    let name = |text: &str| Name::new(text).expect("a name");
    let request = EndpointOfferRequest {
        group,
        copy: copy.map(name),
        slots: vec![OfferedSlot {
            slot: name("cams"),
            parts: parts.iter().map(|part| name(part)).collect(),
        }],
    };
    poll(
        &request,
        &started.handle_of(SIMULATOR_ID),
        &started.core_node_name,
        SIMULATOR_ID,
        &started.core_node_name,
        GOAL_TIMEOUT,
    )
    .await
    .unwrap_or_else(|error| panic!("the daemon takes the offer: {error}"));
}

/// The recorder's services, with the set of its slot `cameras` as its process
/// holds it.
struct Recorder {
    _services: Vec<AbortOnDrop<peppylib::PeppyResult<()>>>,
    cameras: tokio::sync::watch::Receiver<BoundSetState>,
}

impl Recorder {
    async fn serve(started: &StartedCoreNode) -> Self {
        let mut services = answer_readiness(started, RECORDER, RECORDER_ID).await;
        let (held, cameras) = tokio::sync::watch::channel(BoundSetState::seeded(
            config::runtime::BoundProducers::default(),
        ));
        let slots = [(
            "cameras".to_owned(),
            BindingSlotChannel::new(Cardinality::ZeroOrMore, held),
        )];
        services.push(AbortOnDrop(
            peppylib::services::binding_update::listen_for_binding_update(
                &MessengerHandle::from_shared(Arc::clone(&started.shared_messenger)),
                &started.core_node_name,
                RECORDER_ID,
                common::test_node_target(RECORDER),
                Arc::new(slots.into()),
            )
            .await
            .expect("the recorder takes the changes of its slot"),
        ));
        Self {
            _services: services,
            cameras,
        }
    }

    /// Each camera of the slot as a link names it.
    fn cameras(&self) -> Vec<String> {
        let state = self.cameras.borrow();
        state
            .producers
            .iter()
            .map(|member| member.producer.link_target())
            .collect()
    }
}

/// The instances of the fleet that run, in instance order.
async fn running(started: &StartedCoreNode) -> Vec<SerializedInstance> {
    let list = participant_request(started, &StackListRequest::new()).await;
    let graph: SerializedNodeGraph = serde_json::from_str(&list.graph_json).expect("a graph");
    let mut instances: Vec<_> = graph
        .nodes
        .into_iter()
        .filter(|node| [SIMULATOR, RECORDER, RELAY].contains(&node.name.as_str()))
        .flat_map(|node| node.instances)
        .filter(|instance| instance.state == InstanceState::Running)
        .collect();
    instances.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
    instances
}

/// What each instance that runs waits for, as `instance: reason`.
async fn waits(started: &StartedCoreNode) -> Vec<String> {
    running(started)
        .await
        .into_iter()
        .flat_map(|instance| {
            let id = instance.instance_id;
            let unready = instance.unready_links.into_iter();
            unready.map(move |link| format!("{id}: {}", link.reason))
        })
        .collect()
}

async fn ids(started: &StartedCoreNode) -> Vec<String> {
    running(started)
        .await
        .into_iter()
        .map(|instance| instance.instance_id)
        .collect()
}

/// A robot that names a camera which its simulator does not have, for a node of
/// its own or for one of the stack, does not join: the refusal names the camera,
/// and the stack is what it was before, with the other robot in it.
#[tokio::test]
async fn a_robot_with_a_wrong_part_does_not_join() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, launcher) = fleet_with_a_simulator(&started, "");
    let mut responders = answer_readiness(&started, SIMULATOR, SIMULATOR_ID).await;
    let recorder = Recorder::serve(&started).await;
    for relay in ["alpha_relay_inst", "bravo_relay_inst"] {
        responders.extend(answer_readiness(&started, RELAY, relay).await);
    }
    let launch = fleet_launch(launcher, "wrong-part-test");
    execute(&started, &launch).await.assert_completed();

    offer(&started, 1, Some("alpha"), &["chest"]).await;
    let joined = execute(&started, &robot_goal("alpha", "real")).await;
    joined.assert_completed();
    let before = ["alpha_relay_inst", RECORDER_ID, SIMULATOR_ID];
    assert_eq!(ids(&started).await, before);
    assert_eq!(recorder.cameras(), ["sim_inst/cams/alpha.chest"]);

    offer(&started, 2, Some("bravo"), &["chest", "wrist"]).await;
    for (option, field) in [
        ("wrong_link", "`bravo_relay_inst.links.camera`"),
        ("wrong_member", "`recorder_inst.links.cameras`"),
    ] {
        let refused = execute(&started, &robot_goal("bravo", option)).await;
        refused.assert_failed(
            PeppyFailureKind::AttemptFailed,
            &format!(
                "{field}: `sim_inst` offers no `nose` at `cams` for `bravo`: it offers `chest`, \
                 `wrist`"
            ),
        );
        assert_eq!(ids(&started).await, before, "{option}");
        assert_eq!(
            recorder.cameras(),
            ["sim_inst/cams/alpha.chest"],
            "{option}"
        );
        assert_eq!(waits(&started).await, [""; 0], "{option}");
    }
    let list = participant_request(&started, &StackListRequest::new()).await;
    let copies: Vec<_> = list.copies.iter().map(|copy| copy.name.as_str()).collect();
    assert_eq!(copies, ["alpha"]);
}

/// A robot joins while nobody attached it to the simulator yet, and while a
/// reader of the stack names a camera that it does not have: neither is a fault
/// of the join. Each reader says what it waits for, and the one that named a
/// camera of the robot is ready once the simulator offers it. The removal of the
/// robot takes only what the robot added.
#[tokio::test]
async fn a_robot_joins_beside_readers_that_wait() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, launcher) = fleet_with_a_simulator(&started, r#""sim_inst/cams/alpha.nose""#);
    let mut responders = answer_readiness(&started, SIMULATOR, SIMULATOR_ID).await;
    let recorder = Recorder::serve(&started).await;
    responders.extend(answer_readiness(&started, RELAY, "alpha_relay_inst").await);
    let launch = fleet_launch(launcher, "waiting-readers-test");
    execute(&started, &launch).await.assert_completed();
    let not_attached = "`alpha` is not attached to `sim_inst` yet";
    assert_eq!(
        waits(&started).await,
        [format!("{RECORDER_ID}: {not_attached}")]
    );

    let joined = execute(&started, &robot_goal("alpha", "real")).await;
    joined.assert_completed();
    assert_eq!(
        waits(&started).await,
        [
            format!("alpha_relay_inst: {not_attached}"),
            format!("{RECORDER_ID}: {not_attached}"),
            format!("{RECORDER_ID}: {not_attached}"),
        ]
    );
    assert_eq!(
        recorder.cameras(),
        ["sim_inst/cams/alpha.nose", "sim_inst/cams/alpha.chest"]
    );

    offer(&started, 1, Some("alpha"), &["chest"]).await;
    assert_eq!(
        waits(&started).await,
        [format!(
            "{RECORDER_ID}: `sim_inst` offers no `nose` at `cams` for `alpha`: it offers `chest`"
        )]
    );

    let alpha = config::runtime::CopyName::new("alpha").unwrap();
    let removed = execute(&started, &StackRemoveGoal::new(alpha)).await;
    removed.assert_completed();
    assert_eq!(recorder.cameras(), ["sim_inst/cams/alpha.nose"]);

    let again = execute(&started, &robot_goal("alpha", "real")).await;
    again.assert_completed();
    assert_eq!(ids(&started).await.len(), 3);
}

/// A launch whose link names a camera that its simulator does not have fails and
/// leaves no instance.
#[tokio::test]
async fn a_launch_with_a_wrong_part_fails() {
    let started = start_core_node_with_mock_messenger().await;
    let (_directory, launcher) = fleet_with_a_simulator(&started, r#""sim_inst/cams/nose""#);
    let _simulator = answer_readiness(&started, SIMULATOR, SIMULATOR_ID).await;
    let launch = fleet_launch(launcher, "wrong-launch-test");
    let offered_before_the_recorder_is_ready = async {
        poll_until(GOAL_TIMEOUT, "the simulator runs", || {
            let node = started.node_stack.find(SIMULATOR, "v1")?;
            let node = node.read();
            node.instances()
                .iter()
                .any(|instance| instance.state() == InstanceState::Running)
                .then_some(())
        })
        .await;
        offer(&started, 1, None, &["chest"]).await;
        Recorder::serve(&started).await
    };
    let (end, _recorder) = tokio::join!(
        execute(&started, &launch),
        offered_before_the_recorder_is_ready
    );
    end.assert_failed(
        PeppyFailureKind::AttemptFailed,
        "`recorder_inst.links.cameras`: `sim_inst` offers no `nose` at `cams`: it offers `chest`",
    );
    assert_eq!(ids(&started).await, [""; 0]);
}
