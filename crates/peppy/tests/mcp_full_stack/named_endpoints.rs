//! Named endpoints end to end: one simulator process hosts the arms of several
//! robots, and the daemon, the command line and the MCP server reach each arm
//! by its name. The nodes are in `fixtures/named_endpoints`.

use super::*;
use peppy::commands::node::{NodeCommand, NodeCommands};

const SIMULATOR: &str = "simulator_inst";
const DIRECTOR: &str = "director_inst";
/// Reads the arm of alpha, from before alpha joins.
const WATCHER: &str = "watcher_inst";
/// Reads a limb that alpha does not have.
const STRANGER: &str = "stranger_inst";

const NODES: [&str; 4] = [
    "limb_simulator",
    "limb_robot",
    "limb_watcher",
    "limb_director",
];

/// Puts the contracts, the exposure and the compiled nodes of the fixture into
/// the hub of `stack`.
fn stage_limb_nodes(stack: &Stack) {
    let hub = stack.hub.path();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/named_endpoints");
    for documents in ["contracts", "exposures"] {
        for document in fs::read_dir(fixture.join(documents)).expect("the fixture documents") {
            let document = document.expect("a fixture document");
            fs::copy(
                document.path(),
                hub.join(documents).join(document.file_name()),
            )
            .expect("copy a fixture document");
        }
    }
    let node_dirs = NODES.map(|node| {
        let (source, node_dir) = (
            fixture.join("nodes").join(node),
            hub.join("nodes").join(node),
        );
        fs::create_dir_all(node_dir.join("src")).expect("create the node directory");
        fs::copy(
            source.join(NODE_CONFIG_FILE),
            node_dir.join(NODE_CONFIG_FILE),
        )
        .expect("copy the manifest");
        fs::copy(source.join("main.rs"), node_dir.join("src/main.rs")).expect("copy the source");
        fs::write(node_dir.join("Cargo.toml"), provider_cargo_toml(node))
            .expect("write the crate manifest");
        node_dir
    });
    super::super::common::seed_docs_repo(&stack.serve, &stack.ctx, hub);
    for (node, node_dir) in NODES.iter().zip(&node_dirs) {
        NodeCommand {
            command: NodeCommands::Sync {
                path: None,
                include_repositories: false,
            },
        }
        .execute(&super::super::common::serve_app_context(
            &stack.serve,
            node_dir,
        ))
        .unwrap_or_else(|error| panic!("sync {node}: {error}"));
        point_manifest_at_binary(node_dir, &compile_node(node_dir, node, node));
    }
    super::super::common::seed_docs_repo(&stack.serve, &stack.ctx, hub);
}

/// The simulator, a lease holder, the MCP server on `port`, a robot outside
/// any copy, and two readers of alpha, which is no robot of the launch. The
/// option `arm_robot` brings a robot, and `wrong_robot` a robot whose watcher
/// reads a limb that the robot does not have.
fn limb_launcher(port: u16) -> String {
    let robot = |watcher: &str| {
        format!(
            r#"{{
                deployments: [
                    {{ source: {{ name: "limb_robot:v1" }}, instances: [
                        {{ instance_id: "robot_inst", links: {{ simulation: "{SIMULATOR}" }} }},
                    ] }},
                    {watcher}
                ],
                adjustments: [
                    {{ target: "mcp_server", add_links: {{ arm: ["{SIMULATOR}/limbs/arm"] }} }},
                ],
            }}"#
        )
    };
    let (arm_robot, wrong_robot) = (
        robot(""),
        robot(&format!(
            r#"{{ source: {{ name: "limb_watcher:v1" }}, instances: [
                {{ instance_id: "tail_watcher", links: {{ limb: "{SIMULATOR}/limbs/tail" }} }},
            ] }},"#
        )),
    );
    format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            {{
                name: "robot",
                cardinality: "zero_or_more",
                options: {{ arm_robot: {arm_robot}, wrong_robot: {wrong_robot} }},
            }},
        ],
        deployments: [
            {{ source: {{ name: "limb_simulator:v1" }}, instances: [{{ instance_id: "{SIMULATOR}" }}] }},
            {{ source: {{ name: "limb_director:v1" }}, instances: [
                {{ instance_id: "{DIRECTOR}", daemon_scopes: {{ fleet: {{ members: ["lease"] }} }} }},
            ] }},
            {{ source: {{ name: "limb_robot:v1" }}, instances: [
                {{ instance_id: "lone_robot", links: {{ simulation: "{SIMULATOR}" }} }},
            ] }},
            {{ source: {{ name: "limb_watcher:v1" }}, instances: [
                {{ instance_id: "{WATCHER}", links: {{ limb: "{SIMULATOR}/limbs/alpha.arm" }} }},
                {{ instance_id: "{STRANGER}", links: {{ limb: "{SIMULATOR}/limbs/alpha.tail" }} }},
            ] }},
            {{ source: {{ exposures: ["limb_controls:v1"] }}, instances: [
                {{ instance_id: "mcp_server", arguments: {{ port: {port} }} }},
            ] }},
        ],
    }}"#
    )
}

