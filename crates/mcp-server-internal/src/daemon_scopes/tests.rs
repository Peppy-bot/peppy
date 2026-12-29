//! The scopes of the daemon targets of a server, as the launch gives them,
//! and the entries of these targets behind a real endpoint.

use super::DaemonScopes;
use crate::bridges::{PreparedExposure, PreparedTask, Route, prepare};
use crate::moves::MoveRules;
use crate::serve::{ServeError, register_tasks, register_tools};
use crate::test_support::{LoopbackEndpoint, SimulatedClock};
use config::failure_kind::PeppyFailureKind;
use daemon_config::daemon_interface::DaemonInterface;
use daemon_config::mcp_exposure::PeppyMcpExposureParser;
use peppy_codec::consumer::ConsumerIdentity;
use peppy_mcp_catalog::build_exposure_bundle;
use peppy_mcp_runtime::ExposureServer;
use peppylib::clock::PeppyClock;
use peppylib::messaging::{Failure, MessengerHandle, ProducerRef, SenderTarget};
use peppylib::testing::{
    EphemeralRouter, MockServiceCore, READINESS_TIMEOUT, wait_service_reachable,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const SERVER_INSTANCE: &str = "framework_controls_inst";

/// A scope of the framework's endpoint with two robot options of simulated
/// robots: the OpenArm offers a brain and a recorder as features, the SO-101
/// no feature.
fn simulation_scope() -> Value {
    json!({
        "max_copies": 4,
        "options": [
            {
                "option": "openarm_sim",
                "model": "openarm_v2",
                "description": "A simulated OpenArm v2 standing on the floor",
                "features": [
                    { "feature": "ai_brain", "axis": "brain", "option": "ai_brain_vla",
                      "description": "An AI brain that finds items by words" },
                    { "feature": "recorder", "axis": "recorder", "option": "lerobot_recorder",
                      "description": "A recorder of episodes" },
                ],
            },
            { "option": "so101_sim", "model": "so101",
              "description": "A simulated SO-101 clamped on the edge of a table" },
        ],
    })
}

fn targets() -> BTreeMap<String, DaemonInterface> {
    BTreeMap::from([
        ("stack".to_owned(), DaemonInterface::RobotMembership),
        ("fleet".to_owned(), DaemonInterface::RobotLeases),
    ])
}

fn scopes(entries: &[(&str, Value)]) -> BTreeMap<String, Value> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn scope_refusal(scopes: &BTreeMap<String, Value>) -> String {
    match DaemonScopes::parse(SERVER_INSTANCE, &targets(), scopes) {
        Ok(_) => panic!("the server must not start"),
        Err(error @ ServeError::DaemonScopes { .. }) => error.to_string(),
        Err(other) => panic!("expected a scope refusal, got {other}"),
    }
}

/// A server whose daemon targets have no scope stops, and says which
/// targets lack one and how to give it.
#[test]
fn a_server_without_a_scope_does_not_start() {
    assert_eq!(
        scope_refusal(&scopes(&[("fleet", json!({ "members": ["list"] }))])),
        "the daemon targets cannot be served:\n  - daemon target `stack` (robot_membership:v1) has \
         no scope; give it one in the `daemon_scopes` of instance `framework_controls_inst`, or \
         with a `set_daemon_scopes` adjustment on `framework_controls_inst` in the launcher\nA \
         launch and a join check every scope before they start the server; a server started \
         another way, for example with `peppy node run`, gets its scopes from the runtime \
         configuration of its instance only"
    );
}

/// A scope that does not parse and a scope that names no daemon target stop
/// the server, every problem at once.
#[test]
fn a_server_with_a_bad_scope_does_not_start() {
    let refusal = scope_refusal(&scopes(&[
        ("stack", json!({ "max_copies": 4, "options": [] })),
        ("fleet", json!({ "members": ["fly"] })),
        ("recorder", json!({})),
    ]));
    for expected in [
        "\n  - the scope of daemon target `stack` (robot_membership:v1) does not parse: `options` \
         names no option",
        "; correct it in the `daemon_scopes` of instance `framework_controls_inst`, or in the \
         `set_daemon_scopes` adjustment on `framework_controls_inst` in the launcher",
        "\n  - the scope of daemon target `fleet` (robot_leases:v1) does not parse",
        "\n  - `daemon_scopes.recorder` of instance `framework_controls_inst` names no daemon \
         target of this server; its daemon targets: `fleet`, `stack`",
    ] {
        assert!(
            refusal.contains(expected),
            "{expected}\nmissing from: {refusal}"
        );
    }

    DaemonScopes::parse(
        SERVER_INSTANCE,
        &targets(),
        &scopes(&[
            ("stack", simulation_scope()),
            ("fleet", json!({ "vacant": "the stack has one robot" })),
        ]),
    )
    .expect("scopes that parse start the server");
}

// --- The daemon targets behind a real endpoint.

const CORE_NODE: &str = "cn-desk";
/// The per-boot instance id of the daemon that serves the interfaces.
const DAEMON: &str = "core-boot";

/// The design's `framework/framework_controls.json5`.
const FRAMEWORK_CONTROLS: &str = include_str!(
    "../../../daemon-config-internal/src/daemon_interface/fixtures/framework_controls.json5"
);

/// `framework_controls:v1` served as `serve` serves it, on a loopback port:
/// validated against the interfaces, prepared, its schemas narrowed by
/// the scopes, and each entry bound to the daemon that serves the
/// interfaces on the mesh.
async fn framework_controls_endpoint(
    server: &MessengerHandle,
    scopes: &BTreeMap<String, Value>,
) -> LoopbackEndpoint {
    let mut exposure = prepared_framework_controls();
    DaemonScopes::parse(SERVER_INSTANCE, &targets(), scopes)
        .expect("the scopes parse")
        .narrow(&mut exposure.bundle);
    exposure.drop_unpublished_entries();
    let route = server_route(server, PeppyClock::wall());
    let builder = ExposureServer::builder(exposure.bundle);
    let builder = register_tools(builder, exposure.tools, &route);
    let builder = register_tasks(builder, exposure.tasks, &route);
    LoopbackEndpoint::serve(builder.build().expect("the catalog and the handlers agree")).await
}

/// `framework_controls:v1`, validated against the interfaces and prepared.
fn prepared_framework_controls() -> PreparedExposure {
    let document =
        PeppyMcpExposureParser::from_content(FRAMEWORK_CONTROLS).expect("the fixture parses");
    let validated = build_exposure_bundle(
        &document,
        &[],
        &[
            DaemonInterface::RobotMembership.resolved(),
            DaemonInterface::RobotLeases.resolved(),
        ],
    )
    .expect("the fixture validates against the interfaces");
    prepare(vec![validated])
        .expect("the exposure prepares")
        .remove(0)
}

/// How the server's handlers reach the daemon, on the session `server`, with
/// `clock` the clock of the server's instance.
fn server_route(server: &MessengerHandle, clock: PeppyClock) -> Route {
    let identity = ConsumerIdentity {
        core_node: CORE_NODE.to_owned(),
        instance_id: SERVER_INSTANCE.to_owned(),
    };
    let fleet = daemon_at(DaemonInterface::RobotLeases);
    Route {
        messenger: server.clone(),
        identity: identity.clone(),
        bound_producer: Arc::new(|target| {
            daemon_at(match target {
                "stack" => DaemonInterface::RobotMembership,
                _ => DaemonInterface::RobotLeases,
            })
        }),
        rules: MoveRules::new(server.clone(), identity, fleet).expect("the rules lay out"),
        clock,
    }
}

/// The daemon, at the endpoint that serves `interface`.
fn daemon_at(interface: DaemonInterface) -> ProducerRef {
    ProducerRef::new(CORE_NODE, DAEMON).at(interface.endpoint())
}

/// The work of the daemon, such as a robot that joins the stack, takes the
/// machine's time: its goals count their bounds on the machine's clock, also
/// on a server in a simulation, whose other goals count theirs on the
/// simulation's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_goal_on_the_daemon_counts_its_bound_on_the_machines_clock_in_a_simulation() {
    let router = EphemeralRouter::start()
        .await
        .expect("the ephemeral router starts");
    let server = router.connect().await.expect("the server connects");
    let simulation = SimulatedClock::start(&router).await;
    let route = server_route(&server, simulation.clock.clone());

    let tasks = prepared_framework_controls().tasks;
    assert!(!tasks.is_empty(), "the exposure has goals on the daemon");
    for task in tasks {
        assert_eq!(route.clock_of(&task).origin(), None, "{}", task.name);
        let on_a_contract = PreparedTask {
            on_the_daemon: false,
            ..task
        };
        assert_eq!(
            route.clock_of(&on_a_contract).origin(),
            simulation.clock.origin()
        );
    }
}

