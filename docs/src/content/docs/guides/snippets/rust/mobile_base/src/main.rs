use peppygen::consumed_topics::drive::velocity_commands;
use peppygen::emitted_topics::drive::base_states;
use peppygen::{NodeBuilder, NodeRunner, Parameters, Result, Turn};
use std::time::Duration;
use tokio::time::Instant;

const PERIOD: Duration = Duration::from_millis(20);
// The contract says that the base rests when no command arrives for this long.
const COMMAND_WINDOW: Duration = Duration::from_millis(500);

// `mobile_base` implements `velocity_drive`: it emits `base_states` to every
// consumer, and takes `velocity_commands` from the one consumer that has the
// write access. Each command comes with its turn, which ends when the writer
// lets go, stops or is replaced.
struct Commanded {
    turn: Turn,
    velocity: f64,
    arrived: Instant,
}

// Sets the motors for one control period, and answers the velocity they got.
fn drive_motors(last: Option<&Commanded>) -> f64 {
    let Some(last) = last.filter(|last| last.arrived.elapsed() < COMMAND_WINDOW) else {
        return 0.0;
    };
    // `None` once the turn ended, so the base rests even if the last command
    // of the writer said to move. While the permit is held, the turn cannot
    // end and no other writer can start.
    let Some(_permit) = last.turn.try_apply() else {
        return 0.0;
    };
    last.velocity
}

async fn drive(node_runner: &NodeRunner) -> Result<()> {
    let states = base_states::declare_publisher(node_runner).await?;
    let mut commands = velocity_commands::subscribe(node_runner).await?;
    let mut control = tokio::time::interval(PERIOD);
    let mut last: Option<Commanded> = None;
    let mut distance = 0.0;
    loop {
        tokio::select! {
            command = commands.next() => {
                let Some((turn, command)) = command? else {
                    return Ok(()); // subscription closed
                };
                if last.as_ref().is_none_or(|last| last.turn != turn) {
                    println!("{} drives", turn.writer());
                }
                last = Some(Commanded {
                    turn,
                    velocity: command.velocity,
                    arrived: Instant::now(),
                });
            }
            _ = control.tick() => {
                let velocity = drive_motors(last.as_ref());
                distance += velocity * PERIOD.as_secs_f64();
                states
                    .publish(base_states::build_message(distance, velocity)?)
                    .await?;
            }
        }
    }
}

fn main() -> Result<()> {
    NodeBuilder::new().run(async |_args: Parameters, node_runner| {
        tokio::spawn(async move {
            if let Err(e) = drive(&node_runner).await {
                eprintln!("The base stopped driving: {e}");
            }
        });
        Ok(())
    })
}
