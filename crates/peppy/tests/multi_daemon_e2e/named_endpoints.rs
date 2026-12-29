//! Named endpoints and call circles between two machines. The nodes are the
//! Python fixtures `hosting_simulator`, `hosted_rig` and `relay_station`.

use super::*;

pub(super) const HOSTED_RIGS_LAUNCHER_FILE: &str = "hosted_rigs.json5";
/// One simulator, and robots that join it. A `rig` reads and moves its own
/// arm. A `wrong_rig` links to a limb that it does not have.
pub(super) const HOSTED_RIGS_LAUNCHER: &str = r#"{
  peppy_schema: "launcher/v1",
  description: ["A test launcher."],
  deployments: [{ source: { name: "hosting_simulator", tag: "v1" },
    instances: [{ instance_id: "simulator_inst" }] }],
  components: [{ name: "robot", cardinality: "zero_or_more", options: {
    rig: { deployments: [{ source: { name: "hosted_rig", tag: "v1" },
      instances: [{ instance_id: "rig_inst",
        links: { simulation: "simulator_inst", limb: "simulator_inst/limbs/arm" } }] }] },
    wrong_rig: { deployments: [{ source: { name: "hosted_rig", tag: "v1" },
      instances: [{ instance_id: "rig_inst",
        links: { simulation: "simulator_inst", limb: "simulator_inst/limbs/tail" } }] }] }
  } }]
}"#;

pub(super) const RELAY_CIRCLE_LAUNCHER_FILE: &str = "relay_circle.json5";
pub(super) const RELAY_LINE_LAUNCHER_FILE: &str = "relay_line.json5";

/// Two relay stations, `near_inst` and one behind the `peer` label. The near
/// one calls both slots of the far one, which calls `far_links`. A `closing`
/// station that joins calls the near one and is called by the far one.
pub(super) fn relay_launcher(far_links: &str) -> String {
    format!(
        r#"{{
  peppy_schema: "launcher/v1",
  description: ["A test launcher."],
  core_nodes: ["{PEER_LABEL}"],
  deployments: [{{ source: {{ name: "relay_station", tag: "v1" }}, instances: [
    {{ instance_id: "near_inst", links: {{ next: ["far_inst/left", "far_inst/right"] }} }},
    {{ instance_id: "far_inst", core_node: "{PEER_LABEL}", links: {{ next: [{far_links}] }} }}
  ] }}],
  components: [{{ name: "station", cardinality: "zero_or_more", options: {{
    closing: {{
      deployments: [{{ source: {{ name: "relay_station", tag: "v1" }},
        instances: [{{ instance_id: "station_inst", links: {{ next: ["near_inst/left"] }} }}] }}],
      adjustments: [{{ target: "far_inst", add_links: {{ next: ["station_inst/right"] }} }}]
    }},
    end: {{
      deployments: [{{ source: {{ name: "relay_station", tag: "v1" }},
        instances: [{{ instance_id: "station_inst", links: {{ next: [] }} }}] }}],
      adjustments: [{{ target: "far_inst", add_links: {{ next: ["station_inst/right"] }} }}]
    }}
  }} }}]
}}"#
    )
}

const SIMULATOR: &str = "simulator_inst";

/// Waits until the rig of `robot` read its arm in `life` and moved it.
async fn wait_until_rig_works(daemon: &Daemon, robot: &str, life: u32) -> String {
    let rig = format!("{robot}_rig_inst");
    for line in [
        format!("[hosted-rig] reads limbs/{robot}.arm in life {life}\n"),
        format!("[hosted-rig] nudged limbs/{robot}.arm\n"),
        format!("[hosted-rig] moved limbs/{robot}.arm in steps [1, 2, 3]\n"),
    ] {
        daemon.wait_for_node_log(&rig, &line).await;
    }
    daemon.node_log(&rig).await
}

