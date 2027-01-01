//! Who writes to a device of this daemon: the links and the turns that follow
//! the starts, the stops, the crashes and the live changes of its writers and of
//! the device itself, and the writers of other machines, whose daemon alone says
//! whether they still run.
//!
//! The supervision of each daemon here runs on a manual time that no test
//! moves, so no probe or force-kill deadline interferes.

mod common;
#[path = "listen_for_contract_links/named_endpoints.rs"]
mod named_endpoints;
#[path = "listen_for_contract_links/restart.rs"]
mod restart;

use common::{
    CALLER_INSTANCE_ID, GoalEnd, HeldCleanup, Mock, StartedCoreNode, TEST_NODE_TAG, WAIT,
    answer_health_probes, answer_ready_probe, core_node_target, default_instance_plan,
    install_shutdown_listener_for_instance, name, node_service_mock, on_failure,
    peer_daemon_service, run_plan, send_node_add_then_build, settle, stack_log,
    start_core_node_on_manual_time, state_of, write_peppy_json5,
};
use config::failure_kind::PeppyFailureKind;
use config::node::{Cardinality, RestartRequest, WriteAccess};
use config::peppy_config::DEFAULT_SHUTDOWN_GRACE_SECS;
use config::runtime::{BoundProducers, ProducerRef, SlotBindings};
use config::write_access::{
    ContractEndpoint, ContractKey, EndpointState, LinkAccess, ProcessId, TurnId, WriterRef,
};
use core_node::HealthMonitorPolicy;
use core_node::test_support::{dump_runtime_config, instant_restart_backoff, signal_process};
use core_node_api::encoding::{
    ConsumerLinkedRequest, ConsumerLinkedResponse, ContractLinkRequest, ContractUnlinkRequest,
    EndpointStateRequest, EndpointUpdateRequest, FreedWriter, LinkAck, NodeRunResult,
    NodeStopRequest, ParticipantReleaseRequest, ParticipantReserveRequest,
    ParticipantSetsUpdateRequest, ParticipantSliceBeginRequest, SlotSet, StackResetRequest,
    WriteAcquireRequest, WriteAcquireResponse, WriteAdmissionRequest, WriteAdmissionResponse,
    WriteFreeRequest, WriteReleaseRequest,
};
use core_node_api::{InstanceState, ServiceId, ServiceRequest};
use peppylib::core_node::transport::{poll, poll_node_stop};
use peppylib::messaging::{BoundSetState, CoreNodePresenceMessenger, Failure, MessengerHandle};
use peppylib::services::binding_update::BindingSlotChannel;
use peppylib::write_access::WriteGate;
use std::assert_matches;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

const BASE: &str = "base";
const BASE_ID: &str = "base_inst";
const DRIVER: &str = "driver";
const COMMANDER: &str = "commander";
/// The writer slot of [`DRIVER`] and of [`COMMANDER`].
const SLOT: &str = "base";
/// The daemon of another machine.
const CLOUD: &str = "cloud";
const LAUNCH: &str = "driving-launch";
const REQUEST_BOUND: Duration = Duration::from_secs(30);

const DRIVE_LINK: &str = r#"{
    peppy_schema: "contract/v1",
    manifest: { name: "drive_link", tag: "v1", description: ["Drives a base."] },
    interfaces: { topics: {
        emits: [
            {
                name: "drive_states",
                description: "Where the base is.",
                qos_profile: "sensor_data",
                message_format: { x: "f64" },
            },
        ],
        consumes: [
            {
                name: "drive_setpoints",
                description: "How the base moves.",
                qos_profile: "sensor_data",
                message_format: { x: "f64" },
            },
        ],
    } },
}"#;

/// The daemon of the tests with its [`nodes`].
async fn daemon() -> (StartedCoreNode, Vec<TempDir>) {
    let started = empty_daemon().await;
    let directories = nodes(&started).await;
    (started, directories)
}

async fn empty_daemon() -> StartedCoreNode {
    let monitor = HealthMonitorPolicy {
        interval: common::OUT_OF_REACH,
        timeout: common::OUT_OF_REACH,
        failure_threshold: NonZeroU32::MIN,
        kill_after: None,
    };
    start_core_node_on_manual_time(
        monitor,
        instant_restart_backoff(),
        DEFAULT_SHUTDOWN_GRACE_SECS,
    )
    .await
}

/// One node of the tests, with one slot of the contract `drive_link`.
struct TestNode {
    name: &'static str,
    /// How the manifest declares the slot.
    relation: String,
    link_id: &'static str,
    emits: Option<&'static str>,
    consumes: &'static str,
}

impl TestNode {
    /// A node that offers its base at `link_id`, as `cardinality` says.
    fn device(name: &'static str, link_id: &'static str, cardinality: Cardinality) -> Self {
        Self {
            name,
            relation: format!(
                r#"implements: [{{
                    name: "drive_link", tag: "v1", link_id: "{link_id}",
                    cardinality: "{cardinality}",
                }}]"#
            ),
            link_id,
            emits: Some("drive_states"),
            consumes: "drive_setpoints",
        }
    }

    /// A node that writes to the bases of [`SLOT`].
    fn writer(name: &'static str, access: WriteAccess) -> Self {
        Self {
            name,
            relation: depends_on(&format!(r#"write_access: "{access}","#)),
            link_id: SLOT,
            emits: Some("drive_setpoints"),
            consumes: "drive_states",
        }
    }

    /// A node that reads the bases of [`SLOT`].
    fn reader(name: &'static str) -> Self {
        Self {
            name,
            relation: depends_on(""),
            link_id: SLOT,
            emits: None,
            consumes: "drive_states",
        }
    }

    fn manifest(&self, run_cmd: &str) -> String {
        let Self {
            name,
            relation,
            link_id,
            emits,
            consumes,
        } = self;
        let emits = emits.map_or_default(|topic| {
            format!(r#"emits: [{{ link_id: "{link_id}", name: "{topic}" }}],"#)
        });
        format!(
            r#"{{
                peppy_schema: "node/v1",
                manifest: {{
                    name: "{name}", tag: "{TEST_NODE_TAG}", description: ["A test node."],
                    {relation},
                }},
                interfaces: {{ topics: {{
                    {emits}
                    consumes: [{{ link_id: "{link_id}", name: "{consumes}" }}],
                }} }},
                execution: {{ language: "rust", run_cmd: {run_cmd} }},
            }}"#
        )
    }
}