/// The health that `peppy stack list` gives `instance_id`, and why each of its
/// links is not ready.
async fn health_of(stack: &Stack, instance_id: &str) -> (String, Vec<String>) {
    let report = list_nodes_json_collecting(&stack.ctx)
        .await
        .expect("stack list answers");
    let listed: Value = serde_json::from_str(&report.output).expect("the list is JSON");
    let instance = listed["core_nodes"][0]["stack"]["nodes"]
        .as_array()
        .expect("the nodes of the stack")
        .iter()
        .flat_map(|node| node["instances"].as_array().expect("the instances"))
        .find(|instance| instance["instance_id"] == instance_id)
        .unwrap_or_else(|| panic!("`{instance_id}` is not in {listed}"));
    let reasons = instance["unready_links"]
        .as_array()
        .map(|links| {
            links
                .iter()
                .map(|link| link["reason"].as_str().expect("a reason").to_owned())
                .collect()
        })
        .unwrap_or_default();
    let health = instance["health"].as_str().expect("a health word");
    (health.to_owned(), reasons)
}

/// The next `count` states that the watcher read.
async fn sightings(stack: &Stack, count: usize) -> Vec<Value> {
    echo_messages(
        &stack.ctx,
        EchoParams {
            target: super::super::common::link_target(WATCHER),
            topic: "seen".to_owned(),
        },
        count,
    )
    .await
    .expect("the watcher tells what it reads")
}

fn arm(endpoint: &str) -> String {
    format!("{SIMULATOR}/limbs/{endpoint}")
}

/// Asserts that the command line moves the arm at `endpoint`, with a service
/// and with an action, and that this arm answers.
async fn assert_moves(stack: &Stack, endpoint: &str) {
    let limb = format!("limbs/{endpoint}");
    let (lines, ended) = node_call(stack, &arm(endpoint), "nudge", &[]).await;
    ended.unwrap_or_else(|error| panic!("nudge {endpoint}: {error}"));
    assert_eq!(
        lines,
        [json!({ "outcome": "completed", "response": { "limb": limb } })]
    );
    let (lines, ended) = node_call(stack, &arm(endpoint), "move_to", &["steps=2"]).await;
    ended.unwrap_or_else(|error| panic!("move {endpoint}: {error}"));
    assert_eq!(
        lines,
        [
            json!({ "feedback": { "step": 1 } }),
            json!({ "feedback": { "step": 2 } }),
            json!({ "outcome": "completed", "result": { "limb": limb } }),
        ]
    );
}

