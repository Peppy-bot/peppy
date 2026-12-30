use peppygen::consumed_topics::arm::joint_states;
use peppygen::emitted_topics::arm::joint_commands;
use peppygen::{Error, NodeBuilder, NodeRunner, Parameters, Result, write_access};

const WAYPOINTS: [[f64; 3]; 3] = [[0.3, 0.0, 0.0], [0.3, 0.2, -0.1], [0.0, 0.0, 0.0]];
const TOLERANCE: f64 = 0.01;
const MAX_VELOCITY: f64 = 1.0;

// `arm_controller` depends on `arm_link` with `write_access: "while_linked"`:
// it has the write access from the moment the arm is linked, with nothing to
// acquire.

fn is_at(positions: &[f64; 3], waypoint: &[f64; 3]) -> bool {
    positions
        .iter()
        .zip(waypoint)
        .all(|(position, target)| (target - position).abs() < TOLERANCE)
}

async fn control_loop(node_runner: &NodeRunner) -> Result<()> {
    let arm = write_access::arm::bound_producer(node_runner);
    let mut states = joint_states::subscribe(node_runner).await?;
    let commands = joint_commands::declare_publisher(node_runner).await?;

    // The arm can start after this node. `false` when this node stops first.
    if !write_access::arm::wait_linked(node_runner, arm).await? {
        return Ok(());
    }
    println!("commanding {}", arm.instance_id);

    let mut goal = 0;
    while let Some((_arm, state)) = states.next().await? {
        if is_at(&state.positions, &WAYPOINTS[goal]) {
            println!("{} is at waypoint {goal}", arm.instance_id);
            goal = (goal + 1) % WAYPOINTS.len();
        }
        let command = joint_commands::build_message(WAYPOINTS[goal], MAX_VELOCITY)?;
        match commands.publish(arm, command).await {
            Ok(()) => {}
            // The arm stopped. The loop goes on once it runs again.
            Err(Error::NoWriteAccess { .. }) => {
                write_access::arm::wait_linked(node_runner, arm).await?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(async |_args: Parameters, node_runner| {
        tokio::spawn(async move {
            if let Err(e) = control_loop(&node_runner).await {
                eprintln!("The control loop stopped: {e}");
            }
        });
        Ok(())
    })
}
