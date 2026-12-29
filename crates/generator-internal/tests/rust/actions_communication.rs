use crate::helpers::{
    CapturedChild, ConsumerExposerOutput, DEFAULT_WAIT_TIMEOUT, EXPOSED_ACTION_EXAMPLE,
    JOINTS_CONTRACT_ACTION, JOINTS_CONTRACT_NAME, JOINTS_REFINEMENT, NodeProject,
    RUST_STUB_EXECUTION, STUB_NODE_CONFIG, TEST_CORE_NODE, assert_exited_successfully, bind_slot,
    compile_project, compile_project_expecting_failure, consumed_move_arm_action_messages,
    consumer_stub_node_config, contract_consumer_stub_node_config, contract_dep,
    contract_dep_with_kinds, failure_kinds, generate_node_project, implementer_stub_node_config,
    init_cargo_user_node, native_dep, save_runtime_config, shut_down_test_node, spawn_cargo_run,
    test_contract_target, test_node_runtime_config, test_node_target, test_wait_context,
    wait_for_action_reachable_via_target_or_exit, wait_for_action_service_reachable_or_exit,
    wait_for_child, wait_for_health_service_reachable_or_exit,
};
use config::consts::RUNTIME_CONFIG_VAR_NAME;
use config::failure_kind::MemberSection;
use config::node::{Cardinality, ConsumedAction, NativeExposedAction, Refines};
use generator::{ConsumedActionMessage, ContractOrigin, LanguageGenerator};
use peppylib::messaging::SenderTarget;
use std::{fs, time::Duration};
use tempfile::TempDir;

// --- Common test constants
const CONSUMER_NODE_NAME: &str = "consumer_node";
const CONSUMER_INSTANCE_ID: &str = "consumer_instance";
const EXPOSER_INSTANCE_ID: &str = "exposer_instance";
/// The slot at which the exposer implements a contract, as a link names it.
const EXPOSER_ENDPOINT: &str = "exposer_instance/arm_impl";
const BRAIN_NODE_NAME: &str = "brain";

const CONSUMED_ACTION_EXAMPLE: &str = r#"
{
  link_id: "brain",
  name: "move_arm",
}
"#;

/// Generates the consumer of the `move_arm` action of the `brain` node, with
/// its `brain` slot bound to the `bound_exposer_instance` instance, and writes
/// `consumer_main` as its main.
fn prepare_brain_consumer(
    router_host: &str,
    router_port: u16,
    topology: crate::helpers::LocalNodesTopology,
    bound_exposer_instance: &str,
    consumer_main: &str,
) -> NodeProject {
    let temp_dir = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp dir for consumer project");
    let consumed_action: ConsumedAction = json5::from_str(CONSUMED_ACTION_EXAMPLE).unwrap();
    let action_messages = consumed_move_arm_action_messages();
    let dir = generate_node_project::<generator::RustGenerator>(
        &temp_dir,
        &consumer_stub_node_config("brain", "v1", "brain"),
        |generator| {
            generator
                .add_consumed_action(
                    &consumed_action,
                    &action_messages,
                    // The manifest link_id rides into codegen so this `one` slot
                    // exposes the singular `bound_producer()` and fire_goal
                    // membership-checks the passed target instead of emitting a
                    // wildcard.
                    &native_dep("brain", "v1", "brain"),
                )
                .unwrap();
        },
    );
    // Bind the slot with the full (core_node, instance_id) pair, exactly what
    // the validator stamps when a stack launches with
    // `--link brain@<bound_exposer_instance>`.
    let runtime_config = test_node_runtime_config(
        router_host,
        router_port,
        CONSUMER_NODE_NAME,
        CONSUMER_INSTANCE_ID,
    );
    let runtime_config = bind_slot(
        runtime_config,
        "brain",
        TEST_CORE_NODE,
        bound_exposer_instance,
    );
    let runtime_config = crate::helpers::apply_topology(runtime_config, topology);
    let runtime_config = save_runtime_config(&runtime_config, temp_dir.path());
    init_cargo_user_node(&dir);
    fs::write(dir.join("src").join("main.rs"), consumer_main)
        .expect("failed to write consumer main");
    NodeProject::new(temp_dir, dir, runtime_config)
}

/// Generates the exposer of the `move_arm` action of
/// [`EXPOSED_ACTION_EXAMPLE`], deployed as the [`EXPOSER_INSTANCE_ID`]
/// instance of the `brain` node the consumers' slot depends on, and writes
/// `exposer_main` as its main.
fn prepare_brain_exposer(
    router_host: &str,
    router_port: u16,
    topology: crate::helpers::LocalNodesTopology,
    exposer_main: &str,
) -> NodeProject {
    let temp_dir = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp dir for exposer project");
    let exposed_action: NativeExposedAction = json5::from_str(EXPOSED_ACTION_EXAMPLE).unwrap();
    let dir = generate_node_project::<generator::RustGenerator>(
        &temp_dir,
        STUB_NODE_CONFIG,
        |generator| {
            generator.add_exposed_action(&exposed_action, None).unwrap();
        },
    );
    let runtime_config = test_node_runtime_config(
        router_host,
        router_port,
        BRAIN_NODE_NAME,
        EXPOSER_INSTANCE_ID,
    );
    let runtime_config = crate::helpers::apply_topology(runtime_config, topology);
    let runtime_config = save_runtime_config(&runtime_config, temp_dir.path());
    init_cargo_user_node(&dir);
    fs::write(dir.join("src").join("main.rs"), exposer_main).expect("failed to write exposer main");
    NodeProject::new(temp_dir, dir, runtime_config)
}

/// The action that the consumer fires at.
struct ServedAction<'a> {
    name: &'a str,
    target: SenderTarget,
    /// Where the exposer serves it, written as the target of a link.
    producer: &'a str,
}