/// Puts the nodes [`BASE`], [`DRIVER`] (`while_linked`) and [`COMMANDER`]
/// (`on_demand`) in the stack. Each process writes its boot config to the first
/// directory.
async fn nodes(started: &StartedCoreNode) -> Vec<TempDir> {
    add_nodes(
        started,
        &[
            TestNode::device(BASE, "drive_link", Cardinality::One),
            TestNode::writer(DRIVER, WriteAccess::WhileLinked),
            TestNode::writer(COMMANDER, WriteAccess::OnDemand),
        ],
    )
    .await
}

async fn add_nodes(started: &StartedCoreNode, nodes: &[TestNode]) -> Vec<TempDir> {
    let contracts = TempDir::new().expect("a directory for the contract");
    let path = contracts.path().join("drive_link.json5");
    std::fs::write(&path, DRIVE_LINK).expect("the contract is written");
    common::TestPackagesCache::new()
        .contract_fs_entry("drive_link", "v1", &path, DRIVE_LINK)
        .write(&started.peppy_dirs);
    let dumps = TempDir::new().expect("a directory for the boot configs");
    let run_cmd = serde_json::to_string(&[
        "sh",
        "-c",
        &format!("{}; exec sleep 300", dump_runtime_config(dumps.path())),
    ])
    .expect("a run command serializes");
    let mut directories = vec![dumps, contracts];
    for node in nodes {
        let dir = TempDir::new().expect("a node directory");
        write_peppy_json5(dir.path(), &node.manifest(&run_cmd));
        send_node_add_then_build(&started.caller_handle, &started.core_node_name, dir.path())
            .await
            .unwrap_or_else(|error| panic!("`{}` is added and built: {error}", node.name));
        directories.push(dir);
    }
    directories
}

/// The `depends_on` of a node whose [`SLOT`] takes the bases of `drive_link`,
/// with more fields of the slot.
fn depends_on(fields: &str) -> String {
    format!(
        r#"depends_on: {{ contracts: [{{
            name: "drive_link", tag: "v1", link_id: "{SLOT}",
            cardinality: "zero_or_more", {fields}
        }}] }}"#
    )
}

/// The one endpoint of the base that runs on `core_node`.
fn base_of(core_node: &str) -> ContractEndpoint {
    ContractEndpoint::new(
        ProducerRef::new(core_node, BASE_ID),
        "drive_link".parse().expect("an endpoint"),
        ContractKey::new("drive_link", "v1"),
    )
}

fn endpoint(started: &StartedCoreNode) -> ContractEndpoint {
    base_of(&started.core_node_name)
}

/// One process of `instance_id` of `node` as the daemon of a test sees it: it
/// answers the probes and exits on the shutdown request.
struct Process {
    _mocks: (Mock, Mock, Mock),
}

impl Process {
    async fn of(started: &StartedCoreNode, node: &str, instance_id: &str) -> Self {
        let ready = answer_ready_probe(started, node, instance_id).await;
        let health = answer_health_probes(started, node, instance_id).await;
        let (shutdown, _) =
            install_shutdown_listener_for_instance(started, node, TEST_NODE_TAG, instance_id).await;
        settle().await;
        Self {
            _mocks: (ready, health, shutdown),
        }
    }
}

/// A turn that the daemon gave a base, with its writer, or the end of one.
type GivenTurn = Option<(TurnId, String)>;

/// The base: it takes each writer that [`Self::exclude`] does not name, and
/// records each turn that the daemon gives it.
struct Base {
    gate: WriteGate,
    turns: Arc<Mutex<Vec<GivenTurn>>>,
    excluded: Arc<Mutex<Option<String>>>,
    _mocks: (Process, Mock, Mock),
}

impl Base {
    async fn serve(started: &StartedCoreNode) -> Self {
        let turns = Arc::<Mutex<Vec<_>>>::default();
        let excluded = Arc::<Mutex<Option<String>>>::default();
        let (given, refused) = (Arc::clone(&turns), Arc::clone(&excluded));
        let gate = WriteGate::default();
        let installed = gate.clone();
        let mocks = (
            Process::of(started, BASE, BASE_ID).await,
            node_service_mock(
                started,
                BASE,
                BASE_ID,
                ServiceId::EndpointUpdate.name(),
                move |context| {
                    let request = EndpointUpdateRequest::decode(&context.message().payload_bytes())
                        .expect("a turn");
                    let gate = installed.clone();
                    let given = Arc::clone(&given);
                    async move {
                        let turn = request
                            .state
                            .turn
                            .as_ref()
                            .map(|turn| (turn.id, turn.writer.instance.instance_id.clone()));
                        if !gate.install(request.state).await {
                            return Err(Failure::new(
                                PeppyFailureKind::Rejected,
                                "the base rejected the endpoint state".to_owned(),
                            ));
                        }
                        given.lock().unwrap().push(turn);
                        LinkAck.encode().map_err(attempt_failed)
                    }
                },
            )
            .await,
            node_service_mock(
                started,
                BASE,
                BASE_ID,
                ServiceId::WriteAdmission.name(),
                move |context| {
                    let request = WriteAdmissionRequest::decode(&context.message().payload_bytes())
                        .expect("a writer");
                    let writer = request.writer.instance.instance_id;
                    let admitted = if refused.lock().unwrap().as_ref() == Some(&writer) {
                        Err(format!("`{writer}` is too fast for this base"))
                    } else {
                        Ok(())
                    };
                    std::future::ready(
                        WriteAdmissionResponse(admitted)
                            .encode()
                            .map_err(attempt_failed),
                    )
                },
            )
            .await,
        );
        Self {
            gate,
            turns,
            excluded,
            _mocks: mocks,
        }
    }

    /// Serves the base and starts it, with no writer and no launch.
    async fn start(started: &StartedCoreNode) -> Self {
        let base = Self::serve(started).await;
        start(started, BASE, BASE_ID, &[], common::never()).await;
        base
    }

