//! Attaches its robot to the simulator, and takes it out when the node stops.
//! The robot is named by the copy of the instance, `alpha` for the instance
//! `alpha_robot_inst`.

use peppygen::consumed_actions::simulation::attach;
use peppygen::{DEFAULT_FEEDBACK_BOUND, NodeBuilder, Result};
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(10);
const LEAVE_BOUND: Duration = Duration::from_secs(4);

fn main() -> Result<()> {
    NodeBuilder::new().run(
        |_parameters: peppygen::Parameters, node_runner| async move {
            let request = attach::GoalRequest {
                robot: node_runner
                    .processor()
                    .bound_instance_id()
                    .strip_suffix("_robot_inst")
                    .map(str::to_owned),
                limbs: vec!["arm".to_owned()],
            };
            let simulator = attach::bound_producer(&node_runner);
            let mut robot = attach::ActionHandle::fire_goal(
                &node_runner,
                simulator,
                BOUND,
                request,
                DEFAULT_FEEDBACK_BOUND,
            )
            .await?;
            assert!(robot.on_next_feedback_message().await?.standing);
            node_runner.on_shutdown(async move {
                let left = async {
                    robot.cancel_goal(LEAVE_BOUND).await?;
                    robot.get_result(LEAVE_BOUND).await
                };
                if let Err(error) = left.await {
                    eprintln!("the simulator did not take the robot out: {error}");
                }
            });
            Ok(())
        },
    )
}
