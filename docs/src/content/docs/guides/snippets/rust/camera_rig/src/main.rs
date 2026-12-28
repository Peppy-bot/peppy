use peppygen::emitted_topics::cameras::frames;
use peppygen::exposed_services::cameras::set_exposure;
use peppygen::{DeviceEndpoint, NodeBuilder, NodeRunner, Parameters, Result};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const PERIOD: Duration = Duration::from_millis(50);
const DEFAULT_EXPOSURE: f64 = 0.01;

// Renders one camera while a consumer is linked to it. The camera does no work
// while none is.
async fn render(
    node_runner: &NodeRunner,
    camera: &DeviceEndpoint,
    exposure: watch::Receiver<f64>,
) -> Result<()> {
    let publisher = frames::declare_publisher(node_runner, camera).await?;
    let mut links = camera.watch_links();
    loop {
        while !links.is_linked() {
            links.changed().await;
        }
        let frame = frames::build_message(*exposure.borrow(), vec![0; 64])?;
        publisher.publish(frame).await?;
        tokio::time::sleep(PERIOD).await;
    }
}

// Serves one camera of the rig. The endpoint says which one, for the topic and
// for the service.
fn serve(node_runner: &Arc<NodeRunner>, camera: &DeviceEndpoint) {
    let (set, exposure) = watch::channel(DEFAULT_EXPOSURE);

    let (runner, rendered) = (Arc::clone(node_runner), camera.clone());
    tokio::spawn(async move {
        if let Err(e) = render(&runner, &rendered, exposure).await {
            println!("{} renders no more: {e}", rendered.name());
        }
    });

    let (runner, served) = (Arc::clone(node_runner), camera.clone());
    tokio::spawn(async move {
        set_exposure::handle_requests(&runner, &served, move |request| {
            set.send_replace(request.data.seconds);
            Ok(())
        })
        .await
    });
}

fn main() -> Result<()> {
    NodeBuilder::new().run(async |_args: Parameters, node_runner| {
        // A driver asks its hardware for these names.
        let found = ["left".to_owned(), "right".to_owned()];
        let parts = BTreeMap::from([("cameras".to_owned(), found.to_vec())]);
        let rig = node_runner.open_endpoints(None, &parts)?;
        for camera in rig.endpoints() {
            serve(&node_runner, camera);
        }
        // The consumers reach the cameras from here on.
        rig.offer().await?;
        node_runner.on_shutdown(async move { rig.withdraw().await });
        Ok(())
    })
}
