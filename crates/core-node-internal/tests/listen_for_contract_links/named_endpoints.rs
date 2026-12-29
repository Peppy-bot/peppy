//! The named endpoints that one slot of a simulator offers for each robot, and
//! the nodes that read them.

use super::*;
use core_node_api::encoding::{
    EndpointOfferRequest, EndpointWithdrawRequest, OfferedSlot, StackListRequest,
};
use core_node_api::{InstanceHealth, SerializedInstance, SerializedNodeGraph};

const SIMULATOR: &str = "simulator";
const SIMULATOR_ID: &str = "sim_inst";
/// The slot of [`SIMULATOR`] that offers a base for each robot.
const BASES: &str = "bases";
const VIEWER: &str = "viewer";

/// The daemon of the tests with [`SIMULATOR`] and [`VIEWER`].
async fn daemon_with_a_simulator() -> (StartedCoreNode, Vec<TempDir>) {
    let started = empty_daemon().await;
    let nodes = [
        TestNode::device(SIMULATOR, BASES, Cardinality::ZeroOrMore),
        TestNode::reader(VIEWER),
    ];
    let directories = add_nodes(&started, &nodes).await;
    (started, directories)
}

/// Whether something is linked to an endpoint, each time that the simulator
/// hears of it.
type Told = Arc<Mutex<Vec<(String, bool)>>>;

struct Simulator {
    told: Told,
    _mocks: (Process, Mock),
}

impl Simulator {
    async fn start(started: &StartedCoreNode) -> Self {
        let told = Told::default();
        let heard = Arc::clone(&told);
        let mocks = (
            Process::of(started, SIMULATOR, SIMULATOR_ID).await,
            node_service_mock(
                started,
                SIMULATOR,
                SIMULATOR_ID,
                ServiceId::EndpointUpdate.name(),
                move |context| {
                    let request = EndpointUpdateRequest::decode(&context.message().payload_bytes())
                        .expect("a state");
                    let told = (request.endpoint.to_string(), request.state.linked);
                    heard.lock().unwrap().push(told);
                    std::future::ready(LinkAck.encode().map_err(attempt_failed))
                },
            )
            .await,
        );
        start(started, SIMULATOR, SIMULATOR_ID, &[], common::never()).await;
        Self {
            told,
            _mocks: mocks,
        }
    }

    async fn ask<R: ServiceRequest>(started: &StartedCoreNode, request: &R) {
        ask_as(
            started,
            &started.handle_of(SIMULATOR_ID),
            &started.core_node_name,
            SIMULATOR_ID,
            request,
        )
        .await
        .unwrap_or_else(|failure| panic!("the daemon takes the call: {failure}"));
    }

    /// Offers `parts` for `copy`, as the `group`th group of its process.
    async fn offer(started: &StartedCoreNode, group: u64, copy: &str, parts: &[&str]) {
        let request = EndpointOfferRequest {
            group,
            copy: Some(name(copy)),
            slots: vec![OfferedSlot {
                slot: name(BASES),
                parts: parts.iter().map(|part| name(part)).collect(),
            }],
        };
        Self::ask(started, &request).await;
    }

    async fn withdraw(started: &StartedCoreNode, group: u64, copy: &str) {
        let copy = Some(name(copy));
        Self::ask(started, &EndpointWithdrawRequest { group, copy }).await;
    }

    async fn wait_until_told(&self, endpoint: &str, linked: bool) {
        common::poll_until(WAIT, "the simulator hears of the link", || {
            let told = self.told.lock().unwrap();
            let last = told.iter().rfind(|(told, _)| told == endpoint)?;
            (last.1 == linked).then_some(())
        })
        .await;
    }
}

/// The base `member` of the simulator that runs on `core_node`.
fn base_at(core_node: &str, member: &str) -> ProducerRef {
    let endpoint = format!("{BASES}/{member}").parse().expect("an endpoint");
    ProducerRef::new(core_node, SIMULATOR_ID).at(endpoint)
}

