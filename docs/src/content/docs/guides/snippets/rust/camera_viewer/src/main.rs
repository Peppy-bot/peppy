use peppygen::consumed_services::cameras::set_exposure;
use peppygen::consumed_topics::cameras::frames;
use peppygen::{NodeBuilder, NodeRunner, Parameters, Result};
use std::collections::BTreeMap;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);

// `camera_viewer` links any number of cameras at one slot. A link names an
// endpoint, so two cameras of one instance are two producers.
async fn view(node_runner: &NodeRunner) -> Result<()> {
    let cameras = frames::bound_producers(node_runner);
    let request = set_exposure::Request::new(0.02);
    // The call goes to this camera alone.
    set_exposure::poll(node_runner, cameras.first(), TIMEOUT, request).await?;

    let mut subscription = frames::subscribe(node_runner).await?;
    let mut exposures = BTreeMap::new();
    while let Some((camera, frame)) = subscription.next().await? {
        if exposures.insert(camera.clone(), frame.exposure) != Some(frame.exposure) {
            println!("{} exposes {} s", camera.link_target(), frame.exposure);
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    NodeBuilder::new().run(async |_args: Parameters, node_runner| {
        tokio::spawn(async move {
            if let Err(e) = view(&node_runner).await {
                eprintln!("The viewer stopped: {e}");
            }
        });
        Ok(())
    })
}