/// Asserts that the lease of the robot of `endpoint` refuses the service and
/// the action of the command line.
async fn assert_leased(stack: &Stack, endpoint: &str) {
    for (member, settings) in [("nudge", &[][..]), ("move_to", &["steps=2"])] {
        let (lines, ended) = node_call(stack, &arm(endpoint), member, settings).await;
        let error = ended.expect_err("the lease refuses the call");
        assert_eq!(error.exit_code(), CallEnd::Refused.exit_code(), "{error}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["failure_kind"], "leased", "{lines:?}");
    }
}

/// The call `member` of the director for `robot`, which succeeds.
async fn direct(stack: &Stack, member: &str, robot: &str) {
    let (_, ended) = node_call(stack, DIRECTOR, member, &[&format!("robot={robot}")]).await;
    ended.unwrap_or_else(|error| panic!("{member} {robot}: {error}\n{}", stack.run_logs()));
}

async fn nudge_over_mcp(
    client: &mcp_test_support::Client,
    robot: &str,
) -> rmcp::model::CallToolResult {
    client
        .call_tool(
            CallToolRequestParams::new("arm.nudge")
                .with_arguments(object(json!({ "robot": robot }))),
        )
        .await
        .expect("the tool answers")
}

/// Starts `arm.move_to` of `robot` as a task, and returns its id.
async fn start_move_over_mcp(client: &mcp_test_support::Client, robot: &str, steps: u32) -> String {
    let response = client
        .call_tool_once(
            CallToolRequestParams::new("arm.move_to")
                .with_arguments(object(json!({ "robot": robot, "steps": steps }))),
        )
        .await
        .expect("the tool answers");
    let CallToolResponse::Task(created) = response else {
        panic!("expected a task handle, got {response:?}");
    };
    created.task.task_id
}

async fn end_of_task(
    client: &mcp_test_support::Client,
    task_id: &str,
) -> rmcp::model::DetailedTask {
    poll_task_until(client, WAIT, task_id, "a terminal status", |task| {
        task.status().is_terminal()
    })
    .await
}

/// The life of the stack of [`limb_launcher`], in one launch:
///
/// - readers that start before their robot wait for it, and hold no launch back;
/// - each call reaches the arm that it names, and a lease of one robot refuses
///   the moves of its own arm only, from the command line and over MCP;
/// - a robot with a wrong part does not join, and disturbs no other robot;
/// - a robot that leaves and comes back is a new one, with no message of the
///   one before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_simulator_hosts_several_robots_at_named_endpoints() {
    let stack = Stack::boot(false).await;
    stage_limb_nodes(&stack);
    let port = ephemeral_port();
    stack.launch_launcher_or_panic(&limb_launcher(port));
    wait_for_port(port, || stack.run_logs()).await;
    for reader in [WATCHER, STRANGER] {
        assert_eq!(
            health_of(&stack, reader).await,
            (
                "not_ready".to_owned(),
                vec![format!("`alpha` is not attached to `{SIMULATOR}` yet")]
            ),
            "{reader}"
        );
    }

    stack.join("arm_robot", "alpha");
    stack.join("arm_robot", "bravo");
    assert_eq!(
        health_of(&stack, WATCHER).await,
        ("healthy".to_owned(), vec![])
    );
    assert_eq!(
        health_of(&stack, STRANGER).await,
        (
            "not_ready".to_owned(),
            vec![format!(
                "`{SIMULATOR}` offers no `tail` at `limbs` for `alpha`: it offers `arm`"
            )]
        )
    );
    let first_life = sightings(&stack, 3).await;
    let life = first_life[0]["life"].as_u64().expect("a life");
    assert_eq!(
        first_life,
        vec![json!({ "limb": "limbs/alpha.arm", "life": life }); 3]
    );

    let client = connect_with_tasks(&endpoint(port, "/limb_controls/v1/mcp")).await;
    let (robots, _) = listed_robots(&client, "alpha").await;
    assert_eq!(robots, ["alpha", "bravo"]);
    for endpoint in ["alpha.arm", "bravo.arm", "arm"] {
        assert_moves(&stack, endpoint).await;
    }

    direct(&stack, "take", "alpha").await;
    assert_leased(&stack, "alpha.arm").await;
    for endpoint in ["bravo.arm", "arm"] {
        assert_moves(&stack, endpoint).await;
    }
    let refused = nudge_over_mcp(&client, "alpha").await;
    assert_eq!(refused.is_error, Some(true));
    assert_eq!(
        refused.structured_content.expect("a failure")["failure_kind"],
        "leased"
    );
    let moved = nudge_over_mcp(&client, "bravo").await;
    assert_eq!(
        moved.structured_content,
        Some(json!({ "limb": "limbs/bravo.arm" }))
    );
    let refused = start_move_over_mcp(&client, "alpha", 2).await;
    let refused = end_of_task(&client, &refused).await;
    assert!(
        format!("{:?}", refused.payload).contains("leased"),
        "{:?}",
        refused.payload
    );
    let moving = start_move_over_mcp(&client, "bravo", 1000).await;
    client
        .cancel_task(CancelTaskParams::new(&*moving))
        .await
        .expect("the cancel is delivered");
    let stopped = end_of_task(&client, &moving).await;
    assert_eq!(stopped.status(), TaskStatus::Cancelled);
    assert_eq!(
        stopped.task.status_message.as_deref(),
        Some(
            r#"the action was cancelled: the limb stopped on the cancel: {"limb":"limbs/bravo.arm"}"#
        )
    );

    let refusal = stack.join_error("wrong_robot", "charlie");
    assert!(
        refusal.contains(&format!(
            "`charlie_tail_watcher.links.limb`: `{SIMULATOR}` offers no `tail` at `limbs` for \
             `charlie`: it offers `arm`"
        )),
        "{refusal}"
    );
    assert_eq!(stack.daemon_copies().await, ["alpha", "bravo"]);
    let (robots, _) = listed_robots(&client, "alpha").await;
    assert_eq!(robots, ["alpha", "bravo"]);
    assert_moves(&stack, "bravo.arm").await;
    let (_, ended) = node_call(&stack, &arm("charlie.arm"), "nudge", &[]).await;
    let error = ended.expect_err("the robot that did not join has no arm");
    assert!(error.to_string().contains("charlie.arm"), "{error}");

    direct(&stack, "release", "alpha").await;
    stack.remove("alpha");
    assert_eq!(health_of(&stack, WATCHER).await.0, "not_ready");
    assert_moves(&stack, "bravo.arm").await;
    stack.join("arm_robot", "alpha");
    assert_eq!(
        health_of(&stack, WATCHER).await,
        ("healthy".to_owned(), vec![])
    );
    let second_life = sightings(&stack, 3).await;
    let life_again = second_life[0]["life"].as_u64().expect("a life");
    assert!(life_again > life, "{first_life:?}, then {second_life:?}");
    assert_eq!(
        second_life,
        vec![json!({ "limb": "limbs/alpha.arm", "life": life_again }); 3]
    );
    assert_moves(&stack, "alpha.arm").await;

    client.cancel().await.expect("client disconnects");
    stack.reset();
}