/// Runs `consumer` against `exposer`, deployed as the [`EXPOSER_INSTANCE_ID`]
/// instance of `exposer_node_name` and serving `action`. Both projects are
/// compiled first. The exposer starts first and the consumer once the action
/// is reachable. Both nodes are shut down once both health services answer:
/// a node registers its health service only after its setup returned, so by
/// then the consumer has run its whole flow. Returns what the two nodes
/// printed; both exited successfully.
async fn run_consumer_against_exposer(
    router_host: &str,
    router_port: u16,
    consumer: &NodeProject,
    exposer: &NodeProject,
    exposer_node_name: &str,
    action: ServedAction<'_>,
) -> ConsumerExposerOutput {
    compile_project(&consumer.dir);
    compile_project(&exposer.dir);

    let messenger = peppylib::MessengerHandle::connect(router_host, router_port)
        .await
        .expect("failed to create messenger for test control");
    let ctx = test_wait_context(&messenger);

    let mut exposer_child = spawn_cargo_run(
        &exposer.dir,
        &[(RUNTIME_CONFIG_VAR_NAME, &exposer.runtime_config)],
    );
    wait_for_action_reachable_via_target_or_exit(
        &ctx,
        action.target,
        action.name,
        Some(action.producer),
        &mut exposer_child,
        &exposer.dir,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;

    let mut consumer_child = spawn_cargo_run(
        &consumer.dir,
        &[(RUNTIME_CONFIG_VAR_NAME, &consumer.runtime_config)],
    );
    wait_for_health_service_reachable_or_exit(
        &ctx,
        CONSUMER_NODE_NAME,
        CONSUMER_INSTANCE_ID,
        &mut consumer_child,
        &consumer.dir,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;
    wait_for_health_service_reachable_or_exit(
        &ctx,
        exposer_node_name,
        EXPOSER_INSTANCE_ID,
        &mut exposer_child,
        &exposer.dir,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;

    shut_down_test_node(&messenger, CONSUMER_NODE_NAME, CONSUMER_INSTANCE_ID).await;
    shut_down_test_node(&messenger, exposer_node_name, EXPOSER_INSTANCE_ID).await;

    let consumer_output = wait_for_child(
        &mut consumer_child,
        Some(Duration::from_secs(10)),
        &consumer.dir,
    );
    let exposer_output = wait_for_child(
        &mut exposer_child,
        Some(Duration::from_secs(10)),
        &exposer.dir,
    );
    let (consumer_stdout, consumer_stderr) =
        assert_exited_successfully("consumer cargo run", &consumer_output);
    let (exposer_stdout, exposer_stderr) =
        assert_exited_successfully("exposer cargo run", &exposer_output);
    ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        exposer_stderr,
    }
}

/// Runs one native `move_arm` action flow: the consumer fires goals at the
/// exposer of [`EXPOSED_ACTION_EXAMPLE`] through its `brain` slot, bound to
/// that exposer, over a router of its own. Returns what the two nodes printed;
/// both exited successfully.
async fn run_move_arm_flow(
    topology: crate::helpers::LocalNodesTopology,
    consumer_main: &str,
    exposer_main: &str,
) -> ConsumerExposerOutput {
    let instance =
        pmi::HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);
    let consumer = prepare_brain_consumer(
        &router_host,
        router_port,
        topology,
        EXPOSER_INSTANCE_ID,
        consumer_main,
    );
    let exposer = prepare_brain_exposer(&router_host, router_port, topology, exposer_main);
    run_consumer_against_exposer(
        &router_host,
        router_port,
        &consumer,
        &exposer,
        BRAIN_NODE_NAME,
        ServedAction {
            name: "move_arm",
            target: test_node_target(BRAIN_NODE_NAME),
            producer: EXPOSER_INSTANCE_ID,
        },
    )
    .await
}

/// E2E capstone for the bimanual field scenario: two instances of the SAME
/// producer node run on one `core_node`, and a generated consumer whose
/// manifest slot is pinned (via `NodeInstanceConfig.slot_bindings`) to one
/// of them fires goals repeatedly. The full chain under test is
/// runtime-config parse (`slot_bindings` producer lists of `ProducerRef`s)
/// → processor filter resolution → generated `fire_goal` target splice →
/// pinned wire delivery. Every goal must run on the bound instance and the
/// sibling instance must never execute a goal handler.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_pinned_binding_routes_to_bound_instance_of_two() {
    const LEFT_ARM_INSTANCE_ID: &str = "left_arm_instance";
    const RIGHT_ARM_INSTANCE_ID: &str = "right_arm_instance";
    const GOAL_ROUNDS: usize = 3;
    let topology = crate::helpers::LocalNodesTopology::Peer;

    let instance =
        pmi::HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    // --- Consumer (client) project: one pinned slot, bound to the left arm.
    let consumer_main = r#"
use peppygen::consumed_actions::brain::move_arm as brain_move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    // Fire repeatedly: every call resolves its target, so one success does
    // not prove that each call reaches the bound arm.
    for round in 0..3u32 {
        let request = brain_move_arm::GoalRequest {
            arm_id: 7,
            desired_position: [10, 20, 30],
        };
        let mut action_handle = brain_move_arm::ActionHandle::fire_goal(
            &node_runner,
            brain_move_arm::bound_producer(&node_runner),
            Duration::from_secs(5),
            request,
            peppygen::DEFAULT_FEEDBACK_BOUND,
        ).await?;
        let result = action_handle.get_result(Duration::from_secs(5)).await?;
        match result.outcome {
            brain_move_arm::ResultOutcome::Completed(data) => println!(
                "round {} completed success={} final_position={:?}",
                round, data.success, data.final_position
            ),
            other => panic!("expected Completed outcome, got {other:?}"),
        }
    }
    println!("consumer finished all pinned goals");
    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    let consumer = prepare_brain_consumer(
        &router_host,
        router_port,
        topology,
        LEFT_ARM_INSTANCE_ID,
        consumer_main,
    );

    // --- Exposer (server) project: ONE binary, spawned twice below.
    let temp_dir_exposer = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp dir for exposer project");
    let exposed_action: NativeExposedAction = json5::from_str(EXPOSED_ACTION_EXAMPLE).unwrap();
    let user_node_exposer = generate_node_project::<generator::RustGenerator>(
        &temp_dir_exposer,
        STUB_NODE_CONFIG,
        |generator| {
            generator.add_exposed_action(&exposed_action, None).unwrap();
        },
    );

    let arm_runtime_config = |instance_id: &str| {
        let cfg = test_node_runtime_config(&router_host, router_port, BRAIN_NODE_NAME, instance_id);
        crate::helpers::apply_topology(cfg, topology)
    };
    let left_runtime_config_path = temp_dir_exposer.path().join("left_runtime.json5");
    arm_runtime_config(LEFT_ARM_INSTANCE_ID)
        .save_json5_launch_config(&left_runtime_config_path)
        .unwrap();
    let right_runtime_config_path = temp_dir_exposer.path().join("right_runtime.json5");
    arm_runtime_config(RIGHT_ARM_INSTANCE_ID)
        .save_json5_launch_config(&right_runtime_config_path)
        .unwrap();

    init_cargo_user_node(&user_node_exposer);
    let exposer_main = r#"
use peppygen::exposed_actions::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm::ActionHandle::expose(&node_runner).await?;
    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|request| -> Result<move_arm::GoalDecision> {
                    println!("server received goal arm_id={}", request.data.arm_id);
                    Ok(move_arm::GoalDecision::Accept(move_arm::GoalResponse::new(true)))
                })
                .await;
            match maybe_ctx {
                Ok(Some(ctx)) => {
                    let _ = ctx.complete(true, None, [98, 4, 26]).await;
                }
                _ => break,
            }
        }
    });
    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    fs::write(user_node_exposer.join("src").join("main.rs"), exposer_main)
        .expect("failed to write exposer main");

    compile_project(&consumer.dir);
    compile_project(&user_node_exposer);

    let messenger = peppylib::MessengerHandle::connect(&router_host, router_port)
        .await
        .expect("failed to create messenger for test control");

    // Spawn BOTH arms before the consumer, and wait for each to be
    // reachable so the "right arm never ran a goal" assertion can't pass
    // vacuously because the sibling was still booting.
    let left_runtime_config_str = left_runtime_config_path.to_str().unwrap().to_owned();
    let right_runtime_config_str = right_runtime_config_path.to_str().unwrap().to_owned();
    let mut left_child = spawn_cargo_run(
        &user_node_exposer,
        &[(RUNTIME_CONFIG_VAR_NAME, &left_runtime_config_str)],
    );
    let mut right_child = spawn_cargo_run(
        &user_node_exposer,
        &[(RUNTIME_CONFIG_VAR_NAME, &right_runtime_config_str)],
    );

    let ctx = test_wait_context(&messenger);
    wait_for_action_service_reachable_or_exit(
        &ctx,
        BRAIN_NODE_NAME,
        "move_arm",
        Some(LEFT_ARM_INSTANCE_ID),
        &mut left_child,
        &user_node_exposer,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;
    wait_for_action_service_reachable_or_exit(
        &ctx,
        BRAIN_NODE_NAME,
        "move_arm",
        Some(RIGHT_ARM_INSTANCE_ID),
        &mut right_child,
        &user_node_exposer,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;

    let mut consumer_child = spawn_cargo_run(
        &consumer.dir,
        &[(RUNTIME_CONFIG_VAR_NAME, &consumer.runtime_config)],
    );
    wait_for_health_service_reachable_or_exit(
        &ctx,
        CONSUMER_NODE_NAME,
        CONSUMER_INSTANCE_ID,
        &mut consumer_child,
        &consumer.dir,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;

    shut_down_test_node(&messenger, CONSUMER_NODE_NAME, CONSUMER_INSTANCE_ID).await;
    for arm_instance in [LEFT_ARM_INSTANCE_ID, RIGHT_ARM_INSTANCE_ID] {
        shut_down_test_node(&messenger, BRAIN_NODE_NAME, arm_instance).await;
    }

    let consumer_output = wait_for_child(
        &mut consumer_child,
        Some(Duration::from_secs(10)),
        &consumer.dir,
    );
    let left_output = wait_for_child(
        &mut left_child,
        Some(Duration::from_secs(10)),
        &user_node_exposer,
    );
    let right_output = wait_for_child(
        &mut right_child,
        Some(Duration::from_secs(10)),
        &user_node_exposer,
    );

    let (consumer_stdout, consumer_stderr) =
        assert_exited_successfully("consumer cargo run", &consumer_output);
    for round in 0..GOAL_ROUNDS {
        assert!(
            consumer_stdout.contains(&format!("round {round} completed success=true")),
            "pinned goal round {round} did not complete.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
        );
    }
    assert!(
        consumer_stdout.contains("consumer finished all pinned goals"),
        "consumer did not finish all rounds.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );

    let (left_stdout, _) = assert_exited_successfully("left arm cargo run", &left_output);
    let (right_stdout, _) = assert_exited_successfully("right arm cargo run", &right_output);
    assert_eq!(
        left_stdout.matches("server received goal").count(),
        GOAL_ROUNDS,
        "every goal must run on the bound left arm.\nleft stdout:\n{left_stdout}\nright stdout:\n{right_stdout}"
    );
    assert_eq!(
        right_stdout.matches("server received goal").count(),
        0,
        "the unbound right arm must never execute a goal handler.\nleft stdout:\n{left_stdout}\nright stdout:\n{right_stdout}"
    );
}

#[rstest::rstest]
#[case::peer(crate::helpers::LocalNodesTopology::Peer)]
#[case::router(crate::helpers::LocalNodesTopology::Router)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_communication(#[case] topology: crate::helpers::LocalNodesTopology) {
    let consumer_main = r#"
use peppygen::consumed_actions::brain::move_arm as brain_move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    // A goal for the reserved arm is refused through the framework
    // admission ack, with a kind of peppy (a native action declares no
    // kind of its own); no declared response payload rides along.
    let refused = brain_move_arm::ActionHandle::fire_goal(
        &node_runner,
        brain_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        brain_move_arm::GoalRequest {
            arm_id: 99,
            desired_position: [0, 0, 0],
        },
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    println!(
        "refused goal accepted={} refusal={:?} data_present={}",
        refused.accepted,
        refused.refusal,
        refused.data.is_some()
    );

    let request = brain_move_arm::GoalRequest {
        arm_id: 7,
        desired_position: [10, 20, 30],
    };
    let mut action_handle = brain_move_arm::ActionHandle::fire_goal(
        &node_runner,
        brain_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        request,
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    let data = action_handle.data.as_ref().expect("accepted goal carries the declared response");
    println!("goal accepted={} data_accepted={}", action_handle.accepted, data.accepted);

    let feedback = action_handle.on_next_feedback_message().await?;
    assert_eq!(feedback.new_position, [7, 31, 43], "unexpected feedback message");
    println!("feedback message received new_position={:?}", feedback.new_position);

    let result = action_handle.get_result(Duration::from_secs(5)).await?;
    match result.outcome {
        brain_move_arm::ResultOutcome::Completed(data) => println!(
            "result success={} error={:?} final_position={:?}",
            data.success,
            data.error_msg.as_deref(),
            data.final_position
        ),
        other => panic!("expected Completed outcome, got {other:?}"),
    }

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    let exposer_main = r#"
use peppygen::exposed_actions::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm::ActionHandle::expose(&node_runner).await?;

    // Spawn the accept loop so this setup fn returns and the node starts
    // serving (health, etc.). The loop accepts goals and drives each one;
    // the engine routes cancel/result back to the matching goal by goal_id.
    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|request| -> Result<move_arm::GoalDecision> {
                    println!(
                        "server received goal arm_id={} desired={:?}",
                        request.data.arm_id, request.data.desired_position
                    );
                    if request.data.arm_id == 99 {
                        return Ok(move_arm::GoalDecision::refuse(
                            move_arm::FailureKind::PreconditionFailed,
                            "arm 99 is reserved",
                        ));
                    }
                    Ok(move_arm::GoalDecision::Accept(move_arm::GoalResponse::new(true)))
                })
                .await;

            match maybe_ctx {
                Ok(Some(ctx)) => {
                    let feedback_message = [7, 31, 43];
                    let _ = ctx.publish_feedback(feedback_message).await;
                    println!("server emitted feedback message {:?}", feedback_message);

                    let final_position = [98, 4, 26];
                    let _ = ctx.complete(true, None, final_position).await;
                    println!(
                        "server handled result request. Final position sent: {:?}",
                        &final_position
                    );
                }
                _ => break, // None (stream closed / rejected) or Err
            }
        }
    });

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    let ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        exposer_stderr,
    } = run_move_arm_flow(topology, consumer_main, exposer_main).await;
    assert!(
        consumer_stdout.contains(
            "refused goal accepted=false refusal=Some(Failure { kind: PreconditionFailed, message: \"arm 99 is reserved\" }) data_present=false"
        ) && consumer_stdout.contains("goal accepted=true data_accepted=true")
            && consumer_stdout.contains("feedback message received new_position=[7, 31, 43]")
            && consumer_stdout
                .contains("result success=true error=None final_position=[98, 4, 26]"),
        "consumer did not complete the action flow.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );

    assert!(
        exposer_stdout.contains("server received goal arm_id=7 desired=[10, 20, 30]")
            && exposer_stdout.contains("server emitted feedback message [7, 31, 43]")
            && exposer_stdout
                .contains("server handled result request. Final position sent: [98, 4, 26]"),
        "exposer did not process the action endpoints as expected.\nstdout:\n{exposer_stdout}\nstderr:\n{exposer_stderr}"
    );
}

