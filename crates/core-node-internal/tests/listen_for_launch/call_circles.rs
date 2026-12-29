//! Launches and joins whose links let instances call each other in a circle.

use super::copies::{execute, fleet_launch, participant_request, robot_goal};
use super::*;
use common::{DASHBOARD, LISTENER, MOTION, RELAY, calling_nodes, write_peppy_json5};
use config::node::Cardinality;
use core_node_api::SerializedNodeGraph;
use core_node_api::encoding::StackListRequest;
use peppylib::messaging::BoundSetState;
use peppylib::services::binding_update::BindingSlotChannel;

/// The nodes of the tests in the cache of the daemon, and a launcher that
/// deploys `deployments` and whose other fields are `fields`.
fn launcher_of(
    started: &StartedCoreNode,
    deployments: &str,
    fields: &str,
) -> (tempfile::TempDir, PathBuf) {
    let directory = tempdir().unwrap();
    let contract = directory.path().join("motion.json5");
    fs::write(&contract, MOTION).unwrap();
    let nodes = calling_nodes().map(|(name, manifest)| {
        let node = directory.path().join(name);
        fs::create_dir(&node).unwrap();
        write_peppy_json5(&node, &manifest);
        (name, node)
    });
    nodes
        .iter()
        .fold(TestPackagesCache::new(), |cache, (name, node)| {
            cache.fs_entry(name, "v1", node)
        })
        .contract_fs_entry("motion", "v1", &contract, MOTION)
        .write(&started.peppy_dirs);
    let launcher = directory.path().join("fleet.json5");
    let text = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [{deployments}],
            {fields}
        }}"#
    );
    fs::write(&launcher, text).unwrap();
    (directory, launcher)
}

