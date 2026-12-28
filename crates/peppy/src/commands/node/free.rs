//! `peppy node free`: removes from the endpoints of an instance the writer
//! that holds each of them and every writer that no daemon confirms.

use super::ImplementationSlots;
use crate::commands::CALLER_INSTANCE_ID;
use crate::context::AppContext;
use crate::error::Result;
use core_node_api::encoding::{WriteFreeRequest, WriteFreeResponse};
use peppylib::core_node::transport::poll;
use std::fmt::Write;
use std::sync::Arc;
use std::time::Duration;

/// How long the command waits for the daemon, which asks the daemon of each
/// writer and ends the turns at the instance, at the same time for each of
/// them and within a few seconds.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) fn free(ctx: &Arc<AppContext>, slots: &ImplementationSlots) -> Result<()> {
    print!(
        "{}",
        crate::commands::block_on(free_collecting(ctx, slots))?
    );
    Ok(())
}

async fn free_collecting(ctx: &Arc<AppContext>, slots: &ImplementationSlots) -> Result<String> {
    let conn = ctx.connect_to_daemon().await?;
    let request = WriteFreeRequest {
        instance_id: slots.instance_id.clone(),
        link_id: slots.link_id.clone(),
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
        crate::commands::request_error(&format!("Failed to free `{slots}`"), &error)
    })?;
    Ok(report(slots, &answer))
}

/// One line per writer that the daemon removed, or one that says that it
/// removed none.
fn report(slots: &ImplementationSlots, answer: &WriteFreeResponse) -> String {
    if answer.freed.is_empty() {
        return format!(
            "No writer holds `{slots}`, and the daemon of each linked writer confirms it: nothing \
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
            "Freed `{}` of `{}` from {}: {why}",
            freed.contract, slots.instance_id, freed.writer
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::parse_implementation_slots;
    use super::*;
    use config::runtime::ProducerRef;
    use config::write_access::{ContractKey, ProcessId, WriterRef};
    use core_node_api::encoding::FreedWriter;

    fn removed(instance_id: &str, held: bool) -> FreedWriter {
        FreedWriter {
            contract: ContractKey::new("drive_link", "v1"),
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
        let slots = parse_implementation_slots("backbone_inst").expect("an instance");
        assert_eq!(
            report(
                &slots,
                &WriteFreeResponse {
                    freed: vec![removed("headset_inst", true), removed("panel_inst", false)],
                }
            ),
            "Freed `drive_link:v1` of `backbone_inst` from `headset_inst/base` on core node \
             `cloud`: it had the write access\n\
             Freed `drive_link:v1` of `backbone_inst` from `panel_inst/base` on core node \
             `cloud`: its daemon does not confirm that it runs\n"
        );
    }

    #[test]
    fn the_report_says_that_there_was_nothing_to_free() {
        let slots = parse_implementation_slots("backbone_inst/drive").expect("a slot");
        let report = report(&slots, &WriteFreeResponse { freed: Vec::new() });
        assert!(
            report.contains("`backbone_inst/drive`") && report.contains("nothing to free"),
            "{report}"
        );
    }
}