#[rstest::rstest]
#[case::peer(crate::helpers::LocalNodesTopology::Peer)]
#[case::router(crate::helpers::LocalNodesTopology::Router)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_communication_cancel_goal(#[case] topology: crate::helpers::LocalNodesTopology) {
    let consumer_main = r#"
use peppygen::consumed_actions::brain::move_arm as brain_move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let request = brain_move_arm::GoalRequest {
        arm_id: 7,
        desired_position: [10, 20, 30],
    };
    let action_handle = brain_move_arm::ActionHandle::fire_goal(
        &node_runner,
        brain_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        request,
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    println!("goal accepted={}", action_handle.data.as_ref().expect("accepted goal carries the declared response").accepted);

    let cancel_response = action_handle.cancel_goal(Duration::from_secs(5)).await?;
    let accepted = matches!(
        cancel_response.state,
        brain_move_arm::CancelState::Signalled
    );
    println!("cancel accepted={} error=<none>", accepted);

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    let exposer_main = r#"
use peppygen::exposed_actions::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm::ActionHandle::expose(&node_runner).await?;

    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|request| -> Result<move_arm::GoalDecision> {
                    println!(
                        "server received goal arm_id={} desired={:?}",
                        request.data.arm_id, request.data.desired_position
                    );
                    Ok(move_arm::GoalDecision::Accept(move_arm::GoalResponse::new(true)))
                })
                .await;

            match maybe_ctx {
                Ok(Some(ctx)) => {
                    // Wait for a cancel for this goal, then report the cancelled result.
                    ctx.cancel_signal().await;
                    println!("server observed cancel for goal");
                    let _ = ctx
                        .complete_cancelled("goal cancelled by server", false, Some("goal cancelled by server".to_owned()), [0, 0, 0])
                        .await;
                }
                _ => break,
            }
        }
    });

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    let ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        exposer_stderr,
    } = run_move_arm_flow(topology, consumer_main, exposer_main).await;
    assert!(
        consumer_stdout.contains("goal accepted=true")
            && consumer_stdout.contains("cancel accepted=true error=<none>"),
        "consumer did not complete the cancel flow.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );

    assert!(
        exposer_stdout.contains("server received goal arm_id=7 desired=[10, 20, 30]")
            && exposer_stdout.contains("server observed cancel for goal"),
        "exposer did not handle cancel endpoint as expected.\nstdout:\n{exposer_stdout}\nstderr:\n{exposer_stderr}"
    );
}

/// Verifies the goal-completion side of the action lifecycle contract: a
/// client can use a drain-loop pattern (`loop { match
/// on_next_feedback_message().await { Ok(_) => ..., Err(_) => break } }`)
/// to consume every feedback message and reliably exit once the goal is
/// complete. This works because `GoalContext::complete` publishes an
/// end-of-stream sentinel (an empty payload on the per-goal feedback
/// publisher) when it delivers the result. Without that sentinel the loop
/// would hang forever, because the feedback channel never closes on its own.
///
/// End-to-end flow exercised here:
///   1. Client `fire_goal`, server accepts.
///   2. Server emits 3 feedback messages.
///   3. Client's drain-loop receives all 3 in order.
///   4. Server calls `ctx.complete(...)`, which publishes the end-of-stream
///      sentinel on this goal's feedback publisher and stores the result.
///   5. Client's next `on_next_feedback_message().await` returns `Err`
///      (sentinel observed). The drain-loop matches the `Err` arm and
///      breaks.
///   6. Client calls `get_result` and receives the final response.
///
/// Python parity is `actions_communication_drain_loop_until_end_signal`
/// in the python/ test module.
#[rstest::rstest]
#[case::peer(crate::helpers::LocalNodesTopology::Peer)]
#[case::router(crate::helpers::LocalNodesTopology::Router)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_communication_drain_loop_until_end_signal(
    #[case] topology: crate::helpers::LocalNodesTopology,
) {
    let consumer_main = r#"
use peppygen::consumed_actions::brain::move_arm as brain_move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let request = brain_move_arm::GoalRequest {
        arm_id: 7,
        desired_position: [10, 20, 30],
    };
    let mut action_handle = brain_move_arm::ActionHandle::fire_goal(
        &node_runner,
        brain_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        request,
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    println!("goal accepted={}", action_handle.data.as_ref().expect("accepted goal carries the declared response").accepted);
    println!("draining feedback...");

    // Drain-loop pattern: keep reading feedback until the server signals
    // end-of-stream. Without the empty-payload sentinel, this loop would
    // hang forever because mpsc::recv() never returns None.
    let mut feedback_count = 0;
    loop {
        match action_handle.on_next_feedback_message().await {
            Ok(feedback) => {
                feedback_count += 1;
                println!("feedback #{} new_position={:?}", feedback_count, feedback.new_position);
            }
            Err(_) => {
                println!("feedback channel closed after {} messages", feedback_count);
                break;
            }
        }
    }

    let result = action_handle.get_result(Duration::from_secs(5)).await?;
    match result.outcome {
        brain_move_arm::ResultOutcome::Completed(data) => println!(
            "result success={} final_position={:?}",
            data.success,
            data.final_position
        ),
        other => panic!("expected Completed outcome, got {other:?}"),
    }

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    let exposer_main = r#"
use peppygen::exposed_actions::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm::ActionHandle::expose(&node_runner).await?;

    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|request| -> Result<move_arm::GoalDecision> {
                    println!(
                        "server received goal arm_id={} desired={:?}",
                        request.data.arm_id, request.data.desired_position
                    );
                    Ok(move_arm::GoalDecision::Accept(move_arm::GoalResponse::new(true)))
                })
                .await;

            let ctx = match maybe_ctx {
                Ok(Some(ctx)) => ctx,
                _ => break,
            };
            println!("server accepted goal");

            // Emit 3 feedback messages; the client must drain all of them
            // before completion closes the stream.
            for i in 0..3 {
                let pos = [i, i + 1, i + 2];
                let _ = ctx.publish_feedback(pos).await;
                println!("server emitted feedback #{} position={:?}", i + 1, pos);
            }

            let final_position = [99, 99, 99];
            // complete publishes the end-of-stream sentinel, then delivers the result.
            let _ = ctx.complete(true, None, final_position).await;
            println!("server handled result request final_position={:?}", final_position);
        }
    });

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    let ConsumerExposerOutput {
        consumer_stdout,
        exposer_stdout,
        exposer_stderr,
        ..
    } = run_move_arm_flow(topology, consumer_main, exposer_main).await;
    // Critical assertions: client drained all 3 feedback messages, then
    // the End signal closed the loop, then get_result succeeded.
    assert!(
        consumer_stdout.contains("feedback #1 new_position=[0, 1, 2]"),
        "consumer missed first feedback message.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("feedback #2 new_position=[1, 2, 3]"),
        "consumer missed second feedback message.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("feedback #3 new_position=[2, 3, 4]"),
        "consumer missed third feedback message.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("feedback channel closed after 3 messages"),
        "consumer feedback loop did not exit via the close signal.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("result success=true final_position=[99, 99, 99]"),
        "consumer did not receive final result.\nstdout:\n{consumer_stdout}"
    );

    assert!(
        exposer_stdout.contains("server emitted feedback #3 position=[2, 3, 4]")
            && exposer_stdout.contains("server handled result request"),
        "exposer did not complete the action lifecycle.\nstdout:\n{exposer_stdout}\nstderr:\n{exposer_stderr}"
    );
}

