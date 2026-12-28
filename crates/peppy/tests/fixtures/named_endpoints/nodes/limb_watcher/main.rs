//! Publishes again each state that it reads from its limb.

use peppygen::consumed_topics::limb::limb_state;
use peppygen::emitted_topics::seen;
use peppygen::{NodeBuilder, Result};

fn main() -> Result<()> {
    NodeBuilder::new().run(
        |_parameters: peppygen::Parameters, node_runner| async move {
            let mut states = limb_state::subscribe(&node_runner).await?;
            let sightings = seen::declare_publisher(&node_runner).await?;
            tokio::spawn(async move {
                while let Some((_limb, state)) = states.next().await? {
                    sightings
                        .publish(seen::build_message(state.limb, state.life)?)
                        .await?;
                }
                Result::Ok(())
            });
            Ok(())
        },
    )
}
