//! The stack coordinator serves `robot_leases:v1`. Halt commands and move
//! checks follow a participant to its coordinator. A stack listing queries
//! only the daemon whose section it is rendering.

use super::{CALLER_INSTANCE_ID, GOAL_TIMEOUT, command_line_caller};
use crate::context::{AppContext, DaemonConnection};
use crate::error::{Error, Result};
use core_node_api::encoding::{StackListRequest, StackListResponse};
use daemon_config::daemon_interface::DaemonInterface;
use daemon_config::daemon_interface::robot_leases::{FleetLease, RobotLeasesMember};
use peppy_codec::consumer::{MemberBinding, ServiceClient};
use peppylib::core_node::transport::poll;
use peppylib::messaging::ProducerRef;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) fn set_halt(ctx: &AppContext, member: RobotLeasesMember) -> Result<()> {
    super::block_on(async {
        let conn = ctx.connect_to_daemon().await?;
        let daemon = fleet_daemon(&conn).await?;
        call(&conn, &daemon, member, GOAL_TIMEOUT).await?;
        Ok(())
    })
}

/// The daemon that serves the fleet that a command on `conn` reaches: the
/// daemon of the coordinator of the launch that the targeted daemon runs a
/// slice of, else the targeted daemon.
pub(crate) async fn fleet_daemon(conn: &DaemonConnection<'_>) -> Result<ProducerRef> {
    let targeted = stack_listing(conn, &conn.target_core_node).await?;
    let coordinator = match &targeted.launch {
        Some(launch) if launch.coordinator_core_node != targeted.core_node => {
            launch.coordinator_core_node.clone()
        }
        _ => return Ok(fleet_of(&targeted.core_node, &targeted.instance_id)),
    };
    let coordinating = stack_listing(conn, &coordinator).await.map_err(|error| {
        Error::ExecutionFailed(format!(
            "`{}` runs a slice of the launch that `{coordinator}` coordinates, whose daemon \
             serves the fleet: {error}",
            conn.target_core_node
        ))
    })?;
    Ok(fleet_of(&coordinating.core_node, &coordinating.instance_id))
}

/// The endpoint at which the daemon `instance_id` of `core_node` serves the
/// fleet.
pub(super) fn fleet_of(core_node: &str, instance_id: &str) -> ProducerRef {
    ProducerRef::new(core_node, instance_id).at(DaemonInterface::RobotLeases.endpoint())
}

/// The stack listing of the daemon of `core_node`, which names the daemon
/// and the launch of its slice.
async fn stack_listing(conn: &DaemonConnection<'_>, core_node: &str) -> Result<StackListResponse> {
    poll(
        &StackListRequest::new(),
        conn.messenger,
        &conn.core_node_name,
        CALLER_INSTANCE_ID,
        core_node,
        GOAL_TIMEOUT,
    )
    .await
    .map_err(|error| {
        Error::ExecutionFailed(format!(
            "The daemon of `{core_node}` did not list its stack: {error}"
        ))
    })
}

/// Calls the service `member` of `robot_leases:v1` on `daemon` with an empty request.
async fn call(
    conn: &DaemonConnection<'_>,
    daemon: &ProducerRef,
    member: RobotLeasesMember,
    timeout: Duration,
) -> Result<Value> {
    let document = DaemonInterface::RobotLeases.document();
    let name = member.name();
    let failed =
        |error: String| Error::ExecutionFailed(format!("`robot_leases.{name}` failed: {error}"));
    let client =
        ServiceClient::of_contract(document, name).map_err(|error| failed(error.to_string()))?;
    let binding =
        MemberBinding::of_contract(document, name).map_err(|error| failed(error.to_string()))?;
    client
        .call(
            conn.messenger,
            &command_line_caller(conn),
            &binding,
            daemon,
            &json!({}),
            timeout,
        )
        .await
        .map_err(|error| failed(error.to_string()))
}

/// The fields that `stack list` reads from the fleet listing.
#[derive(Debug, serde::Deserialize)]
pub(super) struct LeaseStatus {
    pub halted: bool,
    pub halted_by: String,
    pub leases: Vec<FleetLease>,
}

pub(super) async fn list(
    conn: &DaemonConnection<'_>,
    daemon: &ProducerRef,
    timeout: Duration,
) -> Result<LeaseStatus> {
    let answer = call(conn, daemon, RobotLeasesMember::List, timeout).await?;
    serde_json::from_value(answer).map_err(|error| {
        Error::ExecutionFailed(format!("The fleet listing does not parse: {error}"))
    })
}