/// A generated client keeps every feedback message until it reads it, up to
/// the bound it passed to `fire_goal`: the exposer publishes 1500 messages,
/// more than any fixed buffer of 128 or 1024 newest messages holds, and
/// completes the goal before the consumer reads one. The consumer then reads
/// all 1500, in order, and the end of the stream. Runs the peer topology
/// only; the transport topology is orthogonal to what is under test here.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_feedback_beyond_the_old_buffers_is_kept_in_full() {
    let consumer_main = r#"
use peppygen::consumed_actions::brain::move_arm as brain_move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let bound = peppygen::FeedbackBound::new(std::num::NonZeroUsize::new(4096).unwrap());
    let mut action_handle = brain_move_arm::ActionHandle::fire_goal(
        &node_runner,
        brain_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        brain_move_arm::GoalRequest { arm_id: 7, desired_position: [0, 0, 0] },
        bound,
    ).await?;

    // The goal ends before the first read: every message waits unread.
    let result = action_handle.get_result(Duration::from_secs(30)).await?;
    assert!(matches!(result.outcome, brain_move_arm::ResultOutcome::Completed(_)));

    let mut received = 0;
    loop {
        match action_handle.on_next_feedback_message().await {
            Ok(feedback) => {
                assert_eq!(feedback.new_position, [received, received, received]);
                received += 1;
            }
            Err(peppygen::Error::ActionFeedbackChannelClosed) => break,
            Err(other) => panic!("unexpected feedback error: {other}"),
        }
    }
    println!("feedback received in order count={received}");
    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    let exposer_main = r#"
use peppygen::exposed_actions::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm::ActionHandle::expose(&node_runner).await?;
    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|_request| -> Result<move_arm::GoalDecision> {
                    Ok(move_arm::GoalDecision::accept(move_arm::GoalResponse::new(true)))
                })
                .await;
            let Ok(Some(ctx)) = maybe_ctx else { break };
            for i in 0..1500 {
                ctx.publish_feedback([i, i, i]).await.expect("publish feedback");
            }
            ctx.complete(true, None, [0, 0, 0]).await.expect("complete");
            println!("server published 1500 feedback messages");
        }
    });
    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    let ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        ..
    } = run_move_arm_flow(
        crate::helpers::LocalNodesTopology::Peer,
        consumer_main,
        exposer_main,
    )
    .await;
    assert!(
        exposer_stdout.contains("server published 1500 feedback messages"),
        "exposer did not publish its feedback.\nstdout:\n{exposer_stdout}"
    );
    assert!(
        consumer_stdout.contains("feedback received in order count=1500"),
        "consumer did not read every feedback message.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );
}

/// A generated client that never reads the feedback of its goal keeps the
/// goal when the feedback goes past its bound: the consumer passes a bound
/// of 10 and reads no feedback; the exposer publishes 50 messages, then
/// completes the goal, unless it receives a cancel first. The consumer
/// reads the completed result. Runs the peer topology only.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_feedback_past_the_bound_of_a_caller_that_reads_none_keeps_the_goal() {
    let consumer_main = r#"
use peppygen::consumed_actions::brain::move_arm as brain_move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let bound = peppygen::FeedbackBound::new(std::num::NonZeroUsize::new(10).unwrap());
    let action_handle = brain_move_arm::ActionHandle::fire_goal(
        &node_runner,
        brain_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        brain_move_arm::GoalRequest { arm_id: 7, desired_position: [0, 0, 0] },
        bound,
    ).await?;

    let result = action_handle.get_result(Duration::from_secs(30)).await?;
    match result.outcome {
        brain_move_arm::ResultOutcome::Completed(_) => println!("goal completed"),
        other => panic!("expected Completed outcome, got {other:?}"),
    }
    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    let exposer_main = r#"
use peppygen::exposed_actions::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm::ActionHandle::expose(&node_runner).await?;
    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|_request| -> Result<move_arm::GoalDecision> {
                    Ok(move_arm::GoalDecision::accept(move_arm::GoalResponse::new(true)))
                })
                .await;
            let Ok(Some(ctx)) = maybe_ctx else { break };
            for i in 0..50 {
                ctx.publish_feedback([i, i, i]).await.expect("publish feedback");
            }
            if let Some(cause) = ctx.cancel_cause() {
                println!("server observed cancel cause={cause:?}");
            }
            ctx.complete(true, None, [0, 0, 0]).await.expect("complete");
            println!("server completed the goal");
        }
    });
    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    let ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        ..
    } = run_move_arm_flow(
        crate::helpers::LocalNodesTopology::Peer,
        consumer_main,
        exposer_main,
    )
    .await;
    assert!(
        exposer_stdout.contains("server completed the goal")
            && !exposer_stdout.contains("server observed cancel"),
        "the exposer did not complete the goal untouched.\nstdout:\n{exposer_stdout}"
    );
    assert!(
        consumer_stdout.contains("goal completed"),
        "the consumer did not read the completed result.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );
}

/// A provider can give only a kind that peppy or the contract of its member
/// declares, and the generated `FailureKind` enforces it when the node
/// compiles: a native action declares the kinds of peppy only, so a node
/// that refuses a goal with `Unreachable` does not compile.
#[test]
fn a_native_provider_cannot_give_an_undeclared_kind() {
    let temp_dir = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp dir for exposer project");
    let exposed_action: NativeExposedAction = json5::from_str(EXPOSED_ACTION_EXAMPLE).unwrap();
    let dir = generate_node_project::<generator::RustGenerator>(
        &temp_dir,
        STUB_NODE_CONFIG,
        |generator| {
            generator.add_exposed_action(&exposed_action, None).unwrap();
        },
    );
    init_cargo_user_node(&dir);
    let exposer_main = r#"
use peppygen::exposed_actions::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        let mut action = move_arm::ActionHandle::expose(&node_runner).await?;
        let _ = action
            .handle_goal_next_request(|_request| -> Result<move_arm::GoalDecision> {
                Ok(move_arm::GoalDecision::refuse(
                    move_arm::FailureKind::Unreachable,
                    "no plan to the target",
                ))
            })
            .await;
        Ok(())
    })
}
"#;
    fs::write(dir.join("src").join("main.rs"), exposer_main).expect("failed to write main");

    let stderr = compile_project_expecting_failure(&dir);
    assert!(
        stderr.contains("error[E0599]")
            && stderr.contains("named `Unreachable` found for enum `FailureKind`"),
        "the compiler must refuse the undeclared kind.\nstderr:\n{stderr}"
    );
}

/// Verifies the cancel-honored side of the action lifecycle contract: when
/// the server's worker observes `ctx.cancel_signal()` and reacts with
/// `ctx.complete_cancelled(...)`, completing the goal publishes an
/// end-of-stream sentinel on the per-goal feedback publisher so the client
/// knows no further feedback will arrive.
///
/// End-to-end flow exercised here:
///   1. Client `fire_goal`, server accepts.
///   2. Server emits one warmup feedback message; client receives it.
///   3. Client calls `cancel_goal`; the framework auto-acks `accepted == true`
///      (a live goal received the signal) and the worker's `cancel_signal()`
///      resolves.
///   4. The worker reacts with `complete_cancelled`, which closes this goal's
///      feedback stream.
///   5. The client's next `on_next_feedback_message().await` returns
///      `Err` (instead of blocking forever waiting for feedback that will
///      never come). That `Err` is what this test asserts.
///
/// The ignore-cancel branch is covered by
/// `actions_communication_cancel_reject_keeps_feedback_open`.
///
/// Python parity is
/// `actions_communication_cancel_accept_closes_feedback_stream` in the
/// python/ test module.
#[rstest::rstest]
#[case::peer(crate::helpers::LocalNodesTopology::Peer)]
#[case::router(crate::helpers::LocalNodesTopology::Router)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_communication_cancel_accept_closes_feedback_stream(
    #[case] topology: crate::helpers::LocalNodesTopology,
) {
    let consumer_main = r#"
use peppygen::consumed_actions::brain::move_arm as brain_move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let request = brain_move_arm::GoalRequest {
        arm_id: 7,
        desired_position: [10, 20, 30],
    };
    let mut action_handle = brain_move_arm::ActionHandle::fire_goal(
        &node_runner,
        brain_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        request,
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    println!("goal accepted={}", action_handle.data.as_ref().expect("accepted goal carries the declared response").accepted);

    // Server emits a single warmup feedback before the cancel arrives so
    // we can verify it's received before the close signal.
    let warmup = action_handle.on_next_feedback_message().await?;
    println!("warmup feedback new_position={:?}", warmup.new_position);

    let cancel_response = action_handle.cancel_goal(Duration::from_secs(5)).await?;
    let accepted = matches!(
        cancel_response.state,
        brain_move_arm::CancelState::Signalled
    );
    println!("cancel accepted={}", accepted);

    // The worker honours the cancel with complete_cancelled, which publishes
    // the end-of-stream sentinel, so the next on_next_feedback_message must
    // error.
    match action_handle.on_next_feedback_message().await {
        Ok(msg) => {
            println!("UNEXPECTED feedback after cancel-accept new_position={:?}", msg.new_position);
        }
        Err(err) => {
            println!("feedback closed after cancel-accept err={}", err);
        }
    }

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    let exposer_main = r#"
use peppygen::exposed_actions::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm::ActionHandle::expose(&node_runner).await?;

    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|_request| -> Result<move_arm::GoalDecision> {
                    Ok(move_arm::GoalDecision::Accept(move_arm::GoalResponse::new(true)))
                })
                .await;

            let ctx = match maybe_ctx {
                Ok(Some(ctx)) => ctx,
                _ => break,
            };
            println!("server accepted goal");

            let _ = ctx.publish_feedback([1, 2, 3]).await;
            println!("server emitted warmup feedback");

            // Honor the cancel: completing-cancelled closes the feedback stream.
            ctx.cancel_signal().await;
            let _ = ctx
                .complete_cancelled("cancelled", false, Some("cancelled".to_owned()), [0, 0, 0])
                .await;
            println!("server observed cancel: completing cancelled closes the feedback stream");
        }
    });

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    let ConsumerExposerOutput {
        consumer_stdout,
        exposer_stdout,
        exposer_stderr,
        ..
    } = run_move_arm_flow(topology, consumer_main, exposer_main).await;
    assert!(
        consumer_stdout.contains("warmup feedback new_position=[1, 2, 3]"),
        "consumer did not receive warmup feedback before cancel.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("cancel accepted=true"),
        "consumer did not receive accepted cancel response.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("feedback closed after cancel-accept"),
        "consumer did not receive close signal after cancel-accept.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        !consumer_stdout.contains("UNEXPECTED feedback after cancel-accept"),
        "consumer received unexpected feedback after cancel-accept: close signal must come first.\nstdout:\n{consumer_stdout}"
    );

    assert!(
        exposer_stdout.contains("server observed cancel"),
        "exposer did not reach the cancel-observed path.\nstdout:\n{exposer_stdout}\nstderr:\n{exposer_stderr}"
    );
}