/// The scope narrows the input of each entry of a daemon target, so the
/// runtime refuses input outside it before a call reaches the daemon; a
/// vacant target serves no entry; and a call in the scope reaches the
/// daemon's interface as the call of a contract does, with its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_entries_of_a_daemon_target_reach_the_daemon_within_their_scope() {
    let router = EphemeralRouter::start()
        .await
        .expect("the ephemeral router starts");
    let daemon_session = router.connect().await.expect("the daemon connects");
    let server = router.connect().await.expect("the server connects");
    let interface = DaemonInterface::RobotMembership;
    let robot_membership =
        SenderTarget::contract(interface.name(), interface.tag()).expect("a valid identity");
    let list = MockServiceCore::listen(
        &daemon_session,
        CORE_NODE,
        DAEMON,
        robot_membership.clone().at(interface.endpoint()),
        "list",
    )
    .await
    .expect("the daemon serves list");
    wait_service_reachable(
        &server,
        CORE_NODE,
        SERVER_INSTANCE,
        robot_membership,
        "list",
        &daemon_at(interface),
        READINESS_TIMEOUT,
    )
    .await
    .expect("list becomes reachable");
    let endpoint = framework_controls_endpoint(
        &server,
        &scopes(&[
            ("stack", simulation_scope()),
            ("fleet", json!({ "vacant": "the stack has one robot" })),
        ]),
    )
    .await;

    let outside = endpoint
        .answer_of(
            "stack.join",
            json!({ "name": "bravo", "option": "web_commander", "core_node": CORE_NODE, "features": [] }),
        )
        .await;
    assert!(
        outside.get("error").is_some(),
        "an option outside the scope is refused: {outside}"
    );
    let vacant = endpoint.answer_of("fleet.halt", json!({})).await;
    assert!(
        vacant.get("error").is_some() || vacant["result"]["isError"] == true,
        "a vacant target serves no entry: {vacant}"
    );
    assert!(
        list.captured().is_empty(),
        "no refused call reaches the daemon"
    );

    let (listed, ()) = tokio::join!(endpoint.answer_of("stack.list", json!({})), async {
        let (_request, responder) = list
            .next_request(READINESS_TIMEOUT)
            .await
            .expect("the call reaches the daemon");
        responder
            .respond_failure(Failure::new(
                PeppyFailureKind::PreconditionFailed,
                "this machine runs a slice of launch `launch-1`, which `cn-robot` coordinates",
            ))
            .await
            .expect("the daemon answers");
    });
    assert_eq!(listed["result"]["isError"], true, "{listed}");
    let text = listed["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.contains("which `cn-robot` coordinates"),
        "the answer of the daemon reaches the client: {listed}"
    );
    endpoint.stop().await;
}