async fn listed(started: &StartedCoreNode, instance_id: &str) -> SerializedInstance {
    let answer = ask(started, &StackListRequest::new())
        .await
        .expect("a list");
    let graph: SerializedNodeGraph = serde_json::from_str(&answer.graph_json).expect("a graph");
    graph
        .nodes
        .into_iter()
        .flat_map(|node| node.instances)
        .find(|instance| instance.instance_id == instance_id)
        .unwrap_or_else(|| panic!("`{instance_id}` is listed"))
}

/// Why the link of the viewer `instance_id` is not ready, or `None` when it is.
async fn waits_for(started: &StartedCoreNode, instance_id: &str) -> Option<String> {
    let instance = listed(started, instance_id).await;
    let mut unready = instance.unready_links.clone();
    let expected = if unready.is_empty() {
        InstanceHealth::Healthy
    } else {
        InstanceHealth::NotReady
    };
    assert_eq!(instance.health(), Some(expected));
    let link = unready.pop()?;
    assert_eq!(unready, [], "the viewer has one link");
    assert_eq!(link.link_id, SLOT);
    Some(link.reason)
}

async fn start_viewer(started: &StartedCoreNode, instance_id: &str, base: &ProducerRef) -> Process {
    let process = Process::of(started, VIEWER, instance_id).await;
    start(started, VIEWER, instance_id, &[base], common::never()).await;
    process
}

/// A viewer starts before its simulator and before its robot, says what it
/// waits for, and is ready while the robot is attached. The simulator hears of
/// the first reader of a base and of the loss of the last one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_is_ready_while_its_robot_is_attached() {
    let (started, _dirs) = daemon_with_a_simulator().await;
    let of_alpha = base_at(&started.core_node_name, "alpha.base");
    let _early = start_viewer(&started, "early", &of_alpha).await;
    let absent = "`alpha` is not attached to `sim_inst` yet";
    assert_eq!(waits_for(&started, "early").await.as_deref(), Some(absent));

    let simulator = Simulator::start(&started).await;
    assert_eq!(waits_for(&started, "early").await.as_deref(), Some(absent));

    Simulator::offer(&started, 1, "alpha", &["base", "mast"]).await;
    assert_eq!(waits_for(&started, "early").await, None);
    simulator.wait_until_told("bases/alpha.base", true).await;

    let _late = start_viewer(&started, "late", &of_alpha).await;
    assert_eq!(waits_for(&started, "late").await, None);
    stop(&started, "early").await;
    stop(&started, "late").await;
    simulator.wait_until_told("bases/alpha.base", false).await;
    let told = simulator.told.lock().unwrap().clone();
    assert!(
        !told.contains(&("bases/alpha.mast".to_owned(), true)),
        "nobody reads the mast: {told:?}"
    );
    let base: Vec<bool> = told
        .iter()
        .filter(|(endpoint, _)| endpoint == "bases/alpha.base")
        .map(|(_, linked)| *linked)
        .collect();
    assert_eq!(
        base.chunk_by(|a, b| a == b)
            .map(|run| run[0])
            .collect::<Vec<_>>(),
        [true, false],
        "one reader of two is left in between"
    );
}

/// The robot leaves and another one of its name joins without the part: its
/// reader waits, then says what the robot has. Another robot changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_of_a_part_that_its_robot_does_not_have_says_what_it_has() {
    let (started, _dirs) = daemon_with_a_simulator().await;
    let _simulator = Simulator::start(&started).await;
    Simulator::offer(&started, 1, "alpha", &["base"]).await;
    let base = base_at(&started.core_node_name, "alpha.base");
    let _viewer = start_viewer(&started, "viewer", &base).await;
    assert_eq!(waits_for(&started, "viewer").await, None);

    Simulator::offer(&started, 2, "bravo", &["base"]).await;
    assert_eq!(waits_for(&started, "viewer").await, None);
    Simulator::withdraw(&started, 1, "alpha").await;
    assert_eq!(
        waits_for(&started, "viewer").await.as_deref(),
        Some("`alpha` is not attached to `sim_inst` yet")
    );

    Simulator::offer(&started, 3, "alpha", &["left_arm", "mast"]).await;
    Simulator::withdraw(&started, 1, "alpha").await;
    assert_eq!(
        waits_for(&started, "viewer").await.as_deref(),
        Some("`sim_inst` offers no `base` at `bases` for `alpha`: it offers `left_arm`, `mast`"),
        "a late withdrawal of the first robot leaves the next one"
    );
    assert_eq!(
        state_of(&started, "viewer"),
        Some(InstanceState::Running),
        "a link that is not ready stops nobody"
    );
}