/// Verifies the cancel-ignored side of the action lifecycle contract: a
/// worker is free to observe `ctx.cancel_signal()` and keep going. Ignoring
/// the cancel does NOT close the feedback stream; the goal stays alive,
/// feedback keeps flowing, and the stream is closed only when the worker
/// finally calls `ctx.complete(...)` as part of normal goal completion.
///
/// End-to-end flow exercised here:
///   1. Client `fire_goal`, server accepts.
///   2. Server emits pre-cancel feedback; client receives it.
///   3. Client calls `cancel_goal`; the framework auto-acks `accepted == true`,
///      and the worker's `cancel_signal()` resolves.
///   4. The worker chooses to keep going (does not complete), so the feedback
///      stream stays open.
///   5. Server emits post-cancel feedback; the client still receives it.
///      This is what proves step 4: ignoring the cancel did not close the stream.
///   6. The worker calls `ctx.complete(...)`; this is the step that
///      publishes the end-of-stream sentinel on the per-goal feedback
///      publisher, as part of normal goal completion.
///   7. The client's next `on_next_feedback_message().await` returns
///      `Err`, confirming the stream is closed by completion (not by the
///      earlier cancel).
///
/// The honor-cancel branch is covered by
/// `actions_communication_cancel_accept_closes_feedback_stream`.
///
/// Python parity is
/// `actions_communication_cancel_reject_keeps_feedback_open` in the
/// python/ test module.
#[rstest::rstest]
#[case::peer(crate::helpers::LocalNodesTopology::Peer)]
#[case::router(crate::helpers::LocalNodesTopology::Router)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_communication_cancel_reject_keeps_feedback_open(
    #[case] topology: crate::helpers::LocalNodesTopology,
) {
    let consumer_main = r#"
use peppygen::consumed_actions::brain::move_arm as brain_move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let request = brain_move_arm::GoalRequest {
        arm_id: 7,
        desired_position: [10, 20, 30],
    };
    let mut action_handle = brain_move_arm::ActionHandle::fire_goal(
        &node_runner,
        brain_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        request,
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    println!("goal accepted={}", action_handle.data.as_ref().expect("accepted goal carries the declared response").accepted);

    let pre_cancel = action_handle.on_next_feedback_message().await?;
    println!("pre_cancel feedback new_position={:?}", pre_cancel.new_position);

    let cancel_response = action_handle.cancel_goal(Duration::from_secs(5)).await?;
    let accepted = matches!(
        cancel_response.state,
        brain_move_arm::CancelState::Signalled
    );
    println!("cancel accepted={} error=<none>", accepted);

    // The worker ignores the cancel, so the goal keeps running and its
    // feedback still arrives.
    let post_cancel = action_handle.on_next_feedback_message().await?;
    println!("post_cancel feedback new_position={:?}", post_cancel.new_position);

    let result = action_handle.get_result(Duration::from_secs(5)).await?;
    match result.outcome {
        brain_move_arm::ResultOutcome::Completed(data) => {
            println!("result success={}", data.success)
        }
        other => panic!("expected Completed outcome, got {other:?}"),
    }

    // Completing the goal closed the stream.
    match action_handle.on_next_feedback_message().await {
        Ok(msg) => {
            println!("UNEXPECTED feedback after result new_position={:?}", msg.new_position);
        }
        Err(_) => {
            println!("feedback closed after result");
        }
    }

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    // The worker observes the cancel and keeps going, so no end-of-stream
    // sentinel is published until it completes the goal, and later
    // publish_feedback calls still reach the client.
    let exposer_main = r#"
use peppygen::exposed_actions::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm::ActionHandle::expose(&node_runner).await?;

    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|_request| -> Result<move_arm::GoalDecision> {
                    Ok(move_arm::GoalDecision::Accept(move_arm::GoalResponse::new(true)))
                })
                .await;

            let ctx = match maybe_ctx {
                Ok(Some(ctx)) => ctx,
                _ => break,
            };

            let _ = ctx.publish_feedback([1, 1, 1]).await;
            println!("server emitted pre-cancel feedback");

            // Observe the cancel but choose to keep going (ignore it).
            // Feedback must keep flowing since the goal hasn't completed.
            ctx.cancel_signal().await;
            println!("server observed cancel but keeps going");

            let _ = ctx.publish_feedback([2, 2, 2]).await;
            println!("server emitted post-cancel feedback");

            let _ = ctx.complete(true, None, [9, 9, 9]).await;
            println!("server handled result request");
        }
    });

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    let ConsumerExposerOutput {
        consumer_stdout,
        exposer_stdout,
        ..
    } = run_move_arm_flow(topology, consumer_main, exposer_main).await;
    assert!(
        consumer_stdout.contains("pre_cancel feedback new_position=[1, 1, 1]"),
        "consumer did not receive pre-cancel feedback.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("cancel accepted=true error=<none>"),
        "consumer did not see the auto-acked cancel.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("post_cancel feedback new_position=[2, 2, 2]"),
        "consumer did not receive post-cancel feedback: a worker that ignores the cancel keeps the stream open.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("result success=true"),
        "consumer did not receive result.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("feedback closed after result"),
        "consumer did not receive close signal after result handler.\nstdout:\n{consumer_stdout}"
    );

    assert!(
        exposer_stdout.contains("server emitted pre-cancel feedback")
            && exposer_stdout.contains("server observed cancel but keeps going")
            && exposer_stdout.contains("server emitted post-cancel feedback")
            && exposer_stdout.contains("server handled result request"),
        "exposer did not exercise the cancel-ignored path correctly.\nstdout:\n{exposer_stdout}"
    );
}