    fn exclude(&self, writer: &str) {
        *self.excluded.lock().unwrap() = Some(writer.to_owned());
    }

    /// The writer that the base takes commands of.
    fn takes(&self) -> Option<String> {
        self.gate.writer().map(|writer| writer.instance.instance_id)
    }
}

fn attempt_failed(error: impl std::fmt::Display) -> Failure {
    Failure::new(PeppyFailureKind::AttemptFailed, error.to_string())
}

/// How the start of `instance_id` of `node` ends, with [`SLOT`] bound to
/// `devices`.
async fn try_start(
    started: &StartedCoreNode,
    node: &str,
    instance_id: &str,
    devices: &[&ProducerRef],
    restart: RestartRequest,
) -> GoalEnd<NodeRunResult> {
    let mut plan = default_instance_plan(instance_id);
    if !devices.is_empty() {
        plan.slot_bindings = SlotBindings::from([(SLOT.to_owned(), set_of(devices))]);
    }
    run_plan(started, node, plan, restart)
        .await
        .expect("the daemon takes the goal")
}

fn set_of(devices: &[&ProducerRef]) -> BoundProducers {
    BoundProducers::try_from(devices.iter().copied().cloned().collect::<Vec<_>>())
        .expect("distinct devices")
}

/// Starts `instance_id` of `node` and returns its pid.
async fn start(
    started: &StartedCoreNode,
    node: &str,
    instance_id: &str,
    devices: &[&ProducerRef],
    restart: RestartRequest,
) -> u32 {
    try_start(started, node, instance_id, devices, restart)
        .await
        .completed()
        .pid
        .expect("a started instance has a pid")
}

async fn stop(started: &StartedCoreNode, instance_id: &str) {
    poll_node_stop(
        &NodeStopRequest::new(instance_id),
        &started.caller_handle,
        &started.core_node_name,
        CALLER_INSTANCE_ID,
        core_node_target(&started.core_node_name),
        &started.core_node_name,
        REQUEST_BOUND,
    )
    .await
    .unwrap_or_else(|error| panic!("`{instance_id}` stops: {error}"));
}

/// The answer of the daemon to `request` of the command line.
async fn ask<R: ServiceRequest>(
    started: &StartedCoreNode,
    request: &R,
) -> Result<R::Response, Failure> {
    ask_as(
        started,
        &started.caller_handle,
        &started.core_node_name,
        CALLER_INSTANCE_ID,
        request,
    )
    .await
}

/// The answer of the daemon to `request` of the client `instance_id` of
/// `core_node`.
async fn ask_as<R: ServiceRequest>(
    started: &StartedCoreNode,
    messenger: &MessengerHandle,
    core_node: &str,
    instance_id: &str,
    request: &R,
) -> Result<R::Response, Failure> {
    poll(
        request,
        messenger,
        core_node,
        instance_id,
        &started.core_node_name,
        REQUEST_BOUND,
    )
    .await
    .map_err(|error| {
        error
            .failure()
            .cloned()
            .unwrap_or_else(|| panic!("the daemon answers: {error}"))
    })
}

async fn state(started: &StartedCoreNode) -> EndpointState {
    let request = EndpointStateRequest {
        endpoint: endpoint(started),
    };
    ask(started, &request).await.expect("a device of here").0
}

/// The writer of the base and its process, as the daemon tells anyone.
async fn writer(started: &StartedCoreNode) -> Option<(String, ProcessId)> {
    let turn = state(started).await.turn?;
    Some((turn.writer.instance.instance_id, turn.writer.process))
}

/// Waits until `instance_id` writes to the base, or nobody does, and returns
/// the process of the writer.
async fn wait_for_writer(started: &StartedCoreNode, instance_id: Option<&str>) -> ProcessId {
    let reached = async {
        loop {
            let writer = writer(started).await;
            if writer.as_ref().map(|(id, _)| id.as_str()) == instance_id {
                return writer.map_or_default(|(_, process)| process);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(WAIT, reached)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the writer becomes {instance_id:?}; stack log:\n{}",
                stack_log(started)
            )
        })
}

/// A base runs with no writer. The first writer drives it, a second one does
/// not start and learns who drives, and it drives once the first one stopped.
/// The base is never started again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_starts_only_while_no_other_one_writes() {
    let (started, _dirs) = daemon().await;
    let base = Base::start(&started).await;
    assert_eq!(writer(&started).await, None);
    let device = endpoint(&started).device().clone();

    let _first = Process::of(&started, DRIVER, "first").await;
    let _second = Process::of(&started, DRIVER, "second").await;
    start(&started, DRIVER, "first", &[&device], common::never()).await;
    assert_eq!(base.takes().as_deref(), Some("first"));
    assert_eq!(
        writer(&started).await.map(|(id, _)| id).as_deref(),
        Some("first")
    );

    let refused = try_start(&started, DRIVER, "second", &[&device], common::never()).await;
    let reason = refused.failure_message().to_owned();
    assert!(
        reason.contains("`second/base`") && reason.contains("`first/base`"),
        "{reason}"
    );
    assert_eq!(base.takes().as_deref(), Some("first"));

    stop(&started, "first").await;
    assert_eq!(writer(&started).await, None);
    let _second = Process::of(&started, DRIVER, "second").await;
    start(&started, DRIVER, "second", &[&device], common::never()).await;
    assert_eq!(base.takes().as_deref(), Some("second"));
    assert_eq!(state_of(&started, BASE_ID), Some(InstanceState::Running));
}

/// A writer with the other `write_access` is refused in both orders, and the
/// refusal names the writer that is linked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_two_kinds_of_write_access_never_mix() {
    let (started, _dirs) = daemon().await;
    let _base = Base::start(&started).await;
    let device = endpoint(&started).device().clone();

    for (first, first_id, second, second_id) in [
        (DRIVER, "driver", COMMANDER, "headset"),
        (COMMANDER, "headset", DRIVER, "driver"),
    ] {
        let _first = Process::of(&started, first, first_id).await;
        let _second = Process::of(&started, second, second_id).await;
        start(&started, first, first_id, &[&device], common::never()).await;
        let refused = try_start(&started, second, second_id, &[&device], common::never()).await;
        let reason = refused.failure_message();
        assert!(reason.contains(&format!("`{first_id}/base`")), "{reason}");
        stop(&started, first_id).await;
    }
}