/// A reader on another machine is linked by its daemon, and counts while that
/// daemon is reachable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_reader_counts_while_its_daemon_is_reachable() {
    let (started, _dirs) = daemon_with_a_simulator().await;
    let simulator = Simulator::start(&started).await;
    Simulator::offer(&started, 1, "alpha", &["base"]).await;
    let cloud = Cloud::serve(&started).await;
    let presence = CoreNodePresenceMessenger::declare(&cloud.handle, CLOUD, &cloud.boot)
        .await
        .expect("the daemon is present");
    let request = ContractLinkRequest {
        endpoint: ContractEndpoint::at(
            base_at(&started.core_node_name, "alpha.base"),
            ContractKey::new("drive_link", "v1"),
        )
        .expect("an endpoint"),
        consumer: Cloud::writer(&started, "remote", 7).writer,
        access: LinkAccess::Read,
    };
    cloud.ask(&started, &request).await.expect("a reader");
    simulator.wait_until_told("bases/alpha.base", true).await;

    drop(presence);
    simulator.wait_until_told("bases/alpha.base", false).await;
    let _presence = CoreNodePresenceMessenger::declare(&cloud.handle, CLOUD, &cloud.boot)
        .await
        .expect("the daemon is present again");
    simulator.wait_until_told("bases/alpha.base", true).await;
}

/// The daemon of a device lost its links when it started again: the daemon of
/// the reader makes them once more, and says meanwhile what is out of reach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_daemon_that_starts_again_gets_the_links_of_its_readers() {
    let (started, _dirs) = daemon_with_a_simulator().await;
    let cloud = Cloud::serve(&started).await;
    let (linked, mut links) = tokio::sync::mpsc::unbounded_channel();
    let _links = peer_daemon_service(&started, CLOUD, ServiceId::ContractLink, move |context| {
        let request =
            ContractLinkRequest::decode(&context.message().payload_bytes()).expect("a link");
        linked.send(request).expect("the test runs");
        std::future::ready(LinkAck.encode().map_err(attempt_failed))
    })
    .await;
    let presence = CoreNodePresenceMessenger::declare(&cloud.handle, CLOUD, &cloud.boot)
        .await
        .expect("the daemon is present");
    let base = base_at(CLOUD, "alpha.base");
    let _viewer = start_viewer(&started, "viewer", &base).await;
    let first = next_link(&mut links).await;
    assert_eq!(first.endpoint.device(), &base);
    assert_eq!(first.access, LinkAccess::Read);
    assert_eq!(first.consumer.instance.instance_id, "viewer");

    drop(presence);
    let out_of_reach = async {
        while waits_for(&started, "viewer").await.as_deref()
            != Some("the daemon of `sim_inst/bases/alpha.base@cloud` is out of reach")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(WAIT, out_of_reach)
        .await
        .expect("the viewer says that the daemon is gone");
    while links.try_recv().is_ok() {}
    let _presence = CoreNodePresenceMessenger::declare(&cloud.handle, CLOUD, "cloud-next-boot")
        .await
        .expect("the next start of the daemon is present");
    assert_eq!(next_link(&mut links).await, first);
}

async fn next_link(
    links: &mut tokio::sync::mpsc::UnboundedReceiver<ContractLinkRequest>,
) -> ContractLinkRequest {
    tokio::time::timeout(WAIT, links.recv())
        .await
        .expect("the daemon is asked for the link")
        .expect("the test runs")
}
