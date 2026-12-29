use peppy::commands::Command;
use peppy::commands::node::{NodeCommand, NodeCommands};
use peppy::test_support::ServeCommandEmulation;

use super::common::{link_target, serve_app_context};

/// The command asks the daemon, which knows whether the instance has an
/// endpoint to free. What the daemon removes is tested beside the daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_free_reports_the_refusal_of_the_daemon() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let dir = tempfile::tempdir().expect("a temporary directory");
    let ctx = serve_app_context(&serve, dir.path());

    let error = NodeCommand {
        command: NodeCommands::Free {
            target: link_target("backbone_inst/drive"),
        },
    }
    .execute(&ctx)
    .expect_err("the daemon runs no such instance")
    .to_string();

    assert!(
        error.contains("Failed to free `backbone_inst/drive`")
            && error.contains("this daemon runs no instance `backbone_inst`"),
        "{error}"
    );
}