/// A writer that starts before its device waits for it, and holds a turn once
/// the device runs. A device that starts again has no writer until it runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_waits_for_its_device() {
    let (started, _dirs) = daemon().await;
    let device = endpoint(&started).device().clone();
    let _driver = Process::of(&started, DRIVER, "driver").await;
    start(&started, DRIVER, "driver", &[&device], common::never()).await;
    assert_eq!(writer(&started).await, None);

    let base = Base::serve(&started).await;
    let pid = start(&started, BASE, BASE_ID, &[], on_failure()).await;
    let first_turn = state(&started).await.turn_id().expect("a turn");
    assert_eq!(base.takes().as_deref(), Some("driver"));

    signal_process(pid, "-KILL");
    let next_turn = async {
        loop {
            match state(&started).await.turn_id() {
                Some(turn) if turn != first_turn => return turn,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    };
    let next_turn = tokio::time::timeout(WAIT, next_turn)
        .await
        .expect("the driver writes to the next process of its device");
    assert!(next_turn > first_turn);
    assert_eq!(
        base.turns.lock().unwrap().last(),
        Some(&Some((next_turn, "driver".to_owned())))
    );
}

/// The reason of the device refuses a writer, although nobody writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_refuses_a_writer_with_its_own_reason() {
    let (started, _dirs) = daemon().await;
    let base = Base::start(&started).await;
    base.exclude("racer");
    let _racer = Process::of(&started, DRIVER, "racer").await;
    let refused = try_start(
        &started,
        DRIVER,
        "racer",
        &[endpoint(&started).device()],
        common::never(),
    )
    .await;
    assert!(
        refused
            .failure_message()
            .contains("`racer` is too fast for this base"),
        "{}",
        refused.failure_message()
    );
    assert_eq!(writer(&started).await, None);
}

/// A writer that crashed writes no more. Its next process is another writer,
/// which takes the endpoint again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_that_crashed_is_another_writer_after_its_restart() {
    let (started, _dirs) = daemon().await;
    let base = Base::start(&started).await;
    common::poll_until(WAIT, "the base hears that nobody writes", || {
        (!base.turns.lock().unwrap().is_empty()).then_some(())
    })
    .await;
    let _driver = Process::of(&started, DRIVER, "driver").await;
    let pid = start(
        &started,
        DRIVER,
        "driver",
        &[endpoint(&started).device()],
        on_failure(),
    )
    .await;
    let (_, first_process) = writer(&started).await.expect("the driver writes");

    signal_process(pid, "-KILL");
    let next = async {
        loop {
            match writer(&started).await {
                Some((_, process)) if process != first_process => return,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    };
    tokio::time::timeout(WAIT, next)
        .await
        .expect("the next process of the driver writes");
    let turns = base.turns.lock().unwrap().clone();
    let holders: Vec<Option<&str>> = turns
        .iter()
        .map(|turn| turn.as_ref().map(|(_, writer)| writer.as_str()))
        .collect();
    assert_eq!(holders, [None, Some("driver"), None, Some("driver")]);
    assert_eq!(state_of(&started, BASE_ID), Some(InstanceState::Running));
}

/// A writer that crashed is stopped and started again by hand while the daemon
/// still cleans up after its first process. The end of that cleanup takes
/// nothing from the new process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_started_again_by_hand_keeps_its_device() {
    let (started, _dirs) = daemon().await;
    let base = Base::start(&started).await;
    let device = endpoint(&started).device().clone();
    let _driver = Process::of(&started, DRIVER, "driver").await;
    let pid = start(&started, DRIVER, "driver", &[&device], common::never()).await;
    let (_, first_process) = writer(&started).await.expect("the driver writes");

    let cleanup = HeldCleanup::after_a_crash_of(&started, "driver", pid).await;
    stop(&started, "driver").await;
    start(&started, DRIVER, "driver", &[&device], common::never()).await;
    let second = writer(&started).await;
    assert_matches!(&second, Some((id, process)) if id == "driver" && *process != first_process);

    cleanup.finish_beside_the_next_process(&started).await;
    assert_eq!(writer(&started).await, second);
    assert_eq!(base.takes().as_deref(), Some("driver"));
}

/// A device that crashed is stopped and started again by hand while the daemon
/// still cleans up after its first process. The end of that cleanup takes
/// neither its endpoint nor its writer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_started_again_by_hand_keeps_its_endpoint_and_its_writer() {
    let (started, _dirs) = daemon().await;
    let base = Base::serve(&started).await;
    let pid = start(&started, BASE, BASE_ID, &[], common::never()).await;
    let _driver = Process::of(&started, DRIVER, "driver").await;
    start(
        &started,
        DRIVER,
        "driver",
        &[endpoint(&started).device()],
        common::never(),
    )
    .await;
    let first_turn = state(&started).await.turn_id().expect("the driver writes");

    let cleanup = HeldCleanup::after_a_crash_of(&started, BASE_ID, pid).await;
    stop(&started, BASE_ID).await;
    start(&started, BASE, BASE_ID, &[], common::never()).await;
    let second = state(&started).await;
    let second_turn = second.turn_id().expect("the driver writes again");
    assert!(second_turn > first_turn);

    cleanup.finish_beside_the_next_process(&started).await;
    assert_eq!(state(&started).await, second);
    assert_eq!(base.takes().as_deref(), Some("driver"));
}

/// A writer that crashed, and that nobody starts again, writes no more, and
/// another writer takes its device. Neither waits for the end of the cleanup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_writer_takes_the_device_of_a_crashed_one() {
    let (started, _dirs) = daemon().await;
    let base = Base::start(&started).await;
    let device = endpoint(&started).device().clone();
    let _first = Process::of(&started, DRIVER, "first").await;
    let _second = Process::of(&started, DRIVER, "second").await;
    let pid = start(&started, DRIVER, "first", &[&device], common::never()).await;

    let cleanup = HeldCleanup::after_a_crash_of(&started, "first", pid).await;
    wait_for_writer(&started, None).await;
    start(&started, DRIVER, "second", &[&device], common::never()).await;
    cleanup.finish(&started).await;
    assert_eq!(
        writer(&started).await.map(|(id, _)| id).as_deref(),
        Some("second")
    );
    assert_eq!(base.takes().as_deref(), Some("second"));
    assert_eq!(state_of(&started, "first"), Some(InstanceState::Failed));
}

