//! Hosts the limbs of each robot that attaches, at the endpoints of its copy,
//! while the goal of the robot runs.

use peppygen::emitted_topics::limbs::limb_state;
use peppygen::exposed_actions::limbs::move_to;
use peppygen::exposed_actions::robots::attach;
use peppygen::exposed_services::limbs::nudge;
use peppygen::{DeviceEndpoint, NodeBuilder, NodeRunner, Result};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const PERIOD: Duration = Duration::from_millis(50);
const ENDLESS_STEPS: u32 = 1000;

fn main() -> Result<()> {
    NodeBuilder::new().run(
        |_parameters: peppygen::Parameters, node_runner| async move {
            let mut robots = attach::ActionHandle::expose(&node_runner).await?;
            tokio::spawn(async move {
                let mut life = 0;
                while let Some(robot) = robots
                    .handle_goal_next_request(|_request| Ok(attach::GoalDecision::accept()))
                    .await?
                {
                    life += 1;
                    tokio::spawn(host(Arc::clone(&node_runner), robot, life));
                }
                Result::Ok(())
            });
            Ok(())
        },
    )
}

async fn host(node_runner: Arc<NodeRunner>, robot: attach::GoalContext, life: u32) -> Result<()> {
    let request = &robot.request().data;
    let parts = BTreeMap::from([("limbs".to_owned(), request.limbs.clone())]);
    let limbs = node_runner.open_endpoints(request.robot.as_deref(), &parts)?;
    for limb in limbs.endpoints().cloned() {
        simulate(&node_runner, limb, life).await?;
    }
    limbs.offer().await?;
    robot.publish_feedback(true).await?;
    robot.cancel_signal().await;
    limbs.withdraw().await;
    robot.complete_cancelled("the robot left").await
}

async fn simulate(node_runner: &Arc<NodeRunner>, limb: DeviceEndpoint, life: u32) -> Result<()> {
    let name = limb.name().to_string();

    let states = limb_state::declare_publisher(node_runner, &limb).await?;
    let publishing = name.clone();
    tokio::spawn(async move {
        while states
            .publish(limb_state::build_message(publishing.clone(), life)?)
            .await
            .is_ok()
        {
            tokio::time::sleep(PERIOD).await;
        }
        Result::Ok(())
    });

    let (runner, nudged, answering) = (Arc::clone(node_runner), limb.clone(), name.clone());
    tokio::spawn(async move {
        nudge::handle_requests(&runner, &nudged, |_request| {
            Ok(nudge::Response::new(answering.clone()))
        })
        .await
    });

    let mut goals = move_to::ActionHandle::expose(node_runner, &limb).await?;
    tokio::spawn(async move {
        while let Some(goal) = goals
            .handle_goal_next_request(|_request| Ok(move_to::GoalDecision::accept()))
            .await?
        {
            tokio::spawn(run(goal, name.clone()));
        }
        Result::Ok(())
    });
    Ok(())
}

async fn run(goal: move_to::GoalContext, limb: String) -> Result<()> {
    let steps = goal.request().data.steps;
    if steps < ENDLESS_STEPS {
        for step in 1..=steps {
            goal.publish_feedback(step).await?;
        }
        return goal.complete(limb).await;
    }
    loop {
        goal.publish_feedback(1).await?;
        tokio::select! {
            () = goal.cancel_signal() => {
                return goal.complete_cancelled("the limb stopped on the cancel", limb).await;
            }
            () = tokio::time::sleep(PERIOD) => {}
        }
    }
}