/// Verifies the producer-disappearance side of the action lifecycle contract:
/// when the exposer PROCESS is SIGKILLed mid-goal, no end-of-stream sentinel
/// is ever published (the `GoalContext` dies with the process), so the
/// consumer's feedback drain must fail over to the typed
/// `Error::ActionFeedbackProducerGone` (driven by the producer's liveliness
/// token disappearing) instead of hanging forever or reporting a clean
/// close. `get_result` must then resolve to `ResultOutcome::Abandoned`, as
/// the goal handle's liveliness watch has confirmed the producer gone.
///
/// End-to-end flow exercised here:
///   1. Client `fire_goal`, server accepts and publishes feedback in an
///      endless loop; it never completes the goal, so only the kill ends it.
///   2. Client receives the first feedback (proves the goal is live), then
///      keeps draining.
///   3. The test SIGKILLs the exposer process. SIGKILL closes the TCP socket,
///      so the liveliness DELETE propagates immediately and the consumer's
///      watcher confirms the producer gone after its probe window.
///   4. The client's drain unblocks with `ActionFeedbackProducerGone`
///      (matched explicitly; a clean-close error here would mean a phantom
///      sentinel) and `get_result` yields `ResultOutcome::Abandoned`.
///
/// In-library parity is
/// `concurrent_action_producer_death_unblocks_feedback_and_yields_abandoned`
/// in `peppy-shared/peppylib-rs/tests/actions.rs`.
#[rstest::rstest]
#[case::peer(crate::helpers::LocalNodesTopology::Peer)]
#[case::router(crate::helpers::LocalNodesTopology::Router)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_communication_producer_sigkill_unblocks_drain_and_abandons(
    #[case] topology: crate::helpers::LocalNodesTopology,
) {
    let instance =
        pmi::HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    let consumer_main = r#"
use peppygen::consumed_actions::brain::move_arm as brain_move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let request = brain_move_arm::GoalRequest {
        arm_id: 7,
        desired_position: [10, 20, 30],
    };
    let mut action_handle = brain_move_arm::ActionHandle::fire_goal(
        &node_runner,
        brain_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        request,
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    println!("goal accepted={}", action_handle.data.as_ref().expect("accepted goal carries the declared response").accepted);

    let first = action_handle.on_next_feedback_message().await?;
    println!("first feedback received new_position={:?}", first.new_position);

    // Drain until the producer dies. SIGKILL leaves the goal incomplete, so
    // the clean-close sentinel can never arrive; the only valid exit is the
    // typed producer-gone error. Matching it apart from other errors is the
    // point of this test.
    loop {
        match action_handle.on_next_feedback_message().await {
            Ok(_) => {}
            Err(peppygen::Error::ActionFeedbackProducerGone { instance_id, action_name }) => {
                println!(
                    "feedback drain unblocked: producer gone instance={:?} action={}",
                    instance_id, action_name
                );
                break;
            }
            Err(err) => {
                println!("feedback drain unblocked: UNEXPECTED error={}", err);
                break;
            }
        }
    }

    // The confirmed loss of the producer resolves this at once; the generous
    // timeout only covers scheduler hiccups.
    let result = action_handle.get_result(Duration::from_secs(15)).await?;
    match result.outcome {
        brain_move_arm::ResultOutcome::Abandoned => println!("result outcome=Abandoned"),
        other => println!("result outcome=UNEXPECTED {other:?}"),
    }

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    // The worker never completes the goal and never exits on its own: it
    // must still be mid-goal, sentinel unpublished, when the test SIGKILLs the
    // process.
    let exposer_main = r#"
use peppygen::exposed_actions::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm::ActionHandle::expose(&node_runner).await?;

    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|_request| -> Result<move_arm::GoalDecision> {
                    Ok(move_arm::GoalDecision::Accept(move_arm::GoalResponse::new(true)))
                })
                .await;

            let ctx = match maybe_ctx {
                Ok(Some(ctx)) => ctx,
                _ => break,
            };
            println!("server accepted goal");

            // Publish feedback forever and never complete: the goal must be
            // live (sentinel unpublished) when the test SIGKILLs this
            // process. Per-beat prints are deliberately omitted so the
            // undrained stdout pipe cannot fill and block the loop.
            let mut beat: i32 = 0;
            loop {
                let _ = ctx.publish_feedback([beat, beat, beat]).await;
                beat = beat.wrapping_add(1);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    });

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    let consumer_project = prepare_brain_consumer(
        &router_host,
        router_port,
        topology,
        EXPOSER_INSTANCE_ID,
        consumer_main,
    );
    let exposer_project = prepare_brain_exposer(&router_host, router_port, topology, exposer_main);
    compile_project(&consumer_project.dir);
    compile_project(&exposer_project.dir);

    let messenger = peppylib::MessengerHandle::connect(&router_host, router_port)
        .await
        .expect("failed to create messenger for test control");

    let mut exposer_child = spawn_cargo_run(
        &exposer_project.dir,
        &[(RUNTIME_CONFIG_VAR_NAME, &exposer_project.runtime_config)],
    );

    let ctx = test_wait_context(&messenger);
    wait_for_action_service_reachable_or_exit(
        &ctx,
        BRAIN_NODE_NAME,
        "move_arm",
        None,
        &mut exposer_child,
        &exposer_project.dir,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;

    // The consumer's setup fn blocks inside the drain loop until the
    // producer-gone error fires, so its stdout (not a health probe) is the
    // only way to observe progress before the kill.
    let mut consumer = CapturedChild::new(spawn_cargo_run(
        &consumer_project.dir,
        &[(RUNTIME_CONFIG_VAR_NAME, &consumer_project.runtime_config)],
    ));

    // The goal must be live (accepted + feedback flowing) before the kill,
    // otherwise the test would exercise fire_goal failure, not mid-goal death.
    consumer.wait_for_stdout_contains(
        "first feedback received",
        DEFAULT_WAIT_TIMEOUT,
        &consumer_project.dir,
    );

    // SIGKILL the exposer mid-goal. No graceful close runs: the liveliness
    // token disappearing (TCP socket closed by the kernel) is the only signal
    // the consumer gets.
    exposer_child.kill().expect("failed to SIGKILL exposer");
    let _ = exposer_child.wait();

    // Detection budget: liveliness DELETE propagates immediately on socket
    // close, then the watcher's confirmation probes add up to ~1.5s. The wide
    // timeout only guards against slow CI.
    consumer.wait_for_stdout_contains(
        "result outcome=",
        DEFAULT_WAIT_TIMEOUT,
        &consumer_project.dir,
    );

    // The setup fn has returned, so the node is now serving health/shutdown
    // and can be told to exit cleanly.
    wait_for_health_service_reachable_or_exit(
        &ctx,
        CONSUMER_NODE_NAME,
        CONSUMER_INSTANCE_ID,
        &mut consumer.child,
        &consumer_project.dir,
        DEFAULT_WAIT_TIMEOUT,
    )
    .await;
    shut_down_test_node(&messenger, CONSUMER_NODE_NAME, CONSUMER_INSTANCE_ID).await;

    // Only the consumer's exit is meaningful; the exposer was SIGKILLed, so
    // its status is unconditionally a failure and is not asserted.
    let consumer_output = consumer.wait(Some(Duration::from_secs(10)), &consumer_project.dir);

    let (consumer_stdout, consumer_stderr) =
        assert_exited_successfully("consumer cargo run", &consumer_output);
    assert!(
        consumer_stdout.contains("goal accepted=true"),
        "consumer goal was not accepted.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("first feedback received"),
        "consumer never saw live feedback before the kill.\nstdout:\n{consumer_stdout}"
    );
    // Critical assertion: the drain exited through the typed producer-gone
    // error carrying the dead producer's identity, not a clean close, not a
    // hang, not some other error.
    assert!(
        consumer_stdout.contains(
            r#"feedback drain unblocked: producer gone instance=Some("exposer_instance") action=move_arm"#
        ),
        "consumer drain did not unblock with ActionFeedbackProducerGone.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );
    assert!(
        !consumer_stdout.contains("UNEXPECTED"),
        "consumer hit an unexpected error or outcome.\nstdout:\n{consumer_stdout}"
    );
    assert!(
        consumer_stdout.contains("result outcome=Abandoned"),
        "get_result did not resolve to Abandoned after producer death.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );
}

const ARM_CONTRACT_NAME: &str = "arm_actions";
const ARM_SERVER_NODE_NAME: &str = "arm_server";

const CONSUMED_ACTION_CONTRACT_EXAMPLE: &str = r#"
{
  link_id: "arm",
  name: "move_arm",
}
"#;

/// The `failure_kinds` block of the `arm_actions` contract: both sides of the
/// contract-slot tests generate from it.
const ARM_CONTRACT_FAILURE_KINDS: &[(&str, &str)] = &[
    ("arm_reserved", "The arm of the goal is reserved"),
    ("unreachable", "No plan to the target"),
];

/// Consumer-side contract-slot capstone: the consumer's manifest declares the
/// action's slot under `depends_on.contracts` (not `.nodes`), the producer
/// exposes the same action through a `manifest.implements` slot, and both
/// sides address the wire via `SenderTarget::contract`. The exposer node is
/// deliberately named `arm_server`, a name the consumer never mentions: the
/// contract carries the shared identity. Covers the full lifecycle over a
/// live router: a refusal with a kind of the contract, accept with declared
/// response, feedback, completed result, a cancel that ends a second goal
/// cancelled with the reason of its cause, and a third goal that fails with
/// a kind of the contract and no result. The consumer reads each failure as
/// its typed `Failure`.
#[rstest::rstest]
#[case::peer(crate::helpers::LocalNodesTopology::Peer)]
#[case::router(crate::helpers::LocalNodesTopology::Router)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_communication_via_contract_slot(
    #[case] topology: crate::helpers::LocalNodesTopology,
) {
    let instance =
        pmi::HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    // --- Consumer (client) project: one contract slot, bound to the exposer.
    let temp_dir_consumer = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp dir for consumer project");
    let consumed_action: ConsumedAction =
        json5::from_str(CONSUMED_ACTION_CONTRACT_EXAMPLE).unwrap();
    let action_messages = consumed_move_arm_action_messages();
    let user_node_consumer = generate_node_project::<generator::RustGenerator>(
        &temp_dir_consumer,
        &contract_consumer_stub_node_config(
            ARM_CONTRACT_NAME,
            "v1",
            "arm",
            "one",
            RUST_STUB_EXECUTION,
        ),
        |generator| {
            generator
                .add_consumed_action(
                    &consumed_action,
                    &action_messages,
                    &contract_dep_with_kinds(
                        ARM_CONTRACT_NAME,
                        "v1",
                        "arm",
                        ARM_CONTRACT_FAILURE_KINDS,
                        &[(MemberSection::Action, "move_arm")],
                    ),
                )
                .unwrap();
        },
    );

    let consumer_runtime_config = test_node_runtime_config(
        &router_host,
        router_port,
        CONSUMER_NODE_NAME,
        CONSUMER_INSTANCE_ID,
    );
    let consumer_runtime_config = bind_slot(
        consumer_runtime_config,
        "arm",
        TEST_CORE_NODE,
        EXPOSER_ENDPOINT,
    );
    let consumer_runtime_config = crate::helpers::apply_topology(consumer_runtime_config, topology);
    let consumer_runtime_config_str =
        save_runtime_config(&consumer_runtime_config, temp_dir_consumer.path());

    init_cargo_user_node(&user_node_consumer);
    let consumer_main = r#"
use peppygen::consumed_actions::arm::move_arm as arm_move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    // A refusal with a kind of the contract rides the admission ack and
    // reaches the consumer as its typed `Failure`.
    let refused = arm_move_arm::ActionHandle::fire_goal(
        &node_runner,
        arm_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        arm_move_arm::GoalRequest {
            arm_id: 99,
            desired_position: [0, 0, 0],
        },
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    let refusal = refused.refusal.as_ref().expect("the goal is refused");
    assert_eq!(refusal.kind, arm_move_arm::FailureKind::ArmReserved);
    println!(
        "refused goal accepted={} kind={} message={} data_present={}",
        refused.accepted,
        refusal.kind,
        refusal.message,
        refused.data.is_some()
    );

    // Accepted goal: feedback, then a completed result.
    let mut action_handle = arm_move_arm::ActionHandle::fire_goal(
        &node_runner,
        arm_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        arm_move_arm::GoalRequest {
            arm_id: 7,
            desired_position: [10, 20, 30],
        },
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    let data = action_handle.data.as_ref().expect("accepted goal carries the declared response");
    println!("goal accepted={} data_accepted={}", action_handle.accepted, data.accepted);

    let feedback = action_handle.on_next_feedback_message().await?;
    println!("feedback message received new_position={:?}", feedback.new_position);

    let result = action_handle.get_result(Duration::from_secs(5)).await?;
    match result.outcome {
        arm_move_arm::ResultOutcome::Completed(data) => println!(
            "result success={} final_position={:?}",
            data.success, data.final_position
        ),
        other => panic!("expected Completed outcome, got {other:?}"),
    }

    // Second goal: cancel drives the cancelled result through the same
    // contract-addressed endpoints.
    let cancel_handle = arm_move_arm::ActionHandle::fire_goal(
        &node_runner,
        arm_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        arm_move_arm::GoalRequest {
            arm_id: 8,
            desired_position: [1, 2, 3],
        },
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    let cancel_response = cancel_handle.cancel_goal(Duration::from_secs(5)).await?;
    println!(
        "cancel signalled={}",
        matches!(cancel_response.state, arm_move_arm::CancelState::Signalled)
    );
    let result = cancel_handle.get_result(Duration::from_secs(5)).await?;
    match result.outcome {
        arm_move_arm::ResultOutcome::Cancelled { reason, data } => println!(
            "cancelled result reason={} success={} error={:?}",
            reason,
            data.success,
            data.error_msg.as_deref()
        ),
        other => panic!("expected Cancelled outcome, got {other:?}"),
    }

    // Third goal: the provider fails it with a kind of the contract, and no
    // result.
    let failed_handle = arm_move_arm::ActionHandle::fire_goal(
        &node_runner,
        arm_move_arm::bound_producer(&node_runner),
        Duration::from_secs(5),
        arm_move_arm::GoalRequest {
            arm_id: 9,
            desired_position: [500, 500, 500],
        },
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await?;
    let result = failed_handle.get_result(Duration::from_secs(5)).await?;
    match result.outcome {
        arm_move_arm::ResultOutcome::Failed(failure) => {
            assert_eq!(failure.kind, arm_move_arm::FailureKind::Unreachable);
            println!("failed result kind={} message={}", failure.kind, failure.message)
        }
        other => panic!("expected Failed outcome, got {other:?}"),
    }

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    fs::write(
        user_node_consumer.join("src").join("main.rs"),
        consumer_main,
    )
    .expect("failed to write consumer main");

    // --- Exposer (server) project: exposes the action through a
    // `manifest.implements`-shaped contract origin.
    let temp_dir_exposer = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp dir for exposer project");
    let exposed_action: NativeExposedAction = json5::from_str(EXPOSED_ACTION_EXAMPLE).unwrap();
    let user_node_exposer = generate_node_project::<generator::RustGenerator>(
        &temp_dir_exposer,
        &implementer_stub_node_config(ARM_CONTRACT_NAME, "arm_impl", RUST_STUB_EXECUTION),
        |generator| {
            generator
                .add_exposed_action(
                    &exposed_action,
                    Some(&ContractOrigin {
                        link_id: "arm_impl".to_string(),
                        contract_name: ARM_CONTRACT_NAME.to_string(),
                        contract_tag: "v1".to_string(),
                        cardinality: Cardinality::One,
                        failure_kinds: failure_kinds(
                            ARM_CONTRACT_FAILURE_KINDS,
                            &[(MemberSection::Action, "move_arm")],
                        ),
                    }),
                )
                .unwrap();
        },
    );

    let exposer_runtime_config = test_node_runtime_config(
        &router_host,
        router_port,
        ARM_SERVER_NODE_NAME,
        EXPOSER_INSTANCE_ID,
    );
    let exposer_runtime_config = crate::helpers::apply_topology(exposer_runtime_config, topology);
    let exposer_runtime_config_str =
        save_runtime_config(&exposer_runtime_config, temp_dir_exposer.path());

    init_cargo_user_node(&user_node_exposer);
    let exposer_main = r#"
use peppygen::exposed_actions::arm_impl::move_arm;
use peppygen::NodeBuilder;
use peppygen::Result;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm::ActionHandle::expose(&node_runner).await?;

    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|request| -> Result<move_arm::GoalDecision> {
                    println!(
                        "server received goal arm_id={} desired={:?}",
                        request.data.arm_id, request.data.desired_position
                    );
                    if request.data.arm_id == 99 {
                        return Ok(move_arm::GoalDecision::refuse(
                            move_arm::FailureKind::ArmReserved,
                            "arm 99 is reserved",
                        ));
                    }
                    Ok(move_arm::GoalDecision::Accept(move_arm::GoalResponse::new(true)))
                })
                .await;

            match maybe_ctx {
                Ok(Some(ctx)) => {
                    if ctx.request().data.arm_id == 8 {
                        // Wait for the cancel, then end the goal cancelled
                        // with the reason of its cause.
                        ctx.cancel_signal().await;
                        println!("server observed cancel for goal");
                        let reason = ctx.cancel_cause().expect("the goal is cancelled").reason();
                        let _ = ctx
                            .complete_cancelled(reason, false, Some("goal cancelled by server".to_owned()), [0, 0, 0])
                            .await;
                    } else if ctx.request().data.arm_id == 9 {
                        let _ = ctx
                            .fail(move_arm::FailureKind::Unreachable, "no plan to [500, 500, 500]")
                            .await;
                        println!("server failed goal");
                    } else {
                        let feedback_message = [7, 31, 43];
                        let _ = ctx.publish_feedback(feedback_message).await;
                        println!("server emitted feedback message {:?}", feedback_message);
                        let _ = ctx.complete(true, None, [98, 4, 26]).await;
                        println!("server completed goal");
                    }
                }
                _ => break,
            }
        }
    });

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    fs::write(user_node_exposer.join("src").join("main.rs"), exposer_main)
        .expect("failed to write exposer main");

    let consumer = NodeProject::new(
        temp_dir_consumer,
        user_node_consumer,
        consumer_runtime_config_str,
    );
    let exposer = NodeProject::new(
        temp_dir_exposer,
        user_node_exposer,
        exposer_runtime_config_str,
    );
    let ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        exposer_stderr,
    } = run_consumer_against_exposer(
        &router_host,
        router_port,
        &consumer,
        &exposer,
        ARM_SERVER_NODE_NAME,
        ServedAction {
            name: "move_arm",
            target: test_contract_target(ARM_CONTRACT_NAME),
            producer: EXPOSER_ENDPOINT,
        },
    )
    .await;
    assert!(
        consumer_stdout.contains(
            "refused goal accepted=false kind=arm_reserved message=arm 99 is reserved data_present=false"
        ) && consumer_stdout.contains("goal accepted=true data_accepted=true")
            && consumer_stdout.contains("feedback message received new_position=[7, 31, 43]")
            && consumer_stdout.contains("result success=true final_position=[98, 4, 26]")
            && consumer_stdout.contains("cancel signalled=true")
            && consumer_stdout.contains(
                "cancelled result reason=cancelled by its caller success=false error=Some(\"goal cancelled by server\")"
            )
            && consumer_stdout
                .contains("failed result kind=unreachable message=no plan to [500, 500, 500]"),
        "consumer did not complete the contract-addressed action lifecycle.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
    );

    assert!(
        exposer_stdout.contains("server received goal arm_id=99 desired=[0, 0, 0]")
            && exposer_stdout.contains("server received goal arm_id=7 desired=[10, 20, 30]")
            && exposer_stdout.contains("server emitted feedback message [7, 31, 43]")
            && exposer_stdout.contains("server completed goal")
            && exposer_stdout.contains("server received goal arm_id=8 desired=[1, 2, 3]")
            && exposer_stdout.contains("server observed cancel for goal")
            && exposer_stdout.contains("server failed goal"),
        "exposer did not process the contract-addressed action endpoints as expected.\nstdout:\n{exposer_stdout}\nstderr:\n{exposer_stderr}"
    );
}