/// A writer that acquires on demand: its link alone gives it nothing, a second
/// one is refused by name while the first one holds the endpoint, and each
/// attempt that was released stays released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writers_on_demand_take_turns() {
    let (started, dirs) = daemon().await;
    let base = Base::start(&started).await;
    let device = endpoint(&started).device().clone();
    let _headset = Process::of(&started, COMMANDER, "headset").await;
    let _tablet = Process::of(&started, COMMANDER, "tablet").await;
    for instance_id in ["headset", "tablet"] {
        start(
            &started,
            COMMANDER,
            instance_id,
            &[&device],
            common::never(),
        )
        .await;
    }
    let headset = OnDemand::running(&started, &dirs[0], "headset").await;
    let tablet = OnDemand::running(&started, &dirs[0], "tablet").await;
    assert_eq!(writer(&started).await, None);

    let granted = headset.acquire(&started, 1).await;
    assert_matches!(&granted, WriteAcquireResponse::Granted(state) if state.turn.is_some());
    assert_eq!(base.takes().as_deref(), Some("headset"));
    assert_eq!(headset.acquire(&started, 1).await, granted, "asked again");
    assert_eq!(
        tablet.acquire(&started, 1).await,
        WriteAcquireResponse::Held(headset.writer.clone())
    );
    headset.release(&started, 1).await;
    assert_eq!(base.takes(), None);
    assert_matches!(
        headset.acquire(&started, 1).await,
        WriteAcquireResponse::Refused(_),
        "a released attempt"
    );
    assert_matches!(
        tablet.acquire(&started, 2).await,
        WriteAcquireResponse::Granted(_)
    );

    let stolen = ask_as(
        &started,
        &headset.handle,
        &started.core_node_name,
        "headset",
        &WriteReleaseRequest {
            endpoint: endpoint(&started),
            writer: tablet.writer.clone(),
            attempt: 2,
        },
    )
    .await;
    assert!(stolen.is_err(), "only the writer releases its turn");
    assert_eq!(base.takes().as_deref(), Some("tablet"));
}

/// A process may acquire before the daemon finished its start: its boot config
/// names its devices, so nothing tells it to wait. The link that the start
/// makes afterwards leaves the turn as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_acquires_before_its_start_is_over() {
    let (started, dirs) = daemon().await;
    let base = Base::start(&started).await;
    let device = endpoint(&started).device().clone();
    let acquire = async {
        let headset = OnDemand::running(&started, &dirs[0], "headset").await;
        let granted = headset.acquire(&started, 1).await;
        assert_matches!(granted, WriteAcquireResponse::Granted(_));
        (
            state(&started).await,
            Process::of(&started, COMMANDER, "headset").await,
        )
    };
    let devices = [&device];
    let ((granted, _process), _pid) = tokio::join!(
        acquire,
        start(&started, COMMANDER, "headset", &devices, common::never()),
    );
    assert_eq!(state(&started).await, granted);
    assert_eq!(base.takes().as_deref(), Some("headset"));
}

