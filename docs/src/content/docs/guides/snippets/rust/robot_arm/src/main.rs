use peppygen::clock::PeppyClock;
use peppygen::consumed_topics::joints::joint_commands;
use peppygen::emitted_topics::joints::joint_states;
use peppygen::{NodeBuilder, NodeRunner, Parameters, Result, Turn};
use std::time::Duration;

const PERIOD: Duration = Duration::from_millis(10);

// `robot_arm` implements `arm_link`: it emits `joint_states` to every consumer,
// and takes `joint_commands` from the one consumer that has the write access.
struct Commanded {
    turn: Turn,
    target_positions: [f64; 3],
    max_velocity: f64,
}

// Moves the joints for one control period, and answers their velocities.
fn move_joints(positions: &mut [f64; 3], commanded: Option<&Commanded>) -> [f64; 3] {
    let mut velocities = [0.0; 3];
    let Some(commanded) = commanded else {
        return velocities;
    };
    // `None` once the turn ended, so the arm stops where it is even if the last
    // command of the writer is still far.
    let Some(_permit) = commanded.turn.try_apply() else {
        return velocities;
    };
    let reach = commanded.max_velocity * PERIOD.as_secs_f64();
    for (joint, target) in commanded.target_positions.iter().enumerate() {
        let step = (target - positions[joint]).max(-reach).min(reach);
        positions[joint] += step;
        velocities[joint] = step / PERIOD.as_secs_f64();
    }
    velocities
}

async fn control(node_runner: &NodeRunner, clock: &PeppyClock) -> Result<()> {
    let states = joint_states::declare_publisher(node_runner).await?;
    let mut commands = joint_commands::subscribe(node_runner).await?;
    let mut commanded: Option<Commanded> = None;
    let mut positions = [0.0; 3];

    // At once on a wall binding; at the first tick on a simulated domain.
    clock.started().await;
    let mut steps = clock.steps(PERIOD)?;
    loop {
        tokio::select! {
            command = commands.next() => {
                let Some((turn, command)) = command? else {
                    return Ok(()); // subscription closed
                };
                if commanded.as_ref().is_none_or(|last| last.turn != turn) {
                    println!("{} commands the arm", turn.writer());
                }
                commanded = Some(Commanded {
                    turn,
                    target_positions: command.target_positions,
                    max_velocity: command.max_velocity,
                });
            }
            _ = steps.next_step() => {
                let velocities = move_joints(&mut positions, commanded.as_ref());
                states
                    .publish(joint_states::build_message(positions, velocities, clock.now()?)?)
                    .await?;
            }
        }
    }
}

fn main() -> Result<()> {
    NodeBuilder::new().run(async |_args: Parameters, node_runner| {
        let clock = peppygen::clock::init(&node_runner).await?;
        tokio::spawn(async move {
            if let Err(e) = control(&node_runner, &clock).await {
                eprintln!("The arm stopped: {e}");
            }
        });
        Ok(())
    })
}