/// A deployment of `node` with each `(instance id, links)` of `instances`.
fn deploy(node: &str, instances: &[(&str, &str)]) -> String {
    let instances: String = instances
        .iter()
        .map(|(id, links)| format!(r#"{{ instance_id: "{id}", links: {{ {links} }} }},"#))
        .collect();
    format!(r#"{{ source: {{ name: "{node}", tag: "v1" }}, instances: [{instances}] }},"#)
}

fn circle(links: &str) -> String {
    format!(
        "these links let instances call each other in a circle, in which each can wait for the \
         next one for ever: {links}. Remove one of these links"
    )
}

/// The instances of the stack, but the daemon itself.
async fn instances(started: &StartedCoreNode) -> Vec<String> {
    let list = participant_request(started, &StackListRequest::new()).await;
    let graph: SerializedNodeGraph = serde_json::from_str(&list.graph_json).expect("a graph");
    let mut ids: Vec<_> = graph
        .nodes
        .into_iter()
        .filter(|node| [RELAY, DASHBOARD, LISTENER].contains(&node.name.as_str()))
        .flat_map(|node| node.instances)
        .map(|instance| instance.instance_id)
        .collect();
    ids.sort();
    ids
}

/// A launch starts nothing when two of its instances call each other: over the
/// contract that they both implement, or over it in one direction and over a
/// direct link in the other.
#[tokio::test]
async fn a_launch_whose_instances_call_each_other_fails() {
    for (deployments, links) in [
        (
            deploy(
                RELAY,
                &[
                    ("alpha", r#"peers: ["bravo/left"]"#),
                    ("bravo", r#"peers: ["alpha/right"]"#),
                ],
            ),
            "`alpha.links.peers` calls `bravo`, `bravo.links.peers` calls `alpha`",
        ),
        (
            deploy(RELAY, &[("alpha", r#"peers: ["panel"]"#)])
                + &deploy(DASHBOARD, &[("panel", r#"relays: ["alpha"]"#)]),
            "`alpha.links.peers` calls `panel`, `panel.links.relays` calls `alpha`",
        ),
    ] {
        let started = start_core_node_with_mock_messenger().await;
        let (_directory, launcher) = launcher_of(&started, &deployments, "");
        let refused = execute(&started, &fleet_launch(launcher, "circle-test")).await;
        refused.assert_failed(PeppyFailureKind::Rejected, &circle(links));
        assert_eq!(instances(&started).await, [""; 0]);
    }
}

/// Two instances that listen to each other start, and so does a relay that
/// calls another one, over the contract that both implement in two slots.
#[tokio::test]
async fn a_launch_of_instances_that_call_nobody_back_completes() {
    let started = start_core_node_with_mock_messenger().await;
    let deployments = deploy(
        LISTENER,
        &[
            ("listener_1", r#"peers: ["listener_2"]"#),
            ("listener_2", r#"peers: ["listener_1", "alpha/left"]"#),
        ],
    ) + &deploy(
        RELAY,
        &[
            ("alpha", r#"peers: ["bravo/left", "bravo/right"]"#),
            ("bravo", "peers: []"),
        ],
    );
    let (_directory, launcher) = launcher_of(&started, &deployments, "");
    let mut responders = Vec::new();
    for (node, id) in [
        (LISTENER, "listener_1"),
        (LISTENER, "listener_2"),
        (RELAY, "alpha"),
        (RELAY, "bravo"),
    ] {
        responders.extend(answer_readiness(&started, node, id).await);
    }
    let launched = execute(&started, &fleet_launch(launcher, "no-circle-test")).await;
    launched.assert_completed();
    assert_eq!(
        instances(&started).await,
        ["alpha", "bravo", "listener_1", "listener_2"]
    );
}

/// A robot does not join when the link that it adds to an instance of the stack
/// closes a circle of three: the stack instance, its relay and its dashboard.
/// The same robot joins without that link.
#[tokio::test]
async fn a_join_that_closes_a_circle_of_three_fails() {
    let started = start_core_node_with_mock_messenger().await;
    let robot = |added: &str| {
        let relay = deploy(RELAY, &[("relay", r#"peers: ["panel"]"#)]);
        let panel = deploy(DASHBOARD, &[("panel", r#"relays: ["hub"]"#)]);
        format!(
            "{{
                deployments: [{relay} {panel}],
                {added}
            }}"
        )
    };
    let added = r#"adjustments: [{ target: "hub", add_links: { peers: ["relay/left"] } }],"#;
    let robots = format!(
        r#"components: [{{ name: "robot", cardinality: "zero_or_more", options: {{
            closing: {}, open: {},
        }} }}],"#,
        robot(added),
        robot(""),
    );
    let hub = deploy(RELAY, &[("hub", "peers: []")]);
    let (_directory, launcher) = launcher_of(&started, &hub, &robots);
    let mut responders = answer_readiness(&started, RELAY, "hub").await;
    let (held, peers) = tokio::sync::watch::channel(BoundSetState::seeded(
        config::runtime::BoundProducers::default(),
    ));
    let slots = [(
        "peers".to_owned(),
        BindingSlotChannel::new(Cardinality::ZeroOrMore, held),
    )];
    responders.push(AbortOnDrop(
        peppylib::services::binding_update::listen_for_binding_update(
            &MessengerHandle::from_shared(Arc::clone(&started.shared_messenger)),
            &started.core_node_name,
            "hub",
            common::test_node_target(RELAY),
            Arc::new(slots.into()),
        )
        .await
        .expect("the hub takes the changes of its slot"),
    ));
    for (node, id) in [(RELAY, "bravo_relay"), (DASHBOARD, "bravo_panel")] {
        responders.extend(answer_readiness(&started, node, id).await);
    }
    let launch = fleet_launch(launcher, "join-circle-test");
    execute(&started, &launch).await.assert_completed();

    let refused = execute(&started, &robot_goal("alpha", "closing")).await;
    refused.assert_failed(
        PeppyFailureKind::Rejected,
        &circle(
            "`alpha_panel.links.relays` calls `hub`, `hub.links.peers` calls `alpha_relay`, \
             `alpha_relay.links.peers` calls `alpha_panel`",
        ),
    );
    assert_eq!(instances(&started).await, ["hub"]);
    assert_eq!(peers.borrow().producers.iter().count(), 0);

    let joined = execute(&started, &robot_goal("bravo", "open")).await;
    joined.assert_completed();
    assert_eq!(
        instances(&started).await,
        ["bravo_panel", "bravo_relay", "hub"]
    );
}