/// The process number of `instance_id`, from the boot config that its process
/// wrote to `dumps`.
async fn process_of(dumps: &TempDir, instance_id: &str) -> ProcessId {
    #[derive(serde::Deserialize)]
    struct BootConfig {
        node_instance: NodeInstance,
    }
    #[derive(serde::Deserialize)]
    struct NodeInstance {
        instance_id: String,
        process: ProcessId,
    }
    let written = || {
        std::fs::read_dir(dumps.path())
            .expect("the directory of the boot configs")
            .filter_map(|file| std::fs::read_to_string(file.ok()?.path()).ok())
            .filter_map(|text| json5::from_str::<BootConfig>(&text).ok())
            .map(|config| config.node_instance)
            .find(|config| config.instance_id == instance_id)
    };
    let process = async {
        loop {
            if let Some(config) = written() {
                return config.process;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(WAIT, process)
        .await
        .unwrap_or_else(|_| panic!("the process of `{instance_id}` writes its boot config"))
}

/// One writer that acquires on demand, on this machine or on another one.
struct OnDemand {
    handle: MessengerHandle,
    writer: WriterRef,
}

impl OnDemand {
    /// The process of `instance_id` that this daemon spawned, which wrote its
    /// boot config to `dumps`.
    async fn running(started: &StartedCoreNode, dumps: &TempDir, instance_id: &str) -> Self {
        let process = process_of(dumps, instance_id).await;
        Self {
            handle: started.handle_of(instance_id),
            writer: WriterRef {
                instance: ProducerRef::new(&started.core_node_name, instance_id),
                link_id: SLOT.to_owned(),
                process,
            },
        }
    }

    async fn acquire(&self, started: &StartedCoreNode, attempt: u64) -> WriteAcquireResponse {
        let request = WriteAcquireRequest {
            endpoint: endpoint(started),
            writer: self.writer.clone(),
            attempt,
        };
        self.ask(started, &request).await
    }

    async fn release(&self, started: &StartedCoreNode, attempt: u64) {
        let request = WriteReleaseRequest {
            endpoint: endpoint(started),
            writer: self.writer.clone(),
            attempt,
        };
        self.ask(started, &request).await;
    }

    async fn ask<R: ServiceRequest>(&self, started: &StartedCoreNode, request: &R) -> R::Response {
        let ProducerRef {
            core_node,
            instance_id,
            ..
        } = &self.writer.instance;
        ask_as(started, &self.handle, core_node, instance_id, request)
            .await
            .unwrap_or_else(|failure| panic!("the daemon answers: {failure}"))
    }
}

/// What the daemon of [`CLOUD`] says about its writers.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Says {
    Linked,
    Gone,
    Nothing,
}

/// The daemon of another machine and the writers that it runs.
struct Cloud {
    handle: MessengerHandle,
    boot: String,
    says: Arc<AtomicU8>,
    asked: Arc<AtomicUsize>,
    _service: Mock,
}

impl Cloud {
    async fn serve(started: &StartedCoreNode) -> Self {
        let says = Arc::new(AtomicU8::new(Says::Linked as u8));
        let asked = Arc::<AtomicUsize>::default();
        let (answers, count) = (Arc::clone(&says), Arc::clone(&asked));
        let service =
            peer_daemon_service(started, CLOUD, ServiceId::ConsumerLinked, move |context| {
                ConsumerLinkedRequest::decode(&context.message().payload_bytes())
                    .expect("a question");
                count.fetch_add(1, Ordering::SeqCst);
                let said = answers.load(Ordering::SeqCst);
                std::future::ready(if said == Says::Nothing as u8 {
                    Err(attempt_failed("the machine is cut off"))
                } else {
                    ConsumerLinkedResponse {
                        linked: said == Says::Linked as u8,
                    }
                    .encode()
                    .map_err(attempt_failed)
                })
            })
            .await;
        let (handle, boot) = started.remote_daemon(CLOUD);
        Self {
            handle,
            boot,
            says,
            asked,
            _service: service,
        }
    }

    fn says(&self, says: Says) {
        self.says.store(says as u8, Ordering::SeqCst);
    }

    /// The writer `instance_id` of this machine, with no link yet.
    fn writer(started: &StartedCoreNode, instance_id: &str, process: u64) -> OnDemand {
        OnDemand {
            handle: started.remote_handle_as(CLOUD, instance_id),
            writer: WriterRef {
                instance: ProducerRef::new(CLOUD, instance_id),
                link_id: SLOT.to_owned(),
                process: ProcessId(process),
            },
        }
    }

    async fn link(
        &self,
        started: &StartedCoreNode,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> Result<(), Failure> {
        let request = ContractLinkRequest {
            endpoint: endpoint(started),
            consumer: writer.clone(),
            access: LinkAccess::Write(access),
        };
        self.ask(started, &request).await.map(|_| ())
    }

    async fn unlink(&self, started: &StartedCoreNode, writer: &WriterRef) -> Result<(), Failure> {
        let request = ContractUnlinkRequest {
            endpoint: endpoint(started),
            consumer: writer.clone(),
        };
        self.ask(started, &request).await.map(|_| ())
    }

    async fn ask<R: ServiceRequest>(
        &self,
        started: &StartedCoreNode,
        request: &R,
    ) -> Result<R::Response, Failure> {
        ask_as(started, &self.handle, CLOUD, &self.boot, request).await
    }
}

/// A writer on another machine is linked by its own daemon alone, keeps its
/// turn while that daemon cannot say whether it runs, and loses it to another
/// writer once the daemon says that it is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_writer_is_gone_only_when_its_daemon_says_so() {
    let (started, _dirs) = daemon().await;
    let base = Base::start(&started).await;
    let device = endpoint(&started).device().clone();
    let cloud = Cloud::serve(&started).await;
    let remote = Cloud::writer(&started, "pilot", 7).writer;

    let request = ContractLinkRequest {
        endpoint: endpoint(&started),
        consumer: remote.clone(),
        access: LinkAccess::Write(WriteAccess::WhileLinked),
    };
    let forged = ask_as(
        &started,
        &started.remote_handle_as(CLOUD, "pilot"),
        CLOUD,
        "pilot",
        &request,
    )
    .await
    .expect_err("a node links no writer");
    assert!(forged.message().contains("only the daemon"), "{forged}");
    assert_eq!(writer(&started).await, None);

    cloud
        .link(&started, &remote, WriteAccess::WhileLinked)
        .await
        .expect("the endpoint is free");
    assert_eq!(base.takes().as_deref(), Some("pilot"));

    for (says, reason) in [
        (Says::Linked, "`pilot/base` on core node `cloud`"),
        (Says::Nothing, "does not answer"),
    ] {
        cloud.says(says);
        let _driver = Process::of(&started, DRIVER, "driver").await;
        let refused = try_start(&started, DRIVER, "driver", &[&device], common::never()).await;
        assert!(
            refused.failure_message().contains(reason),
            "{}",
            refused.failure_message()
        );
        assert_eq!(base.takes().as_deref(), Some("pilot"));
    }

    cloud.says(Says::Gone);
    let _driver = Process::of(&started, DRIVER, "driver").await;
    start(&started, DRIVER, "driver", &[&device], common::never()).await;
    assert_eq!(base.takes().as_deref(), Some("driver"));
    cloud
        .unlink(&started, &remote)
        .await
        .expect("a late unlink of the lost writer");
    assert_eq!(base.takes().as_deref(), Some("driver"));
}

/// The daemon of a lost writer that comes back is asked about it, with no other
/// writer in line: a writer that still runs keeps its turn, and one that is gone
/// loses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_that_returns_is_asked_about_its_writers() {
    let (started, _dirs) = daemon().await;
    let base = Base::start(&started).await;
    let cloud = Cloud::serve(&started).await;
    let remote = Cloud::writer(&started, "pilot", 7).writer;
    cloud
        .link(&started, &remote, WriteAccess::WhileLinked)
        .await
        .expect("the endpoint is free");

    let presence = CoreNodePresenceMessenger::declare(&cloud.handle, CLOUD, &cloud.boot)
        .await
        .expect("the daemon is present");
    common::poll_until(WAIT, "the daemon is asked", || {
        (cloud.asked.load(Ordering::SeqCst) == 1).then_some(())
    })
    .await;
    assert_eq!(base.takes().as_deref(), Some("pilot"));

    drop(presence);
    cloud.says(Says::Gone);
    let _presence = CoreNodePresenceMessenger::declare(&cloud.handle, CLOUD, "cloud-next-boot")
        .await
        .expect("the next boot of the daemon is present");
    wait_for_writer(&started, None).await;
    assert_eq!(base.takes(), None);
}

/// A writer that restarts while the daemon of its device is out of reach runs on
/// without the device, and is linked once that daemon answers: after its machine
/// was gone, and after a silence in which it stayed present.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_that_restarts_beside_a_silent_daemon_is_linked_once_it_answers() {
    let (started, _dirs) = daemon().await;
    let cloud = Cloud::serve(&started).await;
    let remote_base = base_of(CLOUD);
    let (linked, mut links) = tokio::sync::mpsc::unbounded_channel();
    // The first `unreadable` answers say nothing, as no answer does.
    let answer_links = async |unreadable: usize| {
        let linked = linked.clone();
        let mut left = unreadable;
        peer_daemon_service(&started, CLOUD, ServiceId::ContractLink, move |context| {
            let request =
                ContractLinkRequest::decode(&context.message().payload_bytes()).expect("a link");
            linked.send(request).expect("the test runs");
            let answer = if left > 0 {
                left -= 1;
                Ok(peppylib::types::Payload::from(vec![u8::MAX]))
            } else {
                LinkAck.encode().map_err(attempt_failed)
            };
            std::future::ready(answer)
        })
        .await
    };
    let _driver = Process::of(&started, DRIVER, "driver").await;
    let answering = answer_links(0).await;
    let mut pid = start(
        &started,
        DRIVER,
        "driver",
        &[remote_base.device()],
        on_failure(),
    )
    .await;
    let mut last = links.recv().await.expect("the first process is linked");

    let mut answering = Some(answering);
    let mut presence = None;
    for _ in ["its machine was gone", "it was silent"] {
        drop(answering.take());
        signal_process(pid, "-KILL");
        pid = common::poll_until(WAIT, "the driver runs again", || {
            let (driver, _) = started
                .node_stack
                .find_instance_and_entity_any_state(&name("driver"))?;
            driver.pid().filter(|next| {
                *next != pid && state_of(&started, "driver") == Some(InstanceState::Running)
            })
        })
        .await;
        assert!(links.try_recv().is_err(), "nobody answers a link");
        let restarted = WriterRef {
            process: ProcessId(last.consumer.process.0 + 1),
            ..last.consumer.clone()
        };
        let question = ConsumerLinkedRequest {
            endpoint: remote_base.clone(),
            consumer: restarted.clone(),
        };
        let answer = cloud.ask(&started, &question).await.expect("an answer");
        assert!(answer.linked, "its acquire makes the link");

        answering = Some(answer_links(1).await);
        if presence.is_none() {
            let declared = CoreNodePresenceMessenger::declare(&cloud.handle, CLOUD, &cloud.boot);
            presence = Some(declared.await.expect("the daemon is present"));
        }
        for _ in ["an unreadable answer", "the answer"] {
            last = tokio::time::timeout(WAIT, links.recv())
                .await
                .expect("the daemon is asked for the link again")
                .expect("the test runs");
            assert_eq!(last.endpoint, remote_base);
            assert_eq!(last.access, LinkAccess::Write(WriteAccess::WhileLinked));
            assert_eq!(last.consumer, restarted);
        }
    }
}

