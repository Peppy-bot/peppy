use std::sync::Arc;
use std::time::Duration;

use peppygen::clock::Steps;
use peppygen::emitted_topics::message_stream;
use peppygen::{NodeBuilder, NodeRunner, Parameters, Result};

/// Emits a "hello {name} count X" message at each step of the instance's
/// clock, every 3 seconds. The loop runs until the cancellation token is triggered.
async fn emit_hello_world_loop(runner: Arc<NodeRunner>, mut steps: Steps, name: String) {
    // Declare the publisher once; every publish below is then lock-free.
    let publisher = match message_stream::declare_publisher(&runner).await {
        Ok(publisher) => publisher,
        Err(e) => {
            eprintln!("Failed to declare message_stream publisher: {e}");
            return;
        }
    };
    let mut counter: u64 = 0;
    loop {
        tokio::select! {
            _ = runner.cancellation_token().cancelled() => break,
            _ = steps.next_step() => {
                counter += 1;
                let message = format!("hello {name} count {counter}");
                println!("{message}");
                match message_stream::build_message(message) {
                    Ok(payload) => {
                        if let Err(e) = publisher.publish(payload).await {
                            eprintln!("Failed to publish hello world: {e}");
                        }
                    }
                    Err(e) => eprintln!("Failed to build hello world message: {e}"),
                }
            }
        }
    }
}

fn main() -> Result<()> {
    NodeBuilder::new().run(async |args: Parameters, node_runner| {
        let runner = node_runner.clone();
        let steps = peppygen::clock::init(&node_runner).await?.steps(Duration::from_secs(3))?;

        // We use tokio::spawn to avoid blocking the closure
        tokio::spawn(emit_hello_world_loop(runner, steps, args.name.clone()));

        Ok(())
    })
}
