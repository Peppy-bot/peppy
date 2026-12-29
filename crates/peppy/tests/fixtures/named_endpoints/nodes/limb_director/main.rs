//! Holds the leases of the robots that it is told to take.

use peppygen::consumed_actions::fleet::lease;
use peppygen::consumed_services::fleet;
use peppygen::exposed_services::{release, take};
use peppygen::{DEFAULT_FEEDBACK_BOUND, NodeBuilder, Result};
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::task::block_in_place;

const BOUND: Duration = Duration::from_secs(10);

fn main() -> Result<()> {
    NodeBuilder::new().run(
        |_parameters: peppygen::Parameters, node_runner| async move {
            let daemon = lease::bound_producer(&node_runner).clone();
            let holding = lease::ActionHandle::fire_goal(
                &node_runner,
                &daemon,
                BOUND,
                DEFAULT_FEEDBACK_BOUND,
            )
            .await?;
            assert!(holding.refusal.is_none(), "{:?}", holding.refusal);

            let (runner, fleet_daemon) = (Arc::clone(&node_runner), daemon.clone());
            tokio::spawn(async move {
                let _holding = holding;
                take::handle_requests(&runner, |request| {
                    let lease = fleet::take::Request::new(request.data.robot, "a test".to_owned());
                    let taken = fleet::take::poll(&runner, &fleet_daemon, BOUND, lease);
                    block_in_place(|| Handle::current().block_on(taken)).map_err(|error| {
                        take::Failure::new(take::FailureKind::Rejected, error.to_string())
                    })
                })
                .await
            });
            tokio::spawn(async move {
                release::handle_requests(&node_runner, |request| {
                    let lease = fleet::release::Request::new(request.data.robot);
                    let released = fleet::release::poll(&node_runner, &daemon, BOUND, lease);
                    block_in_place(|| Handle::current().block_on(released)).map_err(|error| {
                        release::Failure::new(release::FailureKind::Rejected, error.to_string())
                    })
                })
                .await
            });
            Ok(())
        },
    )
}