/// An operator frees a base whose writer nobody can reach. The old writer gets
/// nothing back by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_frees_a_base_from_a_writer_that_nobody_can_reach() {
    let (started, _dirs) = daemon().await;
    let base = Base::start(&started).await;
    let cloud = Cloud::serve(&started).await;
    let stranded = Cloud::writer(&started, "pilot", 7);
    cloud
        .link(&started, &stranded.writer, WriteAccess::OnDemand)
        .await
        .expect("the endpoint is free");
    assert_matches!(
        stranded.acquire(&started, 1).await,
        WriteAcquireResponse::Granted(_)
    );
    cloud.says(Says::Nothing);

    let refused = ask(
        &started,
        &WriteFreeRequest {
            instance_id: name(BASE_ID),
            endpoint: Some("arm".parse().expect("an endpoint")),
        },
    )
    .await
    .expect_err("no such slot");
    assert!(refused.message().contains("`arm`"), "{refused}");
    let freed = ask(
        &started,
        &WriteFreeRequest {
            instance_id: name(BASE_ID),
            endpoint: Some("drive_link".parse().expect("an endpoint")),
        },
    )
    .await
    .expect("the base is freed")
    .freed;
    assert_eq!(
        freed,
        [FreedWriter {
            endpoint: endpoint(&started).name().clone(),
            writer: stranded.writer.clone(),
            held: true,
        }]
    );
    assert_eq!(base.takes(), None);
    assert_matches!(
        stranded.acquire(&started, 1).await,
        WriteAcquireResponse::Refused(_)
    );

    cloud.says(Says::Linked);
    assert_matches!(
        stranded.acquire(&started, 2).await,
        WriteAcquireResponse::Granted(_),
        "a new attempt of a writer that its daemon vouches for"
    );
}

/// A node may not free a device: that is for an operator.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_frees_no_device() {
    let (started, _dirs) = daemon().await;
    let _base = Base::start(&started).await;
    let refused = ask_as(
        &started,
        &started.handle_of(BASE_ID),
        &started.core_node_name,
        BASE_ID,
        &WriteFreeRequest {
            instance_id: name(BASE_ID),
            endpoint: None,
        },
    )
    .await;
    refused.unwrap_err();
}