/// One simulator hosts the robots of two machines: each rig reads, nudges and
/// moves its own arm only, the arm of a robot that leaves rests while the
/// other robot goes on, and the robot that comes back under the same name
/// reads its new life alone. A robot with a wrong part leaves nothing on the
/// machine it was placed on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_simulator_hosts_the_robots_of_two_machines_at_named_endpoints() {
    let federation = start_federation("peppy-named-endpoints").await;
    let (robot, cloud) = (&federation.robot, &federation.cloud);
    let launcher = container_launcher(HOSTED_RIGS_LAUNCHER_FILE);
    require_success(
        robot.peppy(&["stack", "launch", &launcher]).await,
        "launch the simulator",
    );
    let alpha_on_cloud = format!("rig:alpha@{}", federation.cloud_core_node);
    for rig in [alpha_on_cloud.as_str(), "rig:bravo"] {
        require_success(robot.peppy(&["stack", "join", rig]).await, rig);
    }
    wait_until_rig_works(cloud, "alpha", 1).await;
    wait_until_rig_works(robot, "bravo", 2).await;
    let simulated = robot.node_log(SIMULATOR).await;
    for nudge in [
        "limbs/alpha.arm nudged by alpha_rig_inst",
        "limbs/bravo.arm nudged by bravo_rig_inst",
    ] {
        assert!(simulated.contains(nudge), "no `{nudge}` in:\n{simulated}");
    }
    assert_eq!(simulated.matches(" nudged by ").count(), 2, "{simulated}");

    let wrong_on_cloud = format!("wrong_rig:charlie@{}", federation.cloud_core_node);
    let refused = robot.peppy(&["stack", "join", &wrong_on_cloud]).await;
    assert!(!refused.success(), "{}", refused.text);
    let reason = "`simulator_inst` offers no `tail` at `limbs` for `charlie`: it offers `arm`";
    assert!(refused.text.contains(reason), "{}", refused.text);
    cloud.wait_until_holding_none(&["charlie_rig_inst"]).await;
    robot
        .wait_for_node_log(SIMULATOR, "[hosting-simulator] charlie left\n")
        .await;
    let listed = robot.stack_list_json("the refused robot is no copy").await;
    let coordinator = coordinator_section(&listed, &federation.robot_core_node);
    assert_eq!(copy_names(&coordinator), ["alpha", "bravo"]);

    require_success(
        robot.peppy(&["stack", "remove", "alpha"]).await,
        "remove alpha",
    );
    robot
        .wait_for_node_log(SIMULATOR, "[hosting-simulator] alpha left\n")
        .await;
    require_success(
        robot.peppy(&["stack", "join", &alpha_on_cloud]).await,
        "alpha joins again",
    );
    // The first life was alpha's, the second bravo's and the third charlie's.
    let second_stay = wait_until_rig_works(cloud, "alpha", 4).await;
    assert_eq!(second_stay.matches(" reads ").count(), 1, "{second_stay}");

    let bravo = robot.node_log("bravo_rig_inst").await;
    assert_eq!(bravo.matches(" reads ").count(), 1, "{bravo}");
    assert!(!bravo.contains("alpha"), "{bravo}");
    let simulated = robot.node_log(SIMULATOR).await;
    assert!(
        !simulated.contains("limbs/bravo.arm rests"),
        "bravo keeps its reader:\n{simulated}"
    );
}

/// A relay station calls another over the contract that both implement in two
/// slots. A circle of calls is refused wherever its stations run: one of two
/// stations at launch, and one of three that a join would close.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_circle_of_calls_between_two_machines_is_refused() {
    let federation = start_federation("peppy-call-circles").await;
    let (robot, cloud) = (&federation.robot, &federation.cloud);
    let placement = format!("{PEER_LABEL}@{}", federation.cloud_core_node);
    let launch = async |file| {
        let launcher = container_launcher(file);
        robot
            .peppy(&["stack", "launch", "--place", &placement, &launcher])
            .await
    };

    let refused = launch(RELAY_CIRCLE_LAUNCHER_FILE).await;
    assert!(!refused.success(), "{}", refused.text);
    for call in [
        "`near_inst.links.next` calls `far_inst`",
        "`far_inst.links.next` calls `near_inst`",
    ] {
        assert!(refused.text.contains(call), "{}", refused.text);
    }
    robot.wait_until_holding_none(&["near_inst"]).await;
    cloud.wait_until_holding_none(&["far_inst"]).await;

    require_success(
        launch(RELAY_LINE_LAUNCHER_FILE).await,
        "launch two stations in a line",
    );
    for slot in ["left", "right"] {
        let answer = format!("[relay-station] far_inst/{slot} answers\n");
        robot.wait_for_node_log("near_inst", &answer).await;
    }

    let refused = robot.peppy(&["stack", "join", "closing:alpha"]).await;
    assert!(!refused.success(), "{}", refused.text);
    for call in [
        "`near_inst.links.next` calls `far_inst`",
        "`far_inst.links.next` calls `alpha_station_inst`",
        "`alpha_station_inst.links.next` calls `near_inst`",
    ] {
        assert!(refused.text.contains(call), "{}", refused.text);
    }
    robot.wait_until_holding_none(&["alpha_station_inst"]).await;

    require_success(
        robot.peppy(&["stack", "join", "end:bravo"]).await,
        "a station that calls nothing joins at the end of the line",
    );
    let log = cloud
        .wait_for_node_log(
            "far_inst",
            "[relay-station] bravo_station_inst/right answers\n",
        )
        .await;
    assert!(!log.contains("alpha_station_inst"), "{log}");
}