/// Wire-compatibility capstone for `refine`: the producer generates from the
/// contract member with its `refine` block applied (`[f64; 3]` on both the
/// goal and the result), the consumer generates from the member as the
/// contract declares it (`Vec<f64>`), and the two talk over a live router
/// through the contract slot. A goal carrying three joints decodes on the
/// producer and completes with a pinned result the consumer reads as a
/// generic vector. A goal carrying two joints is valid for the contract but
/// not for the producer's pinned shape: the generated server answers it with
/// a refusal of the kind `rejected` carrying the decode error, never hands it
/// to the node's goal
/// handler, and keeps serving, which a third goal proves. A fourth goal
/// meets a decider that fails: the generated server refuses it with the kind
/// `attempt_failed` and the error, and keeps serving, which a fifth goal
/// proves. Runs the peer topology only; the transport topology is orthogonal
/// to what is under test here.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn actions_refined_producer_interoperates_with_generic_consumer() {
    let topology = crate::helpers::LocalNodesTopology::Peer;
    let instance =
        pmi::HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    let contract_action: NativeExposedAction = json5::from_str(JOINTS_CONTRACT_ACTION).unwrap();

    // --- Consumer (client) project: the contract member as written.
    let temp_dir_consumer = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp dir for consumer project");
    let consumed_action: ConsumedAction =
        json5::from_str(r#"{ link_id: "arm", name: "move_arm_joints" }"#).unwrap();
    let action_messages = ConsumedActionMessage::from(&contract_action);
    let user_node_consumer = generate_node_project::<generator::RustGenerator>(
        &temp_dir_consumer,
        &contract_consumer_stub_node_config(
            JOINTS_CONTRACT_NAME,
            "v1",
            "arm",
            "one",
            RUST_STUB_EXECUTION,
        ),
        |generator| {
            generator
                .add_consumed_action(
                    &consumed_action,
                    &action_messages,
                    &contract_dep(JOINTS_CONTRACT_NAME, "v1", "arm"),
                )
                .unwrap();
        },
    );

    let consumer_runtime_config = test_node_runtime_config(
        &router_host,
        router_port,
        CONSUMER_NODE_NAME,
        CONSUMER_INSTANCE_ID,
    );
    let consumer_runtime_config = bind_slot(
        consumer_runtime_config,
        "arm",
        TEST_CORE_NODE,
        EXPOSER_ENDPOINT,
    );
    let consumer_runtime_config = crate::helpers::apply_topology(consumer_runtime_config, topology);
    let consumer_runtime_config_str =
        save_runtime_config(&consumer_runtime_config, temp_dir_consumer.path());

    init_cargo_user_node(&user_node_consumer);
    let consumer_main = r#"
use peppygen::consumed_actions::arm::move_arm_joints as joints;
use peppygen::NodeBuilder;
use peppygen::Result;
use std::time::Duration;

async fn fire(node_runner: &peppygen::NodeRunner, arm_id: u16, joint_positions: Vec<f64>) -> Result<joints::ActionHandle> {
    joints::ActionHandle::fire_goal(
        node_runner,
        joints::bound_producer(node_runner),
        Duration::from_secs(5),
        // The consumer's generated request carries the contract's generic
        // vector; the length is whatever the caller passes.
        joints::GoalRequest { arm_id, joint_positions },
        peppygen::DEFAULT_FEEDBACK_BOUND,
    ).await
}

async fn consume_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    // Three joints: the length the producer pins, so the goal decodes there.
    let mut handle = fire(node_runner, 1, vec![0.1, 0.2, 0.3]).await?;
    println!("goal 1 accepted={}", handle.accepted);
    let result = handle.get_result(Duration::from_secs(5)).await?;
    match result.outcome {
        joints::ResultOutcome::Completed(data) => println!(
            "result 1 success={} final={:?}",
            data.success, data.final_joint_positions
        ),
        other => panic!("expected Completed outcome, got {other:?}"),
    }

    // Two joints: the contract admits it, the producer's pinned shape does
    // not, and the answer is a refusal of the kind `rejected` carrying the
    // decode error.
    let refused = fire(node_runner, 2, vec![0.1, 0.2]).await?;
    let refusal = refused.refusal.as_ref().expect("the goal is refused");
    println!(
        "goal 2 accepted={} kind={} message={}",
        refused.accepted,
        refusal.kind,
        refusal.message
    );

    // The producer kept serving after the refusal.
    let mut handle = fire(node_runner, 3, vec![0.4, 0.5, 0.6]).await?;
    println!("goal 3 accepted={}", handle.accepted);
    let result = handle.get_result(Duration::from_secs(5)).await?;
    match result.outcome {
        joints::ResultOutcome::Completed(data) => println!("result 3 success={}", data.success),
        other => panic!("expected Completed outcome, got {other:?}"),
    }

    // The producer's decider fails on arm 4: the answer is a refusal of the
    // kind `attempt_failed` carrying the error.
    let refused = fire(node_runner, 4, vec![0.7, 0.8, 0.9]).await?;
    let refusal = refused.refusal.as_ref().expect("the goal is refused");
    println!(
        "goal 4 accepted={} kind={} message={}",
        refused.accepted,
        refusal.kind,
        refusal.message
    );

    // The producer kept serving after its decider failed.
    let mut handle = fire(node_runner, 5, vec![0.1, 0.1, 0.1]).await?;
    println!("goal 5 accepted={}", handle.accepted);
    let result = handle.get_result(Duration::from_secs(5)).await?;
    match result.outcome {
        joints::ResultOutcome::Completed(data) => println!("result 5 success={}", data.success),
        other => panic!("expected Completed outcome, got {other:?}"),
    }

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        consume_action(&node_runner).await
    })
}
"#;
    fs::write(
        user_node_consumer.join("src").join("main.rs"),
        consumer_main,
    )
    .expect("failed to write consumer main");

    // --- Exposer (server) project: the same member with the implementer's
    // `refine` block applied, under a `manifest.implements`-shaped origin.
    let temp_dir_exposer = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp dir for exposer project");
    let refinement: config::node::ActionRefinement = json5::from_str(JOINTS_REFINEMENT).unwrap();
    let exposed_action = refinement
        .apply(contract_action)
        .expect("the contract member admits both pins");
    let user_node_exposer = generate_node_project::<generator::RustGenerator>(
        &temp_dir_exposer,
        &implementer_stub_node_config(JOINTS_CONTRACT_NAME, "arm_impl", RUST_STUB_EXECUTION),
        |generator| {
            generator
                .add_exposed_action(
                    &exposed_action,
                    Some(&ContractOrigin {
                        link_id: "arm_impl".to_string(),
                        contract_name: JOINTS_CONTRACT_NAME.to_string(),
                        contract_tag: "v1".to_string(),
                        cardinality: Cardinality::One,
                        failure_kinds: Default::default(),
                    }),
                )
                .unwrap();
        },
    );

    let exposer_runtime_config = test_node_runtime_config(
        &router_host,
        router_port,
        ARM_SERVER_NODE_NAME,
        EXPOSER_INSTANCE_ID,
    );
    let exposer_runtime_config = crate::helpers::apply_topology(exposer_runtime_config, topology);
    let exposer_runtime_config_str =
        save_runtime_config(&exposer_runtime_config, temp_dir_exposer.path());

    init_cargo_user_node(&user_node_exposer);
    let exposer_main = r#"