/// A live change of the devices of a running writer: a gained device takes its
/// commands and a lost one is free. A change with a device that has another
/// writer changes neither the links nor the set of the writer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_change_links_the_gained_device_and_frees_the_lost_one() {
    let started = empty_daemon().await;
    let coordinator = started.remote_handle("coordinator");
    let participant = async |request: &ParticipantSetsUpdateRequest| {
        change_the_slice(&started, &coordinator, request).await
    };
    begin_the_launch(&started, &coordinator).await;
    let _dirs = nodes(&started).await;
    let base = Base::start(&started).await;
    let device = endpoint(&started).device().clone();
    let _driver = Process::of(&started, DRIVER, "driver").await;
    let _rival = Process::of(&started, DRIVER, "rival").await;
    let (set_tx, set) =
        tokio::sync::watch::channel(BoundSetState::seeded(BoundProducers::default()));
    let _binding = common::AbortOnDrop(
        peppylib::services::binding_update::listen_for_binding_update(
            &started.caller_handle,
            &started.core_node_name,
            "driver",
            common::test_node_target(DRIVER),
            Arc::new(BTreeMap::from([(
                SLOT.to_owned(),
                BindingSlotChannel::new(Cardinality::ZeroOrMore, set_tx),
            )])),
        )
        .await
        .expect("the driver takes sets"),
    );
    start(&started, DRIVER, "driver", &[], common::never()).await;

    participant(&driver_writes_to(&[&device]))
        .await
        .expect("the base is free");
    assert_eq!(base.takes().as_deref(), Some("driver"));
    assert!(set.borrow().producers.contains(&device));

    participant(&driver_writes_to(&[]))
        .await
        .expect("a set may shrink");
    assert_eq!(base.takes(), None);
    assert!(!set.borrow().producers.contains(&device));

    start(&started, DRIVER, "rival", &[&device], common::never()).await;
    let refused = participant(&driver_writes_to(&[&device]))
        .await
        .expect_err("the base has another writer");
    assert!(refused.message().contains("`rival/base`"), "{refused}");
    assert_eq!(base.takes().as_deref(), Some("rival"));
    assert!(!set.borrow().producers.contains(&device));
}

/// A writer whose process ends while the daemon of its device still makes the
/// link is unlinked again once the link is made, and the set with that device is
/// not delivered: a process that started since has no link to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_that_ends_while_its_link_is_made_elsewhere_keeps_none() {
    let started = empty_daemon().await;
    let coordinator = started.remote_handle("coordinator");
    begin_the_launch(&started, &coordinator).await;
    let _dirs = nodes(&started).await;
    let _driver = Process::of(&started, DRIVER, "driver").await;
    let pid = start(&started, DRIVER, "driver", &[], common::never()).await;

    let (called, mut calls) = tokio::sync::mpsc::unbounded_channel();
    let (make, made) = tokio::sync::watch::channel(false);
    let link_called = called.clone();
    let _link = peer_daemon_service(&started, CLOUD, ServiceId::ContractLink, move |_| {
        let mut made = made.clone();
        link_called
            .send(ServiceId::ContractLink)
            .expect("the test runs");
        async move {
            made.wait_for(|made| *made).await.expect("the test runs");
            LinkAck.encode().map_err(attempt_failed)
        }
    })
    .await;
    let _unlink = peer_daemon_service(&started, CLOUD, ServiceId::ContractUnlink, move |_| {
        called
            .send(ServiceId::ContractUnlink)
            .expect("the test runs");
        std::future::ready(LinkAck.encode().map_err(attempt_failed))
    })
    .await;

    let remote_base = base_of(CLOUD).device().clone();
    let update = driver_writes_to(&[&remote_base]);
    let end_meanwhile = async {
        assert_eq!(calls.recv().await, Some(ServiceId::ContractLink));
        signal_process(pid, "-KILL");
        assert_eq!(calls.recv().await, Some(ServiceId::ContractUnlink));
        make.send(true).expect("the link waits");
        assert_eq!(calls.recv().await, Some(ServiceId::ContractUnlink));
    };
    let (updated, ()) = tokio::time::timeout(WAIT, async {
        tokio::join!(
            change_the_slice(&started, &coordinator, &update),
            end_meanwhile
        )
    })
    .await
    .expect("the link of the ended writer is removed after it was made");
    let refused = updated.expect_err("the driver ended");
    assert!(
        refused
            .message()
            .contains("the link was removed while it was made"),
        "{refused}"
    );
}

/// The set of [`SLOT`] of the instance `driver`, as its launch changes it.
fn driver_writes_to(devices: &[&ProducerRef]) -> ParticipantSetsUpdateRequest {
    ParticipantSetsUpdateRequest {
        launch_id: LAUNCH.to_owned(),
        sets: vec![SlotSet {
            instance_id: name("driver"),
            link_id: SLOT.to_owned(),
            producers: set_of(devices),
        }],
    }
}

async fn begin_the_launch(started: &StartedCoreNode, coordinator: &MessengerHandle) {
    reserving(started, coordinator, async || {
        ask_as(
            started,
            coordinator,
            "coordinator",
            CALLER_INSTANCE_ID,
            &ParticipantSliceBeginRequest::new(LAUNCH, Vec::new()),
        )
        .await
        .expect("the slice begins");
    })
    .await;
}

async fn change_the_slice(
    started: &StartedCoreNode,
    coordinator: &MessengerHandle,
    request: &ParticipantSetsUpdateRequest,
) -> Result<(), Failure> {
    reserving(started, coordinator, async || {
        ask_as(
            started,
            coordinator,
            "coordinator",
            CALLER_INSTANCE_ID,
            request,
        )
        .await
        .map(|_| ())
    })
    .await
}

/// Runs `change` while the daemon is reserved for [`LAUNCH`].
async fn reserving<T>(
    started: &StartedCoreNode,
    coordinator: &MessengerHandle,
    change: impl AsyncFnOnce() -> T,
) -> T {
    ask_as(
        started,
        coordinator,
        "coordinator",
        CALLER_INSTANCE_ID,
        &ParticipantReserveRequest::new(LAUNCH, "coordinator"),
    )
    .await
    .expect("the daemon is free");
    let changed = change().await;
    ask_as(
        started,
        coordinator,
        "coordinator",
        CALLER_INSTANCE_ID,
        &ParticipantReleaseRequest::new(LAUNCH),
    )
    .await
    .expect("the daemon is released");
    changed
}

/// A reset leaves no link behind: the same names start again and write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_removes_every_link() {
    let (started, _dirs) = daemon().await;
    let _base = Base::start(&started).await;
    let cloud = Cloud::serve(&started).await;
    let remote = Cloud::writer(&started, "pilot", 7).writer;
    cloud
        .link(&started, &remote, WriteAccess::WhileLinked)
        .await
        .expect("the endpoint is free");
    cloud.says(Says::Nothing);

    ask(&started, &StackResetRequest::new())
        .await
        .expect("the stack resets");
    assert_eq!(writer(&started).await, None);
    assert_eq!(state_of(&started, BASE_ID), None);
}
