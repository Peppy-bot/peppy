use peppygen::consumed_topics::base::base_states;
use peppygen::emitted_topics::base::velocity_commands;
use peppygen::{Error, NodeBuilder, NodeRunner, Parameters, Result, write_access};

// `joystick` depends on `velocity_drive` with `write_access: "on_demand"`: it
// reads `base_states` at any time, and sends `velocity_commands` under a grant
// that it acquires and releases.

// Drives the base 0.2 m forward, as a person who takes the joystick does.
async fn drive_forward(node_runner: &NodeRunner) -> Result<()> {
    let base = write_access::base::bound_producer(node_runner);
    let mut states = base_states::subscribe(node_runner).await?;
    let commands = velocity_commands::declare_publisher(node_runner).await?;

    // The answer comes at once: there is no queue for a base that another
    // writer drives.
    let grant = match write_access::base::acquire(node_runner, base).await {
        Ok(grant) => grant,
        Err(Error::WriteAccessHeld { holder, .. }) => {
            println!("{holder} drives {}", base.instance_id);
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    println!("driving {}", base.instance_id);

    let mut start = None;
    while let Some((_base, state)) = states.next().await? {
        if state.distance - *start.get_or_insert(state.distance) >= 0.2 {
            break;
        }
        commands
            .publish(&grant, velocity_commands::build_message(0.5)?)
            .await?;
    }

    // The base comes to rest and is free for the next writer. A grant that
    // goes out of scope is released too.
    grant.release().await;
    println!("let go of {}", base.instance_id);
    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(async |_args: Parameters, node_runner| {
        tokio::spawn(async move {
            if let Err(e) = drive_forward(&node_runner).await {
                eprintln!("The joystick stopped driving: {e}");
            }
        });
        Ok(())
    })
}
