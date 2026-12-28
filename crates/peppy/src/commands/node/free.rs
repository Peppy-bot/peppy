//! `peppy node free`: removes from the endpoints of an instance the writer
//! that holds each of them and every writer that no daemon confirms.

use crate::commands::CALLER_INSTANCE_ID;
use crate::context::AppContext;
use crate::error::Result;
use config::runtime::LinkTarget;
use core_node_api::encoding::{WriteFreeRequest, WriteFreeResponse};
use peppylib::core_node::transport::poll;
use std::fmt::Write;
use std::sync::Arc;
use std::time::Duration;

/// How long the command waits for the daemon, which asks the daemon of each
/// writer and ends the turns at the instance, at the same time for each of
/// them and within a few seconds.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) fn free(ctx: &Arc<AppContext>, target: &LinkTarget) -> Result<()> {
    print!(
        "{}",
        crate::commands::block_on(free_collecting(ctx, target))?
    );
    Ok(())
}

async fn free_collecting(ctx: &Arc<AppContext>, target: &LinkTarget) -> Result<String> {
    let conn = ctx.connect_to_daemon().await?;
    let request = WriteFreeRequest {
        instance_id: target.instance_id.clone(),
        endpoint: target.endpoint.clone(),
    };
    let answer = poll(
        &request,
        conn.messenger,
        &conn.core_node_name,
        CALLER_INSTANCE_ID,
        &conn.target_core_node,
        REQUEST_TIMEOUT,
    )
    .await
    .map_err(|error| {
        crate::commands::request_error(&format!("Failed to free `{target}`"), &error)
    })?;
    Ok(report(target, &answer))
}

/// One line per writer that the daemon removed, or one that says that it
/// removed none.
fn report(target: &LinkTarget, answer: &WriteFreeResponse) -> String {
    if answer.freed.is_empty() {
        return format!(
            "No writer holds `{target}`, and the daemon of each linked writer confirms it: nothing \
             to free\n"
        );
    }
    let mut out = String::new();
    for freed in &answer.freed {
        let why = if freed.held {
            "it had the write access"
        } else {
            "its daemon does not confirm that it runs"
        };
        let _ = writeln!(
            out,
            "Freed `{}/{}` from {}: {why}",
            target.instance_id, freed.endpoint, freed.writer
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::runtime::ProducerRef;
    use config::write_access::{ProcessId, WriterRef};
    use core_node_api::encoding::FreedWriter;

    fn removed(instance_id: &str, held: bool) -> FreedWriter {
        FreedWriter {
            endpoint: "arms/alpha.left".parse().expect("an endpoint"),
            writer: WriterRef {
                instance: ProducerRef::new("cloud", instance_id),
                link_id: "base".to_owned(),
                process: ProcessId(3),
            },
            held,
        }
    }

    #[test]
    fn the_report_names_each_removed_writer_and_why() {
        let target = "backbone_inst".parse().expect("an instance");
        assert_eq!(
            report(
                &target,
                &WriteFreeResponse {
                    freed: vec![removed("headset_inst", true), removed("panel_inst", false)],
                }
            ),
            "Freed `backbone_inst/arms/alpha.left` from `headset_inst/base` on core node \
             `cloud`: it had the write access\n\
             Freed `backbone_inst/arms/alpha.left` from `panel_inst/base` on core node \
             `cloud`: its daemon does not confirm that it runs\n"
        );
    }

    #[test]
    fn the_report_says_that_there_was_nothing_to_free() {
        let target = "backbone_inst/drive".parse().expect("a slot");
        let report = report(&target, &WriteFreeResponse { freed: Vec::new() });
        assert!(
            report.contains("`backbone_inst/drive`") && report.contains("nothing to free"),
            "{report}"
        );
    }
}