use peppygen::exposed_actions::arm_impl::move_arm_joints;
use peppygen::NodeBuilder;
use peppygen::Result;

async fn expose_action(node_runner: &peppygen::NodeRunner) -> Result<()> {
    let mut action = move_arm_joints::ActionHandle::expose(&node_runner).await?;
    tokio::spawn(async move {
        loop {
            let maybe_ctx = action
                .handle_goal_next_request(|request| -> Result<move_arm_joints::GoalDecision> {
                    // The refined request carries the pinned array type; a goal
                    // of any other length never reaches this handler.
                    let joints: [f64; 3] = request.data.joint_positions;
                    println!("server received goal arm_id={} joints={:?}", request.data.arm_id, joints);
                    if request.data.arm_id == 4 {
                        return Err(peppygen::Error::Node("arm 4 is out of service".into()));
                    }
                    Ok(move_arm_joints::GoalDecision::Accept(move_arm_joints::GoalResponse::new(true)))
                })
                .await;

            match maybe_ctx {
                Ok(Some(ctx)) => {
                    let final_joint_positions: [f64; 3] = [1.0, 2.0, 3.0];
                    let _ = ctx.complete(true, final_joint_positions).await;
                    println!("server completed goal");
                }
                _ => break,
            }
        }
    });

    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        expose_action(&node_runner).await
    })
}
"#;
    fs::write(user_node_exposer.join("src").join("main.rs"), exposer_main)
        .expect("failed to write exposer main");

    let consumer = NodeProject::new(
        temp_dir_consumer,
        user_node_consumer,
        consumer_runtime_config_str,
    );
    let exposer = NodeProject::new(
        temp_dir_exposer,
        user_node_exposer,
        exposer_runtime_config_str,
    );
    let ConsumerExposerOutput {
        consumer_stdout,
        consumer_stderr,
        exposer_stdout,
        exposer_stderr,
    } = run_consumer_against_exposer(
        &router_host,
        router_port,
        &consumer,
        &exposer,
        ARM_SERVER_NODE_NAME,
        ServedAction {
            name: "move_arm_joints",
            target: test_contract_target(JOINTS_CONTRACT_NAME),
            producer: EXPOSER_ENDPOINT,
        },
    )
    .await;
    for needle in [
        "goal 1 accepted=true",
        "result 1 success=true final=[1.0, 2.0, 3.0]",
        "goal 2 accepted=false kind=rejected message=goal request does not decode: ",
        "invalid fixed list length for field 'joint_positions': expected 3, got 2",
        "goal 3 accepted=true",
        "result 3 success=true",
        "goal 4 accepted=false kind=attempt_failed message=the goal decider failed: arm 4 is out of service",
        "goal 5 accepted=true",
        "result 5 success=true",
    ] {
        assert!(
            consumer_stdout.contains(needle),
            "consumer stdout lacks `{needle}`.\nstdout:\n{consumer_stdout}\nstderr:\n{consumer_stderr}"
        );
    }

    assert!(
        exposer_stdout.contains("server received goal arm_id=1 joints=[0.1, 0.2, 0.3]")
            && exposer_stdout.contains("server received goal arm_id=3 joints=[0.4, 0.5, 0.6]")
            && exposer_stdout.contains("server received goal arm_id=4 joints=[0.7, 0.8, 0.9]")
            && exposer_stdout.contains("server received goal arm_id=5 joints=[0.1, 0.1, 0.1]")
            && exposer_stdout.matches("server completed goal").count() == 3,
        "exposer did not run exactly the three accepted goals.\nstdout:\n{exposer_stdout}\nstderr:\n{exposer_stderr}"
    );
    assert!(
        !exposer_stdout.contains("arm_id=2"),
        "the undecodable goal must never reach the goal handler.\nstdout:\n{exposer_stdout}"
    );
}
